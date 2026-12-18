//! Origin-scoped action policy: classifies what a command acts on, resolves the frame or URL
//! origin it reaches on the active browser engine, and evaluates the action policy for that origin.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{json, Value};

use super::actions::DaemonState;
use super::bidi::client::SANDBOX;
use super::bidi::session::BidiSession;
use super::cdp::client::CdpClient;
use super::element::{self, RefMap};
use super::policy::{ActionPolicy, PolicyResult};
use super::webdriver::backend::WebDriverSession;
use super::webdriver::client::ELEMENT_KEY;

const POLICY_WORLD_NAME: &str = "ab_policy_probe";
const MAX_FRAME_DESCENT: usize = 10;
const MAX_TRAVERSAL_DEPTH: usize = 16;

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

const ACTIVE_FRAME_ELEMENT_JS: &str = r#"(() => {
    let el = document.activeElement;
    while (el && el.shadowRoot && el.shadowRoot.activeElement) {
        el = el.shadowRoot.activeElement;
    }
    return el && (el.tagName === 'IFRAME' || el.tagName === 'FRAME') ? el : null;
})()"#;

const BIDI_PROBE_LOCATION_JS: &str = "() => ({ origin: window.origin || '', url: location.href })";

const BIDI_HIT_TEST_JS: &str = r#"(x, y) => {
    const el = document.elementFromPoint(x, y);
    if (!el || !el.matches('iframe,frame')) {
        return { iframe: false, child: null, x: x, y: y };
    }
    const rect = el.getBoundingClientRect();
    const view = el.ownerDocument && el.ownerDocument.defaultView;
    const style = view ? view.getComputedStyle(el) : null;
    const borderLeft = style ? (parseFloat(style.borderLeftWidth) || 0) : 0;
    const borderTop = style ? (parseFloat(style.borderTopWidth) || 0) : 0;
    const padLeft = style ? (parseFloat(style.paddingLeft) || 0) : 0;
    const padTop = style ? (parseFloat(style.paddingTop) || 0) : 0;
    return {
        iframe: true,
        child: el.contentWindow || null,
        x: x - rect.left - borderLeft - padLeft,
        y: y - rect.top - borderTop - padTop,
    };
}"#;

const BIDI_FRAME_CHILD_JS: &str = r#"function() {
    const tag = (this && this.tagName) || '';
    if (tag.toUpperCase() !== 'IFRAME' && tag.toUpperCase() !== 'FRAME') {
        return { frame: false, child: null };
    }
    return { frame: true, child: this.contentWindow || null };
}"#;

const CLASSIC_PROBE_LOCATION_JS: &str =
    "return { origin: (document.location.origin || ''), url: (document.location.href || '') };";

const CLASSIC_FOCUS_PROBE_JS: &str = r#"
let el = document.activeElement;
while (el && el.shadowRoot && el.shadowRoot.activeElement) {
    el = el.shadowRoot.activeElement;
}
if (el && (el.tagName === 'IFRAME' || el.tagName === 'FRAME')) {
    return { frame: el };
}
return { origin: (document.location.origin || ''), url: (document.location.href || '') };
"#;

const CLASSIC_HIT_TEST_JS: &str = r#"
const x = arguments[0];
const y = arguments[1];
const el = document.elementFromPoint(x, y);
if (!el || (el.tagName !== 'IFRAME' && el.tagName !== 'FRAME')) {
    return { origin: (document.location.origin || ''), url: (document.location.href || '') };
}
const rect = el.getBoundingClientRect();
let style = null;
try {
    style = (el.ownerDocument.defaultView || window).getComputedStyle(el);
} catch (e) {
    style = null;
}
const borderLeft = style ? (parseFloat(style.borderLeftWidth) || 0) : 0;
const borderTop = style ? (parseFloat(style.borderTopWidth) || 0) : 0;
const padLeft = style ? (parseFloat(style.paddingLeft) || 0) : 0;
const padTop = style ? (parseFloat(style.paddingTop) || 0) : 0;
return {
    frame: el,
    x: x - rect.left - borderLeft - padLeft,
    y: y - rect.top - borderTop - padTop,
};
"#;

const CLASSIC_NODE_DOCUMENT_JS: &str = r#"
const el = arguments[0];
const connected = Boolean(el && el.isConnected);
const doc = el && el.ownerDocument;
return {
    connected: connected,
    origin: (doc && doc.location && doc.location.origin) || '',
    url: (doc && doc.location && doc.location.href) || '',
    tagName: (el && el.tagName) || '',
};
"#;

