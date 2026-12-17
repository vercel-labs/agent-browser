use std::collections::{HashMap, HashSet};

use serde::Serialize;
use serde_json::{json, Value};

use super::actions::DaemonState;
use super::bidi::client::SANDBOX;
use super::bidi::session::BidiSession;
use super::cdp::client::CdpClient;
use super::origin_policy::{collect_frame_tree, FrameNode};
use super::policy::{
    rule_matches_action, ActionPolicy, OriginPattern, OriginPatternSpec, OriginRule, PolicyResult,
};

const AB_GUARD_WORLD: &str = "ab_guard";

const KEY_INPUT_ACTIONS: &[&str] = &[
    "fill",
    "type",
    "keyboard_type",
    "inserttext",
    "press",
    "keydown",
    "keyup",
    "keyboard_key",
    "input_keyboard",
];

const MOUSE_INPUT_ACTIONS: &[&str] = &[
    "click",
    "dblclick",
    "tap",
    "mousedown",
    "mouseup",
    "mousemove",
    "mouse",
    "input_mouse",
    "wheel",
    "input_touch",
];

const GUARD_INSTALL_JS: &str = r#"function (key, mouse) {
  const state = globalThis.__abGuard;
  if (state) {
    state.key = key;
    state.mouse = mouse;
    return;
  }
  globalThis.__abGuard = { key, mouse };
  const block = (event, isKey) => {
    if (!event.isTrusted) return;
    const current = globalThis.__abGuard;
    if ((isKey && current.key) || (!isKey && current.mouse)) {
      event.stopImmediatePropagation();
      event.preventDefault();
    }
  };
  for (const type of ["keydown", "keypress", "keyup", "beforeinput", "input", "textInput", "paste"]) {
    window.addEventListener(type, (event) => block(event, true), { capture: true, passive: false });
  }
  for (const type of ["pointerdown", "pointerup", "mousedown", "mouseup", "click", "dblclick", "auxclick", "contextmenu", "wheel"]) {
    window.addEventListener(type, (event) => block(event, false), { capture: true, passive: false });
  }
}"#;

