use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde_json::{json, Value};

use super::client::SANDBOX;
use super::session::BidiSession;
use super::target::current_document_id;
use crate::native::actions::{self as chrome, DaemonState};
use crate::native::cdp::types::AXNode;
use crate::native::dom_walk::{
    bidi_function, build_ax_nodes, decode_walked_frame, retain_modal_subtree,
    validate_walked_graph, WalkedFrame, WalkedNode, DOM_ACCESS_JS, MAX_WALKED_NODES,
};
use crate::native::element::{
    build_find_element_js, split_text_selector, text_matcher_js, text_selector_needle, RefMap,
};
use crate::native::snapshot::{
    snapshot_from_ax_nodes_scoped, SnapshotOptions, SnapshotOutput, SnapshotRefContext,
    CONTENT_ROLES, HINT_FUNCTION, INTERACTIVE_ROLES, MAX_IFRAME_SNAPSHOT_DEPTH, TABLE_CELL_ROLES,
};

const PAINT_WAIT: Duration = Duration::from_millis(500);

/// Waits two animation frames so Firefox has applied pending DOM changes to its accessibility tree.
const SETTLE_JS: &str =
    "() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => r(0))))";

const CLOSED_SHADOW_HOSTS_JS: &str = r#"(roots) => {
  const tags = new Set(['article', 'aside', 'blockquote', 'body', 'div', 'footer', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'header', 'main', 'nav', 'p', 'section', 'span']);
  const queue = roots && roots.length ? roots.map((pair) => pair[1]) : [document];
  const hosts = [];
  for (let i = 0; i < queue.length; i++) {
    for (const el of queue[i].querySelectorAll('*')) {
      const sr = el.shadowRoot;
      if (sr) queue.push(sr);
      else if (el.localName && (el.localName.includes('-') || tags.has(el.localName))) hosts.push(el);
    }
  }
  return hosts;
}"#;

/// Encodes host and root pairs as the BiDi array of node pairs the resolver scripts read.
fn closed_shadow_pairs_arg(pairs: &[(String, String)]) -> Value {
    json!({
        "type": "array",
        "value": pairs
            .iter()
            .map(|(host, root)| json!({
                "type": "array",
                "value": [{"sharedId": host}, {"sharedId": root}],
            }))
            .collect::<Vec<_>>(),
    })
}

/// Finds the closed shadow roots below `context` and pairs each host with its root.
/// It walks the hosts of roots it has already found so nested closed roots are covered.
async fn closed_shadow_roots(
    ff: &BidiSession,
    context: &str,
) -> Result<Vec<(String, String)>, String> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut pairs: Vec<(String, String)> = Vec::new();
    for _ in 0..16 {
        let raw = ff
            .bidi
            .send(
                "script.callFunction",
                json!({
                    "functionDeclaration": CLOSED_SHADOW_HOSTS_JS,
                    "target": {"context": context, "sandbox": SANDBOX},
                    "arguments": [closed_shadow_pairs_arg(&pairs)],
                    "awaitPromise": true,
                    "resultOwnership": "none",
                    "serializationOptions": {"maxDomDepth": 0, "includeShadowTree": "all"},
                }),
            )
            .await?;
        if raw["type"] == "exception" {
            let text = raw["exceptionDetails"]["text"]
                .as_str()
                .unwrap_or("script exception");
            return Err(format!(
                "Firefox could not read closed shadow roots: {text}"
            ));
        }
        let mut next = Vec::new();
        for item in raw["result"]["value"].as_array().into_iter().flatten() {
            if item["value"]["shadowRoot"]["value"]["mode"] != "closed" {
                continue;
            }
            let (Some(host), Some(root)) = (
                item["sharedId"].as_str(),
                item["value"]["shadowRoot"]["sharedId"].as_str(),
            ) else {
                continue;
            };
            if !seen.insert(root.to_string()) {
                continue;
            }
            found.push((host.to_string(), root.to_string()));
            next.push((host.to_string(), root.to_string()));
        }
        if next.is_empty() {
            break;
        }
        pairs = next;
    }
    Ok(found)
}

