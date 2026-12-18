use serde_json::{json, Value};
use std::collections::{hash_map::Entry, HashMap, HashSet, VecDeque};

use super::actions::DaemonState;
use super::bidi::client::SANDBOX;
use super::bidi::session::BidiSession;
use super::cdp::client::CdpClient;
use super::element::{self, RefMap};
use super::policy::{ActionPolicy, PolicyResult};
use super::webdriver::backend::WebDriverSession;

const POLICY_WORLD_NAME: &str = "ab_origin_probe";
const MAX_FRAME_DESCENT: usize = 10;

const BIDI_PROBE_LOCATION_JS: &str = "() => ({ origin: window.origin || '', url: location.href })";
const BIDI_HIT_TEST_JS: &str = r#"(x, y) => {
    const isFrame = (el) => (el instanceof HTMLIFrameElement || el instanceof HTMLFrameElement || el instanceof HTMLObjectElement || el instanceof HTMLEmbedElement) && !!el.contentWindow;
    const seen = [];
    const collect = (node) => {
        for (const el of node.querySelectorAll('*')) {
            if (isFrame(el)) seen.push(el.contentWindow);
            if (el.shadowRoot) collect(el.shadowRoot);
        }
    };
    collect(document);
    let el = document.elementFromPoint(x, y);
    while (el && el.shadowRoot) {
        const inner = el.shadowRoot.elementFromPoint(x, y);
        if (!inner || inner === el) break;
        el = inner;
    }
    if (!el || (!isFrame(el) && !el.matches('iframe,frame'))) return { iframe: false, child: null, x, y, seen, winFrames: window.frames.length };
    const cs = getComputedStyle(el);
    const pl = parseFloat(cs.paddingLeft) || 0, pr = parseFloat(cs.paddingRight) || 0;
    const pt = parseFloat(cs.paddingTop) || 0, pb = parseFloat(cs.paddingBottom) || 0;
    const w = el.clientWidth - pl - pr, h = el.clientHeight - pt - pb;
    const quads = el.getBoxQuads ? el.getBoxQuads({ box: 'content' }) : null;
    const q = quads && quads.length ? quads[0] : null;
    if (q && q.p1 && q.p2 && q.p3 && q.p4) {
        const ux = q.p2.x - q.p1.x, uy = q.p2.y - q.p1.y;
        const vx = q.p4.x - q.p1.x, vy = q.p4.y - q.p1.y;
        const det = ux * vy - uy * vx;
        if (Math.abs((q.p1.x + ux + vx) - q.p3.x) > 2 || Math.abs((q.p1.y + uy + vy) - q.p3.y) > 2 || Math.abs(det) < 1e-6 || w <= 0 || h <= 0) {
            return { iframe: true, child: null, x: 0, y: 0 };
        }
        const dx = x - q.p1.x, dy = y - q.p1.y;
        const s = (dx * vy - dy * vx) / det;
        const t = (ux * dy - uy * dx) / det;
        return { iframe: true, child: el.contentWindow || null, x: s * w, y: t * h, seen };
    }
    let n = el;
    while (n && n.nodeType === 1) {
        if (getComputedStyle(n).transform !== 'none') return { iframe: true, child: null, x: 0, y: 0 };
        n = n.parentElement || (n.getRootNode && n.getRootNode().host) || null;
    }
    const bl = parseFloat(cs.borderLeftWidth) || 0, bt = parseFloat(cs.borderTopWidth) || 0;
    const r = el.getBoundingClientRect();
    return { iframe: true, child: el.contentWindow || null, x: x - r.left - bl - pl, y: y - r.top - bt - pt, seen };
}"#;
const BIDI_FRAME_CHILD_JS: &str = "function() { const t = (this?.tagName || '').toUpperCase(); return t === 'IFRAME' || t === 'FRAME' ? { frame: true, child: this.contentWindow || null } : { frame: false, child: null }; }";
const ACTIVE_FRAME_ELEMENT_JS: &str = r#"(() => {
    let el = document.activeElement;
    while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement;
    return el && (el.tagName === 'IFRAME' || el.tagName === 'FRAME') ? el : null;
})()"#;

const NODE_DOCUMENT_JS: &str = r#"function() {
    const connected = Boolean(this && this.isConnected);
    const doc = this && this.nodeType === 9 ? this : this && this.ownerDocument;
    const view = doc && doc.defaultView;
    return {
        connected,
        origin: (view && view.origin) || '',
        url: (doc && ((doc.location && doc.location.href) || doc.URL)) || '',
        tagName: (this && this.tagName) || '',
    };
}"#;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SelectorTarget {
    pub(crate) selector: String,
    pub(crate) descend_iframe: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ActionTarget {
    GlobalOnly,
    DeferredDestination,
    Urls(Vec<String>),
    CookieTargets {
        urls: Vec<String>,
        domains: Vec<(String, bool)>,
        include_active: bool,
    },
    Selectors(Vec<SelectorTarget>),
    Coordinates(Vec<(f64, f64)>),
    KeyboardFocus {
        from_top: bool,
    },
    FrameLookup {
        name: Option<String>,
        url: Option<String>,
    },
    ActiveFrame,
    TopFrame,
    AllFrames,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrameOrigin {
    pub(crate) frame_id: String,
    pub(crate) origin: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FrameResolution {
    NoFrame,
    Resolved(FrameOrigin),
    StaleRef {
        ref_id: String,
        frame_label: String,
        origin: Option<String>,
    },
    Unresolved {
        frame: String,
        reason: String,
    },
}

/// Decision returned by origin-scoped policy evaluation before or during dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OriginPolicyDecision {
    Allow,
    Deny(String),
    RequiresConfirmation {
        action: String,
        frame: Option<String>,
        origin: Option<String>,
        approval_key: String,
    },
}

pub(crate) fn non_empty_string(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn url_strings(cmd: &Value, keys: &[&str]) -> Vec<String> {
    keys.iter()
        .filter_map(|k| non_empty_string(cmd.get(*k)))
        .map(str::to_string)
        .collect()
}

fn swipe_points(cmd: &Value) -> Vec<(f64, f64)> {
    let sx = cmd.get("startX").and_then(Value::as_f64).unwrap_or(200.0);
    let sy = cmd.get("startY").and_then(Value::as_f64).unwrap_or(400.0);
    let (ex, ey) = match cmd.get("direction").and_then(Value::as_str) {
        Some(dir) => {
            let d = cmd.get("distance").and_then(Value::as_f64).unwrap_or(300.0);
            let (dx, dy) = match dir {
                "down" => (0.0, d),
                "left" => (-d, 0.0),
                "right" => (d, 0.0),
                _ => (0.0, -d),
            };
            (sx + dx, sy + dy)
        }
        None => (
            cmd.get("endX").and_then(Value::as_f64).unwrap_or(200.0),
            cmd.get("endY").and_then(Value::as_f64).unwrap_or(100.0),
        ),
    };
    vec![(sx, sy), (ex, ey), ((sx + ex) / 2.0, (sy + ey) / 2.0)]
}

pub(crate) fn omitted_pointer(state: &DaemonState) -> (f64, f64) {
    if state.bidi.is_some() {
        (0.0, 0.0)
    } else {
        (state.mouse_state.x, state.mouse_state.y)
    }
}

/// Actions whose handler reads `selector` from the command and acts on the element it names.
const SELECTOR_ACTIONS: &[&str] = &[
    "boundingbox",
    "check",
    "clear",
    "click",
    "count",
    "dblclick",
    "diff_snapshot",
    "dispatch",
    "download",
    "fill",
    "find",
    "focus",
    "getattribute",
    "gettext",
    "highlight",
    "hover",
    "innerhtml",
    "innertext",
    "inputvalue",
    "ischecked",
    "isenabled",
    "isvisible",
    "multiselect",
    "nth",
    "scroll",
    "scrollintoview",
    "select",
    "selectall",
    "setvalue",
    "snapshot",
    "styles",
    "tap",
    "type",
    "uncheck",
    "upload",
    "wait",
];

/// Actions whose keyboard input starts from the active tab on BiDi rather than the active context.
fn keyboard_from_top(action: &str, cmd: &Value) -> bool {
    match action {
        "keyboard" => {
            matches!(
                cmd.get("subaction").and_then(Value::as_str),
                Some("type" | "insertText")
            ) || cmd.get("eventType").and_then(Value::as_str) == Some("char")
        }
        "input_keyboard" => cmd.get("type").and_then(Value::as_str) == Some("char"),
        "inserttext" => true,
        _ => false,
    }
}

fn selector_target(selector: &str, descend_iframe: bool) -> ActionTarget {
    ActionTarget::Selectors(vec![SelectorTarget {
        selector: selector.to_string(),
        descend_iframe,
    }])
}

pub(crate) fn classify_target(
    action: &str,
    cmd: &Value,
    omitted_pointer: (f64, f64),
    state: &DaemonState,
) -> ActionTarget {
    let is_bidi = state.bidi.is_some();
    let is_classic = state.webdriver.is_some();
    if matches!(
        action,
        "close"
            | "confirm"
            | "deny"
            | "launch"
            | "tab_list"
            | "tab_switch"
            | "tab_close"
            | "tab_keep"
            | "window_new"
            | "session_info"
            | "cdp_url"
            | "inspect"
            | "device_list"
            | "flow_list"
            | "flow_steps"
            | "state_list"
            | "state_show"
            | "state_clear"
            | "state_clean"
            | "state_rename"
            | "auth_list"
            | "auth_show"
            | "auth_save"
            | "auth_delete"
            | "credentials_list"
            | "credentials_set"
            | "credentials_get"
            | "credentials_delete"
            | "recording_stop"
            | "video_stop"
            | "trace_stop"
            | "profiler_stop"
            | "stream_disable"
            | "stream_status"
            | "addinitscript"
            | "removeinitscript"
            | "route"
            | "unroute"
            | "har_start"
            | "har_stop"
            | "console"
            | "errors"
            | "headers"
            | "credentials"
            | "offline"
            | "permissions"
            | "screencast_start"
            | "trace_start"
            | "profiler_start"
            | "stream_enable"
            | "geolocation"
            | "timezone"
            | "locale"
            | "useragent"
            | "user_agent"
            | "set_media"
            | "device"
            | "viewport"
            | "expose"
            | "dialog"
    ) {
        return ActionTarget::GlobalOnly;
    }
    let selector = non_empty_string(cmd.get("selector"));
    match action {
        "navigate" | "poppy_join" => return ActionTarget::Urls(url_strings(cmd, &["url"])),
        "diff_url" => return ActionTarget::Urls(url_strings(cmd, &["url1", "url2", "url"])),
        "tab_new" | "recording_start" | "recording_restart" => {
            if let Some(url) = non_empty_string(cmd.get("url")) {
                return ActionTarget::Urls(vec![url.to_string()]);
            }
            if matches!(action, "recording_start" | "recording_restart") {
                return ActionTarget::AllFrames;
            }
        }
        "read" | "a11y" | "vitals" => {
            if let Some(url) = non_empty_string(cmd.get("url")) {
                return ActionTarget::Urls(vec![url.to_string()]);
            }
            return if action == "read" && (is_bidi || is_classic) {
                ActionTarget::ActiveFrame
            } else {
                ActionTarget::TopFrame
            };
        }
        "auth_login" => {
            return non_empty_string(cmd.get("url"))
                .map_or(ActionTarget::DeferredDestination, |u| {
                    ActionTarget::Urls(vec![u.to_string()])
                });
        }
        "state_load" | "request_detail" | "responsebody" => {
            return ActionTarget::DeferredDestination
        }
        "state_save" | "cookies_clear" => return ActionTarget::GlobalOnly,
        "mainframe" | "reload" | "back" | "forward" | "url" | "title" => {
            return ActionTarget::TopFrame
        }
        "screenshot" | "pdf" | "diff_screenshot" | "screencast_start" => {
            return ActionTarget::AllFrames
        }
        "content" | "evalhandle" | "storage_get" | "storage_set" | "storage_clear" => {
            return if is_bidi || is_classic {
                ActionTarget::ActiveFrame
            } else {
                ActionTarget::TopFrame
            }
        }
        "cookies_get" => {
            let urls: Vec<String> = cmd
                .get("urls")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|v| non_empty_string(Some(v)).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            return if urls.is_empty() {
                if is_classic {
                    ActionTarget::ActiveFrame
                } else {
                    ActionTarget::TopFrame
                }
            } else {
                ActionTarget::Urls(urls)
            };
        }
        "cookies_set" => {
            let mut urls = url_strings(cmd, &["url"]);
            let mut domains: Vec<(String, bool)> = Vec::new();
            let mut include_active = false;
            let has_url = non_empty_string(cmd.get("url")).is_some();
            let has_domain = non_empty_string(cmd.get("domain")).is_some();
            if let Some(domain) = non_empty_string(cmd.get("domain")) {
                let secure = cmd.get("secure").and_then(Value::as_bool).unwrap_or(false);
                domains.push((domain.to_string(), secure));
            }
            if let Some(list) = cmd.get("cookies").and_then(Value::as_array) {
                for c in list {
                    let cookie_url = non_empty_string(c.get("url"));
                    let cookie_domain = non_empty_string(c.get("domain"));
                    if cookie_url.is_none() && cookie_domain.is_none() {
                        include_active = true;
                    }
                    if let Some(url) = cookie_url {
                        urls.push(url.to_string());
                    }
                    if let Some(domain) = cookie_domain {
                        let secure = c.get("secure").and_then(Value::as_bool).unwrap_or(false);
                        domains.push((domain.to_string(), secure));
                    }
                }
            } else if !has_url && !has_domain {
                include_active = true;
            }
            if !urls.is_empty() || !domains.is_empty() {
                return ActionTarget::CookieTargets {
                    urls,
                    domains,
                    include_active,
                };
            }
            return if is_classic {
                ActionTarget::ActiveFrame
            } else {
                ActionTarget::TopFrame
            };
        }
        "frame" => {
            if let Some(sel) = selector {
                return selector_target(sel, true);
            }
            let name = non_empty_string(cmd.get("name")).map(str::to_string);
            let url = non_empty_string(cmd.get("url")).map(str::to_string);
            if name.is_some() || url.is_some() {
                return ActionTarget::FrameLookup { name, url };
            }
        }
        "tap" => {
            let has_xy = cmd.get("x").is_some() || cmd.get("y").is_some();
            let point = || {
                let x = cmd.get("x").and_then(Value::as_f64).unwrap_or(200.0);
                let y = cmd.get("y").and_then(Value::as_f64).unwrap_or(200.0);
                ActionTarget::Coordinates(vec![(x, y)])
            };
            if is_classic && has_xy {
                return point();
            }
            if let Some(sel) = selector {
                return selector_target(sel, true);
            }
            return point();
        }
        "input_mouse" | "wheel" => {
            let x = cmd
                .get("x")
                .and_then(Value::as_f64)
                .unwrap_or(omitted_pointer.0);
            let y = cmd
                .get("y")
                .and_then(Value::as_f64)
                .unwrap_or(omitted_pointer.1);
            return ActionTarget::Coordinates(vec![(x, y)]);
        }
        "mousedown" | "mouseup" => return ActionTarget::Coordinates(vec![omitted_pointer]),
        "mouse" | "mousemove" => {
            let x = cmd.get("x").and_then(Value::as_f64).unwrap_or(0.0);
            let y = cmd.get("y").and_then(Value::as_f64).unwrap_or(0.0);
            return ActionTarget::Coordinates(vec![(x, y)]);
        }
        "input_touch" => {
            let pts: Vec<(f64, f64)> = cmd
                .get("touchPoints")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|p| Some((p.get("x")?.as_f64()?, p.get("y")?.as_f64()?)))
                        .collect()
                })
                .unwrap_or_default();
            return ActionTarget::Coordinates(if pts.is_empty() {
                vec![omitted_pointer]
            } else {
                pts
            });
        }
        "swipe" => return ActionTarget::Coordinates(swipe_points(cmd)),
        "keyboard" | "press" | "keydown" | "keyup" | "inserttext" | "input_keyboard" => {
            return ActionTarget::KeyboardFocus {
                from_top: keyboard_from_top(action, cmd),
            };
        }
        "clipboard" => {
            let operation = cmd
                .get("subAction")
                .or_else(|| cmd.get("operation"))
                .and_then(Value::as_str)
                .unwrap_or("read");
            return match operation {
                "copy" | "paste" => ActionTarget::KeyboardFocus { from_top: false },
                _ => ActionTarget::TopFrame,
            };
        }
        "drag" => {
            let sels: Vec<SelectorTarget> = ["source", "target"]
                .iter()
                .filter_map(|k| non_empty_string(cmd.get(*k)))
                .map(|s| SelectorTarget {
                    selector: s.to_string(),
                    descend_iframe: true,
                })
                .collect();
            return if sels.is_empty() {
                ActionTarget::ActiveFrame
            } else {
                ActionTarget::Selectors(sels)
            };
        }
        _ => {}
    }
    if SELECTOR_ACTIONS.contains(&action) {
        if let Some(sel) = selector {
            return selector_target(
                sel,
                matches!(action, "click" | "dblclick" | "tap" | "hover"),
            );
        }
    }
    ActionTarget::ActiveFrame
}