const ORIGIN_GUARD_EVAL_JS: &str = r#"  const defaultPort = (scheme) =>
    scheme === "http" || scheme === "ws" ? 80 : scheme === "https" || scheme === "wss" ? 443 : null;
  const parsePort = (text) => {
    if (!/^[0-9]+$/.test(text)) return null;
    const port = Number(text);
    return port > 0 && port <= 65535 ? port : null;
  };
  const parseOrigin = (value) => {
    if (!value || value === "null") return null;
    if (value === "file://") return { scheme: "file", host: "", port: null };
    const split = value.indexOf("://");
    if (split <= 0) return null;
    const scheme = value.slice(0, split).toLowerCase();
    const authority = value.slice(split + 3);
    if (!authority || /[/?#@\s]/.test(authority)) return null;
    let host = authority;
    let rawPort = null;
    if (authority.startsWith("[")) {
      const close = authority.indexOf("]");
      if (close < 0) return null;
      host = authority.slice(0, close + 1);
      const rest = authority.slice(close + 1);
      if (rest) {
        if (!rest.startsWith(":")) return null;
        rawPort = rest.slice(1);
      }
    } else {
      const colon = authority.indexOf(":");
      if (colon >= 0) {
        if (authority.indexOf(":", colon + 1) >= 0) return null;
        host = authority.slice(0, colon);
        rawPort = authority.slice(colon + 1);
      }
    }
    if (!host) return null;
    let port = null;
    if (rawPort != null) {
      port = parsePort(rawPort);
      if (port == null) return null;
    }
    const def = defaultPort(scheme);
    if (port != null && port === def) port = null;
    return { scheme, host: host.toLowerCase(), port };
  };
  let origin = "";
  try {
    origin = location.origin || "";
  } catch (error) {
    origin = "";
  }
  if (!origin || origin === "null") {
    try {
      origin = new URL(location.href).origin || "";
    } catch (error) {
      origin = "";
    }
  }
  if (origin === "null") origin = "";
  const parsed = parseOrigin(origin);
  const matches = config.rules.filter((rule) => {
    const spec = rule.pattern;
    if (spec.fileOnly) return origin === "file://";
    if (spec.anyOrigin) return origin.length > 0;
    if (!parsed || parsed.scheme === "file") return false;
    if (spec.scheme != null && spec.scheme !== parsed.scheme) return false;
    if (!spec.anyHost) {
      if (spec.hostExact != null) {
        if (spec.hostExact !== parsed.host) return false;
      } else if (spec.hostSuffix != null) {
        if (parsed.host !== spec.hostSuffix && !parsed.host.endsWith("." + spec.hostSuffix)) return false;
      } else {
        return false;
      }
    }
    if (spec.anyPort) return true;
    if (spec.port == null) return parsed.port == null;
    const def = defaultPort(parsed.scheme);
    return (spec.port === def ? null : spec.port) === parsed.port;
  });
  const anyField = (field) => matches.some((rule) => rule[field]);
  const restricted = (field) => matches.some((rule) => rule.hasAllowList && !rule[field]);
  let blockKey;
  let blockMouse;
  if (config.loadError) {
    blockKey = true;
    blockMouse = true;
  } else if (config.defaultDeny) {
    blockKey = config.globalDenyKey || anyField("denyKey") || (!config.globalAllowKey && !anyField("allowKey"));
    blockMouse = config.globalDenyMouse || anyField("denyMouse") || (!config.globalAllowMouse && !anyField("allowMouse"));
  } else {
    blockKey = config.globalDenyKey || anyField("denyKey") || restricted("allowKey");
    blockMouse = config.globalDenyMouse || anyField("denyMouse") || restricted("allowMouse");
  }"#;

/// Which input classes the page guard blocks for a frame's effective origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct GuardMode {
    block_key: bool,
    block_mouse: bool,
}

impl GuardMode {
    fn is_active(&self) -> bool {
        self.block_key || self.block_mouse
    }

    /// Derives the guard mode for `origin` from the same policy checks the action gate uses.
    fn for_origin(policy: Option<&ActionPolicy>, origin: Option<&str>) -> Self {
        let Some(policy) = policy else {
            return Self::default();
        };
        if policy.has_load_error() {
            return Self {
                block_key: true,
                block_mouse: true,
            };
        }
        let blocked = |actions: &[&str]| {
            actions.iter().any(|action| {
                matches!(
                    policy.check_for_origin(action, origin),
                    PolicyResult::Deny(_)
                )
            })
        };
        Self {
            block_key: blocked(KEY_INPUT_ACTIONS),
            block_mouse: blocked(MOUSE_INPUT_ACTIONS),
        }
    }
}

/// Whether the policy can deny key or mouse input for at least one origin, or failed to load.
fn policy_can_deny_input(policy: Option<&ActionPolicy>) -> bool {
    let Some(policy) = policy else {
        return false;
    };
    if policy.has_load_error() {
        return true;
    }
    KEY_INPUT_ACTIONS
        .iter()
        .chain(MOUSE_INPUT_ACTIONS.iter())
        .any(|action| {
            policy.is_globally_denied(action)
                || matches!(policy.check(action), PolicyResult::Deny(_))
                || policy.could_be_restricted_by_origin(action)
        })
}

/// Whether a frame's current document has the guard armed, and with which mode.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FrameGuardState {
    Unarmed,
    Armed {
        session_id: String,
        loader_id: String,
        mode: GuardMode,
    },
}

/// The next guard action required to bring a frame from its current state to its desired mode.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GuardTransition {
    NoOp,
    Arm {
        frame_id: String,
        session_id: String,
        loader_id: String,
        mode: GuardMode,
    },
    Disarm {
        frame_id: String,
        session_id: String,
        loader_id: String,
    },
}

/// Decides whether a frame must be armed, disarmed, or left alone for its current document.
fn plan_transition(
    current: &FrameGuardState,
    frame_id: &str,
    session_id: &str,
    loader_id: &str,
    desired: GuardMode,
) -> GuardTransition {
    match current {
        FrameGuardState::Unarmed => {
            if desired.is_active() {
                GuardTransition::Arm {
                    frame_id: frame_id.to_string(),
                    session_id: session_id.to_string(),
                    loader_id: loader_id.to_string(),
                    mode: desired,
                }
            } else {
                GuardTransition::NoOp
            }
        }
        FrameGuardState::Armed {
            session_id: current_session,
            loader_id: current_loader,
            mode: current_mode,
        } => {
            let same_document = current_session == session_id && current_loader == loader_id;
            if desired.is_active() {
                if same_document && *current_mode == desired {
                    GuardTransition::NoOp
                } else {
                    GuardTransition::Arm {
                        frame_id: frame_id.to_string(),
                        session_id: session_id.to_string(),
                        loader_id: loader_id.to_string(),
                        mode: desired,
                    }
                }
            } else if same_document {
                GuardTransition::Disarm {
                    frame_id: frame_id.to_string(),
                    session_id: session_id.to_string(),
                    loader_id: loader_id.to_string(),
                }
            } else {
                GuardTransition::NoOp
            }
        }
    }
}