#[derive(Default)]
struct WalkCapture {
    nodes: Vec<WalkedNode<String>>,
    node_contexts: Vec<String>,
    shared_ids: Vec<Option<String>>,
    document_ids: HashMap<String, String>,
    root_document_id: Option<String>,
    root_scoped: Option<Vec<usize>>,
}

const PAGE_CHANGED: &str = "The page changed during the snapshot. Run snapshot again.";

fn walker_ref_roles() -> Vec<&'static str> {
    let mut roles = INTERACTIVE_ROLES.to_vec();
    roles.extend(TABLE_CELL_ROLES.iter().copied());
    roles
}

fn scope_nodes_arg(shared_ids: &[String]) -> Value {
    json!({
        "type": "array",
        "value": shared_ids
            .iter()
            .map(|shared_id| json!({"sharedId": shared_id}))
            .collect::<Vec<_>>(),
    })
}

fn walker_args(
    selector: Option<&str>,
    scope_nodes: Option<&[String]>,
    with_urls: bool,
    closed: &[(String, String)],
    keep_all_elements: bool,
    modal_scope: bool,
) -> Vec<Value> {
    vec![
        selector.map(Value::from).unwrap_or(Value::Null),
        json!(with_urls),
        json!(walker_ref_roles()),
        json!(CONTENT_ROLES.to_vec()),
        closed_shadow_pairs_arg(closed),
        json!(true),
        scope_nodes.map(scope_nodes_arg).unwrap_or(Value::Null),
        json!(keep_all_elements),
        json!(modal_scope),
    ]
}

/// Whether the browser parses `selector` as CSS; a selector it rejects is resolved with the
/// element locators instead.
async fn selector_is_css(ff: &BidiSession, context: &str, selector: &str) -> Result<bool, String> {
    let js = format!(
        "() => {{\n{DOM_ACCESS_JS}\ntry {{ call(document, 'querySelectorAll', {selector}); return true; }} catch (error) {{ return false; }} }}",
        selector = serde_json::to_string(selector).unwrap_or_default()
    );
    let parsed = ff
        .bidi
        .call_function_in_sandbox(context, SANDBOX, &js, vec![])
        .await?;
    Ok(parsed == true)
}

/// Every node a non-CSS selector matches in `context`, using the same `xpath=` and `text=` rules
/// the element commands use.
async fn resolve_scope_nodes(
    ff: &BidiSession,
    context: &str,
    selector: &str,
) -> Result<Vec<String>, String> {
    let js = match split_text_selector(selector) {
        Some(_) => match text_selector_needle(selector) {
            Some(needle) => format!("() => ({matcher})(document)", matcher = text_matcher_js(needle)),
            None => "() => []".to_string(),
        },
        None => match selector.strip_prefix("xpath=") {
            Some(xpath) => format!(
                "() => {{\n{DOM_ACCESS_JS}\nconst result = call(document, 'evaluate', {xpath}, document, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null); const nodes = []; for (let i = 0; i < result.snapshotLength; i++) nodes.push(result.snapshotItem(i)); return nodes; }}",
                xpath = serde_json::to_string(xpath).unwrap_or_default()
            ),
            None => format!(
                "() => {{ const el = {}; return el ? [el] : []; }}",
                build_find_element_js(selector)
            ),
        },
    };
    let raw = ff
        .bidi
        .call_function_in_sandbox(context, SANDBOX, &js, vec![])
        .await?;
    Ok(raw
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| node["sharedId"].as_str().map(str::to_string))
        .collect())
}

/// The nodes a non-CSS selector matched at the snapshot root, or `None` when the selector is CSS
/// and the walker can query it itself.
async fn scope_nodes_for(
    ff: &BidiSession,
    context: &str,
    selector: &str,
) -> Result<Option<Vec<String>>, String> {
    let non_css = split_text_selector(selector).is_some()
        || selector.starts_with("xpath=")
        || !selector_is_css(ff, context, selector).await?;
    if non_css {
        return resolve_scope_nodes(ff, context, selector).await.map(Some);
    }
    Ok(None)
}

/// Fails when any captured frame shows a different document now, such as a child frame that
/// navigated while its siblings were walked.
async fn documents_unchanged(
    ff: &BidiSession,
    document_ids: &HashMap<String, String>,
) -> Result<(), String> {
    for (context, expected) in document_ids {
        let current = current_document_id(ff, context)
            .await
            .ok_or_else(|| PAGE_CHANGED.to_string())?;
        if &current != expected {
            return Err(PAGE_CHANGED.to_string());
        }
    }
    Ok(())
}