pub(crate) fn url_origin(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() == "file" {
        return Some("file://".to_string());
    }
    parsed
        .origin()
        .is_tuple()
        .then(|| parsed.origin().ascii_serialization())
}

pub(crate) fn effective_frame_origin(
    security_origin: Option<&str>,
    url: &str,
    parent_origin: Option<&str>,
) -> (Option<String>, bool) {
    if let Some(o) =
        security_origin.filter(|s| !s.is_empty() && *s != "://" && !s.eq_ignore_ascii_case("null"))
    {
        if let Some(norm) = if o == "file://" {
            Some("file://".to_string())
        } else {
            url_origin(o)
        } {
            return (Some(norm), false);
        }
    }
    if let Some(o) = url_origin(url) {
        return (Some(o), true);
    }
    let lower = url.to_ascii_lowercase();
    let inherits_parent = lower.is_empty()
        || lower == "about:blank"
        || lower == "about:srcdoc"
        || lower.starts_with("about:blank?")
        || lower.starts_with("about:blank#")
        || lower.starts_with("javascript:");
    if inherits_parent {
        return (parent_origin.map(str::to_string), true);
    }
    (None, true)
}

pub(crate) fn confirmation_key(
    action: &str,
    frame: Option<&str>,
    origin: Option<&str>,
    url: Option<&str>,
) -> String {
    let mut key = action.to_string();
    if let Some(f) = frame.filter(|v| !v.is_empty()) {
        key.push_str(&format!("|frame={f:?}"));
    }
    if let Some(o) = origin.filter(|v| !v.is_empty()) {
        key.push_str(&format!("|origin={o:?}"));
    }
    if let Some(u) = url.filter(|v| !v.is_empty()) {
        key.push_str(&format!("|url={u:?}"));
    }
    key
}

pub(crate) fn evaluate_actions_without_origin(
    policy: &ActionPolicy,
    confirmed: &HashSet<String>,
    policy_actions: &[String],
) -> OriginPolicyDecision {
    let mut pending = None;
    for a in policy_actions {
        match policy.check(a) {
            PolicyResult::Deny(r) => {
                return OriginPolicyDecision::Deny(format!("Action '{a}' denied by policy: {r}"))
            }
            PolicyResult::RequiresConfirmation if !confirmed.contains(a) && pending.is_none() => {
                pending = Some(a.clone())
            }
            _ => {}
        }
    }
    pending.map_or(OriginPolicyDecision::Allow, |action| {
        OriginPolicyDecision::RequiresConfirmation {
            approval_key: confirmation_key(&action, None, None, None),
            action,
            frame: None,
            origin: None,
        }
    })
}

pub(crate) fn evaluate_resolution(
    policy: &ActionPolicy,
    confirmed: &HashSet<String>,
    command_action: &str,
    policy_actions: &[String],
    resolution: &FrameResolution,
) -> OriginPolicyDecision {
    match resolution {
        FrameResolution::NoFrame => {
            evaluate_actions_without_origin(policy, confirmed, policy_actions)
        }
        FrameResolution::StaleRef {
            ref_id,
            frame_label,
            origin,
        } => {
            if policy_actions
                .iter()
                .any(|a| policy.could_be_restricted_by_origin(a))
            {
                let suffix = origin
                    .as_deref()
                    .map(|o| format!(" (origin '{o}')"))
                    .unwrap_or_default();
                return OriginPolicyDecision::Deny(format!(
                    "Action '{command_action}' denied by policy: stale ref '@{ref_id}' on frame '{frame_label}'{suffix}"
                ));
            }
            OriginPolicyDecision::Allow
        }
        FrameResolution::Unresolved { frame, reason } => {
            if let Some(a) = policy_actions
                .iter()
                .find(|a| policy.could_be_restricted_by_origin(a))
            {
                return OriginPolicyDecision::Deny(format!(
                    "Action '{command_action}' denied by policy: unresolved frame '{frame}' for action '{a}': {reason}"
                ));
            }
            OriginPolicyDecision::Allow
        }
        FrameResolution::Resolved(frame) => {
            if frame.origin.is_none() {
                if let Some(a) = policy_actions
                    .iter()
                    .find(|a| policy.could_be_restricted_by_origin(a))
                {
                    return OriginPolicyDecision::Deny(format!(
                        "Action '{command_action}' denied by policy: frame '{}' has unresolved origin for action '{a}'",
                        frame.frame_id
                    ));
                }
            }
            let disp = frame.origin.as_deref().unwrap_or("unknown");
            let mut pending = None;
            for a in policy_actions {
                match policy.check_for_origin(a, frame.origin.as_deref()) {
                    PolicyResult::Deny(r) => {
                        return OriginPolicyDecision::Deny(format!(
                            "Action '{command_action}' denied by policy on frame '{}' (origin '{disp}'): {r}",
                            frame.frame_id
                        ));
                    }
                    PolicyResult::RequiresConfirmation => {
                        let key = confirmation_key(
                            a,
                            Some(&frame.frame_id),
                            frame.origin.as_deref(),
                            None,
                        );
                        if !confirmed.contains(&key) && pending.is_none() {
                            pending = Some((a.clone(), key));
                        }
                    }
                    PolicyResult::Allow => {}
                }
            }
            pending.map_or(OriginPolicyDecision::Allow, |(action, approval_key)| {
                OriginPolicyDecision::RequiresConfirmation {
                    action,
                    frame: Some(frame.frame_id.clone()),
                    origin: frame.origin.clone(),
                    approval_key,
                }
            })
        }
    }
}

