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

const KEY_INPUT_ACTIONS: &[&str] = &["fill", "type", "press"];

const MOUSE_INPUT_ACTIONS: &[&str] = &["click"];

const KEY_MASK: u64 = (1u64 << KEY_INPUT_ACTIONS.len()) - 1;
const MOUSE_MASK: u64 = ((1u64 << MOUSE_INPUT_ACTIONS.len()) - 1) << KEY_INPUT_ACTIONS.len();

const GUARD_INSTALL_JS: &str = r#"function (key, mouse) {
  const existing = globalThis.__abGuard;
  if (!key && !mouse) {
    if (existing && Array.isArray(existing.listeners)) {
      for (const listener of existing.listeners) {
        window.removeEventListener(listener.type, listener.handler, true);
      }
    }
    delete globalThis.__abGuard;
    return;
  }
  if (existing && Array.isArray(existing.listeners)) {
    existing.key = key;
    existing.mouse = mouse;
    return;
  }
  const state = { key, mouse, listeners: [] };
  globalThis.__abGuard = state;
  const block = (event, isKey) => {
    if (!event.isTrusted) return;
    const current = globalThis.__abGuard;
    if (!current) return;
    if ((isKey && current.key) || (!isKey && current.mouse)) {
      event.stopImmediatePropagation();
      event.preventDefault();
    }
  };
  const attach = (type, isKey) => {
    const handler = (event) => block(event, isKey);
    window.addEventListener(type, handler, { capture: true, passive: false });
    state.listeners.push({ type, handler });
  };
  for (const type of ["keydown", "keypress", "keyup", "beforeinput", "input", "textInput", "paste"]) {
    attach(type, true);
  }
  for (const type of ["click", "mousedown", "mouseup", "dblclick", "contextmenu", "auxclick", "pointerdown", "pointerup", "wheel", "mousemove", "pointermove", "touchstart", "touchmove", "touchend", "touchcancel"]) {
    attach(type, false);
  }
}"#;