/// Per-tab record of armed frames, installed init scripts, and the policy they were synced from.
#[derive(Debug, Default)]
pub(crate) struct AbGuardTracker {
    frames: HashMap<String, FrameGuardState>,
    init_scripts: HashMap<String, (String, String)>,
    bidi_preload_script: Option<(String, String)>,
    policy_signature: Option<String>,
}

impl AbGuardTracker {
    fn clear(&mut self) {
        self.frames.clear();
        self.init_scripts.clear();
        self.bidi_preload_script = None;
        self.policy_signature = None;
    }

    fn forget_frame(&mut self, frame_id: &str) {
        self.frames.remove(frame_id);
    }

    fn forget_session(&mut self, session_id: &str) {
        self.frames.retain(|_, state| {
            !matches!(
                state,
                FrameGuardState::Armed { session_id: armed, .. } if armed == session_id
            )
        });
        self.init_scripts.remove(session_id);
    }

    /// Whether the policy differs from the one the tracker was last synced with.
    fn policy_changed(&self, policy: Option<&ActionPolicy>) -> bool {
        policy_signature(policy) != self.policy_signature
    }
}

fn policy_signature(policy: Option<&ActionPolicy>) -> Option<String> {
    let policy = policy?;
    let serialized = serde_json::to_string(policy).unwrap_or_default();
    Some(format!("{}|{}", serialized, policy.has_load_error()))
}