pub(crate) fn evaluate_urls(
    policy: &ActionPolicy,
    confirmed: &HashSet<String>,
    command_action: &str,
    policy_actions: &[String],
    urls: &[String],
) -> OriginPolicyDecision {
    if urls.is_empty() {
        return evaluate_actions_without_origin(policy, confirmed, policy_actions);
    }
    let mut pending = None;
    for url in urls {
        let origin = url_origin(url);
        if origin.is_none() {
            if let Some(a) = policy_actions
                .iter()
                .find(|a| policy.could_be_restricted_by_origin(a))
            {
                return OriginPolicyDecision::Deny(format!(
                    "Action '{command_action}' denied by policy: destination has unresolved origin for action '{a}'"
                ));
            }
        }
        let disp = origin.as_deref().unwrap_or("unknown");
        for a in policy_actions {
            match policy.check_for_origin(a, origin.as_deref()) {
                PolicyResult::Deny(r) => {
                    return OriginPolicyDecision::Deny(format!(
                        "Action '{command_action}' denied by policy for origin '{disp}': {r}"
                    ));
                }
                PolicyResult::RequiresConfirmation => {
                    let key = confirmation_key(a, None, origin.as_deref(), Some(url.as_str()));
                    if !confirmed.contains(&key) && pending.is_none() {
                        pending = Some((a.clone(), origin.clone(), key));
                    }
                }
                PolicyResult::Allow => {}
            }
        }
    }
    pending.map_or(
        OriginPolicyDecision::Allow,
        |(action, origin, approval_key)| OriginPolicyDecision::RequiresConfirmation {
            action,
            frame: None,
            origin,
            approval_key,
        },
    )
}

pub(crate) fn evaluate_cookie_targets(
    policy: &ActionPolicy,
    confirmed: &HashSet<String>,
    command_action: &str,
    policy_actions: &[String],
    urls: &[String],
    domains: &[(String, bool)],
) -> OriginPolicyDecision {
    let mut pending = None;
    if !urls.is_empty() {
        let decision = evaluate_urls(policy, confirmed, command_action, policy_actions, urls);
        if let Some(deny) = merge_decision(&mut pending, decision) {
            return deny;
        }
    }
    for (domain, secure) in domains {
        let origin_str = format!(
            "{}://{}",
            if *secure { "https" } else { "http" },
            domain.trim().trim_start_matches('.').to_ascii_lowercase()
        );
        for pa in policy_actions {
            let approval_key = confirmation_key(pa, None, Some(&origin_str), None);
            let decision = match policy.cookie_domain_decision(pa, domain, *secure, confirmed) {
                PolicyResult::Allow => OriginPolicyDecision::Allow,
                PolicyResult::Deny(r) => OriginPolicyDecision::Deny(format!(
                    "Action '{command_action}' denied by policy for cookie domain '{domain}': {r}"
                )),
                PolicyResult::RequiresConfirmation => {
                    if confirmed.contains(&approval_key) || confirmed.contains(pa) {
                        OriginPolicyDecision::Allow
                    } else {
                        OriginPolicyDecision::RequiresConfirmation {
                            action: pa.clone(),
                            frame: None,
                            origin: Some(origin_str.clone()),
                            approval_key,
                        }
                    }
                }
            };
            if let Some(deny) = merge_decision(&mut pending, decision) {
                return deny;
            }
        }
    }
    pending.unwrap_or(OriginPolicyDecision::Allow)
}

fn deferred_destination_decision(
    policy: &ActionPolicy,
    confirmed: &HashSet<String>,
    command_action: &str,
    policy_actions: &[String],
) -> OriginPolicyDecision {
    let (non_dest, dest): (Vec<String>, Vec<String>) =
        policy_actions.iter().cloned().partition(|a| {
            !matches!(
                a.as_str(),
                "auth_login"
                    | "state_load"
                    | "navigate"
                    | "responsebody"
                    | "request_detail"
                    | "requests"
            )
        });
    if !non_dest.is_empty() {
        let decision = evaluate_resolution(
            policy,
            confirmed,
            command_action,
            &non_dest,
            &FrameResolution::NoFrame,
        );
        if !matches!(decision, OriginPolicyDecision::Allow) {
            return decision;
        }
    }
    global_denial(policy, command_action, &dest).unwrap_or(OriginPolicyDecision::Allow)
}

pub(crate) fn global_denial(
    policy: &ActionPolicy,
    command_action: &str,
    policy_actions: &[String],
) -> Option<OriginPolicyDecision> {
    for a in policy_actions {
        if policy.is_globally_denied(a) {
            let r = match policy.check_for_origin(a, None) {
                PolicyResult::Deny(r) => r,
                _ => format!("Action '{a}' is denied by policy"),
            };
            return Some(OriginPolicyDecision::Deny(format!(
                "Action '{command_action}' denied by policy: {r}"
            )));
        }
        if !policy.could_be_allowed_or_confirmed(a) {
            return Some(OriginPolicyDecision::Deny(format!(
                "Action '{command_action}' denied by policy: action '{a}' is not allowed on any origin"
            )));
        }
    }
    None
}

fn session_wide_denial(
    policy: &ActionPolicy,
    command_action: &str,
    policy_actions: &[String],
) -> Option<OriginPolicyDecision> {
    if !policy.has_origins() {
        return None;
    }
    for pa in policy_actions {
        if matches!(
            pa.as_str(),
            "cookies_clear"
                | "addinitscript"
                | "removeinitscript"
                | "route"
                | "unroute"
                | "har_start"
                | "har_stop"
                | "console"
                | "errors"
                | "headers"
                | "credentials"
                | "offline"
                | "permissions"
                | "recording_start"
                | "recording_restart"
                | "screencast_start"
                | "trace_start"
                | "profiler_start"
                | "stream_enable"
                | "geolocation"
                | "timezone"
                | "locale"
                | "useragent"
                | "user_agent"
                | "set_media"
                | "device"
                | "viewport"
                | "expose"
                | "dialog"
        ) && policy.any_origin_restricts(pa)
        {
            return Some(OriginPolicyDecision::Deny(format!(
                "Action '{command_action}' denied by policy: session-wide action '{pa}' cannot run while origin rules restrict it"
            )));
        }
    }
    None
}

pub(crate) fn merge_decision(
    pending: &mut Option<OriginPolicyDecision>,
    decision: OriginPolicyDecision,
) -> Option<OriginPolicyDecision> {
    match decision {
        OriginPolicyDecision::Allow => None,
        deny @ OriginPolicyDecision::Deny(_) => Some(deny),
        confirm @ OriginPolicyDecision::RequiresConfirmation { .. } => {
            if pending.is_none() {
                *pending = Some(confirm);
            }
            None
        }
    }
}

/// Evaluates global, URL, cookie, and deferred-destination decisions before launching a browser.
pub(crate) fn check_before_launch(
    state: &mut DaemonState,
    action: &str,
    cmd: &Value,
    policy_actions: &[String],
) -> OriginPolicyDecision {
    if let Some(policy) = state.policy.as_mut() {
        policy.reload();
    }
    let Some(policy) = state.policy.clone() else {
        return OriginPolicyDecision::Allow;
    };
    if !policy.has_origins() || policy.has_load_error() {
        return evaluate_actions_without_origin(
            &policy,
            &state.confirmed_policy_actions,
            policy_actions,
        );
    }
    if let Some(deny) = global_denial(&policy, action, policy_actions) {
        return deny;
    }
    if let Some(deny) = session_wide_denial(&policy, action, policy_actions) {
        return deny;
    }
    let pre_launch: Vec<String> = policy_actions
        .iter()
        .filter(|a| a.starts_with("plugin:") || matches!(a.as_str(), "launch" | "har_start"))
        .cloned()
        .collect();
    if !pre_launch.is_empty() {
        let decision = evaluate_resolution(
            &policy,
            &state.confirmed_policy_actions,
            action,
            &pre_launch,
            &FrameResolution::NoFrame,
        );
        if !matches!(decision, OriginPolicyDecision::Allow) {
            return decision;
        }
    }
    match classify_target(action, cmd, omitted_pointer(state), state) {
        ActionTarget::GlobalOnly => evaluate_resolution(
            &policy,
            &state.confirmed_policy_actions,
            action,
            policy_actions,
            &FrameResolution::NoFrame,
        ),
        ActionTarget::Urls(urls) => evaluate_urls(
            &policy,
            &state.confirmed_policy_actions,
            action,
            policy_actions,
            &urls,
        ),
        ActionTarget::CookieTargets { urls, domains, .. } => evaluate_cookie_targets(
            &policy,
            &state.confirmed_policy_actions,
            action,
            policy_actions,
            &urls,
            &domains,
        ),
        ActionTarget::DeferredDestination => deferred_destination_decision(
            &policy,
            &state.confirmed_policy_actions,
            action,
            policy_actions,
        ),
        _ => OriginPolicyDecision::Allow,
    }
}

/// Evaluates policy decisions across multiple destination URLs and policy actions (deny beats confirm).
pub(crate) fn check_urls_for_actions(
    state: &DaemonState,
    command_action: &str,
    policy_actions: &[&str],
    urls: &[String],
) -> OriginPolicyDecision {
    let Some(policy) = state.policy.as_ref() else {
        return OriginPolicyDecision::Allow;
    };
    let actions: Vec<String> = policy_actions.iter().map(|s| (*s).to_string()).collect();
    if policy.has_load_error() || !policy.has_origins() {
        return evaluate_actions_without_origin(policy, &state.confirmed_policy_actions, &actions);
    }
    evaluate_urls(
        policy,
        &state.confirmed_policy_actions,
        command_action,
        &actions,
        urls,
    )
}

pub(crate) fn check_url(
    state: &DaemonState,
    action: &str,
    policy_action: &str,
    url: &str,
) -> OriginPolicyDecision {
    check_urls_for_actions(state, action, &[policy_action], &[url.to_string()])
}