async fn prepare_snapshot(ff: &mut BidiSession, context: &str) -> Result<(), String> {
    let _ = tokio::time::timeout(
        PAINT_WAIT,
        ff.bidi.call_function(context, SETTLE_JS, None, vec![]),
    )
    .await;
    ff.refresh_frame_tree().await?;
    Ok(())
}

fn backend_ids_for_shared_ids(shared_ids: &[Option<String>]) -> Vec<Option<i64>> {
    shared_ids
        .iter()
        .enumerate()
        .map(|(idx, shared)| shared.as_ref().map(|_| idx as i64))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn capture_frame_tree_recursive<'a>(
    ff: &'a mut BidiSession,
    context: &'a str,
    selector: Option<&'a str>,
    scope_nodes: Option<&'a [String]>,
    with_urls: bool,
    keep_all_elements: bool,
    modal_scope: bool,
    depth: usize,
    visited: &'a mut HashSet<String>,
    budget: &'a mut usize,
    allowed: Option<&'a HashSet<String>>,
) -> Pin<Box<dyn Future<Output = Result<WalkCapture, String>> + Send + 'a>> {
    Box::pin(async move {
        if !visited.insert(context.to_string()) {
            return Err(PAGE_CHANGED.to_string());
        }
        let closed = closed_shadow_roots(ff, context).await?;
        let raw = ff
            .bidi
            .call_function_in_sandbox_serialized(
                context,
                SANDBOX,
                &bidi_function(),
                walker_args(
                    if depth == 0 { selector } else { None },
                    if depth == 0 { scope_nodes } else { None },
                    with_urls,
                    &closed,
                    keep_all_elements,
                    modal_scope,
                ),
                json!({"maxDomDepth": 0, "maxObjectDepth": null}),
            )
            .await?;
        if raw.is_null() {
            return Err(match selector {
                Some(selector) => format!("Selector '{selector}' did not match any element"),
                None => "The snapshot returned no nodes".to_string(),
            });
        }
        let WalkedFrame {
            mut nodes,
            document_id,
            scoped,
            modal,
        } = decode_walked_frame::<String>(
            &raw,
            |value| value["sharedId"].as_str().map(str::to_string),
            |value| value.as_str().map(str::to_string),
        )?;
        if modal_scope {
            if let Some(root) = modal {
                retain_modal_subtree(&mut nodes, root);
            }
        }
        validate_walked_graph(&nodes)?;
        let document_id =
            document_id.ok_or_else(|| "The snapshot returned no document id".to_string())?;
        if nodes.len() > *budget {
            return Err(format!(
                "The snapshot exceeded the maximum of {MAX_WALKED_NODES} nodes"
            ));
        }
        *budget -= nodes.len();
        let mut capture = WalkCapture {
            node_contexts: vec![context.to_string(); nodes.len()],
            shared_ids: nodes.iter().map(|node| node.element.clone()).collect(),
            nodes,
            document_ids: HashMap::from([(context.to_string(), document_id.clone())]),
            root_document_id: Some(document_id),
            root_scoped: if depth == 0 { scoped } else { None },
        };
        if depth >= MAX_IFRAME_SNAPSHOT_DEPTH {
            return Ok(capture);
        }
        let children: Vec<(usize, String)> = capture
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.role == "Iframe")
            .filter_map(|(idx, node)| node.frame_context.clone().map(|context| (idx, context)))
            .collect();
        for (iframe_index, child_context) in children {
            if !ff.contexts.is_child_of(&child_context, context) {
                return Err(
                    "The page's frames changed during the snapshot. Run snapshot again."
                        .to_string(),
                );
            }
            if allowed.is_some_and(|allowed| !allowed.contains(&child_context)) {
                continue;
            }
            let child = capture_frame_tree_recursive(
                ff,
                &child_context,
                None,
                None,
                with_urls,
                keep_all_elements,
                modal_scope,
                depth + 1,
                visited,
                budget,
                allowed,
            )
            .await?;
            merge_capture(&mut capture, iframe_index, child);
        }
        Ok(capture)
    })
}