fn build_frame_apply_script(mode: GuardMode) -> String {
    format!(
        "({GUARD_INSTALL_JS})({}, {})",
        mode.block_key, mode.block_mouse
    )
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsGuardRule {
    pattern: OriginPatternSpec,
    deny_key: bool,
    deny_mouse: bool,
    allow_key: bool,
    allow_mouse: bool,
    has_allow_list: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsGuardConfig {
    load_error: bool,
    default_deny: bool,
    global_deny_key: bool,
    global_deny_mouse: bool,
    global_allow_key: bool,
    global_allow_mouse: bool,
    rules: Vec<JsGuardRule>,
}

fn rule_matches_any(list: Option<&[String]>, actions: &[&str]) -> bool {
    actions
        .iter()
        .any(|action| rule_matches_action(list, action))
}

fn build_guard_rule(pattern: &OriginPattern, rule: &OriginRule) -> JsGuardRule {
    JsGuardRule {
        pattern: pattern.to_spec(),
        deny_key: rule_matches_any(rule.deny.as_deref(), KEY_INPUT_ACTIONS),
        deny_mouse: rule_matches_any(rule.deny.as_deref(), MOUSE_INPUT_ACTIONS),
        allow_key: rule_matches_any(rule.allow.as_deref(), KEY_INPUT_ACTIONS),
        allow_mouse: rule_matches_any(rule.allow.as_deref(), MOUSE_INPUT_ACTIONS),
        has_allow_list: rule.allow.is_some(),
    }
}

fn build_guard_config(policy: &ActionPolicy) -> JsGuardConfig {
    let globally_allowed = |actions: &[&str]| {
        actions
            .iter()
            .all(|action| !matches!(policy.check(action), PolicyResult::Deny(_)))
    };
    JsGuardConfig {
        load_error: policy.has_load_error(),
        default_deny: policy.is_default_deny(),
        global_deny_key: KEY_INPUT_ACTIONS
            .iter()
            .any(|action| policy.is_globally_denied(action)),
        global_deny_mouse: MOUSE_INPUT_ACTIONS
            .iter()
            .any(|action| policy.is_globally_denied(action)),
        global_allow_key: globally_allowed(KEY_INPUT_ACTIONS),
        global_allow_mouse: globally_allowed(MOUSE_INPUT_ACTIONS),
        rules: policy
            .origin_rules()
            .iter()
            .map(|(pattern, rule)| build_guard_rule(pattern, rule))
            .collect(),
    }
}

fn build_init_script(policy: &ActionPolicy) -> String {
    let config = build_guard_config(policy);
    let config_json = serde_json::to_string(&config).unwrap_or_default();
    format!(
        "(() => {{\n  const config = {config_json};\n{ORIGIN_GUARD_EVAL_JS}\n  ({GUARD_INSTALL_JS})(blockKey, blockMouse);\n}})();"
    )
}

/// Syncs the active tab's frames and sessions to the guard mode the current policy requires.
async fn sync_cdp_tab(
    tracker: &mut AbGuardTracker,
    client: &CdpClient,
    top_session_id: &str,
    iframe_sessions: &HashMap<String, String>,
    policy: Option<&ActionPolicy>,
) {
    tracker.policy_signature = policy_signature(policy);
    let can_deny = policy_can_deny_input(policy);
    if !can_deny && tracker.frames.is_empty() && tracker.init_scripts.is_empty() {
        return;
    }
    let tree = collect_frame_tree(client, top_session_id, iframe_sessions).await;
    let mut sessions = vec![top_session_id.to_string()];
    for session_id in iframe_sessions.values() {
        if !sessions.iter().any(|known| known == session_id) {
            sessions.push(session_id.clone());
        }
    }
    if can_deny {
        let source = build_init_script(policy.expect("checked can_deny above"));
        for session_id in &sessions {
            let unchanged = tracker
                .init_scripts
                .get(session_id)
                .is_some_and(|(_, existing)| existing == &source);
            if unchanged {
                continue;
            }
            if let Some((old_identifier, _)) = tracker.init_scripts.remove(session_id) {
                let _ = client
                    .send_command(
                        "Page.removeScriptToEvaluateOnNewDocument",
                        Some(json!({ "identifier": old_identifier })),
                        Some(session_id),
                    )
                    .await;
            }
            let added = client
                .send_command(
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": source, "worldName": AB_GUARD_WORLD })),
                    Some(session_id),
                )
                .await;
            if let Ok(result) = added {
                if let Some(identifier) = result.get("identifier").and_then(Value::as_str) {
                    tracker
                        .init_scripts
                        .insert(session_id.clone(), (identifier.to_string(), source.clone()));
                }
            }
        }
    } else {
        let registered: Vec<(String, String)> = tracker
            .init_scripts
            .drain()
            .map(|(session_id, (identifier, _))| (session_id, identifier))
            .collect();
        for (session_id, identifier) in registered {
            let _ = client
                .send_command(
                    "Page.removeScriptToEvaluateOnNewDocument",
                    Some(json!({ "identifier": identifier })),
                    Some(&session_id),
                )
                .await;
        }
    }
    let live_frames: Vec<&FrameNode> = tree.frames().collect();
    let live_ids: HashSet<&str> = live_frames
        .iter()
        .map(|node| node.frame_id.as_str())
        .collect();
    tracker
        .frames
        .retain(|frame_id, _| live_ids.contains(frame_id.as_str()));
    for node in live_frames {
        let desired = GuardMode::for_origin(policy, node.effective_origin.as_deref());
        let current = tracker
            .frames
            .get(&node.frame_id)
            .cloned()
            .unwrap_or(FrameGuardState::Unarmed);
        let transition = plan_transition(
            &current,
            &node.frame_id,
            &node.session_id,
            node.loader_id.as_deref().unwrap_or_default(),
            desired,
        );
        match transition {
            GuardTransition::NoOp => {
                if !desired.is_active() {
                    tracker.frames.remove(&node.frame_id);
                }
            }
            GuardTransition::Arm {
                frame_id,
                session_id,
                loader_id,
                mode,
            } => {
                if apply_guard_to_frame(client, &session_id, &frame_id, mode)
                    .await
                    .is_ok()
                {
                    tracker.frames.insert(
                        frame_id,
                        FrameGuardState::Armed {
                            session_id,
                            loader_id,
                            mode,
                        },
                    );
                }
            }
            GuardTransition::Disarm {
                frame_id,
                session_id,
                ..
            } => {
                let _ = apply_guard_to_frame(client, &session_id, &frame_id, GuardMode::default())
                    .await;
                tracker.frames.remove(&frame_id);
            }
        }
    }
}

async fn apply_guard_to_frame(
    client: &CdpClient,
    session_id: &str,
    frame_id: &str,
    mode: GuardMode,
) -> Result<(), String> {
    let world = client
        .send_command(
            "Page.createIsolatedWorld",
            Some(json!({ "frameId": frame_id, "worldName": AB_GUARD_WORLD })),
            Some(session_id),
        )
        .await?;
    let execution_context_id = world
        .get("executionContextId")
        .and_then(Value::as_i64)
        .ok_or_else(|| "Page.createIsolatedWorld returned no executionContextId".to_string())?;
    let evaluated = client
        .send_command(
            "Runtime.evaluate",
            Some(json!({
                "contextId": execution_context_id,
                "expression": build_frame_apply_script(mode),
                "returnByValue": true,
            })),
            Some(session_id),
        )
        .await?;
    if let Some(details) = evaluated.get("exceptionDetails") {
        let message = details
            .get("exception")
            .and_then(|exception| exception.get("description"))
            .or_else(|| details.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("guard installation failed");
        return Err(format!("guard installation failed: {message}"));
    }
    Ok(())
}

async fn prepare_preexisting_iframe_session(client: &CdpClient, session_id: &str) {
    let _ = client
        .send_command_no_params("Page.enable", Some(session_id))
        .await;
    let _ = client
        .send_command_no_params("Runtime.enable", Some(session_id))
        .await;
    let _ = client
        .send_command_no_params("DOM.enable", Some(session_id))
        .await;
    let _ = client
        .send_command_no_params("Accessibility.enable", Some(session_id))
        .await;
    let _ = client
        .send_command(
            "Target.setAutoAttach",
            Some(json!({
                "autoAttach": true,
                "waitForDebuggerOnStart": false,
                "flatten": true
            })),
            Some(session_id),
        )
        .await;
    let _ = client
        .send_command_no_wait("Runtime.runIfWaitingForDebugger", None, Some(session_id))
        .await;
}

async fn seed_attached_iframe_sessions(state: &mut DaemonState) {
    let Some(client) = state.browser.as_ref().map(|mgr| mgr.client.clone()) else {
        return;
    };
    for (frame_id, session_id) in client.attached_iframe_sessions() {
        if state.iframe_sessions.get(&frame_id) == Some(&session_id) {
            continue;
        }
        state.iframe_sessions.insert(frame_id, session_id.clone());
        prepare_preexisting_iframe_session(&client, &session_id).await;
    }
}

fn url_origin(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() == "file" {
        return Some("file://".to_string());
    }
    parsed
        .origin()
        .is_tuple()
        .then(|| parsed.origin().ascii_serialization())
}

fn effective_origin(origin: Option<&str>, url: &str, tree_url: &str) -> Option<String> {
    if let Some(origin) = origin.filter(|origin| {
        !origin.is_empty() && *origin != "://" && !origin.eq_ignore_ascii_case("null")
    }) {
        if origin == "file://" {
            return Some("file://".to_string());
        }
        if let Some(normalized) = url_origin(origin) {
            return Some(normalized);
        }
    }
    url_origin(url).or_else(|| url_origin(tree_url))
}

fn flatten_bidi_contexts(entries: &Value, contexts: &mut Vec<(String, String)>) {
    let Some(entries) = entries.as_array() else {
        return;
    };
    for entry in entries {
        if let Some(context) = entry.get("context").and_then(Value::as_str) {
            let url = entry.get("url").and_then(Value::as_str).unwrap_or("");
            contexts.push((context.to_string(), url.to_string()));
        }
        if let Some(children) = entry.get("children") {
            flatten_bidi_contexts(children, contexts);
        }
    }
}

async fn collect_bidi_contexts(ff: &BidiSession) -> Vec<(String, String)> {
    let mut contexts = Vec::new();
    let Ok(tree) = ff.bidi.send("browsingContext.getTree", json!({})).await else {
        return contexts;
    };
    if let Some(entries) = tree.get("contexts") {
        flatten_bidi_contexts(entries, &mut contexts);
    }
    contexts
}

async fn sync_bidi_preload_script(
    tracker: &mut AbGuardTracker,
    ff: &BidiSession,
    policy: Option<&ActionPolicy>,
    can_deny: bool,
) {
    if can_deny {
        if let Some(policy) = policy {
            let source = format!("() => {{ {} }}", build_init_script(policy));
            let unchanged = tracker
                .bidi_preload_script
                .as_ref()
                .is_some_and(|(_, existing)| existing == &source);
            if !unchanged {
                if let Some((old_id, _)) = tracker.bidi_preload_script.take() {
                    let _ = ff
                        .bidi
                        .send("script.removePreloadScript", json!({ "script": old_id }))
                        .await;
                }
                let added = ff
                    .bidi
                    .send(
                        "script.addPreloadScript",
                        json!({
                            "functionDeclaration": source,
                            "sandbox": AB_GUARD_WORLD
                        }),
                    )
                    .await;
                if let Ok(result) = added {
                    if let Some(script_id) = result.get("script").and_then(Value::as_str) {
                        tracker.bidi_preload_script = Some((script_id.to_string(), source));
                    }
                }
            }
        }
    } else if let Some((old_id, _)) = tracker.bidi_preload_script.take() {
        let _ = ff
            .bidi
            .send("script.removePreloadScript", json!({ "script": old_id }))
            .await;
    }
}

async fn sync_bidi(tracker: &mut AbGuardTracker, ff: &BidiSession, policy: Option<&ActionPolicy>) {
    tracker.policy_signature = policy_signature(policy);
    let can_deny = policy_can_deny_input(policy);
    if !can_deny && tracker.frames.is_empty() && tracker.bidi_preload_script.is_none() {
        return;
    }
    sync_bidi_preload_script(tracker, ff, policy, can_deny).await;
    let contexts = collect_bidi_contexts(ff).await;
    let live: HashSet<&str> = contexts
        .iter()
        .map(|(context, _)| context.as_str())
        .collect();
    tracker
        .frames
        .retain(|context, _| live.contains(context.as_str()));
    for (context_id, tree_url) in contexts {
        let probe = ff
            .bidi
            .call_function_in_sandbox(
                &context_id,
                SANDBOX,
                "() => ({ origin: location.origin, url: location.href })",
                vec![],
            )
            .await
            .ok();
        let doc_origin = probe
            .as_ref()
            .and_then(|value| value.get("origin"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let doc_url = probe
            .as_ref()
            .and_then(|value| value.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let origin = effective_origin(Some(doc_origin), doc_url, &tree_url);
        let desired = GuardMode::for_origin(policy, origin.as_deref());
        let loader_id = super::bidi::target::current_document_id(ff, &context_id)
            .await
            .unwrap_or_else(|| tree_url.clone());
        let current = tracker
            .frames
            .get(&context_id)
            .cloned()
            .unwrap_or(FrameGuardState::Unarmed);
        let transition = plan_transition(&current, &context_id, &context_id, &loader_id, desired);
        match transition {
            GuardTransition::NoOp => {
                if !desired.is_active() {
                    tracker.frames.remove(&context_id);
                }
            }
            GuardTransition::Arm {
                frame_id,
                session_id,
                loader_id,
                mode,
            } => {
                let script = format!("() => {}", build_frame_apply_script(mode));
                if ff
                    .bidi
                    .call_function_in_sandbox(&context_id, AB_GUARD_WORLD, &script, vec![])
                    .await
                    .is_ok()
                {
                    tracker.frames.insert(
                        frame_id,
                        FrameGuardState::Armed {
                            session_id,
                            loader_id,
                            mode,
                        },
                    );
                }
            }
            GuardTransition::Disarm { frame_id, .. } => {
                let script = format!("() => {}", build_frame_apply_script(GuardMode::default()));
                let _ = ff
                    .bidi
                    .call_function_in_sandbox(&context_id, AB_GUARD_WORLD, &script, vec![])
                    .await;
                tracker.frames.remove(&frame_id);
            }
        }
    }
}

/// Returns whether the policy differs from the one the guard was last synced with.
pub(crate) fn policy_changed(state: &DaemonState) -> bool {
    state.ab_guard.policy_changed(state.policy.as_ref())
}

/// Clears all guard tracking state.
pub(crate) fn clear(state: &mut DaemonState) {
    state.ab_guard.clear();
}

/// Drops tracking for one frame.
pub(crate) fn forget_frame(state: &mut DaemonState, frame_id: &str) {
    state.ab_guard.forget_frame(frame_id);
}

/// Drops tracking for one session.
pub(crate) fn forget_session(state: &mut DaemonState, session_id: &str) {
    state.ab_guard.forget_session(session_id);
}

/// Syncs the active browser engine's frames and preload scripts to the current policy.
pub(crate) async fn sync(state: &mut DaemonState) {
    if state.browser.is_some() {
        let should_seed = policy_can_deny_input(state.policy.as_ref())
            || state
                .policy
                .as_ref()
                .is_some_and(|policy| policy.has_origins());
        if should_seed {
            seed_attached_iframe_sessions(state).await;
        }
        let top_session_id = state
            .browser
            .as_ref()
            .and_then(|mgr| mgr.active_session_id().ok())
            .map(str::to_string);
        let Some(top_session_id) = top_session_id else {
            state.ab_guard.policy_signature = policy_signature(state.policy.as_ref());
            return;
        };
        let DaemonState {
            browser,
            ab_guard,
            iframe_sessions,
            policy,
            ..
        } = state;
        if let Some(mgr) = browser.as_ref() {
            sync_cdp_tab(
                ab_guard,
                &mgr.client,
                &top_session_id,
                iframe_sessions,
                policy.as_ref(),
            )
            .await;
        }
        return;
    }
    if state.bidi.is_some() {
        let DaemonState {
            bidi,
            ab_guard,
            policy,
            ..
        } = state;
        if let Some(ff) = bidi.as_ref() {
            sync_bidi(ab_guard, ff, policy.as_ref()).await;
        }
        return;
    }
    state.ab_guard.policy_signature = policy_signature(state.policy.as_ref());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy_from_json(json: &str) -> ActionPolicy {
        serde_json::from_str(json).expect("valid action policy")
    }

    #[test]
    fn guard_mode_for_origin_tracks_key_and_mouse_denials() {
        let fill = policy_from_json(r#"{"origins":{"https://blocked.example":{"deny":["fill"]}}}"#);
        assert_eq!(
            GuardMode::for_origin(Some(&fill), Some("https://blocked.example")),
            GuardMode {
                block_key: true,
                block_mouse: false
            }
        );
        assert_eq!(
            GuardMode::for_origin(Some(&fill), Some("https://safe.example")),
            GuardMode::default()
        );

        let click =
            policy_from_json(r#"{"origins":{"https://blocked.example":{"deny":["click"]}}}"#);
        assert_eq!(
            GuardMode::for_origin(Some(&click), Some("https://blocked.example")),
            GuardMode {
                block_key: false,
                block_mouse: true
            }
        );

        let interact =
            policy_from_json(r#"{"origins":{"https://blocked.example":{"deny":["interact"]}}}"#);
        assert_eq!(
            GuardMode::for_origin(Some(&interact), Some("https://blocked.example")),
            GuardMode {
                block_key: true,
                block_mouse: true
            }
        );

        let eval = policy_from_json(r#"{"origins":{"https://blocked.example":{"deny":["eval"]}}}"#);
        assert_eq!(
            GuardMode::for_origin(Some(&eval), Some("https://blocked.example")),
            GuardMode::default()
        );

        let confirm =
            policy_from_json(r#"{"origins":{"https://blocked.example":{"confirm":["click"]}}}"#);
        assert_eq!(
            GuardMode::for_origin(Some(&confirm), Some("https://blocked.example")),
            GuardMode::default()
        );

        let load_error = ActionPolicy::from_path("/nonexistent/ab-guard-policy.json");
        assert!(load_error.has_load_error());
        assert_eq!(
            GuardMode::for_origin(Some(&load_error), Some("https://any.example")),
            GuardMode {
                block_key: true,
                block_mouse: true
            }
        );
        assert_eq!(
            GuardMode::for_origin(None, Some("https://any.example")),
            GuardMode::default()
        );
    }

    #[test]
    fn state_machine_plans_exact_arm_noop_rearm_and_disarm_transitions() {
        let active = GuardMode {
            block_key: true,
            block_mouse: false,
        };
        let other = GuardMode {
            block_key: false,
            block_mouse: true,
        };
        let idle = GuardMode::default();
        assert_eq!(
            plan_transition(&FrameGuardState::Unarmed, "f1", "s1", "l1", idle),
            GuardTransition::NoOp
        );
        assert_eq!(
            plan_transition(&FrameGuardState::Unarmed, "f1", "s1", "l1", active),
            GuardTransition::Arm {
                frame_id: "f1".to_string(),
                session_id: "s1".to_string(),
                loader_id: "l1".to_string(),
                mode: active
            }
        );
        let armed = FrameGuardState::Armed {
            session_id: "s1".to_string(),
            loader_id: "l1".to_string(),
            mode: active,
        };
        assert_eq!(
            plan_transition(&armed, "f1", "s1", "l1", active),
            GuardTransition::NoOp
        );
        assert_eq!(
            plan_transition(&armed, "f1", "s1", "l1", other),
            GuardTransition::Arm {
                frame_id: "f1".to_string(),
                session_id: "s1".to_string(),
                loader_id: "l1".to_string(),
                mode: other
            }
        );
        assert_eq!(
            plan_transition(&armed, "f1", "s1", "l2", active),
            GuardTransition::Arm {
                frame_id: "f1".to_string(),
                session_id: "s1".to_string(),
                loader_id: "l2".to_string(),
                mode: active
            }
        );
        assert_eq!(
            plan_transition(&armed, "f1", "s2", "l1", active),
            GuardTransition::Arm {
                frame_id: "f1".to_string(),
                session_id: "s2".to_string(),
                loader_id: "l1".to_string(),
                mode: active
            }
        );
        assert_eq!(
            plan_transition(&armed, "f1", "s1", "l1", idle),
            GuardTransition::Disarm {
                frame_id: "f1".to_string(),
                session_id: "s1".to_string(),
                loader_id: "l1".to_string()
            }
        );
        assert_eq!(
            plan_transition(&armed, "f1", "s1", "l2", idle),
            GuardTransition::NoOp
        );
        assert_eq!(
            plan_transition(&armed, "f1", "s2", "l1", idle),
            GuardTransition::NoOp
        );
    }

    #[test]
    fn init_script_embeds_normalized_origin_rules() {
        let policy = policy_from_json(
            r#"{"origins":{"HTTPS://Example.COM":{"deny":["fill"]},"*":{"allow":["interact"]}}}"#,
        );
        let script = build_init_script(&policy);
        assert!(script.contains("\"scheme\":\"https\""), "{script}");
        assert!(script.contains("\"hostExact\":\"example.com\""), "{script}");
        assert!(!script.contains("Example.COM"), "{script}");
        assert!(script.contains("\"denyKey\":true"), "{script}");
        assert!(script.contains("\"denyMouse\":false"), "{script}");
        assert!(script.contains("\"anyOrigin\":true"), "{script}");
        assert!(script.contains("\"hasAllowList\":true"), "{script}");
        assert!(script.contains("globalThis.__abGuard"), "{script}");
        assert!(script.contains("event.isTrusted"), "{script}");
    }

    #[test]
    fn bidi_context_tree_flattens_nested_children() {
        let tree = json!({
            "contexts": [
                {
                    "context": "top",
                    "url": "https://top.example/",
                    "children": [
                        {
                            "context": "child",
                            "url": "https://child.example/frame",
                            "children": [
                                { "context": "grand", "url": "about:blank" }
                            ]
                        }
                    ]
                }
            ]
        });
        let mut contexts = Vec::new();
        flatten_bidi_contexts(tree.get("contexts").expect("contexts"), &mut contexts);
        assert_eq!(
            contexts,
            vec![
                ("top".to_string(), "https://top.example/".to_string()),
                (
                    "child".to_string(),
                    "https://child.example/frame".to_string()
                ),
                ("grand".to_string(), "about:blank".to_string()),
            ]
        );
    }

    #[test]
    fn effective_origin_prefers_real_origin_and_falls_back_to_urls() {
        assert_eq!(
            effective_origin(
                Some("HTTPS://Example.COM:443"),
                "https://ignored.example/",
                "https://tree.example/"
            ),
            Some("https://example.com".to_string())
        );
        assert_eq!(
            effective_origin(Some("null"), "", "https://tree.example/page"),
            Some("https://tree.example".to_string())
        );
        assert_eq!(
            effective_origin(Some(""), "about:blank", "https://tree.example/page"),
            Some("https://tree.example".to_string())
        );
        assert_eq!(
            effective_origin(Some("file://"), "about:blank", ""),
            Some("file://".to_string())
        );
    }

    #[test]
    fn frame_apply_scripts_are_expression_and_arrow_forms() {
        let mode = GuardMode {
            block_key: true,
            block_mouse: false,
        };
        let cdp = build_frame_apply_script(mode);
        assert!(cdp.starts_with("(function (key, mouse)"), "{cdp}");
        assert!(cdp.ends_with("(true, false)"), "{cdp}");
        let bidi = format!("() => {}", build_frame_apply_script(mode));
        assert!(bidi.starts_with("() => (function (key, mouse)"), "{bidi}");
        assert!(!bidi.ends_with(';'), "{bidi}");
    }

    #[test]
    fn tracker_clear_and_forget_session_drop_owned_state() {
        let mut tracker = AbGuardTracker::default();
        tracker.policy_signature = Some("policy".to_string());
        tracker.bidi_preload_script = Some(("script-id".to_string(), "source".to_string()));
        tracker.frames.insert(
            "frame".to_string(),
            FrameGuardState::Armed {
                session_id: "session".to_string(),
                loader_id: "loader".to_string(),
                mode: GuardMode {
                    block_key: true,
                    block_mouse: false,
                },
            },
        );
        tracker.init_scripts.insert(
            "session".to_string(),
            ("init".to_string(), "src".to_string()),
        );
        tracker.forget_session("session");
        assert!(tracker.frames.is_empty());
        assert!(tracker.init_scripts.is_empty());
        tracker.clear();
        assert!(tracker.bidi_preload_script.is_none());
        assert!(tracker.policy_signature.is_none());
    }
}