/// Drops saved-state origins and cookies the current policy does not allow for `state_save`.
pub(crate) fn filter_storage_state_for_save(
    state: &DaemonState,
    storage: &mut super::state::StorageState,
) {
    let Some(policy) = state.policy.as_ref() else {
        return;
    };
    if !policy.has_origins() {
        return;
    }
    storage.origins.retain(|origin_entry| {
        matches!(
            check_url(state, "state_save", "state_save", &origin_entry.origin),
            OriginPolicyDecision::Allow
        )
    });
    let confirmed = &state.confirmed_policy_actions;
    storage.cookies.retain(|cookie| {
        matches!(
            policy.cookie_domain_decision("state_save", &cookie.domain, cookie.secure, confirmed),
            PolicyResult::Allow
        )
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrameNode {
    pub(crate) frame_id: String,
    pub(crate) parent_id: Option<String>,
    pub(crate) session_id: String,
    pub(crate) name: Option<String>,
    pub(crate) url: String,
    pub(crate) loader_id: Option<String>,
    pub(crate) security_origin: Option<String>,
    pub(crate) effective_origin: Option<String>,
}

impl FrameNode {
    pub(crate) fn to_frame_origin(&self) -> FrameOrigin {
        FrameOrigin {
            frame_id: self.frame_id.clone(),
            origin: self.effective_origin.clone(),
        }
    }

    fn fill_missing_from(&mut self, other: &FrameNode) {
        if self.parent_id.is_none() {
            self.parent_id.clone_from(&other.parent_id);
        }
        if self.name.is_none() {
            self.name.clone_from(&other.name);
        }
        if self.url.is_empty() {
            self.url.clone_from(&other.url);
        }
        if self.security_origin.is_none() {
            self.security_origin.clone_from(&other.security_origin);
        }
        if self.loader_id.is_none() {
            self.loader_id.clone_from(&other.loader_id);
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FrameTreeIndex {
    pub(crate) top_frame_id: String,
    pub(crate) top_session_id: String,
    pub(crate) frames: HashMap<String, FrameNode>,
}

fn collect_frame_nodes(
    tree: &Value,
    parent_sid: &str,
    iframe_sessions: &HashMap<String, String>,
    nodes: &mut HashMap<String, FrameNode>,
) -> String {
    let sid = if let Some(frame) = tree.get("frame") {
        let Some(id) = frame.get("id").and_then(Value::as_str) else {
            return parent_sid.to_string();
        };
        let sid = iframe_sessions
            .get(id)
            .cloned()
            .unwrap_or_else(|| parent_sid.to_string());
        let mut node = FrameNode {
            frame_id: id.to_string(),
            parent_id: frame
                .get("parentId")
                .and_then(Value::as_str)
                .map(str::to_string),
            session_id: sid.clone(),
            name: non_empty_string(frame.get("name")).map(str::to_string),
            url: frame
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            loader_id: non_empty_string(frame.get("loaderId")).map(str::to_string),
            security_origin: frame
                .get("securityOrigin")
                .and_then(Value::as_str)
                .map(str::to_string),
            effective_origin: None,
        };
        match nodes.entry(id.to_string()) {
            Entry::Vacant(slot) => {
                slot.insert(node);
            }
            Entry::Occupied(mut slot) => {
                let existing = slot.get_mut();
                if parent_sid == sid {
                    node.fill_missing_from(existing);
                    *existing = node;
                } else {
                    existing.fill_missing_from(&node);
                }
            }
        }
        sid
    } else {
        parent_sid.to_string()
    };
    if let Some(children) = tree.get("childFrames").and_then(Value::as_array) {
        for child in children {
            collect_frame_nodes(child, &sid, iframe_sessions, nodes);
        }
    }
    sid
}

fn build_frame_tree_index(
    top_session_id: &str,
    trees: &[(String, Option<Value>)],
    iframe_sessions: &HashMap<String, String>,
) -> FrameTreeIndex {
    let mut nodes = HashMap::new();
    for (sid, tree) in trees {
        if let Some(t) = tree {
            collect_frame_nodes(t, sid, iframe_sessions, &mut nodes);
        }
    }
    let top_frame_id = trees
        .first()
        .and_then(|(_, t)| t.as_ref()?.get("frame")?.get("id")?.as_str())
        .unwrap_or_default()
        .to_string();
    let mut frames = HashMap::new();
    if !top_frame_id.is_empty() {
        let mut children: HashMap<String, Vec<String>> = HashMap::new();
        for n in nodes.values() {
            if let Some(pid) = &n.parent_id {
                children
                    .entry(pid.clone())
                    .or_default()
                    .push(n.frame_id.clone());
            }
        }
        let mut queue = VecDeque::from([(top_frame_id.clone(), None::<String>)]);
        while let Some((fid, parent_origin)) = queue.pop_front() {
            let Some(node) = nodes.get(&fid) else {
                continue;
            };
            if frames.contains_key(&fid) {
                continue;
            }
            let (origin, _) = effective_frame_origin(
                node.security_origin.as_deref(),
                &node.url,
                parent_origin.as_deref(),
            );
            let mut resolved = node.clone();
            resolved.effective_origin = origin.clone();
            frames.insert(fid.clone(), resolved);
            if let Some(kids) = children.get(&fid) {
                for k in kids {
                    queue.push_back((k.clone(), origin.clone()));
                }
            }
        }
    }
    FrameTreeIndex {
        top_frame_id,
        top_session_id: top_session_id.to_string(),
        frames,
    }
}

/// Reads the active page's frame tree across the top and every attached OOPIF session.
///
/// A failed `Page.getFrameTree` yields an empty index, so callers fail closed instead of
/// evaluating in an unisolated world.
pub(crate) async fn collect_frame_tree(
    client: &CdpClient,
    top_session_id: &str,
    iframe_sessions: &HashMap<String, String>,
) -> FrameTreeIndex {
    let mut known = iframe_sessions.clone();
    known.extend(client.attached_iframe_sessions());
    let mut sessions = vec![top_session_id.to_string()];
    let mut dedicated: Vec<&str> = known.values().map(String::as_str).collect();
    dedicated.sort_unstable();
    dedicated.dedup();
    for sid in dedicated {
        if !sessions.iter().any(|k| k == sid) {
            sessions.push(sid.to_string());
        }
    }
    let trees = futures_util::future::join_all(sessions.into_iter().map(|sid| async move {
        let tree = client
            .send_command_no_params("Page.getFrameTree", Some(&sid))
            .await
            .ok()
            .and_then(|r| r.get("frameTree").cloned());
        (sid, tree)
    }))
    .await;
    build_frame_tree_index(top_session_id, &trees, &known)
}

pub(crate) async fn probe_context_id(
    client: &CdpClient,
    session_id: &str,
    frame_id: &str,
) -> Result<i64, String> {
    let reply = client
        .send_command(
            "Page.createIsolatedWorld",
            Some(json!({ "frameId": frame_id, "worldName": POLICY_WORLD_NAME, "grantUniveralAccess": false })),
            Some(session_id),
        )
        .await?;
    reply
        .get("executionContextId")
        .and_then(Value::as_i64)
        .ok_or_else(|| "missing executionContextId".to_string())
}

async fn resolve_backend_in_world(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
    context_id: i64,
) -> Option<String> {
    client
        .send_command(
            "DOM.resolveNode",
            Some(json!({
                "backendNodeId": backend_node_id,
                "objectGroup": "agent-browser-policy",
                "executionContextId": context_id,
            })),
            Some(session_id),
        )
        .await
        .ok()?
        .get("object")?
        .get("objectId")?
        .as_str()
        .map(str::to_string)
}

pub(crate) async fn describe_node_frame_id(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: Option<i64>,
    object_id: Option<&str>,
) -> Option<String> {
    let params = match (backend_node_id, object_id) {
        (Some(id), _) => json!({ "backendNodeId": id, "depth": 0 }),
        (None, Some(id)) => json!({ "objectId": id, "depth": 0 }),
        (None, None) => return None,
    };
    let node = client
        .send_command("DOM.describeNode", Some(params), Some(session_id))
        .await
        .ok()?
        .get("node")?
        .clone();
    node.get("contentDocument")
        .and_then(|d| d.get("frameId"))
        .and_then(Value::as_str)
        .or_else(|| node.get("frameId").and_then(Value::as_str))
        .map(str::to_string)
}

fn is_frame_tag(tag: &str) -> bool {
    tag.eq_ignore_ascii_case("IFRAME") || tag.eq_ignore_ascii_case("FRAME")
}

pub(crate) fn frame_label(frame_id: &str) -> String {
    if frame_id.is_empty() {
        "main".to_string()
    } else {
        frame_id.to_string()
    }
}

impl FrameTreeIndex {
    pub(crate) fn frames(&self) -> impl Iterator<Item = &FrameNode> + '_ {
        self.frames.values()
    }

    pub(crate) fn get(&self, frame_id: &str) -> Option<&FrameNode> {
        self.frames.get(frame_id)
    }

    pub(crate) fn frame_origin(&self, frame_id: &str) -> FrameResolution {
        match self.frames.get(frame_id) {
            Some(node) => FrameResolution::Resolved(node.to_frame_origin()),
            None => FrameResolution::Unresolved {
                frame: frame_label(frame_id),
                reason: "frame is not in the frame tree".to_string(),
            },
        }
    }

    pub(crate) fn top_frame_resolution(&self) -> FrameResolution {
        self.frame_origin(&self.top_frame_id)
    }

    pub(crate) fn active_frame_node(
        &self,
        active_frame_id: Option<&str>,
    ) -> Result<&FrameNode, FrameResolution> {
        if let Some(fid) = active_frame_id.filter(|s| !s.is_empty()) {
            return self
                .frames
                .get(fid)
                .ok_or_else(|| FrameResolution::Unresolved {
                    frame: fid.to_string(),
                    reason: "active frame is not in the frame tree".to_string(),
                });
        }
        self.frames
            .get(&self.top_frame_id)
            .ok_or_else(|| FrameResolution::Unresolved {
                frame: "main".to_string(),
                reason: "top frame is not in the frame tree".to_string(),
            })
    }

    pub(crate) fn active_frame_resolution(&self, active_frame_id: Option<&str>) -> FrameResolution {
        match self.active_frame_node(active_frame_id) {
            Ok(node) => FrameResolution::Resolved(node.to_frame_origin()),
            Err(res) => res,
        }
    }

    fn stale_ref(&self, ref_id: &str, frame_id: Option<&str>) -> FrameResolution {
        let node = frame_id.map_or_else(
            || self.frames.get(&self.top_frame_id),
            |f| self.frames.get(f),
        );
        let label = frame_id
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| (!self.top_frame_id.is_empty()).then(|| self.top_frame_id.clone()))
            .unwrap_or_else(|| "main".to_string());
        FrameResolution::StaleRef {
            ref_id: ref_id.to_string(),
            frame_label: label,
            origin: node.and_then(|n| n.effective_origin.clone()),
        }
    }

    pub(crate) async fn resolve_ref_frame(
        &self,
        client: &CdpClient,
        top_session_id: &str,
        ref_map: &RefMap,
        ref_id: &str,
        descend_iframe: bool,
    ) -> FrameResolution {
        let entry = match ref_map.resolve_entry(top_session_id, ref_id) {
            Ok(e) => e,
            Err(_) => {
                let fid = ref_map
                    .stale_entry(top_session_id, ref_id)
                    .and_then(|e| e.frame_id.as_deref());
                return self.stale_ref(ref_id, fid);
            }
        };
        let fid = entry
            .frame_id
            .as_deref()
            .unwrap_or(self.top_frame_id.as_str());
        let (Some(backend_id), Some(node)) = (entry.backend_node_id, self.get(fid)) else {
            return self.stale_ref(ref_id, Some(fid));
        };
        if entry
            .loader_id()
            .is_some_and(|exp| node.loader_id.as_deref() != Some(exp))
        {
            return self.stale_ref(ref_id, Some(&node.frame_id));
        }
        let Ok(ctx_id) = probe_context_id(client, &node.session_id, &node.frame_id).await else {
            return self.stale_ref(ref_id, Some(&node.frame_id));
        };
        let Some(obj_id) =
            resolve_backend_in_world(client, &node.session_id, backend_id, ctx_id).await
        else {
            return self.stale_ref(ref_id, Some(&node.frame_id));
        };
        let called = client
            .send_command(
                "Runtime.callFunctionOn",
                Some(json!({ "objectId": obj_id, "functionDeclaration": NODE_DOCUMENT_JS, "returnByValue": true, "awaitPromise": false })),
                Some(&node.session_id),
            )
            .await;
        let _ = client
            .send_command(
                "Runtime.releaseObject",
                Some(json!({ "objectId": obj_id })),
                Some(&node.session_id),
            )
            .await;
        let Some(val) = called
            .ok()
            .and_then(|r| r.get("result")?.get("value").cloned())
        else {
            return self.stale_ref(ref_id, Some(&node.frame_id));
        };
        if val.get("connected").and_then(Value::as_bool) != Some(true) {
            return self.stale_ref(ref_id, Some(&node.frame_id));
        }
        let origin = val.get("origin").and_then(Value::as_str).unwrap_or("");
        let doc_url = val.get("url").and_then(Value::as_str).unwrap_or("");
        let tag = val.get("tagName").and_then(Value::as_str).unwrap_or("");
        if descend_iframe && is_frame_tag(tag) {
            let Some(child_id) =
                describe_node_frame_id(client, &node.session_id, Some(backend_id), None).await
            else {
                return FrameResolution::Unresolved {
                    frame: node.frame_id.clone(),
                    reason: "iframe target frame id unresolved".to_string(),
                };
            };
            return self.frame_origin(&child_id);
        }
        let (eff_origin, _) =
            effective_frame_origin(Some(origin), doc_url, node.effective_origin.as_deref());
        FrameResolution::Resolved(FrameOrigin {
            frame_id: node.frame_id.clone(),
            origin: eff_origin,
        })
    }

    pub(crate) async fn resolve_selector_frame(
        &self,
        client: &CdpClient,
        top_session_id: &str,
        ref_map: &RefMap,
        active_frame_id: Option<&str>,
        target: &SelectorTarget,
    ) -> FrameResolution {
        if let Some(ref_id) = element::parse_ref(&target.selector) {
            return self
                .resolve_ref_frame(
                    client,
                    top_session_id,
                    ref_map,
                    &ref_id,
                    target.descend_iframe,
                )
                .await;
        }
        let start = match self.active_frame_node(active_frame_id) {
            Ok(n) => n,
            Err(r) => return r,
        };
        if !target.descend_iframe {
            return FrameResolution::Resolved(start.to_frame_origin());
        }
        match eval_iframe_object_id(
            client,
            &start.session_id,
            &start.frame_id,
            &element::build_find_element_js(&target.selector),
            "selector",
        )
        .await
        {
            Ok(Some(cid)) => self.frame_origin(&cid),
            Ok(None) => FrameResolution::Resolved(start.to_frame_origin()),
            Err(reason) => FrameResolution::Unresolved {
                frame: start.frame_id.clone(),
                reason,
            },
        }
    }

    pub(crate) async fn resolve_coordinate_frame(
        &self,
        client: &CdpClient,
        x: f64,
        y: f64,
    ) -> FrameResolution {
        let (mut sid, mut fid, mut vx, mut vy) =
            (self.top_session_id.clone(), self.top_frame_id.clone(), x, y);
        for _ in 0..MAX_FRAME_DESCENT {
            let (sx, sy) = viewport_scroll(client, &sid).await;
            let hit = match client
                .send_command(
                    "DOM.getNodeForLocation",
                    Some(json!({
                        "x": (vx + sx).round() as i64,
                        "y": (vy + sy).round() as i64,
                        "includeUserAgentShadowDOM": true,
                        "ignorePointerEventsNone": false,
                    })),
                    Some(&sid),
                )
                .await
            {
                Ok(h) => h,
                Err(e) => {
                    return FrameResolution::Unresolved {
                        frame: frame_label(&fid),
                        reason: format!("hit-test failed: {e}"),
                    }
                }
            };
            let hit_fid = hit.get("frameId").and_then(Value::as_str);
            let Some(bid) = hit.get("backendNodeId").and_then(Value::as_i64) else {
                return FrameResolution::Unresolved {
                    frame: frame_label(hit_fid.unwrap_or(&fid)),
                    reason: "hit-test returned no node".into(),
                };
            };
            if let Some(child_id) = describe_node_frame_id(client, &sid, Some(bid), None).await {
                let Some(child) = self.get(&child_id) else {
                    return FrameResolution::Unresolved {
                        frame: frame_label(&child_id),
                        reason: "hit-test frame not in tree".into(),
                    };
                };
                if child.session_id != sid {
                    let Some(mapped) = map_oopif_point(client, &sid, &fid, bid, vx, vy).await
                    else {
                        return FrameResolution::Unresolved {
                            frame: frame_label(&child.frame_id),
                            reason: "could not map point into OOPIF".into(),
                        };
                    };
                    (vx, vy) = mapped;
                    sid = child.session_id.clone();
                    fid = child_id;
                    continue;
                }
                return FrameResolution::Resolved(child.to_frame_origin());
            }
            return self.frame_origin(hit_fid.unwrap_or(&fid));
        }
        FrameResolution::Unresolved {
            frame: frame_label(&fid),
            reason: "coordinate frame descent limit reached".into(),
        }
    }

    pub(crate) async fn resolve_keyboard_focus_frame(&self, client: &CdpClient) -> FrameResolution {
        let (mut sid, mut fid) = (self.top_session_id.clone(), self.top_frame_id.clone());
        for _ in 0..MAX_FRAME_DESCENT {
            match eval_iframe_object_id(client, &sid, &fid, ACTIVE_FRAME_ELEMENT_JS, "focus").await
            {
                Ok(Some(child_id)) => {
                    let Some(child) = self.get(&child_id) else {
                        return FrameResolution::Unresolved {
                            frame: frame_label(&child_id),
                            reason: "focused frame not in tree".into(),
                        };
                    };
                    sid = child.session_id.clone();
                    fid = child.frame_id.clone();
                }
                Ok(None) => return self.frame_origin(&fid),
                Err(reason) => {
                    return FrameResolution::Unresolved {
                        frame: frame_label(&fid),
                        reason,
                    }
                }
            }
        }
        FrameResolution::Unresolved {
            frame: frame_label(&fid),
            reason: "focus frame descent limit reached".into(),
        }
    }
}

async fn eval_iframe_object_id(
    client: &CdpClient,
    session_id: &str,
    frame_id: &str,
    expression: &str,
    label: &str,
) -> Result<Option<String>, String> {
    let context_id = probe_context_id(client, session_id, frame_id)
        .await
        .map_err(|e| format!("{label} probe context failed: {e}"))?;
    let eval = client
        .send_command(
            "Runtime.evaluate",
            Some(json!({
                "expression": expression,
                "returnByValue": false,
                "awaitPromise": false,
                "contextId": context_id,
            })),
            Some(session_id),
        )
        .await
        .map_err(|e| format!("{label} probe failed: {e}"))?;
    if eval.get("exceptionDetails").is_some() {
        return Err(format!("{label} probe threw"));
    }
    let Some(obj_id) = eval
        .get("result")
        .and_then(|r| r.get("objectId"))
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return if label == "selector" {
            Err("selector did not resolve to a node".into())
        } else {
            Ok(None)
        };
    };
    let child_id = describe_node_frame_id(client, session_id, None, Some(&obj_id)).await;
    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(json!({ "objectId": obj_id })),
            Some(session_id),
        )
        .await;
    if label == "focus" && child_id.is_none() {
        return Err("focused iframe frame id could not be resolved".into());
    }
    Ok(child_id)
}

async fn viewport_scroll(client: &CdpClient, session_id: &str) -> (f64, f64) {
    let Ok(m) = client
        .send_command_no_params("Page.getLayoutMetrics", Some(session_id))
        .await
    else {
        return (0.0, 0.0);
    };
    let vp = m
        .get("cssVisualViewport")
        .or_else(|| m.get("visualViewport"));
    (
        vp.and_then(|v| v.get("pageX"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        vp.and_then(|v| v.get("pageY"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    )
}

async fn map_oopif_point(
    client: &CdpClient,
    session_id: &str,
    parent_frame_id: &str,
    backend_node_id: i64,
    vx: f64,
    vy: f64,
) -> Option<(f64, f64)> {
    let content = client
        .send_command(
            "DOM.getBoxModel",
            Some(json!({ "backendNodeId": backend_node_id })),
            Some(session_id),
        )
        .await
        .ok()?
        .get("model")?
        .get("content")?
        .as_array()?
        .clone();
    if content.len() < 8 {
        return None;
    }
    let f = |i: usize| content.get(i)?.as_f64();
    let (x0, y0, x1, y1, x2, y2, x3, y3) = (f(0)?, f(1)?, f(2)?, f(3)?, f(4)?, f(5)?, f(6)?, f(7)?);
    let (ux, uy) = (x1 - x0, y1 - y0);
    let (vx_q, vy_q) = (x3 - x0, y3 - y0);
    if ((x0 + ux + vx_q) - x2).abs() > 2.0 || ((y0 + uy + vy_q) - y2).abs() > 2.0 {
        return None;
    }
    let det = ux * vy_q - uy * vx_q;
    if det.abs() < 1e-6 {
        return None;
    }
    let ctx_id = probe_context_id(client, session_id, parent_frame_id)
        .await
        .ok()?;
    let obj_id = client
        .send_command(
            "DOM.resolveNode",
            Some(json!({ "backendNodeId": backend_node_id, "executionContextId": ctx_id })),
            Some(session_id),
        )
        .await
        .ok()?
        .get("object")?
        .get("objectId")?
        .as_str()?
        .to_string();
    let dims = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(json!({
                "objectId": obj_id,
                "functionDeclaration": "function() { const cs = getComputedStyle(this); const pl = parseFloat(cs.paddingLeft)||0, pr = parseFloat(cs.paddingRight)||0, pt = parseFloat(cs.paddingTop)||0, pb = parseFloat(cs.paddingBottom)||0; return [this.clientWidth - pl - pr, this.clientHeight - pt - pb]; }",
                "returnByValue": true,
                "awaitPromise": false,
            })),
            Some(session_id),
        )
        .await;
    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(json!({ "objectId": obj_id })),
            Some(session_id),
        )
        .await;
    let dims = dims.ok()?.get("result")?.get("value")?.clone();
    let w = dims.get(0)?.as_f64()?;
    let h = dims.get(1)?.as_f64()?;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let dx = vx - x0;
    let dy = vy - y0;
    let s = (dx * vy_q - dy * vx_q) / det;
    let t = (ux * dy - uy * dx) / det;
    Some((s * w, t * h))
}

#[allow(clippy::too_many_arguments)]
async fn enforce_cdp(
    client: &CdpClient,
    top_session_id: &str,
    ref_map: &RefMap,
    iframe_sessions: &HashMap<String, String>,
    active_frame_id: Option<&str>,
    policy: &ActionPolicy,
    confirmed: &HashSet<String>,
    command_action: &str,
    policy_actions: &[String],
    target: &ActionTarget,
) -> OriginPolicyDecision {
    let eval = |res: &FrameResolution| {
        evaluate_resolution(policy, confirmed, command_action, policy_actions, res)
    };
    let tree = collect_frame_tree(client, top_session_id, iframe_sessions).await;
    match target {
        ActionTarget::DeferredDestination => global_denial(policy, command_action, policy_actions)
            .unwrap_or(OriginPolicyDecision::Allow),
        ActionTarget::GlobalOnly => {
            evaluate_actions_without_origin(policy, confirmed, policy_actions)
        }
        ActionTarget::Urls(urls) => {
            evaluate_urls(policy, confirmed, command_action, policy_actions, urls)
        }
        ActionTarget::CookieTargets { urls, domains, .. } => evaluate_cookie_targets(
            policy,
            confirmed,
            command_action,
            policy_actions,
            urls,
            domains,
        ),
        ActionTarget::Selectors(sels) => {
            let mut pending = None;
            for sel in sels {
                let res = tree
                    .resolve_selector_frame(client, top_session_id, ref_map, active_frame_id, sel)
                    .await;
                if let Some(deny) = merge_decision(&mut pending, eval(&res)) {
                    return deny;
                }
            }
            pending.unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::Coordinates(pts) if !pts.is_empty() => {
            let mut pending = None;
            for &(x, y) in pts {
                let res = tree.resolve_coordinate_frame(client, x, y).await;
                if let Some(deny) = merge_decision(&mut pending, eval(&res)) {
                    return deny;
                }
            }
            pending.unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::Coordinates(_) | ActionTarget::ActiveFrame => {
            eval(&tree.active_frame_resolution(active_frame_id))
        }
        ActionTarget::KeyboardFocus { .. } => {
            eval(&tree.resolve_keyboard_focus_frame(client).await)
        }
        ActionTarget::FrameLookup { name, url } => {
            let mut pending = None;
            for node in tree.frames() {
                let by_name = name
                    .as_deref()
                    .is_some_and(|n| node.name.as_deref() == Some(n));
                let by_url = url.as_deref().is_some_and(|u| node.url.contains(u));
                if !by_name && !by_url {
                    continue;
                }
                let res = FrameResolution::Resolved(node.to_frame_origin());
                if let Some(deny) = merge_decision(&mut pending, eval(&res)) {
                    return deny;
                }
            }
            pending.unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::TopFrame => eval(&tree.top_frame_resolution()),
        ActionTarget::AllFrames => {
            if tree.frames().next().is_none() {
                return eval(&FrameResolution::Unresolved {
                    frame: "main".into(),
                    reason: "frame tree unavailable for capture".into(),
                });
            }
            let mut pending = None;
            for node in tree.frames() {
                let res = FrameResolution::Resolved(node.to_frame_origin());
                if let Some(deny) = merge_decision(&mut pending, eval(&res)) {
                    return deny;
                }
            }
            pending.unwrap_or(OriginPolicyDecision::Allow)
        }
    }
}

async fn enforce_live_target(
    state: &mut DaemonState,
    policy: &ActionPolicy,
    target: &ActionTarget,
    command_action: &str,
    policy_actions: &[String],
) -> OriginPolicyDecision {
    if let Some(ff) = state.bidi.as_ref() {
        return enforce_bidi(
            ff,
            &state.ref_map,
            policy,
            &state.confirmed_policy_actions,
            command_action,
            policy_actions,
            target,
        )
        .await;
    }
    if let Some(wb) = state.webdriver.as_mut() {
        return enforce_classic(
            wb,
            &state.ref_map,
            policy,
            &state.confirmed_policy_actions,
            command_action,
            policy_actions,
            target,
        )
        .await;
    }
    if let Some(mgr) = state.browser.as_ref() {
        if let Ok(top_session_id) = mgr.active_session_id() {
            return enforce_cdp(
                &mgr.client,
                top_session_id,
                &state.ref_map,
                &state.iframe_sessions,
                state.active_frame_id.as_deref(),
                policy,
                &state.confirmed_policy_actions,
                command_action,
                policy_actions,
                target,
            )
            .await;
        }
    }
    let res = FrameResolution::Unresolved {
        frame: "main".to_string(),
        reason: "no active page session is available to resolve the target frame origin"
            .to_string(),
    };
    evaluate_resolution(
        policy,
        &state.confirmed_policy_actions,
        command_action,
        policy_actions,
        &res,
    )
}

async fn dispatch_target(
    state: &mut DaemonState,
    policy: &ActionPolicy,
    target: &ActionTarget,
    command_action: &str,
    policy_actions: &[String],
) -> OriginPolicyDecision {
    if let Some(deny) = session_wide_denial(policy, command_action, policy_actions) {
        return deny;
    }
    let needs_prepare = match target {
        ActionTarget::GlobalOnly | ActionTarget::Urls(_) => false,
        ActionTarget::CookieTargets { include_active, .. } => *include_active,
        _ => true,
    };
    if state.webdriver.is_some() && needs_prepare {
        if let Err(error) =
            super::webdriver::actions::prepare_session_for_policy(command_action, state).await
        {
            return OriginPolicyDecision::Deny(format!(
                "Action '{command_action}' denied by policy: could not restore WebDriver session: {error}"
            ));
        }
    }
    match target {
        ActionTarget::DeferredDestination => deferred_destination_decision(
            policy,
            &state.confirmed_policy_actions,
            command_action,
            policy_actions,
        ),
        ActionTarget::GlobalOnly => evaluate_resolution(
            policy,
            &state.confirmed_policy_actions,
            command_action,
            policy_actions,
            &FrameResolution::NoFrame,
        ),
        ActionTarget::Urls(urls) => evaluate_urls(
            policy,
            &state.confirmed_policy_actions,
            command_action,
            policy_actions,
            urls,
        ),
        ActionTarget::CookieTargets {
            urls,
            domains,
            include_active,
        } => {
            let mut pending = None;
            let cookie_decision = evaluate_cookie_targets(
                policy,
                &state.confirmed_policy_actions,
                command_action,
                policy_actions,
                urls,
                domains,
            );
            if let Some(deny) = merge_decision(&mut pending, cookie_decision) {
                return deny;
            }
            if *include_active {
                let active_target = if state.webdriver.is_some() {
                    ActionTarget::ActiveFrame
                } else {
                    ActionTarget::TopFrame
                };
                let active_decision = enforce_live_target(
                    state,
                    policy,
                    &active_target,
                    command_action,
                    policy_actions,
                )
                .await;
                if let Some(deny) = merge_decision(&mut pending, active_decision) {
                    return deny;
                }
            }
            pending.unwrap_or(OriginPolicyDecision::Allow)
        }
        _ => enforce_live_target(state, policy, target, command_action, policy_actions).await,
    }
}

/// Checks the page a capture lands on after redirects, against the live origin or every frame.
pub(crate) async fn check_landed_capture(
    state: &mut DaemonState,
    command_action: &str,
    policy_actions: &[String],
    all_frames: bool,
) -> OriginPolicyDecision {
    let Some(policy) = state.policy.clone() else {
        return OriginPolicyDecision::Allow;
    };
    if !policy.has_origins() {
        return OriginPolicyDecision::Allow;
    }
    let target = if all_frames {
        ActionTarget::AllFrames
    } else {
        ActionTarget::TopFrame
    };
    dispatch_target(state, &policy, &target, command_action, policy_actions).await
}

async fn resolve_click_new_tab_href(state: &mut DaemonState, selector: &str) -> Option<String> {
    if state.bidi.is_some() {
        let t = super::bidi::target::resolve_target(state, selector)
            .await
            .ok()?;
        let ff = state.bidi.as_ref()?;
        let h = ff.bidi.call_function_on_in_sandbox(&t.context, SANDBOX, "function() { const l = this.closest ? this.closest('a[href]') : null; return l ? l.href : null; }", t.node_ref()).await.ok()?;
        return h.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    }
    let mgr = state.browser.as_ref()?;
    let session_id = mgr.active_session_id().ok()?;
    let (obj_id, eff_sid) = element::resolve_element_object_id(
        &mgr.client,
        session_id,
        &state.ref_map,
        selector,
        &state.iframe_sessions,
    )
    .await
    .ok()?;
    let called = mgr
        .client
        .send_command(
            "Runtime.callFunctionOn",
            Some(json!({ "objectId": obj_id, "functionDeclaration": super::interaction::CLICK_HREF_JS, "returnByValue": true })),
            Some(&eff_sid),
        )
        .await;
    let _ = mgr
        .client
        .send_command(
            "Runtime.releaseObject",
            Some(json!({ "objectId": obj_id })),
            Some(&eff_sid),
        )
        .await;
    called
        .ok()?
        .get("result")?
        .get("value")?
        .as_str()
        .filter(|h| !h.is_empty())
        .map(str::to_string)
}

/// Checks a browser-dependent target at dispatch time against the live frame or element.
pub(crate) async fn check_at_dispatch(
    state: &mut DaemonState,
    action: &str,
    cmd: &Value,
    policy_actions: &[String],
) -> OriginPolicyDecision {
    let Some(policy) = state.policy.clone() else {
        return OriginPolicyDecision::Allow;
    };
    if !policy.has_origins() || policy.has_load_error() {
        return OriginPolicyDecision::Allow;
    }
    let click_new_tab =
        action == "click" && cmd.get("newTab").and_then(Value::as_bool) == Some(true);
    let needs_dest = click_new_tab && policy.could_be_restricted_by_origin("navigate");
    if !needs_dest
        && !policy_actions
            .iter()
            .any(|a| policy.could_be_restricted_by_origin(a))
    {
        return OriginPolicyDecision::Allow;
    }
    let tracked = matches!(action, "mousedown" | "mouseup");
    let pointer = if state.bidi.is_some()
        && matches!(action, "input_mouse" | "wheel" | "mousedown" | "mouseup")
        && (tracked
            || cmd.get("x").and_then(Value::as_f64).is_none()
            || cmd.get("y").and_then(Value::as_f64).is_none())
    {
        match super::bidi::interact::local_mouse_position(state).await {
            Ok(p) => p,
            Err(e) => {
                let res = FrameResolution::Unresolved {
                    frame: "main".into(),
                    reason: format!("BiDi mouse position failed: {e}"),
                };
                return evaluate_resolution(
                    &policy,
                    &state.confirmed_policy_actions,
                    action,
                    policy_actions,
                    &res,
                );
            }
        }
    } else {
        omitted_pointer(state)
    };
    let target = classify_target(action, cmd, pointer, state);
    let source = dispatch_target(state, &policy, &target, action, policy_actions).await;
    if !needs_dest || matches!(&source, OriginPolicyDecision::Deny(_)) {
        return source;
    }
    let dest = match non_empty_string(cmd.get("selector")) {
        Some(sel) => match resolve_click_new_tab_href(state, sel).await {
            Some(href) => check_url(state, "click", "navigate", &href),
            None => OriginPolicyDecision::Allow,
        },
        None => OriginPolicyDecision::Allow,
    };
    match dest {
        OriginPolicyDecision::Deny(r) => OriginPolicyDecision::Deny(r),
        d @ OriginPolicyDecision::RequiresConfirmation { .. }
            if matches!(&source, OriginPolicyDecision::Allow) =>
        {
            d
        }
        _ => source,
    }
}

/// Checks the policy for a selector a subaction resolved on its own.
pub(crate) async fn check_selector(
    state: &mut DaemonState,
    action: &str,
    selector: &str,
    descend_iframe: bool,
) -> OriginPolicyDecision {
    let Some(policy) = state.policy.clone() else {
        return OriginPolicyDecision::Allow;
    };
    let policy_actions = [action.to_string()];
    if !policy.has_origins() || policy.has_load_error() {
        return evaluate_actions_without_origin(
            &policy,
            &state.confirmed_policy_actions,
            &policy_actions,
        );
    }
    if !policy.could_be_restricted_by_origin(action) {
        return OriginPolicyDecision::Allow;
    }
    if let Some(deny) = global_denial(&policy, action, &policy_actions) {
        return deny;
    }
    let target = ActionTarget::Selectors(vec![SelectorTarget {
        selector: selector.to_string(),
        descend_iframe,
    }]);
    dispatch_target(state, &policy, &target, action, &policy_actions).await
}

fn collect_bidi_tree_rec(
    contexts: &Value,
    urls: &mut HashMap<String, String>,
    children: &mut HashMap<String, HashSet<String>>,
) {
    let Some(entries) = contexts.as_array() else {
        return;
    };
    for e in entries {
        if let Some(c) = e.get("context").and_then(Value::as_str) {
            urls.insert(
                c.to_string(),
                e.get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            );
            let child_ids: HashSet<String> = e
                .get("children")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|ch| ch.get("context").and_then(Value::as_str))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            children.insert(c.to_string(), child_ids);
        }
        if let Some(ch) = e.get("children") {
            collect_bidi_tree_rec(ch, urls, children);
        }
    }
}

async fn bidi_tree_info(
    ff: &BidiSession,
) -> Option<(HashMap<String, String>, HashMap<String, HashSet<String>>)> {
    let t = ff
        .bidi
        .send("browsingContext.getTree", json!({}))
        .await
        .ok()?;
    let contexts = t.get("contexts")?;
    let mut urls = HashMap::new();
    let mut children = HashMap::new();
    collect_bidi_tree_rec(contexts, &mut urls, &mut children);
    Some((urls, children))
}

async fn collect_bidi_context_urls(ff: &BidiSession) -> HashMap<String, String> {
    bidi_tree_info(ff)
        .await
        .map(|(urls, _)| urls)
        .unwrap_or_default()
}

async fn bidi_subtree_contexts(ff: &BidiSession, root: &str) -> Option<Vec<String>> {
    let tree = ff
        .bidi
        .send("browsingContext.getTree", json!({ "root": root }))
        .await
        .ok()?;
    let roots = tree.get("contexts").and_then(Value::as_array)?;
    let mut contexts = Vec::new();
    collect_bidi_contexts(roots, &mut contexts);
    let ids: Vec<String> = contexts
        .iter()
        .filter_map(|c| c.get("context").and_then(Value::as_str).map(str::to_string))
        .collect();
    (!ids.is_empty()).then_some(ids)
}

const BIDI_FRAME_NAMES_JS: &str =
    "() => Array.from(document.querySelectorAll('iframe,frame')).map(f => [f.name, f.contentWindow])";

fn collect_bidi_contexts<'a>(contexts: &'a [Value], out: &mut Vec<&'a Value>) {
    for context in contexts {
        out.push(context);
        if let Some(children) = context.get("children").and_then(Value::as_array) {
            collect_bidi_contexts(children, out);
        }
    }
}

/// The active tab's first descendant context whose frame name equals `name` or whose URL contains
/// `url`, matching the matching rules of `bidi::query::frame`.
async fn find_bidi_frame(
    ff: &BidiSession,
    name: Option<&str>,
    url: Option<&str>,
) -> Result<Option<String>, String> {
    let tree = ff
        .bidi
        .send(
            "browsingContext.getTree",
            json!({ "root": ff.contexts.active_tab() }),
        )
        .await?;
    let roots = tree
        .get("contexts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut contexts = Vec::new();
    collect_bidi_contexts(roots, &mut contexts);
    let mut names = HashMap::new();
    if name.is_some() {
        for context in &contexts {
            let has_children = context
                .get("children")
                .and_then(Value::as_array)
                .is_some_and(|children| !children.is_empty());
            let Some(id) = context.get("context").and_then(Value::as_str) else {
                continue;
            };
            if !has_children {
                continue;
            }
            let Ok(reply) = ff
                .bidi
                .call_function_in_sandbox(id, SANDBOX, BIDI_FRAME_NAMES_JS, vec![])
                .await
            else {
                continue;
            };
            for pair in reply.as_array().into_iter().flatten() {
                if let (Some(frame_name), Some(child)) = (
                    pair.get(0).and_then(Value::as_str),
                    pair.get(1).and_then(Value::as_str),
                ) {
                    names.insert(child.to_string(), frame_name.to_string());
                }
            }
        }
    }
    for context in contexts {
        let Some(id) = context.get("context").and_then(Value::as_str) else {
            continue;
        };
        let by_name = name.is_some_and(|n| names.get(id).map(String::as_str) == Some(n));
        let by_url = url.is_some_and(|u| {
            context
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|frame_url| frame_url.contains(u))
        });
        if by_name || by_url {
            return Ok(Some(id.to_string()));
        }
    }
    Ok(None)
}

async fn probe_bidi_context(
    ff: &BidiSession,
    ctx: &str,
    urls: &HashMap<String, String>,
) -> FrameResolution {
    let reply = match ff
        .bidi
        .call_function_in_sandbox(ctx, SANDBOX, BIDI_PROBE_LOCATION_JS, vec![])
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return FrameResolution::Unresolved {
                frame: frame_label(ctx),
                reason: format!("BiDi location probe failed: {e}"),
            }
        }
    };
    let doc_o = reply.get("origin").and_then(Value::as_str).unwrap_or("");
    let doc_u = reply.get("url").and_then(Value::as_str).unwrap_or("");
    let url = if doc_u.is_empty() {
        urls.get(ctx).map(String::as_str).unwrap_or("")
    } else {
        doc_u
    };
    if doc_o.is_empty() && url.is_empty() {
        return FrameResolution::Unresolved {
            frame: frame_label(ctx),
            reason: "page location could not be resolved".into(),
        };
    }
    let (origin, _) = effective_frame_origin(Some(doc_o), url, None);
    FrameResolution::Resolved(FrameOrigin {
        frame_id: ctx.into(),
        origin,
    })
}

async fn bidi_iframe_child(
    ff: &BidiSession,
    ctx: &str,
    this: Value,
) -> Result<Option<String>, String> {
    let r = ff
        .bidi
        .call_function_on_in_sandbox(ctx, SANDBOX, BIDI_FRAME_CHILD_JS, this)
        .await
        .map_err(|e| format!("iframe probe failed: {e}"))?;
    if r.get("frame").and_then(Value::as_bool) == Some(false) {
        return Ok(None);
    }
    r.get("child")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| Some(s.to_string()))
        .ok_or_else(|| "iframe child context unresolved".into())
}

async fn bidi_stale_ref(
    ff: &BidiSession,
    ref_id: &str,
    label: &str,
    ctx: &str,
    urls: &HashMap<String, String>,
) -> FrameResolution {
    let origin = match probe_bidi_context(ff, ctx, urls).await {
        FrameResolution::Resolved(f) => f.origin,
        _ => urls.get(ctx).and_then(|u| url_origin(u)),
    };
    FrameResolution::StaleRef {
        ref_id: ref_id.into(),
        frame_label: label.into(),
        origin,
    }
}

async fn resolve_bidi_selector(
    ff: &BidiSession,
    ref_map: &RefMap,
    target: &SelectorTarget,
    urls: &HashMap<String, String>,
    children: &HashMap<String, HashSet<String>>,
) -> FrameResolution {
    let active = ff.contexts.active().to_string();
    if let Some(ref_id) = element::parse_ref(&target.selector) {
        let entry = match ref_map.resolve_entry(&active, &ref_id) {
            Ok(e) => e,
            Err(_) => {
                let lbl = ref_map
                    .stale_entry(&active, &ref_id)
                    .and_then(|e| e.frame_id.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| active.clone());
                return bidi_stale_ref(ff, &ref_id, &lbl, &active, urls).await;
            }
        };
        let lbl = entry
            .frame_id
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| active.clone());
        let Some(nid) = entry.backend_node_id else {
            return bidi_stale_ref(ff, &ref_id, &lbl, &active, urls).await;
        };
        let Some((ctx, sid, did)) = ff
            .refs
            .iter()
            .find(|(_, v)| **v == nid)
            .map(|((c, s, d), _)| (c.clone(), s.clone(), d.clone()))
        else {
            return bidi_stale_ref(ff, &ref_id, &lbl, &active, urls).await;
        };
        if super::bidi::target::current_document_id(ff, &ctx)
            .await
            .as_deref()
            != Some(did.as_str())
        {
            return bidi_stale_ref(ff, &ref_id, &ctx, &ctx, urls).await;
        }
        let Ok(val) = ff
            .bidi
            .call_function_on_in_sandbox(
                &ctx,
                SANDBOX,
                NODE_DOCUMENT_JS,
                json!({ "sharedId": sid }),
            )
            .await
        else {
            return bidi_stale_ref(ff, &ref_id, &ctx, &ctx, urls).await;
        };
        if val.get("connected").and_then(Value::as_bool) != Some(true) {
            return bidi_stale_ref(ff, &ref_id, &ctx, &ctx, urls).await;
        }
        let (doc_o, doc_u, tag) = (
            val.get("origin").and_then(Value::as_str).unwrap_or(""),
            val.get("url").and_then(Value::as_str).unwrap_or(""),
            val.get("tagName").and_then(Value::as_str).unwrap_or(""),
        );
        if target.descend_iframe && is_frame_tag(tag) {
            return match bidi_iframe_child(ff, &ctx, json!({ "sharedId": sid })).await {
                Ok(Some(ch)) => probe_bidi_context(ff, &ch, urls).await,
                Ok(None) => FrameResolution::Unresolved {
                    frame: frame_label(&ctx),
                    reason: "iframe child context unresolved".into(),
                },
                Err(e) => FrameResolution::Unresolved {
                    frame: frame_label(&ctx),
                    reason: e,
                },
            };
        }
        let url = if doc_u.is_empty() {
            urls.get(&ctx).map(String::as_str).unwrap_or("")
        } else {
            doc_u
        };
        let (origin, _) = effective_frame_origin(Some(doc_o), url, None);
        return FrameResolution::Resolved(FrameOrigin {
            frame_id: ctx,
            origin,
        });
    }
    if target.descend_iframe {
        let find = element::build_find_element_js(&target.selector);
        let js = format!(
            "() => {{ const el = {find}; if (!el) return {{ found: false }}; const t = (el.tagName || '').toUpperCase(); const frame = t === 'IFRAME' || t === 'FRAME'; const r = el.getBoundingClientRect ? el.getBoundingClientRect() : null; return {{ found: true, frame, child: frame ? (el.contentWindow || null) : null, x: r ? r.left + r.width / 2 : null, y: r ? r.top + r.height / 2 : null }}; }}"
        );
        let probe = match ff
            .bidi
            .call_function_in_sandbox(&active, SANDBOX, &js, vec![])
            .await
        {
            Ok(v) => v,
            Err(e) => {
                return FrameResolution::Unresolved {
                    frame: frame_label(&active),
                    reason: format!("selector probe failed: {e}"),
                }
            }
        };
        if probe.get("found").and_then(Value::as_bool) != Some(true) {
            return FrameResolution::Unresolved {
                frame: frame_label(&active),
                reason: "selector did not resolve".into(),
            };
        }
        if probe.get("frame").and_then(Value::as_bool) == Some(true) {
            return match probe
                .get("child")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                Some(child) => probe_bidi_context(ff, child, urls).await,
                None => FrameResolution::Unresolved {
                    frame: frame_label(&active),
                    reason: "iframe child context unresolved".into(),
                },
            };
        }
        if children.get(&active).is_some_and(|c| !c.is_empty()) {
            let (Some(cx), Some(cy)) = (
                probe.get("x").and_then(Value::as_f64),
                probe.get("y").and_then(Value::as_f64),
            ) else {
                return FrameResolution::Unresolved {
                    frame: frame_label(&active),
                    reason: "element bounds unavailable for iframe hit-test".into(),
                };
            };
            return resolve_bidi_coord(ff, &active, cx, cy, urls, children).await;
        }
    }
    probe_bidi_context(ff, &active, urls).await
}