fn merge_capture(parent: &mut WalkCapture, iframe_index: usize, mut child: WalkCapture) {
    let base = parent.nodes.len();
    for node in &mut child.nodes {
        if node.parent < 0 {
            node.parent = iframe_index as i64;
        } else {
            node.parent += base as i64;
        }
    }
    parent.nodes.extend(child.nodes);
    parent.node_contexts.extend(child.node_contexts);
    parent.shared_ids.extend(child.shared_ids);
    parent.document_ids.extend(child.document_ids);
}

async fn capture_frame_tree(
    ff: &mut BidiSession,
    context: &str,
    selector: Option<&str>,
    with_urls: bool,
    keep_all_elements: bool,
    modal_scope: bool,
    allowed: Option<&HashSet<String>>,
) -> Result<WalkCapture, String> {
    prepare_snapshot(ff, context).await?;
    let scope_nodes = match selector {
        Some(selector) => scope_nodes_for(ff, context, selector).await?,
        None => None,
    };
    let mut visited = HashSet::new();
    let mut budget = MAX_WALKED_NODES;
    let capture = capture_frame_tree_recursive(
        ff,
        context,
        selector,
        scope_nodes.as_deref(),
        with_urls,
        keep_all_elements,
        modal_scope,
        0,
        &mut visited,
        &mut budget,
        allowed,
    )
    .await?;
    validate_walked_graph(&capture.nodes)?;
    documents_unchanged(ff, &capture.document_ids).await?;
    Ok(capture)
}

fn backend_ids_and_metadata(capture: WalkCapture) -> (Vec<AXNode>, Vec<(String, String)>) {
    let backend_ids = backend_ids_for_shared_ids(&capture.shared_ids);
    let nodes = build_ax_nodes(&capture.nodes, &backend_ids);
    let metadata = capture
        .node_contexts
        .into_iter()
        .zip(
            capture
                .shared_ids
                .into_iter()
                .map(|shared| shared.unwrap_or_default()),
        )
        .collect();
    (nodes, metadata)
}

/// Returns the walked accessibility nodes and the BiDi context/sharedId pair for each one. Every
/// node keeps its live element so a role that cannot take a snapshot ref, such as an unnamed
/// landmark, still resolves to a target.
pub(crate) async fn role_nodes(
    ff: &mut BidiSession,
    context: &str,
    allowed_contexts: Option<&HashSet<String>>,
) -> Result<(Vec<AXNode>, Vec<(String, String)>), String> {
    if allowed_contexts.is_some_and(|allowed| !allowed.contains(context)) {
        return Ok((Vec::new(), Vec::new()));
    }
    let capture =
        capture_frame_tree(ff, context, None, false, true, false, allowed_contexts).await?;
    Ok(backend_ids_and_metadata(capture))
}
/// Ref tracking captured before a snapshot so it can be rolled back.
pub(crate) struct SnapshotCheckpoint {
    refs: HashMap<(String, String, String), i64>,
    next_node_id: i64,
    shadow_ids: HashSet<i64>,
}

impl SnapshotCheckpoint {
    pub(crate) fn capture(ff: &BidiSession) -> Self {
        Self {
            refs: ff.refs.clone(),
            next_node_id: ff.next_node_id,
            shadow_ids: ff.shadow_ids.clone(),
        }
    }

    pub(crate) fn restore(self, ff: &mut BidiSession) {
        ff.refs = self.refs;
        ff.next_node_id = self.next_node_id;
        ff.shadow_ids = self.shadow_ids;
    }
}

fn recover_failed_capture(ff: &mut BidiSession, checkpoint: SnapshotCheckpoint) {
    checkpoint.restore(ff);
}