const ORIGIN_GUARD_EVAL_JS: &str = r#"  const KEY_MASK = config.keyMask;
  const MOUSE_MASK = config.mouseMask;
  const defaultPort = (scheme) => {
    if (scheme === "http" || scheme === "ws") return 80;
    if (scheme === "https" || scheme === "wss") return 443;
    if (scheme === "ftp") return 21;
    return null;
  };
  const parsePort = (text) => {
    if (!/^[0-9]+$/.test(text)) return null;
    const port = Number(text);
    return port >= 0 && port <= 65535 ? port : null;
  };
  const parseOrigin = (value) => {
    if (!value || value === "null") return null;
    if (value === "file://") return { scheme: "file", host: "", port: null };
    const split = value.indexOf("://");
    if (split <= 0) return null;
    const scheme = value.slice(0, split).toLowerCase();
    const authority = value.slice(split + 3);
    if (!authority || /[/?#@\s]/.test(authority)) return null;
    let rawHost = authority;
    let rawPort = null;
    if (authority.startsWith("[")) {
      const close = authority.indexOf("]");
      if (close < 0) return null;
      rawHost = authority.slice(0, close + 1);
      const rest = authority.slice(close + 1);
      if (rest) {
        if (!rest.startsWith(":")) return null;
        rawPort = rest.slice(1);
      }
    } else {
      const colon = authority.indexOf(":");
      if (colon >= 0) {
        if (authority.indexOf(":", colon + 1) >= 0) return null;
        rawHost = authority.slice(0, colon);
        rawPort = authority.slice(colon + 1);
      }
    }
    if (!rawHost) return null;
    let host;
    try {
      host = new URL("http://" + rawHost + "/").hostname;
    } catch (error) {
      return null;
    }
    if (!host || host.includes("*")) return null;
    let port = null;
    if (rawPort != null) {
      port = parsePort(rawPort);
      if (port == null) return null;
    }
    const def = defaultPort(scheme);
    if (port != null && port === def) port = null;
    return { scheme, host, port };
  };
  const resolveOrigin = () => {
    let origin = "";
    try {
      origin = window.origin || "";
    } catch (error) {
      origin = "";
    }
    if (!origin || origin === "null") {
      let href = "";
      try {
        href = location.href || "";
      } catch (error) {
        href = "";
      }
      if (href === "about:blank" || href === "about:srcdoc") {
        let parent = window.parent;
        for (let depth = 0; depth < 32 && parent && parent !== window; depth += 1) {
          try {
            const parentOrigin = parent.origin;
            if (parentOrigin && parentOrigin !== "null") {
              origin = parentOrigin;
              break;
            }
            if (parent === parent.parent) break;
            parent = parent.parent;
          } catch (error) {
            break;
          }
        }
      }
      if (!origin || origin === "null") {
        if (/^file:/i.test(href)) {
          origin = "file://";
        } else {
          try {
            origin = new URL(href).origin || "";
          } catch (error) {
            origin = "";
          }
        }
      }
    }
    if (!origin || origin === "null") {
      let href = "";
      try {
        href = location.href || "";
      } catch (error) {
        href = "";
      }
      if (/^file:/i.test(href)) origin = "file://";
    }
    return origin === "null" ? "" : origin;
  };
  const matchingRules = (origin) => {
    const parsed = parseOrigin(origin);
    return config.rules.filter((rule) => {
      const spec = rule.pattern;
      if (spec.file) return origin === "file://";
      if (spec.any) return origin.length > 0;
      if (!parsed || parsed.scheme === "file") return false;
      if (spec.scheme != null && spec.scheme !== parsed.scheme) return false;
      if (!spec.hostAny) {
        if (spec.hostExact != null) {
          if (spec.hostExact !== parsed.host) return false;
        } else if (spec.hostSuffix != null) {
          if (parsed.host !== spec.hostSuffix && !parsed.host.endsWith("." + spec.hostSuffix)) return false;
        } else {
          return false;
        }
      }
      if (spec.portAny) return true;
      if (spec.portExact != null) {
        const def = defaultPort(parsed.scheme);
        return (spec.portExact === def ? null : spec.portExact) === parsed.port;
      }
      if (spec.portDefault) return parsed.port == null;
      return false;
    });
  };
  const isDenied = (bit, origin) => {
    if ((config.globalDeny & bit) !== 0) return true;
    const matches = matchingRules(origin);
    for (const rule of matches) {
      if ((rule.denyMask & bit) !== 0) return true;
    }
    if (!config.defaultDeny) {
      for (const rule of matches) {
        if ((rule.confirmMask & bit) !== 0) continue;
        if (rule.hasAllow && (rule.allowMask & bit) === 0) return true;
      }
      return false;
    }
    if ((config.globalConfirm & bit) !== 0) return false;
    for (const rule of matches) {
      if ((rule.confirmMask & bit) !== 0) return false;
    }
    if (config.hasGlobalAllow && (config.globalAllow & bit) !== 0) return false;
    for (const rule of matches) {
      if ((rule.allowMask & bit) !== 0) return false;
    }
    return true;
  };
  const origin = resolveOrigin();
  const allMask = KEY_MASK | MOUSE_MASK;
  let deniedMask = 0;
  if (config.loadError) {
    deniedMask = allMask;
  } else {
    for (let bit = 1; bit <= allMask; bit <<= 1) {
      if (isDenied(bit, origin)) deniedMask |= bit;
    }
  }
  const blockKey = (deniedMask & KEY_MASK) === KEY_MASK;
  const blockMouse = (deniedMask & MOUSE_MASK) === MOUSE_MASK;"#;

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
            actions.iter().all(|action| {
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

fn action_can_deny(policy: &ActionPolicy, action: &str) -> bool {
    if policy.has_load_error()
        || policy.is_globally_denied(action)
        || policy
            .origin_rules()
            .iter()
            .any(|(_, rule)| rule_matches_action(rule.deny.as_deref(), action))
    {
        return true;
    }
    if !policy.is_default_deny() {
        return policy.origin_rules().iter().any(|(_, rule)| {
            let allow_restricts = rule.allow.as_ref().is_some_and(|allow| {
                !allow.is_empty() && !rule_matches_action(Some(allow.as_slice()), action)
            });
            let confirmed = rule_matches_action(rule.confirm.as_deref(), action);
            allow_restricts && !confirmed
        });
    }
    if matches!(
        policy.check(action),
        PolicyResult::Allow | PolicyResult::RequiresConfirmation
    ) {
        return false;
    }
    !policy.origin_rules().iter().any(|(pattern, rule)| {
        pattern.raw() == "*"
            && (rule_matches_action(rule.allow.as_deref(), action)
                || rule_matches_action(rule.confirm.as_deref(), action))
    })
}

/// Whether the policy can deny key or mouse input for at least one origin, or failed to load.
fn policy_can_deny_input(policy: Option<&ActionPolicy>) -> bool {
    let Some(policy) = policy else {
        return false;
    };
    KEY_INPUT_ACTIONS
        .iter()
        .chain(MOUSE_INPUT_ACTIONS.iter())
        .any(|action| action_can_deny(policy, action))
}

/// A frame tracked by the guard, including the session and document that received it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedFrame {
    session_id: String,
    doc_key: String,
    mode: GuardMode,
}

/// The next guard action required to bring a frame from its current state to its desired mode.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GuardTransition {
    NoOp,
    Arm {
        frame_id: String,
        session_id: String,
        doc_key: String,
        mode: GuardMode,
    },
    Disarm {
        frame_id: String,
        session_id: String,
    },
}

/// Decides whether a frame must be armed, disarmed, or left alone for its current document.
fn plan_transition(
    current: Option<&TrackedFrame>,
    frame_id: &str,
    session_id: &str,
    doc_key: &str,
    desired: GuardMode,
) -> GuardTransition {
    if !desired.is_active() {
        return match current {
            Some(_) => GuardTransition::Disarm {
                frame_id: frame_id.to_string(),
                session_id: session_id.to_string(),
            },
            None => GuardTransition::NoOp,
        };
    }
    match current {
        Some(current)
            if current.session_id == session_id
                && current.doc_key == doc_key
                && current.mode == desired =>
        {
            GuardTransition::NoOp
        }
        _ => GuardTransition::Arm {
            frame_id: frame_id.to_string(),
            session_id: session_id.to_string(),
            doc_key: doc_key.to_string(),
            mode: desired,
        },
    }
}

/// Per-tab record of armed frames, installed init scripts, and the policy they were synced from.
#[derive(Debug, Default)]
pub(crate) struct AbGuardTracker {
    frames: HashMap<String, TrackedFrame>,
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
        self.frames
            .retain(|_, frame| frame.session_id != session_id);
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
    deny_mask: u64,
    allow_mask: u64,
    has_allow: bool,
    confirm_mask: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsGuardConfig {
    load_error: bool,
    default_deny: bool,
    key_mask: u64,
    mouse_mask: u64,
    global_deny: u64,
    global_allow: u64,
    has_global_allow: bool,
    global_confirm: u64,
    rules: Vec<JsGuardRule>,
}

struct PolicyLists {
    allow: Option<Vec<String>>,
    deny: Option<Vec<String>>,
    confirm: Option<Vec<String>>,
}

fn policy_lists(policy: &ActionPolicy) -> PolicyLists {
    let value = serde_json::to_value(policy).unwrap_or(Value::Null);
    let list = |field: &str| {
        value.get(field).and_then(Value::as_array).map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
    };
    PolicyLists {
        allow: list("allow"),
        deny: list("deny"),
        confirm: list("confirm"),
    }
}

fn action_mask(list: Option<&[String]>, actions: &[&str], offset: usize) -> u64 {
    let mut mask = 0u64;
    for (index, action) in actions.iter().enumerate() {
        if rule_matches_action(list, action) {
            mask |= 1u64 << (offset + index);
        }
    }
    mask
}

fn combined_mask(list: Option<&[String]>) -> u64 {
    action_mask(list, KEY_INPUT_ACTIONS, 0)
        | action_mask(list, MOUSE_INPUT_ACTIONS, KEY_INPUT_ACTIONS.len())
}

fn build_guard_rule(pattern: &OriginPattern, rule: &OriginRule) -> JsGuardRule {
    JsGuardRule {
        pattern: pattern.to_spec(),
        deny_mask: combined_mask(rule.deny.as_deref()),
        allow_mask: combined_mask(rule.allow.as_deref()),
        has_allow: rule.allow.as_ref().is_some_and(|allow| !allow.is_empty()),
        confirm_mask: combined_mask(rule.confirm.as_deref()),
    }
}

fn build_guard_config(policy: &ActionPolicy) -> JsGuardConfig {
    let lists = policy_lists(policy);
    JsGuardConfig {
        load_error: policy.has_load_error(),
        default_deny: policy.is_default_deny(),
        key_mask: KEY_MASK,
        mouse_mask: MOUSE_MASK,
        global_deny: combined_mask(lists.deny.as_deref()),
        global_allow: combined_mask(lists.allow.as_deref()),
        has_global_allow: lists.allow.as_ref().is_some_and(|list| !list.is_empty()),
        global_confirm: combined_mask(lists.confirm.as_deref()),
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

async fn sync_init_script(
    client: &CdpClient,
    tracker: &mut AbGuardTracker,
    session_id: &str,
    source: &str,
) {
    if tracker
        .init_scripts
        .get(session_id)
        .is_some_and(|(_, existing)| existing == source)
    {
        return;
    }
    if let Some((old_identifier, _)) = tracker.init_scripts.get(session_id).cloned() {
        let removed = client
            .send_command(
                "Page.removeScriptToEvaluateOnNewDocument",
                Some(json!({ "identifier": old_identifier })),
                Some(session_id),
            )
            .await;
        if removed.is_err() {
            return;
        }
        tracker.init_scripts.remove(session_id);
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
            tracker.init_scripts.insert(
                session_id.to_string(),
                (identifier.to_string(), source.to_string()),
            );
        }
    }
}

/// Syncs the active tab's frames and sessions to the guard mode the current policy requires.
async fn sync_cdp_tab(
    tracker: &mut AbGuardTracker,
    client: &CdpClient,
    top_session_id: &str,
    iframe_sessions: &HashMap<String, String>,
    active_iframe_sessions: &HashSet<String>,
    policy: Option<&ActionPolicy>,
) {
    tracker.policy_signature = policy_signature(policy);
    let can_deny = policy_can_deny_input(policy);
    if !can_deny && tracker.frames.is_empty() && tracker.init_scripts.is_empty() {
        return;
    }
    let tree = collect_frame_tree(client, top_session_id, iframe_sessions).await;
    let live_frames: Vec<&FrameNode> = tree.frames().collect();
    let live_ids: HashSet<&str> = live_frames
        .iter()
        .map(|node| node.frame_id.as_str())
        .collect();
    let mut sessions = vec![top_session_id.to_string()];
    for session_id in active_iframe_sessions {
        if !sessions.iter().any(|known| known == session_id) {
            sessions.push(session_id.clone());
        }
    }
    for node in &live_frames {
        if !sessions.iter().any(|known| known == &node.session_id) {
            sessions.push(node.session_id.clone());
        }
    }
    if can_deny {
        let source = build_init_script(policy.expect("checked can_deny above"));
        for session_id in &sessions {
            sync_init_script(client, tracker, session_id, &source).await;
        }
    } else {
        let registered: Vec<(String, String)> = tracker
            .init_scripts
            .iter()
            .map(|(session_id, (identifier, _))| (session_id.clone(), identifier.clone()))
            .collect();
        for (session_id, identifier) in registered {
            let removed = client
                .send_command(
                    "Page.removeScriptToEvaluateOnNewDocument",
                    Some(json!({ "identifier": identifier })),
                    Some(&session_id),
                )
                .await;
            if removed.is_ok() {
                tracker.init_scripts.remove(&session_id);
            }
        }
    }
    if can_deny {
        let current_sessions: HashSet<&str> = sessions.iter().map(String::as_str).collect();
        tracker.frames.retain(|frame_id, tracked| {
            !(current_sessions.contains(tracked.session_id.as_str())
                && !live_ids.contains(frame_id.as_str()))
        });
        for node in live_frames {
            let desired = GuardMode::for_origin(policy, node.effective_origin.as_deref());
            let doc_key = node.loader_id.as_deref().unwrap_or_default();
            let transition = plan_transition(
                tracker.frames.get(&node.frame_id),
                &node.frame_id,
                &node.session_id,
                doc_key,
                desired,
            );
            match transition {
                GuardTransition::NoOp => {}
                GuardTransition::Arm {
                    frame_id,
                    session_id,
                    doc_key,
                    mode,
                } => {
                    if apply_guard_to_frame(client, &session_id, &frame_id, mode)
                        .await
                        .is_ok()
                    {
                        tracker.frames.insert(
                            frame_id,
                            TrackedFrame {
                                session_id,
                                doc_key,
                                mode,
                            },
                        );
                    }
                }
                GuardTransition::Disarm {
                    frame_id,
                    session_id,
                } => {
                    if apply_guard_to_frame(client, &session_id, &frame_id, GuardMode::default())
                        .await
                        .is_ok()
                    {
                        tracker.frames.remove(&frame_id);
                    }
                }
            }
        }
    } else {
        let mut seen = HashSet::new();
        let tracked: Vec<(String, TrackedFrame)> = tracker
            .frames
            .iter()
            .map(|(frame_id, frame)| (frame_id.clone(), frame.clone()))
            .collect();
        for (frame_id, frame) in tracked {
            seen.insert(frame_id.clone());
            if apply_guard_to_frame(client, &frame.session_id, &frame_id, GuardMode::default())
                .await
                .is_ok()
            {
                tracker.frames.remove(&frame_id);
            }
        }
        for node in live_frames {
            if seen.insert(node.frame_id.clone()) {
                let _ = apply_guard_to_frame(
                    client,
                    &node.session_id,
                    &node.frame_id,
                    GuardMode::default(),
                )
                .await;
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

async fn seed_attached_iframe_sessions(state: &mut DaemonState) {
    let Some(client) = state.browser.as_ref().map(|mgr| mgr.client.clone()) else {
        return;
    };
    for (frame_id, session_id) in client.attached_iframe_sessions() {
        if state.iframe_sessions.get(&frame_id) == Some(&session_id) {
            continue;
        }
        state.iframe_sessions.insert(frame_id, session_id.clone());
        if let Some(mgr) = state.browser.as_ref() {
            let _ = mgr.prepare_domains_pub(&session_id).await;
            let _ = client
                .send_command_no_params("DOM.enable", Some(&session_id))
                .await;
            let _ = client
                .send_command_no_params("Accessibility.enable", Some(&session_id))
                .await;
        }
        prepare_new_session(state, &session_id).await;
        let _ = client
            .send_command_no_wait("Runtime.runIfWaitingForDebugger", None, Some(&session_id))
            .await;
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
                if let Some((old_id, _)) = tracker.bidi_preload_script.clone() {
                    let removed = ff
                        .bidi
                        .send("script.removePreloadScript", json!({ "script": old_id }))
                        .await;
                    if removed.is_err() {
                        return;
                    }
                    tracker.bidi_preload_script = None;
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
    } else if let Some((old_id, _)) = tracker.bidi_preload_script.clone() {
        let removed = ff
            .bidi
            .send("script.removePreloadScript", json!({ "script": old_id }))
            .await;
        if removed.is_ok() {
            tracker.bidi_preload_script = None;
        }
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
    if !can_deny {
        let mut seen = HashSet::new();
        let tracked: Vec<(String, TrackedFrame)> = tracker
            .frames
            .iter()
            .map(|(context_id, frame)| (context_id.clone(), frame.clone()))
            .collect();
        let script = format!("() => {}", build_frame_apply_script(GuardMode::default()));
        for (context_id, _) in tracked {
            seen.insert(context_id.clone());
            if ff
                .bidi
                .call_function_in_sandbox(&context_id, AB_GUARD_WORLD, &script, vec![])
                .await
                .is_ok()
            {
                tracker.frames.remove(&context_id);
            }
        }
        for (context_id, _) in contexts {
            if seen.insert(context_id.clone()) {
                let _ = ff
                    .bidi
                    .call_function_in_sandbox(&context_id, AB_GUARD_WORLD, &script, vec![])
                    .await;
            }
        }
        return;
    }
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
                "() => ({ origin: window.origin || \"\", url: location.href })",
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
        let transition = plan_transition(
            tracker.frames.get(&context_id),
            &context_id,
            &context_id,
            &loader_id,
            desired,
        );
        match transition {
            GuardTransition::NoOp => {}
            GuardTransition::Arm {
                frame_id,
                session_id,
                doc_key,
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
                        TrackedFrame {
                            session_id,
                            doc_key,
                            mode,
                        },
                    );
                }
            }
            GuardTransition::Disarm { frame_id, .. } => {
                let script = format!("() => {}", build_frame_apply_script(GuardMode::default()));
                if ff
                    .bidi
                    .call_function_in_sandbox(&context_id, AB_GUARD_WORLD, &script, vec![])
                    .await
                    .is_ok()
                {
                    tracker.frames.remove(&frame_id);
                }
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

/// Installs the guard preload script on a new CDP session when the policy can deny input.
pub(crate) async fn prepare_new_session(state: &mut DaemonState, session_id: &str) {
    if !policy_can_deny_input(state.policy.as_ref()) {
        return;
    }
    let Some(client) = state.browser.as_ref().map(|mgr| mgr.client.clone()) else {
        return;
    };
    let source = {
        let Some(policy) = state.policy.as_ref() else {
            return;
        };
        build_init_script(policy)
    };
    sync_init_script(&client, &mut state.ab_guard, session_id, &source).await;
}

/// Disarms every tracked frame and removes all installed preload scripts before a browser closes.
pub(crate) async fn disarm_all(state: &mut DaemonState) {
    let tracked: Vec<(String, TrackedFrame)> = state
        .ab_guard
        .frames
        .iter()
        .map(|(frame_id, frame)| (frame_id.clone(), frame.clone()))
        .collect();
    let init_scripts: Vec<(String, String)> = state
        .ab_guard
        .init_scripts
        .iter()
        .map(|(session_id, (identifier, _))| (session_id.clone(), identifier.clone()))
        .collect();
    let bidi_preload = state.ab_guard.bidi_preload_script.clone();
    if let Some(client) = state.browser.as_ref().map(|mgr| mgr.client.clone()) {
        let iframe_sessions = state.iframe_sessions.clone();
        let top_session_id = state
            .browser
            .as_ref()
            .and_then(|mgr| mgr.active_session_id().ok())
            .map(str::to_string);
        let mut disarmed = HashSet::new();
        if let Some(top_session_id) = top_session_id {
            let tree = collect_frame_tree(&client, &top_session_id, &iframe_sessions).await;
            for node in tree.frames() {
                if disarmed.insert(node.frame_id.clone()) {
                    let _ = apply_guard_to_frame(
                        &client,
                        &node.session_id,
                        &node.frame_id,
                        GuardMode::default(),
                    )
                    .await;
                }
            }
        }
        for (frame_id, frame) in &tracked {
            if disarmed.insert(frame_id.clone()) {
                let _ = apply_guard_to_frame(
                    &client,
                    &frame.session_id,
                    frame_id,
                    GuardMode::default(),
                )
                .await;
            }
        }
        for (session_id, identifier) in &init_scripts {
            let _ = client
                .send_command(
                    "Page.removeScriptToEvaluateOnNewDocument",
                    Some(json!({ "identifier": identifier })),
                    Some(session_id),
                )
                .await;
        }
    }
    if let Some(ff) = state.bidi.as_ref() {
        if let Some((script_id, _)) = &bidi_preload {
            let _ = ff
                .bidi
                .send("script.removePreloadScript", json!({ "script": script_id }))
                .await;
        }
        for (context_id, _) in &tracked {
            let script = format!("() => {}", build_frame_apply_script(GuardMode::default()));
            let _ = ff
                .bidi
                .call_function_in_sandbox(context_id, AB_GUARD_WORLD, &script, vec![])
                .await;
        }
    }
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
            active_iframe_sessions,
            policy,
            ..
        } = state;
        if let Some(mgr) = browser.as_ref() {
            sync_cdp_tab(
                ab_guard,
                &mgr.client,
                &top_session_id,
                iframe_sessions,
                active_iframe_sessions,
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
        let keys = policy_from_json(
            r#"{"origins":{"https://blocked.example":{"deny":["fill","type","press"]}}}"#,
        );
        assert_eq!(
            GuardMode::for_origin(Some(&keys), Some("https://blocked.example")),
            GuardMode {
                block_key: true,
                block_mouse: false
            }
        );
        assert_eq!(
            GuardMode::for_origin(Some(&keys), Some("https://safe.example")),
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

        let all_input = policy_from_json(
            r#"{"origins":{"https://blocked.example":{"deny":["click","fill","interact"]}}}"#,
        );
        assert_eq!(
            GuardMode::for_origin(Some(&all_input), Some("https://blocked.example")),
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
            plan_transition(None, "f1", "s1", "l1", idle),
            GuardTransition::NoOp
        );
        assert_eq!(
            plan_transition(None, "f1", "s1", "l1", active),
            GuardTransition::Arm {
                frame_id: "f1".to_string(),
                session_id: "s1".to_string(),
                doc_key: "l1".to_string(),
                mode: active
            }
        );
        let armed = TrackedFrame {
            session_id: "s1".to_string(),
            doc_key: "l1".to_string(),
            mode: active,
        };
        assert_eq!(
            plan_transition(Some(&armed), "f1", "s1", "l1", active),
            GuardTransition::NoOp
        );
        assert_eq!(
            plan_transition(Some(&armed), "f1", "s1", "l1", other),
            GuardTransition::Arm {
                frame_id: "f1".to_string(),
                session_id: "s1".to_string(),
                doc_key: "l1".to_string(),
                mode: other
            }
        );
        assert_eq!(
            plan_transition(Some(&armed), "f1", "s1", "l2", active),
            GuardTransition::Arm {
                frame_id: "f1".to_string(),
                session_id: "s1".to_string(),
                doc_key: "l2".to_string(),
                mode: active
            }
        );
        assert_eq!(
            plan_transition(Some(&armed), "f1", "s2", "l1", active),
            GuardTransition::Arm {
                frame_id: "f1".to_string(),
                session_id: "s2".to_string(),
                doc_key: "l1".to_string(),
                mode: active
            }
        );
        assert_eq!(
            plan_transition(Some(&armed), "f1", "s1", "l1", idle),
            GuardTransition::Disarm {
                frame_id: "f1".to_string(),
                session_id: "s1".to_string()
            }
        );
        assert_eq!(
            plan_transition(None, "f1", "s1", "l1", idle),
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
        assert!(script.contains("\"denyMask\":"), "{script}");
        assert!(script.contains("\"allowMask\":"), "{script}");
        assert!(script.contains("\"confirmMask\":"), "{script}");
        assert!(script.contains("\"hasAllow\":true"), "{script}");
        assert!(script.contains("\"any\":true"), "{script}");
        assert!(script.contains("globalThis.__abGuard"), "{script}");
        assert!(script.contains("event.isTrusted"), "{script}");
        assert!(script.contains("removeEventListener"), "{script}");
        assert!(script.contains("mousemove"), "{script}");
    }

    #[test]
    fn init_script_and_guard_mode_cover_partial_allow_confirm_ipv6_and_file() {
        let partial =
            policy_from_json(r#"{"origins":{"https://allow.example":{"allow":["fill"]}}}"#);
        let partial_config = build_guard_config(&partial);
        assert_eq!(partial_config.rules.len(), 1);
        assert!(partial_config.rules[0].has_allow);
        assert_ne!(partial_config.rules[0].allow_mask & 1, 0);
        assert_eq!(partial_config.rules[0].allow_mask & MOUSE_MASK, 0);
        let partial_script = build_init_script(&partial);
        assert!(
            partial_script.contains("\"hasAllow\":true"),
            "{partial_script}"
        );
        assert_eq!(
            GuardMode::for_origin(Some(&partial), Some("https://allow.example")),
            GuardMode {
                block_key: false,
                block_mouse: true
            }
        );

        let confirm = policy_from_json(
            r#"{"confirm":["fill","click"],"origins":{"https://confirm.example":{"confirm":["fill","click"]}}}"#,
        );
        assert!(!policy_can_deny_input(Some(&confirm)));
        assert_eq!(
            GuardMode::for_origin(Some(&confirm), Some("https://confirm.example")),
            GuardMode::default()
        );
        let confirm_config = build_guard_config(&confirm);
        assert_ne!(confirm_config.global_confirm & (KEY_MASK | MOUSE_MASK), 0);
        assert_eq!(confirm_config.global_deny, 0);
        let confirm_script = build_init_script(&confirm);
        assert!(
            confirm_script.contains("\"globalConfirm\":"),
            "{confirm_script}"
        );

        let globals =
            policy_from_json(r#"{"deny":["fill"],"allow":["click"],"confirm":["press"]}"#);
        let globals_config = build_guard_config(&globals);
        assert_ne!(globals_config.global_deny & KEY_MASK, 0);
        assert_ne!(globals_config.global_allow & MOUSE_MASK, 0);
        assert!(globals_config.has_global_allow);
        assert_ne!(globals_config.global_confirm & KEY_MASK, 0);

        let ipv6 = policy_from_json(
            r#"{"origins":{"http://[::ffff:192.0.2.1]":{"deny":["fill","type","press"]}}}"#,
        );
        assert_eq!(
            GuardMode::for_origin(Some(&ipv6), Some("http://[::ffff:c000:201]")),
            GuardMode {
                block_key: true,
                block_mouse: false
            }
        );
        let ipv6_script = build_init_script(&ipv6);
        assert!(
            ipv6_script.contains("\"hostExact\":\"[::ffff:c000:201]\""),
            "{ipv6_script}"
        );

        let file = policy_from_json(r#"{"origins":{"file://":{"deny":["click"]}}}"#);
        assert_eq!(
            GuardMode::for_origin(Some(&file), Some("file://")),
            GuardMode {
                block_key: false,
                block_mouse: true
            }
        );
        let file_script = build_init_script(&file);
        assert!(file_script.contains("\"file\":true"), "{file_script}");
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
            TrackedFrame {
                session_id: "session".to_string(),
                doc_key: "loader".to_string(),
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