async fn resolve_bidi_coord(
    ff: &BidiSession,
    start: &str,
    x: f64,
    y: f64,
    urls: &HashMap<String, String>,
    children: &HashMap<String, HashSet<String>>,
) -> FrameResolution {
    let (mut ctx, mut px, mut py, mut seen) =
        (start.to_string(), x, y, HashSet::from([start.to_string()]));
    for _ in 0..MAX_FRAME_DESCENT {
        let Ok(r) = ff
            .bidi
            .call_function_in_sandbox(&ctx, SANDBOX, BIDI_HIT_TEST_JS, vec![json!(px), json!(py)])
            .await
        else {
            return FrameResolution::Unresolved {
                frame: frame_label(&ctx),
                reason: "BiDi hit-test failed".into(),
            };
        };
        if r.get("iframe").and_then(Value::as_bool) != Some(true) {
            let seen: HashSet<&str> = r
                .get("seen")
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let win_frames = r.get("winFrames").and_then(Value::as_u64).unwrap_or(0) as usize;
            if win_frames > seen.len()
                || children
                    .get(&ctx)
                    .is_some_and(|exp| exp.iter().any(|id| !seen.contains(id.as_str())))
            {
                return FrameResolution::Unresolved {
                    frame: frame_label(&ctx),
                    reason: "uninspected child iframe (closed shadow root) cannot be hit-tested"
                        .into(),
                };
            }
            return probe_bidi_context(ff, &ctx, urls).await;
        }
        let Some(ch) = r
            .get("child")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return FrameResolution::Unresolved {
                frame: frame_label(&ctx),
                reason: "iframe hit-test missing child".into(),
            };
        };
        if !seen.insert(ch.to_string()) {
            return FrameResolution::Unresolved {
                frame: frame_label(ch),
                reason: "iframe hit-test cycle".into(),
            };
        }
        ctx = ch.to_string();
        px = r.get("x").and_then(Value::as_f64).unwrap_or(px);
        py = r.get("y").and_then(Value::as_f64).unwrap_or(py);
    }
    FrameResolution::Unresolved {
        frame: frame_label(&ctx),
        reason: "iframe hit-test depth limit".into(),
    }
}