#[derive(Debug, Clone, PartialEq)]
struct SelectorTarget {
    selector: String,
    descend_iframe: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum ActionTarget {
    GlobalOnly,
    Urls(Vec<String>),
    Selectors(Vec<SelectorTarget>),
    Coordinates(Vec<(f64, f64)>),
    KeyboardFocus,
    ActiveFrame,
    TopFrame,
}

fn non_empty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn url_strings(cmd: &Value, keys: &[&str]) -> Vec<String> {
    keys.iter()
        .filter_map(|key| non_empty_string(cmd.get(*key)))
        .map(str::to_string)
        .collect()
}

fn swipe_points(cmd: &Value) -> Vec<(f64, f64)> {
    let start_x = cmd.get("startX").and_then(Value::as_f64).unwrap_or(200.0);
    let start_y = cmd.get("startY").and_then(Value::as_f64).unwrap_or(400.0);
    let (end_x, end_y) = match cmd.get("direction").and_then(Value::as_str) {
        Some(direction) => {
            let distance = cmd.get("distance").and_then(Value::as_f64).unwrap_or(300.0);
            let (dx, dy) = match direction {
                "down" => (0.0, distance),
                "left" => (-distance, 0.0),
                "right" => (distance, 0.0),
                _ => (0.0, -distance),
            };
            (start_x + dx, start_y + dy)
        }
        None => (
            cmd.get("endX").and_then(Value::as_f64).unwrap_or(200.0),
            cmd.get("endY").and_then(Value::as_f64).unwrap_or(100.0),
        ),
    };
    vec![
        (start_x, start_y),
        (end_x, end_y),
        ((start_x + end_x) / 2.0, (start_y + end_y) / 2.0),
    ]
}

fn omitted_pointer(state: &DaemonState) -> (f64, f64) {
    if state.bidi.is_some() || state.webdriver.is_some() {
        (0.0, 0.0)
    } else {
        (state.mouse_state.x, state.mouse_state.y)
    }
}

async fn omitted_pointer_for_action(
    state: &DaemonState,
    action: &str,
    cmd: &Value,
) -> Result<(f64, f64), FrameResolution> {
    match action {
        "mousemove" => Ok((
            cmd.get("x").and_then(Value::as_f64).unwrap_or(0.0),
            cmd.get("y").and_then(Value::as_f64).unwrap_or(0.0),
        )),
        "mousedown" | "mouseup" | "wheel" => {
            let x = cmd.get("x").and_then(Value::as_f64);
            let y = cmd.get("y").and_then(Value::as_f64);
            if x.is_some() && y.is_some() {
                return Ok((x.unwrap_or(0.0), y.unwrap_or(0.0)));
            }
            let fallback = if state.bidi.is_some() {
                super::bidi::interact::local_mouse_position(state)
                    .await
                    .map_err(|error| FrameResolution::Unresolved {
                        frame: "main".to_string(),
                        reason: format!("BiDi mouse position probe failed: {error}"),
                    })?
            } else {
                (state.mouse_state.x, state.mouse_state.y)
            };
            Ok((x.unwrap_or(fallback.0), y.unwrap_or(fallback.1)))
        }
        _ => Ok(omitted_pointer(state)),
    }
}

fn classify_target(action: &str, cmd: &Value, omitted_pointer: (f64, f64)) -> ActionTarget {
    if matches!(
        action,
        "close"
            | "confirm"
            | "deny"
            | "mainframe"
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
            | "poppy_join"
    ) {
        return ActionTarget::GlobalOnly;
    }
    match action {
        "navigate" => return ActionTarget::Urls(url_strings(cmd, &["url"])),
        "diff_url" => return ActionTarget::Urls(url_strings(cmd, &["url1", "url2", "url"])),
        "tab_new" | "read" | "a11y" | "vitals" | "recording_start" | "recording_restart" => {
            if let Some(url) = non_empty_string(cmd.get("url")) {
                return ActionTarget::Urls(vec![url.to_string()]);
            }
        }
        "auth_login" => {
            return match non_empty_string(cmd.get("url")) {
                Some(url) => ActionTarget::Urls(vec![url.to_string()]),
                None => ActionTarget::ActiveFrame,
            };
        }
        "evalhandle" => return ActionTarget::TopFrame,
        "mouse" | "input_mouse" | "wheel" | "mousedown" | "mouseup" => {
            return ActionTarget::Coordinates(vec![(
                cmd.get("x")
                    .and_then(Value::as_f64)
                    .unwrap_or(omitted_pointer.0),
                cmd.get("y")
                    .and_then(Value::as_f64)
                    .unwrap_or(omitted_pointer.1),
            )]);
        }
        "mousemove" => {
            return ActionTarget::Coordinates(vec![(
                cmd.get("x").and_then(Value::as_f64).unwrap_or(0.0),
                cmd.get("y").and_then(Value::as_f64).unwrap_or(0.0),
            )]);
        }
        "input_touch" => {
            let points: Vec<(f64, f64)> = cmd
                .get("touchPoints")
                .and_then(Value::as_array)
                .map(|points| {
                    points
                        .iter()
                        .filter_map(|point| {
                            Some((
                                point.get("x").and_then(Value::as_f64)?,
                                point.get("y").and_then(Value::as_f64)?,
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            return ActionTarget::Coordinates(if points.is_empty() {
                vec![omitted_pointer]
            } else {
                points
            });
        }
        "swipe" => return ActionTarget::Coordinates(swipe_points(cmd)),
        "keyboard" | "press" | "keydown" | "keyup" | "inserttext" | "input_keyboard" => {
            return ActionTarget::KeyboardFocus;
        }
        "clipboard" => {
            return match cmd.get("operation").and_then(Value::as_str) {
                Some("copy" | "paste") => ActionTarget::KeyboardFocus,
                _ => ActionTarget::ActiveFrame,
            };
        }
        "drag" => {
            let selectors: Vec<SelectorTarget> = ["source", "target"]
                .iter()
                .filter_map(|key| non_empty_string(cmd.get(*key)))
                .map(|selector| SelectorTarget {
                    selector: selector.to_string(),
                    descend_iframe: true,
                })
                .collect();
            return if selectors.is_empty() {
                ActionTarget::ActiveFrame
            } else {
                ActionTarget::Selectors(selectors)
            };
        }
        _ => {}
    }
    if let Some(selector) = non_empty_string(cmd.get("selector")) {
        return ActionTarget::Selectors(vec![SelectorTarget {
            selector: selector.to_string(),
            descend_iframe: matches!(action, "click" | "dblclick" | "tap" | "hover" | "frame"),
        }]);
    }
    ActionTarget::ActiveFrame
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

fn effective_frame_origin(
    security_origin: Option<&str>,
    url: &str,
    parent_origin: Option<&str>,
) -> (Option<String>, bool) {
    if let Some(security_origin) = security_origin.filter(|origin| {
        !origin.is_empty() && *origin != "://" && !origin.eq_ignore_ascii_case("null")
    }) {
        let normalized = if security_origin == "file://" {
            Some("file://".to_string())
        } else {
            url_origin(security_origin)
        };
        if let Some(origin) = normalized {
            return (Some(origin), false);
        }
    }
    if let Some(origin) = url_origin(url) {
        return (Some(origin), true);
    }
    if let Some(parent) = parent_origin {
        return (Some(parent.to_string()), true);
    }
    (None, true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FrameOrigin {
    frame_id: String,
    session_id: String,
    origin: Option<String>,
    url: String,
    is_sandboxed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FrameResolution {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrameNode {
    pub(crate) frame_id: String,
    pub(crate) parent_id: Option<String>,
    pub(crate) session_id: String,
    pub(crate) url: String,
    pub(crate) loader_id: Option<String>,
    pub(crate) security_origin: Option<String>,
    pub(crate) effective_origin: Option<String>,
    pub(crate) is_sandboxed: bool,
}

impl FrameNode {
    fn to_frame_origin(&self) -> FrameOrigin {
        FrameOrigin {
            frame_id: self.frame_id.clone(),
            session_id: self.session_id.clone(),
            origin: self.effective_origin.clone(),
            url: self.url.clone(),
            is_sandboxed: self.is_sandboxed,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FrameTreeIndex {
    top_frame_id: String,
    top_session_id: String,
    frames: HashMap<String, FrameNode>,
}

fn collect_frame_nodes(
    tree: &Value,
    parent_session_id: &str,
    iframe_sessions: &HashMap<String, String>,
    nodes: &mut HashMap<String, FrameNode>,
) -> String {
    let session_id = if let Some(frame) = tree.get("frame") {
        let Some(frame_id) = frame.get("id").and_then(Value::as_str) else {
            return parent_session_id.to_string();
        };
        let session_id = iframe_sessions
            .get(frame_id)
            .cloned()
            .unwrap_or_else(|| parent_session_id.to_string());
        let node = FrameNode {
            frame_id: frame_id.to_string(),
            parent_id: frame
                .get("parentId")
                .and_then(Value::as_str)
                .map(str::to_string),
            session_id: session_id.clone(),
            url: frame
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            loader_id: frame
                .get("loaderId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string),
            security_origin: frame
                .get("securityOrigin")
                .and_then(Value::as_str)
                .map(str::to_string),
            effective_origin: None,
            is_sandboxed: false,
        };
        let authoritative = parent_session_id == session_id;
        match nodes.entry(frame_id.to_string()) {
            Entry::Vacant(slot) => {
                slot.insert(node);
            }
            Entry::Occupied(mut slot) => {
                let existing = slot.get_mut();
                if authoritative {
                    let mut merged = node;
                    if merged.parent_id.is_none() {
                        merged.parent_id.clone_from(&existing.parent_id);
                    }
                    if merged.url.is_empty() {
                        merged.url.clone_from(&existing.url);
                    }
                    if merged.security_origin.is_none() {
                        merged.security_origin.clone_from(&existing.security_origin);
                    }
                    if merged.loader_id.is_none() {
                        merged.loader_id.clone_from(&existing.loader_id);
                    }
                    *existing = merged;
                } else {
                    if existing.parent_id.is_none() {
                        existing.parent_id.clone_from(&node.parent_id);
                    }
                    if existing.url.is_empty() {
                        existing.url = node.url;
                    }
                    if existing.security_origin.is_none() {
                        existing.security_origin = node.security_origin;
                    }
                    if existing.loader_id.is_none() {
                        existing.loader_id = node.loader_id;
                    }
                }
            }
        }
        session_id
    } else {
        parent_session_id.to_string()
    };
    if let Some(children) = tree.get("childFrames").and_then(Value::as_array) {
        for child in children {
            collect_frame_nodes(child, &session_id, iframe_sessions, nodes);
        }
    }
    session_id
}

fn build_frame_tree_index(
    top_session_id: &str,
    trees: &[(String, Option<Value>)],
    iframe_sessions: &HashMap<String, String>,
) -> FrameTreeIndex {
    let mut nodes: HashMap<String, FrameNode> = HashMap::new();
    for (session_id, tree) in trees {
        if let Some(tree) = tree {
            collect_frame_nodes(tree, session_id, iframe_sessions, &mut nodes);
        }
    }
    let top_frame_id = trees
        .first()
        .and_then(|(_, tree)| tree.as_ref())
        .and_then(|tree| tree.get("frame"))
        .and_then(|frame| frame.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut frames: HashMap<String, FrameNode> = HashMap::new();
    if !top_frame_id.is_empty() {
        let mut children: HashMap<String, Vec<String>> = HashMap::new();
        for node in nodes.values() {
            if let Some(parent_id) = &node.parent_id {
                children
                    .entry(parent_id.clone())
                    .or_default()
                    .push(node.frame_id.clone());
            }
        }
        let mut queue: VecDeque<(String, Option<String>)> =
            VecDeque::from([(top_frame_id.clone(), None)]);
        while let Some((frame_id, parent_origin)) = queue.pop_front() {
            let Some(node) = nodes.get(&frame_id) else {
                continue;
            };
            if frames.contains_key(&frame_id) {
                continue;
            }
            let (effective_origin, is_sandboxed) = effective_frame_origin(
                node.security_origin.as_deref(),
                &node.url,
                parent_origin.as_deref(),
            );
            let mut resolved = node.clone();
            resolved.effective_origin = effective_origin.clone();
            resolved.is_sandboxed = is_sandboxed;
            frames.insert(frame_id.clone(), resolved);
            if let Some(child_ids) = children.get(&frame_id) {
                for child_id in child_ids {
                    queue.push_back((child_id.clone(), effective_origin.clone()));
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

async fn probe_runtime_top_frame(client: &CdpClient, session_id: &str) -> Option<FrameNode> {
    let evaluated = client
        .send_command(
            "Runtime.evaluate",
            Some(json!({
                "expression": "JSON.stringify({ origin: window.origin || '', url: location.href })",
                "returnByValue": true,
                "awaitPromise": false,
            })),
            Some(session_id),
        )
        .await
        .ok()?;
    let value = evaluated.get("result")?.get("value")?;
    let parsed: Value = match value.as_str() {
        Some(text) => serde_json::from_str(text).ok()?,
        None => value.clone(),
    };
    let origin = parsed.get("origin").and_then(Value::as_str).unwrap_or("");
    let url = parsed.get("url").and_then(Value::as_str).unwrap_or("");
    let (effective_origin, is_sandboxed) = effective_frame_origin(Some(origin), url, None);
    Some(FrameNode {
        frame_id: "main".to_string(),
        parent_id: None,
        session_id: session_id.to_string(),
        url: url.to_string(),
        loader_id: None,
        security_origin: Some(origin.to_string()),
        effective_origin,
        is_sandboxed,
    })
}

/// Reads the active page's frame tree from the top session and every dedicated OOPIF session,
/// falling back to the runtime location on engines without frame-tree support.
pub(crate) async fn collect_frame_tree(
    client: &CdpClient,
    top_session_id: &str,
    iframe_sessions: &HashMap<String, String>,
) -> FrameTreeIndex {
    let mut sessions = vec![top_session_id.to_string()];
    let mut dedicated: Vec<&str> = iframe_sessions.values().map(String::as_str).collect();
    dedicated.sort_unstable();
    dedicated.dedup();
    for session_id in dedicated {
        if !sessions.iter().any(|known| known == session_id) {
            sessions.push(session_id.to_string());
        }
    }
    let requests = sessions.into_iter().map(|session_id| async move {
        let tree = client
            .send_command_no_params("Page.getFrameTree", Some(&session_id))
            .await
            .ok()
            .and_then(|result| result.get("frameTree").cloned());
        (session_id, tree)
    });
    let trees = futures_util::future::join_all(requests).await;
    let index = build_frame_tree_index(top_session_id, &trees, iframe_sessions);
    if index.frames.is_empty() || index.top_frame_id.is_empty() {
        if let Some(node) = probe_runtime_top_frame(client, top_session_id).await {
            return FrameTreeIndex {
                top_frame_id: node.frame_id.clone(),
                top_session_id: top_session_id.to_string(),
                frames: HashMap::from([(node.frame_id.clone(), node)]),
            };
        }
    }
    index
}

async fn create_probe_world(
    client: &CdpClient,
    session_id: &str,
    frame_id: &str,
) -> Result<i64, String> {
    let result = client
        .send_command(
            "Page.createIsolatedWorld",
            Some(json!({
                "frameId": frame_id,
                "worldName": POLICY_WORLD_NAME,
                "grantUniveralAccess": false,
            })),
            Some(session_id),
        )
        .await?;
    result
        .get("executionContextId")
        .and_then(Value::as_i64)
        .ok_or_else(|| "missing executionContextId".to_string())
}

fn is_unsupported_cdp_method(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("method not found")
        || lower.contains("unknown method")
        || lower.contains("wasn't found")
        || lower.contains("not supported")
        || lower.contains("unsupported")
}

async fn probe_context_id(
    client: &CdpClient,
    session_id: &str,
    frame_id: &str,
) -> Result<Option<i64>, String> {
    match create_probe_world(client, session_id, frame_id).await {
        Ok(context_id) => Ok(Some(context_id)),
        Err(error) if is_unsupported_cdp_method(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn resolve_backend_in_world(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
    context_id: Option<i64>,
) -> Option<String> {
    let mut params = json!({
        "backendNodeId": backend_node_id,
        "objectGroup": "agent-browser-policy",
    });
    if let Some(context_id) = context_id {
        params["executionContextId"] = json!(context_id);
    }
    let result = client
        .send_command("DOM.resolveNode", Some(params), Some(session_id))
        .await
        .ok()?;
    result
        .get("object")
        .and_then(|object| object.get("objectId"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

async fn describe_node_frame_id(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: Option<i64>,
    object_id: Option<&str>,
) -> Option<String> {
    let params = match (backend_node_id, object_id) {
        (Some(backend_node_id), _) => json!({ "backendNodeId": backend_node_id, "depth": 0 }),
        (None, Some(object_id)) => json!({ "objectId": object_id, "depth": 0 }),
        (None, None) => return None,
    };
    let describe = client
        .send_command("DOM.describeNode", Some(params), Some(session_id))
        .await
        .ok()?;
    let node = describe.get("node")?;
    node.get("contentDocument")
        .and_then(|document| document.get("frameId"))
        .and_then(Value::as_str)
        .or_else(|| node.get("frameId").and_then(Value::as_str))
        .map(str::to_string)
}

async fn viewport_scroll(client: &CdpClient, session_id: &str) -> (f64, f64) {
    let Ok(metrics) = client
        .send_command_no_params("Page.getLayoutMetrics", Some(session_id))
        .await
    else {
        return (0.0, 0.0);
    };
    let viewport = metrics
        .get("cssVisualViewport")
        .or_else(|| metrics.get("visualViewport"));
    let x = viewport
        .and_then(|viewport| viewport.get("pageX"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let y = viewport
        .and_then(|viewport| viewport.get("pageY"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    (x, y)
}

async fn content_origin(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
) -> Option<(f64, f64)> {
    let model = client
        .send_command(
            "DOM.getBoxModel",
            Some(json!({ "backendNodeId": backend_node_id })),
            Some(session_id),
        )
        .await
        .ok()?;
    let content = model.get("model")?.get("content")?.as_array()?;
    let x = content.first()?.as_f64()?;
    let y = content.get(1)?.as_f64()?;
    Some((x, y))
}

fn is_frame_tag(tag_name: &str) -> bool {
    tag_name.eq_ignore_ascii_case("IFRAME") || tag_name.eq_ignore_ascii_case("FRAME")
}

fn frame_label(frame_id: &str) -> String {
    if frame_id.is_empty() {
        "main".to_string()
    } else {
        frame_id.to_string()
    }
}

impl FrameTreeIndex {
    /// Iterates over every frame in the indexed tree.
    pub(crate) fn frames(&self) -> impl Iterator<Item = &FrameNode> + '_ {
        self.frames.values()
    }

    #[cfg(test)]
    fn top_frame_id(&self) -> &str {
        &self.top_frame_id
    }

    fn get(&self, frame_id: &str) -> Option<&FrameNode> {
        self.frames.get(frame_id)
    }

    fn frame_origin(&self, frame_id: &str) -> FrameResolution {
        match self.frames.get(frame_id) {
            Some(node) => FrameResolution::Resolved(node.to_frame_origin()),
            None => FrameResolution::Unresolved {
                frame: frame_label(frame_id),
                reason: "frame is not in the frame tree".to_string(),
            },
        }
    }

    fn top_frame_resolution(&self) -> FrameResolution {
        self.frame_origin(&self.top_frame_id)
    }

    fn active_frame_node(
        &self,
        active_frame_id: Option<&str>,
    ) -> Result<&FrameNode, FrameResolution> {
        if let Some(frame_id) = active_frame_id.filter(|frame_id| !frame_id.is_empty()) {
            return self
                .frames
                .get(frame_id)
                .ok_or_else(|| FrameResolution::Unresolved {
                    frame: frame_id.to_string(),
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

    fn active_frame_resolution(&self, active_frame_id: Option<&str>) -> FrameResolution {
        match self.active_frame_node(active_frame_id) {
            Ok(node) => FrameResolution::Resolved(node.to_frame_origin()),
            Err(resolution) => resolution,
        }
    }

    fn stale_ref(&self, ref_id: &str, frame_id: Option<&str>) -> FrameResolution {
        let node = match frame_id {
            Some(frame_id) => self.frames.get(frame_id),
            None => self.frames.get(&self.top_frame_id),
        };
        let frame_label = frame_id
            .filter(|frame_id| !frame_id.is_empty())
            .map(str::to_string)
            .or_else(|| (!self.top_frame_id.is_empty()).then(|| self.top_frame_id.clone()))
            .unwrap_or_else(|| "main".to_string());
        FrameResolution::StaleRef {
            ref_id: ref_id.to_string(),
            frame_label,
            origin: node.and_then(|node| node.effective_origin.clone()),
        }
    }

    async fn resolve_ref_frame(
        &self,
        client: &CdpClient,
        top_session_id: &str,
        ref_map: &RefMap,
        ref_id: &str,
        descend_iframe: bool,
    ) -> FrameResolution {
        let entry = match ref_map.resolve_entry(top_session_id, ref_id) {
            Ok(entry) => entry,
            Err(_) => {
                let frame_id = ref_map
                    .stale_entry(top_session_id, ref_id)
                    .and_then(|entry| entry.frame_id.as_deref());
                return self.stale_ref(ref_id, frame_id);
            }
        };
        let frame_id = entry
            .frame_id
            .as_deref()
            .unwrap_or(self.top_frame_id.as_str());
        let Some(backend_node_id) = entry.backend_node_id else {
            return self.stale_ref(ref_id, Some(frame_id));
        };
        let Some(frame_node) = self.get(frame_id) else {
            return self.stale_ref(ref_id, Some(frame_id));
        };
        if let Some(expected) = entry.loader_id() {
            if frame_node.loader_id.as_deref() != Some(expected) {
                return self.stale_ref(ref_id, Some(&frame_node.frame_id));
            }
        }
        let context_id =
            match create_probe_world(client, &frame_node.session_id, &frame_node.frame_id).await {
                Ok(context_id) => Some(context_id),
                Err(error) if is_unsupported_cdp_method(&error) => None,
                Err(_) => return self.stale_ref(ref_id, Some(&frame_node.frame_id)),
            };
        let Some(object_id) =
            resolve_backend_in_world(client, &frame_node.session_id, backend_node_id, context_id)
                .await
        else {
            return self.stale_ref(ref_id, Some(&frame_node.frame_id));
        };
        let called = client
            .send_command(
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": object_id,
                    "functionDeclaration": NODE_DOCUMENT_JS,
                    "returnByValue": true,
                    "awaitPromise": false,
                })),
                Some(&frame_node.session_id),
            )
            .await;
        let value = called.ok().and_then(|reply| {
            reply
                .get("result")
                .and_then(|result| result.get("value"))
                .cloned()
        });
        let _ = client
            .send_command(
                "Runtime.releaseObject",
                Some(json!({ "objectId": object_id })),
                Some(&frame_node.session_id),
            )
            .await;
        let Some(value) = value else {
            return self.stale_ref(ref_id, Some(&frame_node.frame_id));
        };
        if value.get("connected").and_then(Value::as_bool) != Some(true) {
            return self.stale_ref(ref_id, Some(&frame_node.frame_id));
        }
        let doc_origin = value.get("origin").and_then(Value::as_str).unwrap_or("");
        let doc_url = value.get("url").and_then(Value::as_str).unwrap_or("");
        let tag_name = value.get("tagName").and_then(Value::as_str).unwrap_or("");
        let (effective_origin, is_sandboxed) = effective_frame_origin(
            Some(doc_origin),
            doc_url,
            frame_node.effective_origin.as_deref(),
        );
        if descend_iframe && is_frame_tag(tag_name) {
            let Some(child_frame_id) =
                describe_node_frame_id(client, &frame_node.session_id, Some(backend_node_id), None)
                    .await
            else {
                return FrameResolution::Unresolved {
                    frame: frame_node.frame_id.clone(),
                    reason: "iframe target frame id could not be resolved".to_string(),
                };
            };
            let Some(child) = self.get(&child_frame_id) else {
                return FrameResolution::Unresolved {
                    frame: child_frame_id,
                    reason: "iframe target frame is not in the frame tree".to_string(),
                };
            };
            return FrameResolution::Resolved(child.to_frame_origin());
        }
        let url = if doc_url.is_empty() {
            frame_node.url.clone()
        } else {
            doc_url.to_string()
        };
        FrameResolution::Resolved(FrameOrigin {
            frame_id: frame_node.frame_id.clone(),
            session_id: frame_node.session_id.clone(),
            origin: effective_origin,
            url,
            is_sandboxed,
        })
    }

    async fn resolve_selector_frame(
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
            Ok(node) => node,
            Err(resolution) => return resolution,
        };
        if !target.descend_iframe {
            return FrameResolution::Resolved(start.to_frame_origin());
        }
        let context_id = match probe_context_id(client, &start.session_id, &start.frame_id).await {
            Ok(context_id) => context_id,
            Err(error) => {
                return FrameResolution::Unresolved {
                    frame: start.frame_id.clone(),
                    reason: format!("selector probe context failed: {error}"),
                }
            }
        };
        let mut params = json!({
            "expression": element::build_find_element_js(&target.selector),
            "returnByValue": false,
            "awaitPromise": false,
        });
        if let Some(context_id) = context_id {
            params["contextId"] = json!(context_id);
        }
        let evaluated = client
            .send_command("Runtime.evaluate", Some(params), Some(&start.session_id))
            .await;
        let evaluated = match evaluated {
            Ok(reply) => reply,
            Err(error) => {
                return FrameResolution::Unresolved {
                    frame: start.frame_id.clone(),
                    reason: format!("selector probe failed: {error}"),
                }
            }
        };
        if evaluated.get("exceptionDetails").is_some() {
            return FrameResolution::Unresolved {
                frame: start.frame_id.clone(),
                reason: "selector probe threw an exception".to_string(),
            };
        }
        let object_id = evaluated
            .get("result")
            .and_then(|result| result.get("objectId"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let Some(object_id) = object_id else {
            return FrameResolution::Unresolved {
                frame: start.frame_id.clone(),
                reason: "selector did not resolve to a node".to_string(),
            };
        };
        let child_frame_id =
            describe_node_frame_id(client, &start.session_id, None, Some(&object_id)).await;
        let _ = client
            .send_command(
                "Runtime.releaseObject",
                Some(json!({ "objectId": object_id })),
                Some(&start.session_id),
            )
            .await;
        let Some(child_frame_id) = child_frame_id else {
            return FrameResolution::Resolved(start.to_frame_origin());
        };
        let Some(child) = self.get(&child_frame_id) else {
            return FrameResolution::Unresolved {
                frame: child_frame_id,
                reason: "selector iframe target is not in the frame tree".to_string(),
            };
        };
        FrameResolution::Resolved(child.to_frame_origin())
    }

    async fn resolve_coordinate_frame(
        &self,
        client: &CdpClient,
        x: f64,
        y: f64,
    ) -> FrameResolution {
        let mut current_session = self.top_session_id.clone();
        let mut current_frame = self.top_frame_id.clone();
        let mut viewport_x = x;
        let mut viewport_y = y;
        for _ in 0..MAX_FRAME_DESCENT {
            let (scroll_x, scroll_y) = viewport_scroll(client, &current_session).await;
            let document_x = viewport_x + scroll_x;
            let document_y = viewport_y + scroll_y;
            let hit = client
                .send_command(
                    "DOM.getNodeForLocation",
                    Some(json!({
                        "x": document_x.round() as i64,
                        "y": document_y.round() as i64,
                        "includeUserAgentShadowDOM": true,
                        "ignorePointerEventsNone": false,
                    })),
                    Some(&current_session),
                )
                .await;
            let hit = match hit {
                Ok(hit) => hit,
                Err(error) => {
                    return FrameResolution::Unresolved {
                        frame: frame_label(&current_frame),
                        reason: format!("coordinate hit-test failed: {error}"),
                    }
                }
            };
            let hit_frame_id = hit.get("frameId").and_then(Value::as_str);
            let Some(backend_node_id) = hit.get("backendNodeId").and_then(Value::as_i64) else {
                return FrameResolution::Unresolved {
                    frame: frame_label(hit_frame_id.unwrap_or(&current_frame)),
                    reason: "coordinate hit-test returned no node".to_string(),
                };
            };
            let child_frame_id =
                describe_node_frame_id(client, &current_session, Some(backend_node_id), None).await;
            if let Some(child_frame_id) = child_frame_id {
                let Some(child) = self.get(&child_frame_id) else {
                    return FrameResolution::Unresolved {
                        frame: frame_label(&child_frame_id),
                        reason: "coordinate hit-test frame is not in the frame tree".to_string(),
                    };
                };
                if child.session_id != current_session {
                    let Some((origin_x, origin_y)) =
                        content_origin(client, &current_session, backend_node_id).await
                    else {
                        return FrameResolution::Unresolved {
                            frame: frame_label(&child.frame_id),
                            reason:
                                "coordinate hit-test could not map the point into the child frame"
                                    .to_string(),
                        };
                    };
                    viewport_x -= origin_x;
                    viewport_y -= origin_y;
                    current_session = child.session_id.clone();
                    current_frame = child_frame_id;
                    continue;
                }
                return FrameResolution::Resolved(child.to_frame_origin());
            }
            return self.frame_origin(hit_frame_id.unwrap_or(&current_frame));
        }
        FrameResolution::Unresolved {
            frame: frame_label(&current_frame),
            reason: "coordinate frame descent limit reached".to_string(),
        }
    }

    async fn resolve_keyboard_focus_frame(&self, client: &CdpClient) -> FrameResolution {
        let mut current_session = self.top_session_id.clone();
        let mut current_frame = self.top_frame_id.clone();
        for _ in 0..MAX_FRAME_DESCENT {
            let context_id = match probe_context_id(client, &current_session, &current_frame).await
            {
                Ok(context_id) => context_id,
                Err(error) => {
                    return FrameResolution::Unresolved {
                        frame: frame_label(&current_frame),
                        reason: format!("focus probe context failed: {error}"),
                    }
                }
            };
            let mut params = json!({
                "expression": ACTIVE_FRAME_ELEMENT_JS,
                "returnByValue": false,
                "awaitPromise": false,
            });
            if let Some(context_id) = context_id {
                params["contextId"] = json!(context_id);
            }
            let evaluated = client
                .send_command("Runtime.evaluate", Some(params), Some(&current_session))
                .await;
            let evaluated = match evaluated {
                Ok(reply) => reply,
                Err(error) => {
                    return FrameResolution::Unresolved {
                        frame: frame_label(&current_frame),
                        reason: format!("focus probe failed: {error}"),
                    }
                }
            };
            if evaluated.get("exceptionDetails").is_some() {
                return FrameResolution::Unresolved {
                    frame: frame_label(&current_frame),
                    reason: "focus probe threw an exception".to_string(),
                };
            }
            let object_id = evaluated
                .get("result")
                .and_then(|result| result.get("objectId"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let Some(object_id) = object_id else {
                return self.frame_origin(&current_frame);
            };
            let child_frame_id =
                describe_node_frame_id(client, &current_session, None, Some(&object_id)).await;
            let _ = client
                .send_command(
                    "Runtime.releaseObject",
                    Some(json!({ "objectId": object_id })),
                    Some(&current_session),
                )
                .await;
            let Some(child_frame_id) = child_frame_id else {
                return FrameResolution::Unresolved {
                    frame: frame_label(&current_frame),
                    reason: "focused iframe frame id could not be resolved".to_string(),
                };
            };
            let Some(child) = self.get(&child_frame_id) else {
                return FrameResolution::Unresolved {
                    frame: frame_label(&child_frame_id),
                    reason: "focused frame is not in the frame tree".to_string(),
                };
            };
            current_session = child.session_id.clone();
            current_frame = child.frame_id.clone();
        }
        FrameResolution::Unresolved {
            frame: frame_label(&current_frame),
            reason: "focus frame descent limit reached".to_string(),
        }
    }
}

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

fn confirmation_key(
    action: &str,
    frame: Option<&str>,
    origin: Option<&str>,
    target_url: Option<&str>,
) -> String {
    let mut key = action.to_string();
    if let Some(frame) = frame.filter(|value| !value.is_empty()) {
        key.push_str(&format!("|frame={frame:?}"));
    }
    if let Some(origin) = origin.filter(|value| !value.is_empty()) {
        key.push_str(&format!("|origin={origin:?}"));
    }
    if let Some(url) = target_url.filter(|value| !value.is_empty()) {
        key.push_str(&format!("|url={url:?}"));
    }
    key
}

fn evaluate_actions_without_origin(
    policy: &ActionPolicy,
    confirmed: &HashSet<String>,
    policy_actions: &[String],
) -> OriginPolicyDecision {
    let mut confirmation = None;
    for policy_action in policy_actions {
        match policy.check(policy_action) {
            PolicyResult::Deny(reason) => {
                return OriginPolicyDecision::Deny(format!(
                    "Action '{}' denied by policy: {}",
                    policy_action, reason
                ));
            }
            PolicyResult::RequiresConfirmation => {
                if !confirmed.contains(policy_action) && confirmation.is_none() {
                    confirmation = Some(policy_action.clone());
                }
            }
            PolicyResult::Allow => {}
        }
    }
    match confirmation {
        Some(action) => {
            let approval_key = confirmation_key(&action, None, None, None);
            OriginPolicyDecision::RequiresConfirmation {
                action,
                frame: None,
                origin: None,
                approval_key,
            }
        }
        None => OriginPolicyDecision::Allow,
    }
}

fn evaluate_resolution(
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
                .any(|action| policy.could_be_restricted_by_origin(action))
            {
                let origin_suffix = origin
                    .as_deref()
                    .map(|origin| format!(" (origin '{}')", origin))
                    .unwrap_or_default();
                return OriginPolicyDecision::Deny(format!(
                    "Action '{}' denied by policy: stale ref '@{}' on frame '{}'{}",
                    command_action, ref_id, frame_label, origin_suffix
                ));
            }
            OriginPolicyDecision::Allow
        }
        FrameResolution::Unresolved { frame, reason } => {
            if let Some(action) = policy_actions
                .iter()
                .find(|action| policy.could_be_restricted_by_origin(action))
            {
                return OriginPolicyDecision::Deny(format!(
                    "Action '{}' denied by policy: unresolved frame '{}' for action '{}': {}",
                    command_action, frame, action, reason
                ));
            }
            OriginPolicyDecision::Allow
        }
        FrameResolution::Resolved(frame) => {
            let origin_display = frame.origin.as_deref().unwrap_or("unknown");
            let mut confirmation: Option<(String, String)> = None;
            for action in policy_actions {
                match policy.check_for_origin(action, frame.origin.as_deref()) {
                    PolicyResult::Deny(reason) => {
                        return OriginPolicyDecision::Deny(format!(
                            "Action '{}' denied by policy on frame '{}' (origin '{}'): {}",
                            command_action, frame.frame_id, origin_display, reason
                        ));
                    }
                    PolicyResult::RequiresConfirmation => {
                        let key = confirmation_key(
                            action,
                            Some(&frame.frame_id),
                            frame.origin.as_deref(),
                            None,
                        );
                        if !confirmed.contains(&key) && confirmation.is_none() {
                            confirmation = Some((action.clone(), key));
                        }
                    }
                    PolicyResult::Allow => {}
                }
            }
            match confirmation {
                Some((action, approval_key)) => OriginPolicyDecision::RequiresConfirmation {
                    action,
                    frame: Some(frame.frame_id.clone()),
                    origin: frame.origin.clone(),
                    approval_key,
                },
                None => OriginPolicyDecision::Allow,
            }
        }
    }
}

fn evaluate_urls(
    policy: &ActionPolicy,
    confirmed: &HashSet<String>,
    command_action: &str,
    policy_actions: &[String],
    urls: &[String],
) -> OriginPolicyDecision {
    if urls.is_empty() {
        return evaluate_actions_without_origin(policy, confirmed, policy_actions);
    }
    let mut confirmation: Option<(String, Option<String>, String)> = None;
    for url in urls {
        let origin = url_origin(url);
        let origin_display = origin.as_deref().unwrap_or("unknown");
        for action in policy_actions {
            match policy.check_for_origin(action, origin.as_deref()) {
                PolicyResult::Deny(reason) => {
                    return OriginPolicyDecision::Deny(format!(
                        "Action '{}' denied by policy on url '{}' (origin '{}'): {}",
                        command_action, url, origin_display, reason
                    ));
                }
                PolicyResult::RequiresConfirmation => {
                    let key = confirmation_key(action, None, origin.as_deref(), Some(url.as_str()));
                    if !confirmed.contains(&key) && confirmation.is_none() {
                        confirmation = Some((action.clone(), origin.clone(), key));
                    }
                }
                PolicyResult::Allow => {}
            }
        }
    }
    match confirmation {
        Some((action, origin, approval_key)) => OriginPolicyDecision::RequiresConfirmation {
            action,
            frame: None,
            origin,
            approval_key,
        },
        None => OriginPolicyDecision::Allow,
    }
}

fn global_denial(
    policy: &ActionPolicy,
    command_action: &str,
    policy_actions: &[String],
) -> Option<OriginPolicyDecision> {
    for policy_action in policy_actions {
        if policy.is_globally_denied(policy_action) {
            let reason = match policy.check_for_origin(policy_action, None) {
                PolicyResult::Deny(reason) => reason,
                _ => format!("Action '{}' is denied by policy", policy_action),
            };
            return Some(OriginPolicyDecision::Deny(format!(
                "Action '{}' denied by policy: {}",
                command_action, reason
            )));
        }
        if !policy.could_be_allowed_or_confirmed(policy_action) {
            return Some(OriginPolicyDecision::Deny(format!(
                "Action '{}' denied by policy: action '{}' is not allowed on any origin",
                command_action, policy_action
            )));
        }
    }
    None
}

fn merge_decision(
    confirmation: &mut Option<OriginPolicyDecision>,
    decision: OriginPolicyDecision,
) -> Option<OriginPolicyDecision> {
    match decision {
        OriginPolicyDecision::Allow => None,
        deny @ OriginPolicyDecision::Deny(_) => Some(deny),
        confirm @ OriginPolicyDecision::RequiresConfirmation { .. } => {
            if confirmation.is_none() {
                *confirmation = Some(confirm);
            }
            None
        }
    }
}

fn collect_bidi_context_urls_from_tree(contexts: &Value, urls: &mut HashMap<String, String>) {
    let Some(entries) = contexts.as_array() else {
        return;
    };
    for entry in entries {
        if let Some(context) = entry.get("context").and_then(Value::as_str) {
            let url = entry.get("url").and_then(Value::as_str).unwrap_or("");
            urls.insert(context.to_string(), url.to_string());
        }
        if let Some(children) = entry.get("children") {
            collect_bidi_context_urls_from_tree(children, urls);
        }
    }
}

async fn collect_bidi_context_urls(ff: &BidiSession) -> HashMap<String, String> {
    let mut urls = HashMap::new();
    let Ok(tree) = ff.bidi.send("browsingContext.getTree", json!({})).await else {
        return urls;
    };
    if let Some(contexts) = tree.get("contexts") {
        collect_bidi_context_urls_from_tree(contexts, &mut urls);
    }
    urls
}

async fn probe_bidi_context(
    ff: &BidiSession,
    context: &str,
    tree_urls: &HashMap<String, String>,
) -> FrameResolution {
    let reply = match ff
        .bidi
        .call_function_in_sandbox(context, SANDBOX, BIDI_PROBE_LOCATION_JS, vec![])
        .await
    {
        Ok(reply) => reply,
        Err(error) => {
            return FrameResolution::Unresolved {
                frame: frame_label(context),
                reason: format!("BiDi location probe failed: {error}"),
            }
        }
    };
    let doc_origin = reply.get("origin").and_then(Value::as_str).unwrap_or("");
    let doc_url = reply.get("url").and_then(Value::as_str).unwrap_or("");
    let tree_url = tree_urls.get(context).map(String::as_str).unwrap_or("");
    let url = if doc_url.is_empty() {
        tree_url
    } else {
        doc_url
    };
    if doc_origin.is_empty() && url.is_empty() {
        return FrameResolution::Unresolved {
            frame: frame_label(context),
            reason: "page location could not be resolved".to_string(),
        };
    }
    let (origin, is_sandboxed) = effective_frame_origin(Some(doc_origin), url, None);
    FrameResolution::Resolved(FrameOrigin {
        frame_id: context.to_string(),
        session_id: context.to_string(),
        origin,
        url: url.to_string(),
        is_sandboxed,
    })
}

async fn bidi_iframe_child_context(
    ff: &BidiSession,
    context: &str,
    this: Value,
) -> Result<Option<String>, String> {
    let reply = ff
        .bidi
        .call_function_on_in_sandbox(context, SANDBOX, BIDI_FRAME_CHILD_JS, this)
        .await
        .map_err(|error| format!("iframe probe failed: {error}"))?;
    if reply.get("frame").and_then(Value::as_bool) == Some(false) {
        return Ok(None);
    }
    Ok(reply
        .get("child")
        .and_then(Value::as_str)
        .filter(|child| !child.is_empty() && *child != context)
        .map(str::to_string))
}

async fn bidi_stale_ref(
    ff: &BidiSession,
    ref_id: &str,
    frame_label: &str,
    origin_context: &str,
    tree_urls: &HashMap<String, String>,
) -> FrameResolution {
    let origin = match probe_bidi_context(ff, origin_context, tree_urls).await {
        FrameResolution::Resolved(frame) => frame.origin,
        _ => tree_urls
            .get(origin_context)
            .and_then(|url| url_origin(url)),
    };
    FrameResolution::StaleRef {
        ref_id: ref_id.to_string(),
        frame_label: frame_label.to_string(),
        origin,
    }
}

async fn resolve_bidi_ref_frame(
    ff: &BidiSession,
    ref_map: &RefMap,
    active: &str,
    ref_id: &str,
    descend_iframe: bool,
    tree_urls: &HashMap<String, String>,
) -> FrameResolution {
    let entry = match ref_map.resolve_entry(active, ref_id) {
        Ok(entry) => entry,
        Err(_) => {
            let frame_label = ref_map
                .stale_entry(active, ref_id)
                .and_then(|entry| entry.frame_id.clone())
                .filter(|label| !label.is_empty())
                .unwrap_or_else(|| active.to_string());
            return bidi_stale_ref(ff, ref_id, &frame_label, active, tree_urls).await;
        }
    };
    let stale_label = entry
        .frame_id
        .clone()
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| active.to_string());
    let Some(node_id) = entry.backend_node_id else {
        return bidi_stale_ref(ff, ref_id, &stale_label, active, tree_urls).await;
    };
    let found = ff.refs.iter().find(|(_, value)| **value == node_id).map(
        |((context, shared_id, document_id), _)| {
            (context.clone(), shared_id.clone(), document_id.clone())
        },
    );
    let Some((context, shared_id, document_id)) = found else {
        return bidi_stale_ref(ff, ref_id, &stale_label, active, tree_urls).await;
    };
    if super::bidi::target::current_document_id(ff, &context)
        .await
        .as_deref()
        != Some(document_id.as_str())
    {
        return bidi_stale_ref(ff, ref_id, &context, &context, tree_urls).await;
    }
    let called = ff
        .bidi
        .call_function_on_in_sandbox(
            &context,
            SANDBOX,
            NODE_DOCUMENT_JS,
            json!({ "sharedId": shared_id }),
        )
        .await;
    let Ok(value) = called else {
        return bidi_stale_ref(ff, ref_id, &context, &context, tree_urls).await;
    };
    if value.get("connected").and_then(Value::as_bool) != Some(true) {
        return bidi_stale_ref(ff, ref_id, &context, &context, tree_urls).await;
    }
    let doc_origin = value.get("origin").and_then(Value::as_str).unwrap_or("");
    let doc_url = value.get("url").and_then(Value::as_str).unwrap_or("");
    let tag_name = value.get("tagName").and_then(Value::as_str).unwrap_or("");
    if descend_iframe && is_frame_tag(tag_name) {
        return match bidi_iframe_child_context(ff, &context, json!({ "sharedId": shared_id })).await
        {
            Ok(Some(child)) => probe_bidi_context(ff, &child, tree_urls).await,
            Ok(None) => FrameResolution::Unresolved {
                frame: frame_label(&context),
                reason: "iframe child browsing context could not be resolved".to_string(),
            },
            Err(error) => FrameResolution::Unresolved {
                frame: frame_label(&context),
                reason: error,
            },
        };
    }
    let tree_url = tree_urls.get(&context).map(String::as_str).unwrap_or("");
    let url = if doc_url.is_empty() {
        tree_url
    } else {
        doc_url
    };
    let (origin, is_sandboxed) = effective_frame_origin(Some(doc_origin), url, None);
    FrameResolution::Resolved(FrameOrigin {
        frame_id: context.clone(),
        session_id: context,
        origin,
        url: url.to_string(),
        is_sandboxed,
    })
}

async fn resolve_bidi_coordinate_frame(
    ff: &BidiSession,
    start: &str,
    x: f64,
    y: f64,
    tree_urls: &HashMap<String, String>,
) -> FrameResolution {
    let mut context = start.to_string();
    let mut point_x = x;
    let mut point_y = y;
    let mut visited = HashSet::from([context.clone()]);
    for _ in 0..MAX_TRAVERSAL_DEPTH {
        let reply = match ff
            .bidi
            .call_function_in_sandbox(
                &context,
                SANDBOX,
                BIDI_HIT_TEST_JS,
                vec![json!(point_x), json!(point_y)],
            )
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                return FrameResolution::Unresolved {
                    frame: frame_label(&context),
                    reason: format!("BiDi hit-test failed: {error}"),
                }
            }
        };
        if reply.get("iframe").and_then(Value::as_bool) != Some(true) {
            return probe_bidi_context(ff, &context, tree_urls).await;
        }
        let Some(child) = reply
            .get("child")
            .and_then(Value::as_str)
            .filter(|child| !child.is_empty())
        else {
            return FrameResolution::Unresolved {
                frame: frame_label(&context),
                reason: "iframe hit-test returned no child browsing context".to_string(),
            };
        };
        if !visited.insert(child.to_string()) {
            return FrameResolution::Unresolved {
                frame: frame_label(child),
                reason: "iframe hit-test detected a cycle".to_string(),
            };
        }
        context = child.to_string();
        point_x = reply.get("x").and_then(Value::as_f64).unwrap_or(point_x);
        point_y = reply.get("y").and_then(Value::as_f64).unwrap_or(point_y);
    }
    FrameResolution::Unresolved {
        frame: frame_label(&context),
        reason: "iframe hit-test depth limit reached".to_string(),
    }
}

async fn resolve_bidi_selector_frame(
    ff: &BidiSession,
    ref_map: &RefMap,
    target: &SelectorTarget,
    tree_urls: &HashMap<String, String>,
) -> FrameResolution {
    let active = ff.contexts.active().to_string();
    if let Some(ref_id) = element::parse_ref(&target.selector) {
        return resolve_bidi_ref_frame(
            ff,
            ref_map,
            &active,
            &ref_id,
            target.descend_iframe,
            tree_urls,
        )
        .await;
    }
    if target.descend_iframe {
        let shared_id = match super::bidi::target::find_element(ff, &active, &target.selector).await
        {
            Ok(Some(shared_id)) => shared_id,
            Ok(None) => {
                return FrameResolution::Unresolved {
                    frame: frame_label(&active),
                    reason: "selector did not resolve to an element".to_string(),
                }
            }
            Err(super::bidi::target::FindError::Script(error))
            | Err(super::bidi::target::FindError::Transport(error)) => {
                return FrameResolution::Unresolved {
                    frame: frame_label(&active),
                    reason: format!("selector probe failed: {error}"),
                }
            }
        };
        match bidi_iframe_child_context(ff, &active, json!({ "sharedId": shared_id })).await {
            Ok(Some(child)) => return probe_bidi_context(ff, &child, tree_urls).await,
            Ok(None) => {}
            Err(error) => {
                return FrameResolution::Unresolved {
                    frame: frame_label(&active),
                    reason: error,
                }
            }
        }
    }
    probe_bidi_context(ff, &active, tree_urls).await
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
    let tree_urls = collect_bidi_context_urls(ff).await;
    match target {
        ActionTarget::ActiveFrame => {
            let active = ff.contexts.active().to_string();
            let resolution = probe_bidi_context(ff, &active, &tree_urls).await;
            evaluate_resolution(
                policy,
                confirmed,
                command_action,
                policy_actions,
                &resolution,
            )
        }
        ActionTarget::KeyboardFocus => {
            let start = ff.contexts.active_tab().to_string();
            let resolution = match super::bidi::forms::focused_context(&ff.bidi, &start, None).await
            {
                Ok(context) => probe_bidi_context(ff, &context, &tree_urls).await,
                Err(error) => FrameResolution::Unresolved {
                    frame: frame_label(&start),
                    reason: format!("focused frame probe failed: {error}"),
                },
            };
            evaluate_resolution(
                policy,
                confirmed,
                command_action,
                policy_actions,
                &resolution,
            )
        }
        ActionTarget::TopFrame => {
            let context = ff.contexts.active().to_string();
            let resolution = probe_bidi_context(ff, &context, &tree_urls).await;
            evaluate_resolution(
                policy,
                confirmed,
                command_action,
                policy_actions,
                &resolution,
            )
        }
        ActionTarget::Coordinates(points) => {
            if points.is_empty() {
                let active = ff.contexts.active().to_string();
                let resolution = probe_bidi_context(ff, &active, &tree_urls).await;
                return evaluate_resolution(
                    policy,
                    confirmed,
                    command_action,
                    policy_actions,
                    &resolution,
                );
            }
            let start = ff.contexts.active().to_string();
            let mut confirmation = None;
            for &(x, y) in points {
                let resolution = resolve_bidi_coordinate_frame(ff, &start, x, y, &tree_urls).await;
                let decision = evaluate_resolution(
                    policy,
                    confirmed,
                    command_action,
                    policy_actions,
                    &resolution,
                );
                if let Some(deny) = merge_decision(&mut confirmation, decision) {
                    return deny;
                }
            }
            confirmation.unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::Selectors(selectors) => {
            let mut confirmation = None;
            for selector in selectors {
                let resolution =
                    resolve_bidi_selector_frame(ff, ref_map, selector, &tree_urls).await;
                let decision = evaluate_resolution(
                    policy,
                    confirmed,
                    command_action,
                    policy_actions,
                    &resolution,
                );
                if let Some(deny) = merge_decision(&mut confirmation, decision) {
                    return deny;
                }
            }
            confirmation.unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::GlobalOnly => {
            evaluate_actions_without_origin(policy, confirmed, policy_actions)
        }
        ActionTarget::Urls(urls) => {
            evaluate_urls(policy, confirmed, command_action, policy_actions, urls)
        }
    }
}

fn classic_resolution(
    wb: &WebDriverSession,
    frame_label: &str,
    security_origin: Option<&str>,
    url: &str,
) -> FrameResolution {
    let (origin, is_sandboxed) = effective_frame_origin(security_origin, url, None);
    FrameResolution::Resolved(FrameOrigin {
        frame_id: frame_label.to_string(),
        session_id: wb.session_key().unwrap_or_default(),
        origin,
        url: url.to_string(),
        is_sandboxed,
    })
}

fn classic_probe_resolution(
    wb: &WebDriverSession,
    frame_label: &str,
    value: &Value,
) -> FrameResolution {
    let origin = value.get("origin").and_then(Value::as_str).unwrap_or("");
    let url = value.get("url").and_then(Value::as_str).unwrap_or("");
    classic_resolution(wb, frame_label, Some(origin), url)
}

async fn classic_location_resolution(
    wb: &WebDriverSession,
    frame_label: &str,
    value: &Value,
    top_frame: bool,
) -> FrameResolution {
    if top_frame {
        match wb.client.get_url().await {
            Ok(url) => {
                if let Some(origin) = url_origin(&url) {
                    return classic_resolution(wb, frame_label, Some(origin.as_str()), &url);
                }
            }
            Err(error) => {
                return FrameResolution::Unresolved {
                    frame: frame_label.to_string(),
                    reason: format!("WebDriver get_url failed: {error}"),
                };
            }
        }
    }
    let origin = value.get("origin").and_then(Value::as_str).unwrap_or("");
    let url = value.get("url").and_then(Value::as_str).unwrap_or("");
    if origin.is_empty() && url.is_empty() {
        return FrameResolution::Unresolved {
            frame: frame_label.to_string(),
            reason: "frame probe returned no location".to_string(),
        };
    }
    classic_probe_resolution(wb, frame_label, value)
}

fn classic_iframe_ref(value: &Value) -> Option<String> {
    let frame = value.get("frame")?;
    frame
        .get(ELEMENT_KEY)
        .and_then(Value::as_str)
        .or_else(|| frame.as_str())
        .filter(|reference| !reference.is_empty())
        .map(str::to_string)
}

fn classic_frame_label(chain: &[String]) -> String {
    if chain.is_empty() {
        "main".to_string()
    } else {
        chain.join("/")
    }
}

enum ClassicProbe {
    Location,
    Focus,
    Point(f64, f64),
}

impl ClassicProbe {
    fn script(&self) -> (&'static str, Vec<Value>) {
        match self {
            ClassicProbe::Location => (CLASSIC_PROBE_LOCATION_JS, Vec::new()),
            ClassicProbe::Focus => (CLASSIC_FOCUS_PROBE_JS, Vec::new()),
            ClassicProbe::Point(x, y) => (CLASSIC_HIT_TEST_JS, vec![json!(x), json!(y)]),
        }
    }

    fn update_point(&mut self, value: &Value) {
        if let ClassicProbe::Point(x, y) = self {
            if let Some(next_x) = value.get("x").and_then(Value::as_f64) {
                *x = next_x;
            }
            if let Some(next_y) = value.get("y").and_then(Value::as_f64) {
                *y = next_y;
            }
        }
    }
}

async fn probe_classic_frames(
    wb: &mut WebDriverSession,
    mut probe: ClassicProbe,
) -> FrameResolution {
    let mut chain: Vec<String> = Vec::new();
    let mut outcome = None;
    for _ in 0..=8 {
        let frame_label = classic_frame_label(&chain);
        let (script, args) = probe.script();
        let value = match wb.client.execute_script(script, args).await {
            Ok(value) => value,
            Err(error) => {
                outcome = Some(FrameResolution::Unresolved {
                    frame: frame_label,
                    reason: format!("frame probe failed: {error}"),
                });
                break;
            }
        };
        if let Some(iframe_ref) = classic_iframe_ref(&value) {
            if chain.len() >= 8 {
                outcome = Some(FrameResolution::Unresolved {
                    frame: frame_label,
                    reason: "iframe descent depth limit reached".to_string(),
                });
                break;
            }
            probe.update_point(&value);
            chain.push(iframe_ref.clone());
            if let Err(error) = wb.client.switch_to_frame(Some(&iframe_ref)).await {
                outcome = Some(FrameResolution::Unresolved {
                    frame: classic_frame_label(&chain),
                    reason: format!("iframe switch failed: {error}"),
                });
                break;
            }
            continue;
        }
        let resolution =
            classic_location_resolution(wb, &frame_label, &value, chain.is_empty()).await;
        outcome = Some(resolution);
        break;
    }
    let outcome = outcome.unwrap_or_else(|| FrameResolution::Unresolved {
        frame: classic_frame_label(&chain),
        reason: "frame probe did not finish".to_string(),
    });
    if chain.is_empty() {
        return outcome;
    }
    match wb.restore_frames(&chain).await {
        Ok(()) => outcome,
        Err(error) => {
            let frame = match &outcome {
                FrameResolution::Resolved(frame) => frame.frame_id.clone(),
                FrameResolution::StaleRef { frame_label, .. } => frame_label.clone(),
                FrameResolution::Unresolved { frame, .. } => frame.clone(),
                FrameResolution::NoFrame => classic_frame_label(&chain),
            };
            FrameResolution::Unresolved {
                frame,
                reason: format!("failed to restore frames after policy probe: {error}"),
            }
        }
    }
}

fn classic_stale_ref(ref_id: &str, frame_label: Option<&str>) -> FrameResolution {
    FrameResolution::StaleRef {
        ref_id: ref_id.to_string(),
        frame_label: frame_label
            .filter(|label| !label.is_empty())
            .unwrap_or("main")
            .to_string(),
        origin: None,
    }
}

async fn resolve_classic_selector_frame(
    wb: &mut WebDriverSession,
    ref_map: &RefMap,
    target: &SelectorTarget,
) -> FrameResolution {
    let Some(ref_id) = element::parse_ref(&target.selector) else {
        return probe_classic_frames(wb, ClassicProbe::Location).await;
    };
    let session_key = wb.session_key().unwrap_or_default();
    let entry = match ref_map.resolve_entry(&session_key, &ref_id) {
        Ok(entry) => entry,
        Err(_) => {
            let frame_label = ref_map
                .stale_entry(&session_key, &ref_id)
                .and_then(|entry| entry.frame_id.clone());
            return classic_stale_ref(&ref_id, frame_label.as_deref());
        }
    };
    let stale_label = entry.frame_id.clone();
    let Some(backend_node_id) = entry.backend_node_id else {
        return classic_stale_ref(&ref_id, stale_label.as_deref());
    };
    let Some(handle) = wb.element_for_id(backend_node_id).cloned() else {
        return classic_stale_ref(&ref_id, stale_label.as_deref());
    };
    let frames = handle.frames.clone();
    let frame_label = stale_label
        .filter(|label| !label.is_empty())
        .or_else(|| (!frames.is_empty()).then(|| frames.join("/")))
        .unwrap_or_else(|| "main".to_string());
    let mut chain = frames.clone();
    let mut switch_error = None;
    let mut child_probe = None;
    let probe = match wb.enter_frame(&frames).await {
        Ok(()) => {
            wb.client
                .execute_script(
                    CLASSIC_NODE_DOCUMENT_JS,
                    vec![json!({ ELEMENT_KEY: handle.id })],
                )
                .await
        }
        Err(error) => Err(error),
    };
    let descend_child = match &probe {
        Ok(value) => {
            value.get("connected").and_then(Value::as_bool) == Some(true)
                && target.descend_iframe
                && is_frame_tag(value.get("tagName").and_then(Value::as_str).unwrap_or(""))
        }
        Err(_) => false,
    };
    if descend_child {
        match wb.client.switch_to_frame(Some(&handle.id)).await {
            Ok(()) => {
                chain.push(handle.id.clone());
                child_probe = Some(
                    wb.client
                        .execute_script(CLASSIC_PROBE_LOCATION_JS, Vec::new())
                        .await,
                );
            }
            Err(error) => switch_error = Some(error),
        }
    }
    let restore = wb.restore_frames(&chain).await;
    let value = match (probe, restore) {
        (Ok(value), Ok(())) => value,
        (Ok(_), Err(error)) => {
            return FrameResolution::Unresolved {
                frame: frame_label,
                reason: format!("failed to restore frames after selector probe: {error}"),
            }
        }
        (Err(error), Ok(())) => {
            return FrameResolution::Unresolved {
                frame: frame_label,
                reason: format!("selector probe failed: {error}"),
            }
        }
        (Err(error), Err(restore)) => {
            return FrameResolution::Unresolved {
                frame: frame_label,
                reason: format!(
                    "selector probe failed: {error}; also failed to restore frames: {restore}"
                ),
            }
        }
    };
    if let Some(error) = switch_error {
        return FrameResolution::Unresolved {
            frame: format!("{frame_label}/{}", handle.id),
            reason: format!("iframe switch failed: {error}"),
        };
    }
    if value.get("connected").and_then(Value::as_bool) != Some(true) {
        return classic_stale_ref(&ref_id, Some(&frame_label));
    }
    if let Some(child) = child_probe {
        let child_label = format!("{frame_label}/{}", handle.id);
        let child_value = match child {
            Ok(value) => value,
            Err(error) => {
                return FrameResolution::Unresolved {
                    frame: child_label,
                    reason: format!("iframe location probe failed: {error}"),
                }
            }
        };
        return classic_location_resolution(wb, &child_label, &child_value, false).await;
    }
    classic_location_resolution(wb, &frame_label, &value, frames.is_empty()).await
}

async fn enforce_classic(
    wb: &mut WebDriverSession,
    ref_map: &RefMap,
    policy: &ActionPolicy,
    confirmed: &HashSet<String>,
    command_action: &str,
    policy_actions: &[String],
    target: &ActionTarget,
) -> OriginPolicyDecision {
    match target {
        ActionTarget::ActiveFrame | ActionTarget::TopFrame => {
            let resolution = probe_classic_frames(wb, ClassicProbe::Location).await;
            evaluate_resolution(
                policy,
                confirmed,
                command_action,
                policy_actions,
                &resolution,
            )
        }
        ActionTarget::KeyboardFocus => {
            let resolution = probe_classic_frames(wb, ClassicProbe::Focus).await;
            evaluate_resolution(
                policy,
                confirmed,
                command_action,
                policy_actions,
                &resolution,
            )
        }
        ActionTarget::Coordinates(points) => {
            if points.is_empty() {
                let resolution = probe_classic_frames(wb, ClassicProbe::Location).await;
                return evaluate_resolution(
                    policy,
                    confirmed,
                    command_action,
                    policy_actions,
                    &resolution,
                );
            }
            let mut confirmation = None;
            for &(x, y) in points {
                let resolution = probe_classic_frames(wb, ClassicProbe::Point(x, y)).await;
                let decision = evaluate_resolution(
                    policy,
                    confirmed,
                    command_action,
                    policy_actions,
                    &resolution,
                );
                if let Some(deny) = merge_decision(&mut confirmation, decision) {
                    return deny;
                }
            }
            confirmation.unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::Selectors(selectors) => {
            let mut confirmation = None;
            for selector in selectors {
                let resolution = resolve_classic_selector_frame(wb, ref_map, selector).await;
                let decision = evaluate_resolution(
                    policy,
                    confirmed,
                    command_action,
                    policy_actions,
                    &resolution,
                );
                if let Some(deny) = merge_decision(&mut confirmation, decision) {
                    return deny;
                }
            }
            confirmation.unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::GlobalOnly => {
            evaluate_actions_without_origin(policy, confirmed, policy_actions)
        }
        ActionTarget::Urls(urls) => {
            evaluate_urls(policy, confirmed, command_action, policy_actions, urls)
        }
    }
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
    match target {
        ActionTarget::GlobalOnly => {
            evaluate_actions_without_origin(policy, confirmed, policy_actions)
        }
        ActionTarget::Urls(urls) => {
            evaluate_urls(policy, confirmed, command_action, policy_actions, urls)
        }
        ActionTarget::Selectors(selectors) => {
            let tree = collect_frame_tree(client, top_session_id, iframe_sessions).await;
            let mut confirmation = None;
            for selector in selectors {
                let resolution = tree
                    .resolve_selector_frame(
                        client,
                        top_session_id,
                        ref_map,
                        active_frame_id,
                        selector,
                    )
                    .await;
                let decision = evaluate_resolution(
                    policy,
                    confirmed,
                    command_action,
                    policy_actions,
                    &resolution,
                );
                if let Some(deny) = merge_decision(&mut confirmation, decision) {
                    return deny;
                }
            }
            confirmation.unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::Coordinates(points) => {
            let tree = collect_frame_tree(client, top_session_id, iframe_sessions).await;
            if points.is_empty() {
                let resolution = tree.active_frame_resolution(active_frame_id);
                return evaluate_resolution(
                    policy,
                    confirmed,
                    command_action,
                    policy_actions,
                    &resolution,
                );
            }
            let mut confirmation = None;
            for &(x, y) in points {
                let resolution = tree.resolve_coordinate_frame(client, x, y).await;
                let decision = evaluate_resolution(
                    policy,
                    confirmed,
                    command_action,
                    policy_actions,
                    &resolution,
                );
                if let Some(deny) = merge_decision(&mut confirmation, decision) {
                    return deny;
                }
            }
            confirmation.unwrap_or(OriginPolicyDecision::Allow)
        }
        ActionTarget::KeyboardFocus => {
            let tree = collect_frame_tree(client, top_session_id, iframe_sessions).await;
            let resolution = tree.resolve_keyboard_focus_frame(client).await;
            evaluate_resolution(
                policy,
                confirmed,
                command_action,
                policy_actions,
                &resolution,
            )
        }
        ActionTarget::ActiveFrame => {
            let tree = collect_frame_tree(client, top_session_id, iframe_sessions).await;
            let resolution = tree.active_frame_resolution(active_frame_id);
            evaluate_resolution(
                policy,
                confirmed,
                command_action,
                policy_actions,
                &resolution,
            )
        }
        ActionTarget::TopFrame => {
            let tree = collect_frame_tree(client, top_session_id, iframe_sessions).await;
            let resolution = tree.top_frame_resolution();
            evaluate_resolution(
                policy,
                confirmed,
                command_action,
                policy_actions,
                &resolution,
            )
        }
    }
}

async fn dispatch_target(
    state: &mut DaemonState,
    policy: &ActionPolicy,
    target: &ActionTarget,
    command_action: &str,
    policy_actions: &[String],
) -> OriginPolicyDecision {
    if state.webdriver.is_some()
        && !matches!(target, ActionTarget::GlobalOnly | ActionTarget::Urls(_))
    {
        if let Err(error) =
            super::webdriver::actions::prepare_session_for_policy(command_action, state).await
        {
            return OriginPolicyDecision::Deny(format!(
                "Action '{}' denied by policy: could not restore the WebDriver session: {}",
                command_action, error
            ));
        }
    }
    let DaemonState {
        bidi,
        webdriver,
        browser,
        ref_map,
        iframe_sessions,
        active_frame_id,
        confirmed_policy_actions,
        ..
    } = state;
    match target {
        ActionTarget::GlobalOnly => evaluate_resolution(
            policy,
            confirmed_policy_actions,
            command_action,
            policy_actions,
            &FrameResolution::NoFrame,
        ),
        ActionTarget::Urls(urls) => evaluate_urls(
            policy,
            confirmed_policy_actions,
            command_action,
            policy_actions,
            urls,
        ),
        _ => {
            if let Some(ff) = bidi.as_ref() {
                return enforce_bidi(
                    ff,
                    ref_map,
                    policy,
                    confirmed_policy_actions,
                    command_action,
                    policy_actions,
                    target,
                )
                .await;
            }
            if let Some(wb) = webdriver.as_mut() {
                return enforce_classic(
                    wb,
                    ref_map,
                    policy,
                    confirmed_policy_actions,
                    command_action,
                    policy_actions,
                    target,
                )
                .await;
            }
            if let Some(mgr) = browser.as_ref() {
                if let Ok(top_session_id) = mgr.active_session_id() {
                    return enforce_cdp(
                        &mgr.client,
                        top_session_id,
                        ref_map,
                        iframe_sessions,
                        active_frame_id.as_deref(),
                        policy,
                        confirmed_policy_actions,
                        command_action,
                        policy_actions,
                        target,
                    )
                    .await;
                }
            }
            evaluate_resolution(
                policy,
                confirmed_policy_actions,
                command_action,
                policy_actions,
                &FrameResolution::Unresolved {
                    frame: "main".to_string(),
                    reason: "no active browser session for the policy probe".to_string(),
                },
            )
        }
    }
}

/// Checks a command before a browser is launched, reloading its policy and evaluating global,
/// URL, and origin-independent targets.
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
    let pointer = omitted_pointer(state);
    let target = classify_target(action, cmd, pointer);
    match target {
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
        _ => OriginPolicyDecision::Allow,
    }
}

async fn resolve_click_new_tab_href(state: &mut DaemonState, selector: &str) -> Option<String> {
    if state.bidi.is_some() {
        let target = super::bidi::target::resolve_target(state, selector)
            .await
            .ok()?;
        let ff = state.bidi.as_ref()?;
        let href = ff
            .bidi
            .call_function_on_in_sandbox(
                &target.context,
                SANDBOX,
                "function() { const link = this.closest ? this.closest('a[href]') : null; return link ? link.href : null; }",
                target.node_ref(),
            )
            .await
            .ok()?;
        return href
            .as_str()
            .filter(|href| !href.is_empty())
            .map(str::to_string);
    }
    let mgr = state.browser.as_ref()?;
    let session_id = mgr.active_session_id().ok()?;
    let (object_id, effective_session_id) = element::resolve_element_object_id(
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
            Some(json!({
                "objectId": object_id,
                "functionDeclaration": super::interaction::CLICK_HREF_JS,
                "returnByValue": true,
            })),
            Some(&effective_session_id),
        )
        .await;
    let _ = mgr
        .client
        .send_command(
            "Runtime.releaseObject",
            Some(json!({ "objectId": object_id })),
            Some(&effective_session_id),
        )
        .await;
    let reply = called.ok()?;
    reply
        .get("result")?
        .get("value")?
        .as_str()
        .filter(|href| !href.is_empty())
        .map(str::to_string)
}

/// Checks a browser-dependent target at dispatch time against the live frame or element on the
/// active engine.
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
    let needs_destination = click_new_tab && policy.could_be_restricted_by_origin("navigate");
    if !needs_destination
        && !policy_actions
            .iter()
            .any(|policy_action| policy.could_be_restricted_by_origin(policy_action))
    {
        return OriginPolicyDecision::Allow;
    }
    let pointer = match omitted_pointer_for_action(state, action, cmd).await {
        Ok(pointer) => pointer,
        Err(resolution) => {
            return evaluate_resolution(
                &policy,
                &state.confirmed_policy_actions,
                action,
                policy_actions,
                &resolution,
            );
        }
    };
    let target = classify_target(action, cmd, pointer);
    let source = dispatch_target(state, &policy, &target, action, policy_actions).await;
    if !needs_destination {
        return source;
    }
    if matches!(&source, OriginPolicyDecision::Deny(_)) {
        return source;
    }
    let destination = match non_empty_string(cmd.get("selector")) {
        Some(selector) => match resolve_click_new_tab_href(state, selector).await {
            Some(href) => check_url(state, "click", "navigate", &href),
            None => OriginPolicyDecision::Allow,
        },
        None => OriginPolicyDecision::Allow,
    };
    match destination {
        OriginPolicyDecision::Deny(reason) => OriginPolicyDecision::Deny(reason),
        destination @ OriginPolicyDecision::RequiresConfirmation { .. }
            if matches!(&source, OriginPolicyDecision::Allow) =>
        {
            destination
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

/// Checks the policy for an action whose target browsing context was already resolved by the caller.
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
                reason: "no active BiDi session for the policy probe".to_string(),
            },
        );
    };
    let tree_urls = collect_bidi_context_urls(ff).await;
    let resolution = probe_bidi_context(ff, context, &tree_urls).await;
    evaluate_resolution(
        &policy,
        &state.confirmed_policy_actions,
        action,
        &policy_actions,
        &resolution,
    )
}

/// Checks the policy for every URL a command is about to navigate to; a denial beats a confirmation.
pub(crate) fn check_urls(
    state: &DaemonState,
    command_action: &str,
    policy_action: &str,
    urls: &[String],
) -> OriginPolicyDecision {
    let Some(policy) = state.policy.as_ref() else {
        return OriginPolicyDecision::Allow;
    };
    let policy_actions = [policy_action.to_string()];
    if policy.has_load_error() {
        return evaluate_actions_without_origin(
            policy,
            &state.confirmed_policy_actions,
            &policy_actions,
        );
    }
    if !policy.has_origins() {
        return OriginPolicyDecision::Allow;
    }
    evaluate_urls(
        policy,
        &state.confirmed_policy_actions,
        command_action,
        &policy_actions,
        urls,
    )
}

/// Checks the policy for a URL a command is about to navigate to.
pub(crate) fn check_url(
    state: &DaemonState,
    action: &str,
    policy_action: &str,
    url: &str,
) -> OriginPolicyDecision {
    check_urls(state, action, policy_action, &[url.to_string()])
}
#[cfg(test)]
mod tests {
    use super::*;

    fn policy(json: &str) -> ActionPolicy {
        serde_json::from_str(json).expect("valid action policy")
    }

    fn actions(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn classify_global_targets() {
        for action in ["close", "mainframe", "tab_list", "launch", "poppy_join"] {
            assert_eq!(
                classify_target(action, &json!({}), (1.0, 2.0)),
                ActionTarget::GlobalOnly,
                "{action}"
            );
        }
    }

    #[test]
    fn classify_url_targets() {
        assert_eq!(
            classify_target(
                "navigate",
                &json!({ "url": "https://a.example" }),
                (0.0, 0.0)
            ),
            ActionTarget::Urls(vec!["https://a.example".to_string()])
        );
        assert_eq!(
            classify_target(
                "diff_url",
                &json!({ "url1": "https://a.example", "url2": "https://b.example" }),
                (0.0, 0.0)
            ),
            ActionTarget::Urls(vec![
                "https://a.example".to_string(),
                "https://b.example".to_string()
            ])
        );
        assert_eq!(
            classify_target(
                "tab_new",
                &json!({ "url": "https://a.example" }),
                (0.0, 0.0)
            ),
            ActionTarget::Urls(vec!["https://a.example".to_string()])
        );
        assert_eq!(
            classify_target("tab_new", &json!({}), (0.0, 0.0)),
            ActionTarget::ActiveFrame
        );
        assert_eq!(
            classify_target("auth_login", &json!({}), (0.0, 0.0)),
            ActionTarget::ActiveFrame
        );
    }

    #[test]
    fn classify_coordinate_targets() {
        assert_eq!(
            classify_target("mouse", &json!({}), (10.0, 20.0)),
            ActionTarget::Coordinates(vec![(10.0, 20.0)])
        );
        assert_eq!(
            classify_target("wheel", &json!({ "x": 5.0, "y": 6.0 }), (10.0, 20.0)),
            ActionTarget::Coordinates(vec![(5.0, 6.0)])
        );
        assert_eq!(
            classify_target("mousemove", &json!({}), (10.0, 20.0)),
            ActionTarget::Coordinates(vec![(0.0, 0.0)])
        );
        assert_eq!(
            classify_target("mousemove", &json!({ "x": 3.0 }), (10.0, 20.0)),
            ActionTarget::Coordinates(vec![(3.0, 0.0)])
        );
        assert_eq!(
            classify_target("evalhandle", &json!({}), (0.0, 0.0)),
            ActionTarget::TopFrame
        );
        assert_eq!(
            classify_target("mousedown", &json!({}), (10.0, 20.0)),
            ActionTarget::Coordinates(vec![(10.0, 20.0)])
        );
        assert_eq!(
            classify_target(
                "input_touch",
                &json!({ "touchPoints": [{ "x": 1.0, "y": 2.0 }, { "x": 3.0, "y": 4.0 }] }),
                (10.0, 20.0)
            ),
            ActionTarget::Coordinates(vec![(1.0, 2.0), (3.0, 4.0)])
        );
        assert_eq!(
            classify_target("input_touch", &json!({ "touchPoints": [] }), (10.0, 20.0)),
            ActionTarget::Coordinates(vec![(10.0, 20.0)])
        );
        assert_eq!(
            classify_target("swipe", &json!({}), (10.0, 20.0)),
            ActionTarget::Coordinates(vec![(200.0, 400.0), (200.0, 100.0), (200.0, 250.0)])
        );
        assert_eq!(
            classify_target(
                "swipe",
                &json!({ "startX": 100.0, "startY": 200.0, "direction": "left", "distance": 50.0 }),
                (10.0, 20.0)
            ),
            ActionTarget::Coordinates(vec![(100.0, 200.0), (50.0, 200.0), (75.0, 200.0)])
        );
    }

    #[test]
    fn classify_keyboard_targets() {
        for action in [
            "press",
            "keyboard",
            "keydown",
            "keyup",
            "inserttext",
            "input_keyboard",
        ] {
            assert_eq!(
                classify_target(action, &json!({}), (0.0, 0.0)),
                ActionTarget::KeyboardFocus,
                "{action}"
            );
        }
        assert_eq!(
            classify_target("clipboard", &json!({ "operation": "copy" }), (0.0, 0.0)),
            ActionTarget::KeyboardFocus
        );
        assert_eq!(
            classify_target("clipboard", &json!({ "operation": "paste" }), (0.0, 0.0)),
            ActionTarget::KeyboardFocus
        );
        assert_eq!(
            classify_target("clipboard", &json!({ "operation": "write" }), (0.0, 0.0)),
            ActionTarget::ActiveFrame
        );
    }

    #[test]
    fn classify_selector_targets() {
        assert_eq!(
            classify_target(
                "drag",
                &json!({ "source": "#from", "target": "#to" }),
                (0.0, 0.0)
            ),
            ActionTarget::Selectors(vec![
                SelectorTarget {
                    selector: "#from".to_string(),
                    descend_iframe: true
                },
                SelectorTarget {
                    selector: "#to".to_string(),
                    descend_iframe: true
                }
            ])
        );
        assert_eq!(
            classify_target("click", &json!({ "selector": "@e1" }), (0.0, 0.0)),
            ActionTarget::Selectors(vec![SelectorTarget {
                selector: "@e1".to_string(),
                descend_iframe: true
            }])
        );
        assert_eq!(
            classify_target("fill", &json!({ "selector": "#name" }), (0.0, 0.0)),
            ActionTarget::Selectors(vec![SelectorTarget {
                selector: "#name".to_string(),
                descend_iframe: false
            }])
        );
        assert_eq!(
            classify_target("frame", &json!({ "selector": "#frame" }), (0.0, 0.0)),
            ActionTarget::Selectors(vec![SelectorTarget {
                selector: "#frame".to_string(),
                descend_iframe: true
            }])
        );
        assert_eq!(
            classify_target("evaluate", &json!({ "script": "1" }), (0.0, 0.0)),
            ActionTarget::ActiveFrame
        );
    }

    #[test]
    fn url_origin_normalizes_cases() {
        assert_eq!(
            url_origin("https://example.com:443/path"),
            Some("https://example.com".to_string())
        );
        assert_eq!(
            url_origin("blob:https://blob.example/id"),
            Some("https://blob.example".to_string())
        );
        assert_eq!(
            url_origin("file:///tmp/page.html"),
            Some("file://".to_string())
        );
        assert_eq!(url_origin("about:blank"), None);
        assert_eq!(url_origin("about:srcdoc"), None);
        assert_eq!(url_origin("data:text/html,hi"), None);
    }

    #[test]
    fn effective_origin_prefers_real_security_origin() {
        assert_eq!(
            effective_frame_origin(
                Some("https://Example.COM:443"),
                "https://example.com/page",
                None
            ),
            (Some("https://example.com".to_string()), false)
        );
        assert_eq!(
            effective_frame_origin(Some("file://"), "file:///tmp/frame.html", None),
            (Some("file://".to_string()), false)
        );
    }

    #[test]
    fn effective_origin_falls_back_for_sandboxed_frames() {
        assert_eq!(
            effective_frame_origin(
                Some("null"),
                "https://child.example/page",
                Some("https://parent.example")
            ),
            (Some("https://child.example".to_string()), true)
        );
        assert_eq!(
            effective_frame_origin(Some("://"), "about:blank", Some("https://parent.example")),
            (Some("https://parent.example".to_string()), true)
        );
        assert_eq!(
            effective_frame_origin(None, "about:srcdoc", None),
            (None, true)
        );
        assert_eq!(
            effective_frame_origin(None, "blob:https://blob.example/id", None),
            (Some("https://blob.example".to_string()), true)
        );
    }

    fn resolved(frame_id: &str, origin: &str) -> FrameResolution {
        FrameResolution::Resolved(FrameOrigin {
            frame_id: frame_id.to_string(),
            session_id: "session-1".to_string(),
            origin: Some(origin.to_string()),
            url: format!("{origin}/page"),
            is_sandboxed: false,
        })
    }

    #[test]
    fn stale_ref_is_denied_when_the_origin_policy_restricts_the_action() {
        let policy = policy(
            r#"{"default":"allow","origins":{"https://restricted.example":{"deny":["click"]}}}"#,
        );
        let resolution = FrameResolution::StaleRef {
            ref_id: "e7".to_string(),
            frame_label: "frame-9".to_string(),
            origin: Some("https://restricted.example".to_string()),
        };
        let decision = evaluate_resolution(
            &policy,
            &HashSet::new(),
            "click",
            &actions(&["click"]),
            &resolution,
        );
        match decision {
            OriginPolicyDecision::Deny(message) => {
                assert!(message.contains("stale ref '@e7'"), "{message}");
                assert!(message.contains("frame-9"), "{message}");
                assert!(message.contains("https://restricted.example"), "{message}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
    }

    #[test]
    fn resolved_frame_is_denied_naming_frame_and_origin() {
        let policy = policy(
            r#"{"default":"allow","origins":{"https://restricted.example":{"deny":["click"]}}}"#,
        );
        let decision = evaluate_resolution(
            &policy,
            &HashSet::new(),
            "click",
            &actions(&["click"]),
            &resolved("frame-1", "https://restricted.example"),
        );
        match decision {
            OriginPolicyDecision::Deny(message) => {
                assert!(message.contains("frame-1"), "{message}");
                assert!(message.contains("https://restricted.example"), "{message}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
    }

    #[test]
    fn resolved_frame_on_another_origin_is_allowed() {
        let policy = policy(
            r#"{"default":"allow","origins":{"https://restricted.example":{"deny":["click"]}}}"#,
        );
        assert_eq!(
            evaluate_resolution(
                &policy,
                &HashSet::new(),
                "click",
                &actions(&["click"]),
                &resolved("frame-1", "https://safe.example"),
            ),
            OriginPolicyDecision::Allow
        );
    }

    #[test]
    fn confirmed_actions_pass_on_a_confirming_origin() {
        let policy = policy(
            r#"{"default":"allow","origins":{"https://ask.example":{"confirm":["click"]}}}"#,
        );
        let resolution = resolved("frame-2", "https://ask.example");
        let approval_key =
            confirmation_key("click", Some("frame-2"), Some("https://ask.example"), None);
        assert_eq!(
            evaluate_resolution(
                &policy,
                &HashSet::new(),
                "click",
                &actions(&["click"]),
                &resolution,
            ),
            OriginPolicyDecision::RequiresConfirmation {
                action: "click".to_string(),
                frame: Some("frame-2".to_string()),
                origin: Some("https://ask.example".to_string()),
                approval_key: approval_key.clone(),
            }
        );
        let confirmed: HashSet<String> = [approval_key].into_iter().collect();
        assert_eq!(
            evaluate_resolution(
                &policy,
                &confirmed,
                "click",
                &actions(&["click"]),
                &resolution
            ),
            OriginPolicyDecision::Allow
        );
    }

    #[test]
    fn urls_are_evaluated_by_origin() {
        let policy = policy(
            r#"{"default":"allow","origins":{"https://restricted.example":{"deny":["navigate"]}}}"#,
        );
        let decision = evaluate_urls(
            &policy,
            &HashSet::new(),
            "navigate",
            &actions(&["navigate"]),
            &["https://restricted.example/next".to_string()],
        );
        match decision {
            OriginPolicyDecision::Deny(message) => {
                assert!(
                    message.contains("https://restricted.example/next"),
                    "{message}"
                );
                assert!(message.contains("https://restricted.example"), "{message}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
        assert_eq!(
            evaluate_urls(
                &policy,
                &HashSet::new(),
                "navigate",
                &actions(&["navigate"]),
                &["https://safe.example/next".to_string()],
            ),
            OriginPolicyDecision::Allow
        );
    }

    #[test]
    fn frame_tree_inherits_sandboxed_origin_from_parent() {
        let top_tree = json!({
            "frame": {
                "id": "top",
                "loaderId": "L1",
                "url": "https://parent.example/",
                "securityOrigin": "https://parent.example"
            },
            "childFrames": [
                {
                    "frame": {
                        "id": "child",
                        "parentId": "top",
                        "loaderId": "L2",
                        "url": "about:blank",
                        "securityOrigin": "null"
                    }
                }
            ]
        });
        let index = build_frame_tree_index(
            "top-session",
            &[("top-session".to_string(), Some(top_tree))],
            &HashMap::new(),
        );
        assert_eq!(index.top_frame_id(), "top");
        let child = index.get("child").expect("child frame");
        assert_eq!(
            child.effective_origin.as_deref(),
            Some("https://parent.example")
        );
        assert!(child.is_sandboxed);
        assert_eq!(child.session_id, "top-session");
    }

    #[test]
    fn frame_tree_prefers_the_dedicated_oopif_session() {
        let top_tree = json!({
            "frame": {
                "id": "top",
                "loaderId": "L1",
                "url": "https://parent.example/",
                "securityOrigin": "https://parent.example"
            },
            "childFrames": [
                {
                    "frame": {
                        "id": "child",
                        "parentId": "top",
                        "loaderId": "L2",
                        "url": "https://parent.example/stale"
                    }
                }
            ]
        });
        let oopif_tree = json!({
            "frame": {
                "id": "child",
                "loaderId": "L3",
                "url": "https://child.example/page",
                "securityOrigin": "https://child.example"
            }
        });
        let iframe_sessions = HashMap::from([("child".to_string(), "child-session".to_string())]);
        let index = build_frame_tree_index(
            "top-session",
            &[
                ("top-session".to_string(), Some(top_tree)),
                ("child-session".to_string(), Some(oopif_tree)),
            ],
            &iframe_sessions,
        );
        let child = index.get("child").expect("child frame");
        assert_eq!(child.session_id, "child-session");
        assert_eq!(child.loader_id.as_deref(), Some("L3"));
        assert_eq!(
            child.effective_origin.as_deref(),
            Some("https://child.example")
        );
        assert_eq!(child.parent_id.as_deref(), Some("top"));
        assert!(!child.is_sandboxed);
    }

    #[test]
    fn bidi_context_urls_flatten_children() {
        let tree = json!({
            "contexts": [
                {
                    "context": "top",
                    "url": "https://top.example/",
                    "children": [
                        { "context": "child", "url": "https://child.example/frame" }
                    ]
                }
            ]
        });
        let mut urls = HashMap::new();
        collect_bidi_context_urls_from_tree(tree.get("contexts").expect("contexts"), &mut urls);
        assert_eq!(
            urls.get("top").map(String::as_str),
            Some("https://top.example/")
        );
        assert_eq!(
            urls.get("child").map(String::as_str),
            Some("https://child.example/frame")
        );
    }

    #[test]
    fn check_before_launch_reloads_policy_and_decides_url_origin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("policy.json");
        std::fs::write(
            &path,
            r#"{"default":"allow","origins":{"https://pay.example":{"deny":["navigate"]}}}"#,
        )
        .expect("write policy");
        let mut state = DaemonState::new();
        state.policy =
            Some(ActionPolicy::load(path.to_str().expect("policy path")).expect("policy"));
        let blocked = json!({ "action": "navigate", "url": "https://pay.example/card" });
        match check_before_launch(&mut state, "navigate", &blocked, &actions(&["navigate"])) {
            OriginPolicyDecision::Deny(message) => {
                assert!(message.contains("https://pay.example"), "{message}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
        let allowed = json!({ "action": "navigate", "url": "https://shop.example/cart" });
        assert_eq!(
            check_before_launch(&mut state, "navigate", &allowed, &actions(&["navigate"])),
            OriginPolicyDecision::Allow
        );
    }

    #[test]
    fn check_before_launch_defers_selector_targets_until_dispatch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("policy.json");
        std::fs::write(
            &path,
            r#"{"default":"allow","origins":{"https://pay.example":{"deny":["click"]}}}"#,
        )
        .expect("write policy");
        let mut state = DaemonState::new();
        state.policy =
            Some(ActionPolicy::load(path.to_str().expect("policy path")).expect("policy"));
        let cmd = json!({ "action": "click", "selector": "#pay" });
        assert_eq!(
            check_before_launch(&mut state, "click", &cmd, &actions(&["click"])),
            OriginPolicyDecision::Allow
        );
    }

    #[test]
    fn check_url_denies_restricted_origin() {
        let mut state = DaemonState::new();
        state.policy = Some(policy(
            r#"{"default":"allow","origins":{"https://pay.example":{"deny":["navigate"]}}}"#,
        ));
        match check_url(&state, "click", "navigate", "https://pay.example/next") {
            OriginPolicyDecision::Deny(message) => {
                assert!(message.contains("https://pay.example"), "{message}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
        assert_eq!(
            check_url(&state, "click", "navigate", "https://shop.example/next"),
            OriginPolicyDecision::Allow
        );
    }

    #[tokio::test]
    async fn check_selector_respects_global_policy_without_a_browser() {
        let mut state = DaemonState::new();
        state.policy = Some(policy(r#"{"confirm":["click"]}"#));
        assert_eq!(
            check_selector(&mut state, "click", "#submit", true).await,
            OriginPolicyDecision::RequiresConfirmation {
                action: "click".to_string(),
                frame: None,
                origin: None,
                approval_key: "click".to_string(),
            }
        );
        let mut state = DaemonState::new();
        state.policy = Some(policy(r#"{"deny":["click"]}"#));
        match check_selector(&mut state, "click", "#submit", true).await {
            OriginPolicyDecision::Deny(message) => {
                assert!(message.contains("denied by policy"), "{message}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
    }

    #[test]
    fn confirmation_key_binds_an_action_to_its_target() {
        assert_eq!(confirmation_key("click", None, None, None), "click");
        assert_eq!(
            confirmation_key("click", Some(""), Some(""), Some("")),
            "click"
        );
        let frame_key =
            |frame: &str| confirmation_key("click", Some(frame), Some("https://ask.example"), None);
        assert_ne!(frame_key("frame-1"), frame_key("frame-2"));
        let click_policy = policy(
            r#"{"default":"allow","origins":{"https://ask.example":{"confirm":["click"]}}}"#,
        );
        let confirmed: HashSet<String> = [frame_key("frame-1")].into_iter().collect();
        assert_eq!(
            evaluate_resolution(
                &click_policy,
                &confirmed,
                "click",
                &actions(&["click"]),
                &resolved("frame-1", "https://ask.example")
            ),
            OriginPolicyDecision::Allow
        );
        assert_eq!(
            evaluate_resolution(
                &click_policy,
                &confirmed,
                "click",
                &actions(&["click"]),
                &resolved("frame-2", "https://ask.example")
            ),
            OriginPolicyDecision::RequiresConfirmation {
                action: "click".to_string(),
                frame: Some("frame-2".to_string()),
                origin: Some("https://ask.example".to_string()),
                approval_key: frame_key("frame-2"),
            }
        );
        let url_policy = policy(
            r#"{"default":"allow","origins":{"https://ask.example":{"confirm":["navigate"]}}}"#,
        );
        let url_key =
            |url: &str| confirmation_key("navigate", None, Some("https://ask.example"), Some(url));
        assert_ne!(
            url_key("https://ask.example/a"),
            url_key("https://ask.example/b")
        );
        let confirmed: HashSet<String> = [url_key("https://ask.example/a")].into_iter().collect();
        assert_eq!(
            evaluate_urls(
                &url_policy,
                &confirmed,
                "navigate",
                &actions(&["navigate"]),
                &["https://ask.example/a".to_string()]
            ),
            OriginPolicyDecision::Allow
        );
        assert_eq!(
            evaluate_urls(
                &url_policy,
                &confirmed,
                "navigate",
                &actions(&["navigate"]),
                &["https://ask.example/b".to_string()]
            ),
            OriginPolicyDecision::RequiresConfirmation {
                action: "navigate".to_string(),
                frame: None,
                origin: Some("https://ask.example".to_string()),
                approval_key: url_key("https://ask.example/b"),
            }
        );
    }

    #[test]
    fn check_urls_denies_when_any_url_is_denied_even_if_another_confirms() {
        let mut state = DaemonState::new();
        state.policy = Some(policy(
            r#"{"default":"allow","origins":{"https://ask.example":{"confirm":["navigate"]},"https://blocked.example":{"deny":["navigate"]}}}"#,
        ));
        let urls = vec![
            "https://ask.example/a".to_string(),
            "https://blocked.example/b".to_string(),
        ];
        match check_urls(&state, "state_load", "navigate", &urls) {
            OriginPolicyDecision::Deny(message) => {
                assert!(message.contains("https://blocked.example"), "{message}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
    }

    #[test]
    fn classic_probes_use_document_location() {
        for probe in [
            CLASSIC_PROBE_LOCATION_JS,
            CLASSIC_FOCUS_PROBE_JS,
            CLASSIC_HIT_TEST_JS,
        ] {
            assert!(probe.contains("document.location.origin"), "{probe}");
            assert!(probe.contains("document.location.href"), "{probe}");
            assert!(!probe.contains("window.origin"), "{probe}");
        }
        assert!(CLASSIC_NODE_DOCUMENT_JS.contains("doc.location.origin"));
        assert!(CLASSIC_NODE_DOCUMENT_JS.contains("doc.location.href"));
        assert!(!CLASSIC_NODE_DOCUMENT_JS.contains("window.origin"));
        assert!(!CLASSIC_NODE_DOCUMENT_JS.contains("view.origin"));
    }

    #[test]
    fn unresolved_frame_denies_origin_restricted_actions() {
        let restricted = policy(
            r#"{"default":"allow","origins":{"https://restricted.example":{"deny":["click"]}}}"#,
        );
        let resolution = FrameResolution::Unresolved {
            frame: "frame-9".to_string(),
            reason: "hit-test failed".to_string(),
        };
        match evaluate_resolution(
            &restricted,
            &HashSet::new(),
            "click",
            &actions(&["click"]),
            &resolution,
        ) {
            OriginPolicyDecision::Deny(message) => {
                assert!(message.contains("frame-9"), "{message}");
                assert!(message.contains("hit-test failed"), "{message}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
        let plain = policy(
            r#"{"default":"allow","origins":{"https://restricted.example":{"deny":["navigate"]}}}"#,
        );
        assert_eq!(
            evaluate_resolution(
                &plain,
                &HashSet::new(),
                "click",
                &actions(&["click"]),
                &resolution
            ),
            OriginPolicyDecision::Allow
        );
    }

    #[test]
    fn check_url_allows_plain_policies_without_origins() {
        let mut state = DaemonState::new();
        state.policy = Some(policy(r#"{"deny":["navigate"]}"#));
        assert_eq!(
            check_url(&state, "click", "navigate", "https://pay.example/next"),
            OriginPolicyDecision::Allow
        );
    }
}
