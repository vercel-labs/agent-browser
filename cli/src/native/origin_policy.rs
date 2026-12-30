#![allow(dead_code, unused_imports)]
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