async fn enforce_bidi(
    ff: &BidiSession,
    ref_map: &RefMap,
    policy: &ActionPolicy,
    confirmed: &HashSet<String>,
    command_action: &str,
    policy_actions: &[String],
    target: &ActionTarget,
) -> OriginPolicyDecision {
    let eval = |res: &FrameResolution| {
        evaluate_resolution(policy, confirmed, command_action, policy_actions, res)
    };
    match target {
        ActionTarget::DeferredDestination => {
            return global_denial(policy, command_action, policy_actions)
                .unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::GlobalOnly => {
            return evaluate_actions_without_origin(policy, confirmed, policy_actions)
        }
        ActionTarget::Urls(u) => {
            return evaluate_urls(policy, confirmed, command_action, policy_actions, u)
        }
        ActionTarget::CookieTargets { urls, domains, .. } => {
            return evaluate_cookie_targets(
                policy,
                confirmed,
                command_action,
                policy_actions,
                urls,
                domains,
            )
        }
        _ => {}
    }
    let Some((urls, children)) = bidi_tree_info(ff).await else {
        return eval(&FrameResolution::Unresolved {
            frame: "main".into(),
            reason: "BiDi frame tree unavailable".into(),
        });
    };
    match target {
        ActionTarget::ActiveFrame => {
            eval(&probe_bidi_context(ff, ff.contexts.active(), &urls).await)
        }
        ActionTarget::TopFrame => {
            eval(&probe_bidi_context(ff, ff.contexts.active_tab(), &urls).await)
        }
        ActionTarget::AllFrames => {
            let Some(contexts) = bidi_subtree_contexts(ff, ff.contexts.active_tab()).await else {
                return eval(&FrameResolution::Unresolved {
                    frame: "main".into(),
                    reason: "BiDi capture context tree unavailable".into(),
                });
            };
            let mut pending = None;
            for ctx in contexts {
                let res = probe_bidi_context(ff, &ctx, &urls).await;
                if let Some(deny) = merge_decision(&mut pending, eval(&res)) {
                    return deny;
                }
            }
            pending.unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::KeyboardFocus { from_top } => {
            let start = if *from_top {
                ff.contexts.active_tab().to_string()
            } else {
                ff.contexts.active().to_string()
            };
            let res = match super::bidi::forms::focused_context_checked(
                &ff.bidi, &start, &children, None,
            )
            .await
            {
                Ok(ctx) => probe_bidi_context(ff, &ctx, &urls).await,
                Err(e) => FrameResolution::Unresolved {
                    frame: frame_label(&start),
                    reason: format!("BiDi focus probe failed: {e}"),
                },
            };
            eval(&res)
        }
        ActionTarget::FrameLookup { name, url } => {
            let res = match find_bidi_frame(ff, name.as_deref(), url.as_deref()).await {
                Ok(Some(ctx)) => probe_bidi_context(ff, &ctx, &urls).await,
                Ok(None) => return OriginPolicyDecision::Allow,
                Err(reason) => FrameResolution::Unresolved {
                    frame: name
                        .clone()
                        .or_else(|| url.clone())
                        .unwrap_or_else(|| "frame".to_string()),
                    reason,
                },
            };
            eval(&res)
        }
        ActionTarget::Selectors(sels) => {
            let mut pending = None;
            for sel in sels {
                let res = resolve_bidi_selector(ff, ref_map, sel, &urls, &children).await;
                if let Some(deny) = merge_decision(&mut pending, eval(&res)) {
                    return deny;
                }
            }
            pending.unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::Coordinates(pts) if !pts.is_empty() => {
            let active = ff.contexts.active().to_string();
            let mut pending = None;
            for &(x, y) in pts {
                let res = resolve_bidi_coord(ff, &active, x, y, &urls, &children).await;
                if let Some(deny) = merge_decision(&mut pending, eval(&res)) {
                    return deny;
                }
            }
            pending.unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::Coordinates(_) => {
            eval(&probe_bidi_context(ff, ff.contexts.active(), &urls).await)
        }
        _ => unreachable!(),
    }
}

/// Checks the policy for an action whose BiDi browsing context was already resolved.
pub(crate) async fn check_bidi_context(
    state: &mut DaemonState,
    action: &str,
    context: &str,
) -> OriginPolicyDecision {
    let Some(policy) = state.policy.clone() else {
        return OriginPolicyDecision::Allow;
    };
    let policy_actions = [action.to_string()];
    if !policy.has_origins() || policy.has_load_error() {
        return evaluate_actions_without_origin(
            &policy,
            &state.confirmed_policy_actions,
            &policy_actions,
        );
    }
    if !policy.could_be_restricted_by_origin(action) {
        return OriginPolicyDecision::Allow;
    }
    if let Some(deny) = global_denial(&policy, action, &policy_actions) {
        return deny;
    }
    let Some(ff) = state.bidi.as_ref() else {
        return evaluate_resolution(
            &policy,
            &state.confirmed_policy_actions,
            action,
            &policy_actions,
            &FrameResolution::Unresolved {
                frame: frame_label(context),
                reason: "no active BiDi session".into(),
            },
        );
    };
    let urls = collect_bidi_context_urls(ff).await;
    let res = probe_bidi_context(ff, context, &urls).await;
    evaluate_resolution(
        &policy,
        &state.confirmed_policy_actions,
        action,
        &policy_actions,
        &res,
    )
}

/// Checks a semantic BiDi target element against its own context or the iframe child it owns.
pub(crate) async fn check_bidi_target_element(
    state: &DaemonState,
    action: &str,
    context: &str,
    shared_id: &str,
    descend_iframe: bool,
) -> OriginPolicyDecision {
    let Some(policy) = state.policy.clone() else {
        return OriginPolicyDecision::Allow;
    };
    let policy_actions = [action.to_string()];
    if !policy.has_origins() || policy.has_load_error() {
        return evaluate_actions_without_origin(
            &policy,
            &state.confirmed_policy_actions,
            &policy_actions,
        );
    }
    if !policy.could_be_restricted_by_origin(action) {
        return OriginPolicyDecision::Allow;
    }
    if let Some(deny) = global_denial(&policy, action, &policy_actions) {
        return deny;
    }
    let eval = |res: &FrameResolution| {
        evaluate_resolution(
            &policy,
            &state.confirmed_policy_actions,
            action,
            &policy_actions,
            res,
        )
    };
    let Some(ff) = state.bidi.as_ref() else {
        return eval(&FrameResolution::Unresolved {
            frame: frame_label(context),
            reason: "no active BiDi session".into(),
        });
    };
    let Some((urls, _children)) = bidi_tree_info(ff).await else {
        return eval(&FrameResolution::Unresolved {
            frame: frame_label(context),
            reason: "BiDi frame tree unavailable".into(),
        });
    };
    if descend_iframe {
        match bidi_iframe_child(ff, context, json!({ "sharedId": shared_id })).await {
            Ok(Some(child_ctx)) => eval(&probe_bidi_context(ff, &child_ctx, &urls).await),
            Ok(None) => eval(&probe_bidi_context(ff, context, &urls).await),
            Err(reason) => eval(&FrameResolution::Unresolved {
                frame: frame_label(context),
                reason,
            }),
        }
    } else {
        eval(&probe_bidi_context(ff, context, &urls).await)
    }
}

/// Whether the current WebDriver Classic frame may run `action` without probing its origin.
pub(crate) async fn classic_current_frame_allowed(
    _wb: &WebDriverSession,
    policy: &ActionPolicy,
    _confirmed: &HashSet<String>,
    action: &str,
) -> bool {
    !policy.has_origins() || !policy.could_be_restricted_by_origin(action)
}

async fn classic_top_resolution(wb: &WebDriverSession) -> FrameResolution {
    match wb.client.get_url().await {
        Ok(url) => {
            let (origin, _) = effective_frame_origin(url_origin(&url).as_deref(), &url, None);
            FrameResolution::Resolved(FrameOrigin {
                frame_id: "main".into(),
                origin,
            })
        }
        Err(e) => FrameResolution::Unresolved {
            frame: "main".into(),
            reason: format!("WebDriver get_url failed: {e}"),
        },
    }
}

/// Evaluates an action policy against a collected CDP frame node, honoring confirmed keys.
pub(crate) fn evaluate_frame_node(
    policy: &ActionPolicy,
    confirmed: &HashSet<String>,
    action: &str,
    node: &FrameNode,
) -> OriginPolicyDecision {
    let res = FrameResolution::Resolved(node.to_frame_origin());
    evaluate_resolution(policy, confirmed, action, &[action.to_string()], &res)
}

async fn enforce_classic(
    wb: &mut WebDriverSession,
    _ref_map: &RefMap,
    policy: &ActionPolicy,
    confirmed: &HashSet<String>,
    command_action: &str,
    policy_actions: &[String],
    target: &ActionTarget,
) -> OriginPolicyDecision {
    let eval = |res: &FrameResolution| {
        evaluate_resolution(policy, confirmed, command_action, policy_actions, res)
    };
    match target {
        ActionTarget::DeferredDestination => global_denial(policy, command_action, policy_actions)
            .unwrap_or(OriginPolicyDecision::Allow),
        ActionTarget::GlobalOnly => {
            evaluate_actions_without_origin(policy, confirmed, policy_actions)
        }
        ActionTarget::Urls(u) => {
            evaluate_urls(policy, confirmed, command_action, policy_actions, u)
        }
        ActionTarget::CookieTargets { urls, domains, .. } => evaluate_cookie_targets(
            policy,
            confirmed,
            command_action,
            policy_actions,
            urls,
            domains,
        ),
        ActionTarget::TopFrame => eval(&classic_top_resolution(wb).await),
        ActionTarget::FrameLookup { name, url } => eval(&FrameResolution::Unresolved {
            frame: name
                .clone()
                .or_else(|| url.clone())
                .unwrap_or_else(|| "frame".to_string()),
            reason: "WebDriver Classic cannot verify child frame origins without an isolated world"
                .into(),
        }),
        ActionTarget::ActiveFrame
        | ActionTarget::AllFrames
        | ActionTarget::Coordinates(_)
        | ActionTarget::KeyboardFocus { .. }
        | ActionTarget::Selectors(_) => {
            if !wb.active_frames().is_empty() {
                return eval(&FrameResolution::Unresolved {
                    frame: wb.active_frames().join("/"),
                    reason: "WebDriver Classic cannot verify child frame targets without an isolated world"
                        .into(),
                });
            }
            let res = match wb.client.has_child_frame().await {
                Ok(false) => classic_top_resolution(wb).await,
                Ok(true) => FrameResolution::Unresolved {
                    frame: "iframe".into(),
                    reason: "WebDriver Classic cannot verify child frame targets without an isolated world"
                        .into(),
                },
                Err(e) => FrameResolution::Unresolved {
                    frame: "main".into(),
                    reason: format!("WebDriver frame probe failed: {e}"),
                },
            };
            eval(&res)
        }
    }
}