/// Renders the active tab as a Chrome-format snapshot, including iframes and shadow roots.
pub async fn take_snapshot(
    ff: &mut BidiSession,
    options: &SnapshotOptions,
    ref_map: &mut RefMap,
) -> Result<SnapshotOutput, String> {
    let context = ff.contexts.active().to_string();
    let checkpoint = SnapshotCheckpoint::capture(ff);
    let result = async {
        let capture = capture_frame_tree(
            ff,
            &context,
            options.selector.as_deref(),
            options.urls,
            false,
            options.selector.is_none(),
            options.allowed_frames.as_ref(),
        )
        .await?;
        let root_document = capture.root_document_id.clone().ok_or_else(|| {
            "The page changed during the snapshot. Run snapshot again.".to_string()
        })?;
        let scoped = if let Some(selector) = options.selector.as_deref() {
            let scoped = capture
                .root_scoped
                .as_ref()
                .ok_or_else(|| format!("Selector '{selector}' did not match any element"))?;
            if scoped.is_empty() {
                return Err(format!("Selector '{selector}' did not match any element"));
            }
            Some(
                scoped
                    .iter()
                    .map(|index| index.to_string())
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };
        let mut urls = HashMap::new();
        let mut cursor_elements = HashMap::new();
        let mut node_contexts = HashMap::new();
        let mut shared_ids = HashMap::new();
        let mut backend_ids = Vec::with_capacity(capture.nodes.len());
        let bidi = ff.bidi.clone();
        let BidiSession {
            refs,
            next_node_id,
            shadow_ids,
            ..
        } = ff;
        for (idx, node) in capture.nodes.iter().enumerate() {
            let Some(shared_id) = capture.shared_ids[idx].as_ref() else {
                backend_ids.push(None);
                continue;
            };
            let context =
                capture.node_contexts.get(idx).cloned().ok_or_else(|| {
                    "The snapshot returned inconsistent node metadata".to_string()
                })?;
            let document_id = capture.document_ids.get(&context).cloned().ok_or_else(|| {
                "The snapshot returned inconsistent document metadata".to_string()
            })?;
            let key = (context.clone(), shared_id.clone(), document_id);
            let id = *refs.entry(key).or_insert_with(|| {
                *next_node_id += 1;
                *next_node_id
            });
            node_contexts.insert(id, context);
            shared_ids.insert(id, shared_id.clone());
            if node.in_shadow {
                shadow_ids.insert(id);
            }
            if let Some(cursor) = node.cursor.clone() {
                cursor_elements.insert(id, cursor);
            }
            if node.role == "link" {
                if let Some(href) = node.href.clone() {
                    urls.insert(id, href);
                }
            }
            backend_ids.push(Some(id));
        }
        let nodes = build_ax_nodes(&capture.nodes, &backend_ids);
        let known = ref_map.observe_document(&context, None, Some(&root_document));
        let scope_ids = scoped.as_deref();
        let tree = snapshot_from_ax_nodes_scoped(
            &nodes,
            &urls,
            &cursor_elements,
            options,
            ref_map,
            SnapshotRefContext {
                node_contexts: &node_contexts,
                session_id: &context,
                frame_id: None,
                document_is_known: known,
            },
            scope_ids,
            |targets| async {
                let calls = targets.into_iter().map(|(idx, id)| {
                    let (bidi, node_contexts, shared_ids) = (&bidi, &node_contexts, &shared_ids);
                    async move {
                        let this = json!({"sharedId": shared_ids.get(&id)?});
                        let hint = bidi
                            .call_function(
                                node_contexts.get(&id)?,
                                HINT_FUNCTION,
                                Some(this),
                                vec![],
                            )
                            .await
                            .ok()?;
                        hint.is_object().then_some((idx, hint))
                    }
                });
                futures_util::future::join_all(calls)
                    .await
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
            },
        )
        .await;
        documents_unchanged(ff, &capture.document_ids).await?;
        Ok(tree)
    }
    .await;
    if result.is_err() {
        recover_failed_capture(ff, checkpoint);
    }
    result
}

/// Returns the browsing contexts allowed for `action`, or `None` when no origin rule restricts it.
pub(crate) async fn permitted_contexts_for_action(
    state: &mut DaemonState,
    action: &str,
) -> Option<HashSet<String>> {
    let restricted = state
        .policy
        .as_ref()
        .is_some_and(|policy| policy.has_origins() && policy.could_be_restricted_by_origin(action));
    if !restricted {
        return None;
    }
    let contexts = {
        let ff = state.bidi.as_mut()?;
        let _ = ff.refresh_frame_tree().await;
        ff.contexts.in_tab(ff.contexts.active_tab())
    };
    let mut allowed = HashSet::new();
    for context in contexts {
        let decision =
            crate::native::origin_policy::check_bidi_context(state, action, &context).await;
        if matches!(
            decision,
            crate::native::origin_policy::OriginPolicyDecision::Allow
        ) {
            allowed.insert(context);
        }
    }
    Some(allowed)
}

/// Restricts `snapshot` to the browsing contexts whose origin allows or confirms it.
pub(crate) async fn allow_permitted_contexts(
    state: &mut DaemonState,
    options: &mut SnapshotOptions,
) {
    if let Some(allowed) = permitted_contexts_for_action(state, "snapshot").await {
        options.allowed_frames = Some(allowed);
    }
}

/// Takes a staged snapshot, restoring the capture when it fails.
pub(crate) async fn stage_snapshot(
    state: &mut DaemonState,
    options: &SnapshotOptions,
    mut staged: RefMap,
) -> Result<(SnapshotOutput, RefMap), String> {
    let mut options = options.clone();
    allow_permitted_contexts(state, &mut options).await;
    let ff = state.bidi.as_mut().ok_or("Browser not launched")?;
    let tree = Box::pin(take_snapshot(ff, &options, &mut staged)).await?;
    Ok((tree, staged))
}

/// Handles the `snapshot` action.
pub async fn snapshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let mut options = chrome::snapshot_options(cmd);
    allow_permitted_contexts(state, &mut options).await;
    let ff = state.bidi.as_mut().ok_or("Browser not launched")?;
    let previous_refs = state.ref_map.ref_ids();
    let mut staged_ref_map = state.ref_map.for_snapshot();
    let checkpoint = SnapshotCheckpoint::capture(ff);
    let tree = match Box::pin(take_snapshot(ff, &options, &mut staged_ref_map)).await {
        Ok(tree) => tree,
        Err(error) => {
            recover_failed_capture(ff, checkpoint);
            return Err(error);
        }
    };
    let session_id = ff.contexts.active_tab().to_string();
    state.ref_map.commit_snapshot(staged_ref_map, &session_id);
    let url = ff.url().await.unwrap_or_default();
    chrome::snapshot_response(cmd, state, session_id, &options, previous_refs, tree, url)
}

/// Handles the `diff_snapshot` action.
pub async fn diff_snapshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let session_id = state
        .bidi
        .as_ref()
        .ok_or("Browser not launched")?
        .contexts
        .active_tab()
        .to_string();
    let scope = chrome::diff_snapshot_scope(cmd, state, &session_id)?;
    let mut options = scope.options();
    allow_permitted_contexts(state, &mut options).await;
    let ff = state.bidi.as_mut().ok_or("Browser not launched")?;
    let checkpoint = SnapshotCheckpoint::capture(ff);
    let mut current_ref_map = state.ref_map.for_snapshot();
    let current = match Box::pin(take_snapshot(ff, &options, &mut current_ref_map)).await {
        Ok(current) => current,
        Err(error) => {
            recover_failed_capture(ff, checkpoint);
            return Err(error);
        }
    };
    let result =
        chrome::diff_snapshot_response(cmd, state, session_id, scope, current, current_ref_map);
    if result.is_err() {
        if let Some(ff) = state.bidi.as_mut() {
            recover_failed_capture(ff, checkpoint);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::bidi::session::tests::{
        fake_session, fake_session_with, fake_session_with_replies, fake_session_with_script,
        FakeReply,
    };
    use serde_json::json;

    #[tokio::test]
    async fn closed_shadow_roots_finds_nested_closed_roots_and_skips_open_ones() {
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let log = requests.clone();
        let stage = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let depth = stage.clone();
        let (ff, _tx, _calls) = fake_session_with_replies(move |request| {
            log.lock().unwrap().push(request.clone());
            let step = depth.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let result = match step {
                0 => json!([
                    {"sharedId": "host-1", "value": {"shadowRoot": {"sharedId": "root-1", "value": {"mode": "closed"}}}},
                    {"sharedId": "host-open", "value": {"shadowRoot": {"sharedId": "root-open", "value": {"mode": "open"}}}},
                    {"sharedId": "host-no-root", "value": {"shadowRoot": null}},
                ]),
                1 => json!([
                    {"sharedId": "host-2", "value": {"shadowRoot": {"sharedId": "root-2", "value": {"mode": "closed"}}}},
                    {"sharedId": "host-1", "value": {"shadowRoot": {"sharedId": "root-1", "value": {"mode": "closed"}}}},
                ]),
                _ => json!([]),
            };
            FakeReply::Result(json!({"result": {"type": "array", "value": result}}))
        })
        .await;

        let roots = closed_shadow_roots(&ff, "ctx-active").await.unwrap();

        assert_eq!(
            roots,
            vec![
                ("host-1".to_string(), "root-1".to_string()),
                ("host-2".to_string(), "root-2".to_string()),
            ]
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[0]["params"]["serializationOptions"]["maxDomDepth"],
            0
        );
        assert_eq!(
            requests[0]["params"]["serializationOptions"]["includeShadowTree"],
            "all"
        );
    }

    #[test]
    fn backend_ids_for_shared_ids_maps_shared_nodes_by_index() {
        assert_eq!(
            backend_ids_for_shared_ids(&[Some("a".to_string()), None, Some("c".to_string()),]),
            vec![Some(0), None, Some(2)]
        );
    }

    #[tokio::test]
    async fn snapshot_checkpoint_restores_refs_next_id_and_shadow_ids() {
        let (mut ff, _, _) = fake_session().await;
        ff.refs
            .insert(("ctx".into(), "sid-1".into(), "doc-1".into()), 7);
        ff.next_node_id = 11;
        ff.shadow_ids.insert(7);
        let checkpoint = SnapshotCheckpoint::capture(&ff);
        ff.refs
            .insert(("ctx".into(), "sid-2".into(), "doc-1".into()), 8);
        ff.next_node_id = 12;
        ff.shadow_ids.insert(8);

        recover_failed_capture(&mut ff, checkpoint);

        assert_eq!(ff.refs.len(), 1);
        assert_eq!(ff.next_node_id, 11);
        assert_eq!(ff.shadow_ids, std::collections::HashSet::from([7]));
    }

    #[test]
    fn walker_args_carry_scope_nodes_and_keep_flag_last() {
        let args = walker_args(
            Some("xpath=//b"),
            Some(&["n1".to_string()]),
            false,
            &[],
            true,
            true,
        );
        assert_eq!(args.len(), 9);
        assert_eq!(
            args[6],
            json!({"type": "array", "value": [{"sharedId": "n1"}]})
        );
        assert_eq!(args[7], json!(true));
        assert_eq!(args[8], json!(true));
        let plain = walker_args(None, None, true, &[], false, false);
        assert!(plain[6].is_null());
        assert_eq!(plain[7], json!(false));
        assert_eq!(plain[8], json!(false));
    }

    /// A walker reply with a named root and an unnamed landmark, keeping the landmark's element
    /// only when the walker was told to keep every element.
    fn landmark_walker_reply(keep_element: bool) -> Value {
        let mut main = vec![
            json!({"type": "number", "value": 0}),
            json!({"type": "string", "value": "main"}),
            json!({"type": "string", "value": ""}),
        ];
        if keep_element {
            main.push(json!({"type": "node", "sharedId": "main-1"}));
        } else {
            main.push(json!({"type": "null"}));
        }
        json!({"type": "success", "result": {"type": "object", "value": [
            ["nodes", {"type": "array", "value": [
                {"type": "array", "value": [
                    {"type": "number", "value": -1},
                    {"type": "string", "value": "RootWebArea"},
                    {"type": "string", "value": "Fixture"},
                    {"type": "node", "sharedId": "doc-el"}
                ]},
                {"type": "array", "value": main},
            ]}],
            ["doc", {"type": "node", "sharedId": "doc-el"}],
            ["scoped", {"type": "array", "value": []}],
        ]}})
    }

    /// A fake session that answers the walker and records the arguments each walker call received.
    async fn landmark_session() -> (BidiSession, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        let walkers = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let log = walkers.clone();
        let (ff, _tx, _calls) = fake_session_with(move |request: &Value| {
            if request["method"] != "script.callFunction" {
                return json!({});
            }
            let params = &request["params"];
            let js = params["functionDeclaration"].as_str().unwrap_or_default();
            if js.contains("RootWebArea") {
                log.lock().unwrap().push(params.clone());
                let keep = params["arguments"][7]["value"].as_bool().unwrap_or(false);
                return landmark_walker_reply(keep);
            }
            if js.contains("shadowRoot") {
                return json!({"type": "success", "result": {"type": "array", "value": []}});
            }
            if js == "() => document" {
                return json!({"type": "success", "result": {"type": "node", "sharedId": "doc-el"}});
            }
            json!({"type": "success", "result": {"type": "undefined"}})
        })
        .await;
        (ff, walkers)
    }

    /// `find role` walks with every element kept, so an unnamed landmark resolves to its sharedId.
    #[tokio::test]
    async fn role_nodes_keeps_live_elements_for_unnamed_landmarks() {
        let (mut ff, walkers) = landmark_session().await;

        let (nodes, targets) = role_nodes(&mut ff, "ctx-active", None).await.unwrap();

        assert_eq!(
            walkers.lock().unwrap()[0]["arguments"][7],
            json!({"type": "boolean", "value": true})
        );
        let (backend_id, name) =
            chrome::find_ax_node_by_role(&nodes, "main", None, false, None).unwrap();
        assert_eq!(name, "");
        assert_eq!(
            targets[backend_id as usize],
            ("ctx-active".to_string(), "main-1".to_string())
        );
    }

    /// Snapshot capture walks without keeping every element, so refs stay the only live handles.
    #[tokio::test]
    async fn snapshot_capture_walks_without_keeping_every_element() {
        let (mut ff, walkers) = landmark_session().await;
        let mut ref_map = RefMap::new();

        take_snapshot(&mut ff, &SnapshotOptions::default(), &mut ref_map)
            .await
            .unwrap();

        assert_eq!(
            walkers.lock().unwrap()[0]["arguments"][7],
            json!({"type": "boolean", "value": false})
        );
    }

    #[tokio::test]
    async fn css_selectors_are_left_to_the_walker() {
        let (ff, _, _) = fake_session_with_script(
            |_| json!({"type": "success", "result": {"type": "boolean", "value": true}}),
        )
        .await;
        assert_eq!(
            scope_nodes_for(&ff, "ctx-active", "#main").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn non_css_scope_selectors_resolve_to_shared_ids() {
        let (ff, _, calls) = fake_session_with_script(|params| {
            let js = params["functionDeclaration"].as_str().unwrap_or_default();
            assert!(
                js.contains("XPathResult.ORDERED_NODE_SNAPSHOT_TYPE"),
                "{js}"
            );
            json!({"type": "success", "result": {"type": "array", "value": [
                {"type": "node", "sharedId": "n1"},
                {"type": "node", "sharedId": "n2"}
            ]}})
        })
        .await;

        let nodes = scope_nodes_for(&ff, "ctx-active", "xpath=//button")
            .await
            .unwrap();

        assert_eq!(nodes, Some(vec!["n1".to_string(), "n2".to_string()]));
        assert_eq!(*calls.lock().unwrap(), ["script.callFunction"]);
    }

    #[tokio::test]
    async fn a_child_frame_document_change_fails_revalidation_and_rolls_back() {
        let (mut ff, _, _) = fake_session_with_script(|params| {
            let context = params["target"]["context"].as_str().unwrap_or_default();
            let document = if context == "ctx-child" {
                "doc-new"
            } else {
                "doc-root"
            };
            json!({"type": "success", "result": {"type": "node", "sharedId": document}})
        })
        .await;
        ff.refs
            .insert(("ctx-root".into(), "old".into(), "doc-root".into()), 1);
        ff.next_node_id = 1;
        let checkpoint = SnapshotCheckpoint::capture(&ff);
        ff.refs
            .insert(("ctx-child".into(), "fresh".into(), "doc-root".into()), 2);
        ff.next_node_id = 2;
        let document_ids = HashMap::from([
            ("ctx-root".to_string(), "doc-root".to_string()),
            ("ctx-child".to_string(), "doc-root".to_string()),
        ]);

        let changed = documents_unchanged(&ff, &document_ids).await;
        assert_eq!(changed.unwrap_err(), PAGE_CHANGED);

        recover_failed_capture(&mut ff, checkpoint);
        assert_eq!(ff.refs.len(), 1);
        assert_eq!(ff.next_node_id, 1);
    }
}
