use std::collections::{HashMap, HashSet};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{json, Value};
use tokio::sync::broadcast;

use super::client::SANDBOX;
use super::firefox_devtools::{actor_is_gone, RdpClient, Tab};
use super::session::FirefoxSession;
use super::target::{current_document_id, find_element, FindError};
use crate::native::actions::{self as chrome, DaemonState};
use crate::native::cdp::types::{AXNode, AXProperty, AXValue};
use crate::native::element::RefMap;
use crate::native::snapshot::{
    cursor_info_from_value, snapshot_from_ax_nodes_scoped, SnapshotOptions, SnapshotOutput,
    SnapshotRefContext, CURSOR_DETECTION_JS, HINT_FUNCTION,
};

const PAINT_WAIT: Duration = Duration::from_millis(500);
const SNAPSHOT_DEADLINE: Duration = Duration::from_secs(30);

/// How long the selected tab is asked alone before the other tabs are asked too.
const SELECTED_TAB_HEAD_START: Duration = Duration::from_millis(500);

/// Waits two animation frames so Firefox has applied pending DOM changes to its accessibility tree.
const SETTLE_JS: &str =
    "() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => r(0))))";

/// Resolves selectors across every shadow root, marking collisions for exact accessible-actor lookup.
/// A text leaf resolves to the element that holds the text when that element has no node of its own.
/// `closed` pairs each closed shadow root's host with the root, which the page itself cannot reach.
/// It returns frame windows, so it must run in the sandbox, where a page cannot replace `contentWindow`.
const RESOLVE_JS: &str = r#"(tree, closed) => {
  const closedRoots = new Map(closed || []);
  const shadowOf = (el) => el.shadowRoot || closedRoots.get(el) || null;
  const roots = [document];
  for (let i = 0; i < roots.length; i++) {
    for (const el of roots[i].querySelectorAll('*')) {
      const sr = shadowOf(el);
      if (sr) roots.push(sr);
    }
  }
  const out = [];
  const within = (el, owner) => {
    for (let node = el; node; node = node.parentNode || node.host) if (node === owner) return true;
    return false;
  };
  const walk = ([sel, role, nodeType, kids], owner) => {
    let el = role === 'document' ? document : null;
    let ambiguous = false;
    const text = nodeType === 3 || (nodeType == null && role === 'text leaf');
    if (role !== 'document' && sel && !text) {
      for (const root of roots) {
        try {
          const hit = root.querySelector(sel);
          if (hit) {
            if (el) { el = null; ambiguous = true; break; }
            el = hit;
          }
        } catch (_) {}
      }
    }
    if (el && owner && !within(el, owner)) { el = null; ambiguous = true; }
    const holder = text && sel && sel.endsWith('#text') ? sel.slice(0, -5) || null : null;
    out.push([el, role === 'internal frame' && el ? el.contentWindow : null, !!el && el.getRootNode() instanceof ShadowRoot, ambiguous, holder, owner]);
    for (const k of kids) walk(k, el || owner);
  };
  walk(JSON.parse(tree), null);
  const claims = new Map();
  for (const entry of out) if (entry[0]) claims.set(entry[0], (claims.get(entry[0]) || 0) + 1);
  for (const entry of out) if (entry[0] && claims.get(entry[0]) > 1) entry[3] = true;
  const resolved = new Set(out.map(entry => entry[0]).filter(Boolean));
  for (const entry of out) {
    if (!entry[4]) continue;
    const hits = roots.flatMap(root => {
      try { return [...root.querySelectorAll(entry[4])].slice(0, 2); } catch (_) { return []; }
    });
    if (hits.length !== 1 || resolved.has(hits[0])) continue;
    if (entry[5] && !within(hits[0], entry[5])) continue;
    resolved.add(hits[0]);
    entry[0] = hits[0];
    entry[2] = hits[0].getRootNode() instanceof ShadowRoot;
  }
  return out.map(entry => entry.slice(0, 4));
}"#;

/// Lists the hosts that can carry a shadow root below `roots`, which pairs hosts with roots.
/// A closed root is invisible to the page, so the caller reads it through `includeShadowTree`.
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

/// Resolves an exact sequence of root-local selectors through shadow hosts, closed roots included.
/// It returns a frame window, so it must run in the sandbox like `RESOLVE_JS`.
const RESOLVE_CHAIN_JS: &str = r#"(input, closed) => {
  const closedRoots = new Map(closed || []);
  const [chain, role] = JSON.parse(input);
  let root = document;
  let el = null;
  for (let i = 0; i < chain.length; i++) {
    el = root.querySelector(chain[i]);
    if (!el) return [null];
    if (i + 1 < chain.length) {
      root = el.shadowRoot || closedRoots.get(el);
      if (!root) return [null];
    }
  }
  return [el, role === 'internal frame' ? el.contentWindow : null, el.getRootNode() instanceof ShadowRoot];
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
    ff: &FirefoxSession,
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

/// Converts a Firefox DevTools `accessible.snapshot` tree into Chrome-shaped accessibility nodes.
/// `durable_id` supplies the stable integer stored as `backend_d_o_m_node_id` for each node.
pub fn ax_nodes_from_snapshot(
    root: &Value,
    durable_id: &mut dyn FnMut(&Value) -> Option<i64>,
) -> Vec<AXNode> {
    let mut nodes = Vec::new();
    push_node(root, durable_id, &mut nodes);
    nodes
}

fn ax_value(kind: &str, value: Value) -> AXValue {
    AXValue {
        value_type: kind.to_string(),
        value: Some(value),
    }
}

fn property(name: &str, value: bool) -> AXProperty {
    AXProperty {
        name: name.to_string(),
        value: ax_value("boolean", Value::Bool(value)),
    }
}

fn push_node(
    node: &Value,
    durable_id: &mut dyn FnMut(&Value) -> Option<i64>,
    nodes: &mut Vec<AXNode>,
) -> String {
    let id = nodes.len().to_string();
    let states: Vec<&str> = node["states"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let role = match node["role"].as_str().unwrap_or("") {
        "document" => "RootWebArea",
        "text leaf" => "StaticText",
        "label" => "LabelText",
        "internal frame" => "Iframe",
        "entry" | "password text" => "textbox",
        "search" if states.contains(&"editable") => "searchbox",
        "spin button" => "spinbutton",
        other => other,
    };
    let mut properties: Vec<AXProperty> = [
        ("checked", "checked"),
        ("expanded", "expanded"),
        ("selected", "selected"),
        ("unavailable", "disabled"),
        ("required", "required"),
    ]
    .iter()
    .filter(|(state, _)| states.contains(state))
    .map(|(_, name)| property(name, true))
    .collect();
    let level = node["level"]
        .as_str()
        .or_else(|| node["attributes"]["level"].as_str())
        .and_then(|l| l.parse::<i64>().ok());
    if let Some(level) = level {
        properties.push(AXProperty {
            name: "level".to_string(),
            value: ax_value("integer", json!(level)),
        });
    }
    let text = |key: &str| {
        node[key]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| ax_value("string", json!(s)))
    };
    // Feed Firefox's durable BiDi id into the shared backend-node ref allocator.
    let backend_node_id = durable_id(node);
    nodes.push(AXNode {
        node_id: id.clone(),
        role: Some(ax_value("role", json!(role))),
        name: text("name"),
        value: if role == "link" { None } else { text("value") },
        description: None,
        properties: Some(properties),
        child_ids: None,
        backend_d_o_m_node_id: backend_node_id,
        ignored: None,
    });
    let child_ids: Vec<String> = node["children"]
        .as_array()
        .map(|c| c.iter().map(|c| push_node(c, durable_id, nodes)).collect())
        .unwrap_or_default();
    let index = id.parse::<usize>().unwrap_or(0);
    nodes[index].child_ids = Some(child_ids);
    id
}

#[derive(Clone)]
struct AccessibleSource {
    actor: String,
    inspector: String,
    path: Vec<usize>,
}

/// Fetches a document snapshot and retains its actor for exact DOM-node lookup.
async fn document_snapshot(
    rdp: &RdpClient,
    target: &Value,
) -> Result<(Value, AccessibleSource), String> {
    let accessibility = target["accessibilityActor"]
        .as_str()
        .ok_or("Firefox DevTools returned no accessibility actor")?;
    let walker = rdp.request(accessibility, "getWalker", json!({})).await?;
    let walker = walker["walker"]["actor"]
        .as_str()
        .ok_or("Firefox DevTools returned no accessibility walker")?;
    let children = rdp.request(walker, "children", json!({})).await?;
    let document = children["children"][0]["actor"]
        .as_str()
        .ok_or("Firefox DevTools returned no document accessible")?;
    let snapshot = rdp.request(document, "snapshot", json!({})).await?;
    Ok((
        snapshot.get("snapshot").cloned().unwrap_or(snapshot),
        AccessibleSource {
            actor: document.to_string(),
            inspector: target["inspectorActor"].as_str().unwrap_or("").to_string(),
            path: Vec::new(),
        },
    ))
}

/// Frame targets seen through the tab watchers, indexed by browsing context id.
/// A watcher only announces existing frames the first time it watches, so the events are kept for later snapshots.
pub struct FrameWatch {
    events: broadcast::Receiver<Value>,
    actors: HashMap<String, Value>,
    tabs: HashSet<String>,
}

fn record_target(actors: &mut HashMap<String, Value>, event: &Value) {
    if let (Some(id), Some(_)) = (
        event["target"]["browsingContextID"].as_u64(),
        event["target"]["accessibilityActor"].as_str(),
    ) {
        actors.insert(id.to_string(), event["target"].clone());
    }
}

/// Returns the target of the cross-process frame whose BiDi context is `window`.
async fn frame_actor(
    ff: &mut FirefoxSession,
    tab: &str,
    window: &str,
    deadline: tokio::time::Instant,
) -> Result<Value, String> {
    let rdp = ff.rdp.clone();
    let watch = ff.frames.get_or_insert_with(|| FrameWatch {
        events: rdp.subscribe(),
        actors: HashMap::new(),
        tabs: HashSet::new(),
    });
    if !watch.tabs.contains(tab) {
        let watcher = rdp
            .request(
                tab,
                "getWatcher",
                json!({"isServerTargetSwitchingEnabled": true}),
            )
            .await?;
        let watcher = watcher["actor"]
            .as_str()
            .ok_or("Firefox DevTools returned no watcher")?;
        rdp.request(watcher, "watchTargets", json!({"targetType": "frame"}))
            .await?;
        watch.tabs.insert(tab.to_string());
    }
    loop {
        while let Ok(e) = watch.events.try_recv() {
            record_target(&mut watch.actors, &e);
        }
        if let Some(actor) = watch.actors.get(window) {
            return Ok(actor.clone());
        }
        match tokio::time::timeout_at(deadline, watch.events.recv()).await {
            Ok(Ok(e)) => record_target(&mut watch.actors, &e),
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err(format!(
                    "Firefox did not announce frame target {window}: event stream closed"
                ));
            }
            Err(_) => {
                return Err(format!(
                    "Firefox did not announce frame target {window} before the snapshot deadline"
                ));
            }
        }
    }
}

fn shape(node: &Value) -> Value {
    let role = node["role"].as_str().unwrap_or("");
    let kids: Vec<Value> = match (role, node["children"].as_array()) {
        ("internal frame", _) | (_, None) => Vec::new(),
        (_, Some(c)) => c.iter().map(shape).collect(),
    };
    json!([
        node["nodeCssSelector"].as_str().unwrap_or(""),
        role,
        node["nodeType"],
        kids
    ])
}

fn resolution_paths(node: &Value, path: &mut Vec<usize>, paths: &mut Vec<Vec<usize>>) {
    paths.push(path.clone());
    if node["role"] != "internal frame" {
        if let Some(children) = node["children"].as_array() {
            for (i, child) in children.iter().enumerate() {
                path.push(i);
                resolution_paths(child, path, paths);
                path.pop();
            }
        }
    }
}

async fn accessible_at(
    rdp: &RdpClient,
    source: &AccessibleSource,
    path: &[usize],
    children: &mut HashMap<String, Vec<Value>>,
) -> Result<String, String> {
    let mut actor = source.actor.clone();
    for &index in source.path.iter().chain(path) {
        if !children.contains_key(&actor) {
            let response = rdp.request(&actor, "children", json!({})).await?;
            children.insert(
                actor.clone(),
                response["children"].as_array().cloned().unwrap_or_default(),
            );
        }
        actor = children[&actor]
            .get(index)
            .and_then(|node| node["actor"].as_str())
            .ok_or("Firefox accessibility tree changed during snapshot")?
            .to_string();
    }
    Ok(actor)
}

async fn attached_node(
    rdp: &RdpClient,
    walker: &str,
    actor: &str,
    path: Value,
    nodes: &mut HashMap<String, Value>,
) -> Result<Value, String> {
    let response = rdp
        .request(
            walker,
            "getNodeFromActor",
            json!({"actorID": actor, "path": path}),
        )
        .await?;
    let attached = &response["node"];
    for node in attached["newParents"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(std::iter::once(&attached["node"]))
    {
        if let Some(actor) = node["actor"].as_str() {
            nodes.insert(actor.to_string(), node.clone());
        }
    }
    if attached["node"]["actor"].as_str().is_none() {
        return Err("Firefox could not locate the snapshot DOM node".to_string());
    }
    Ok(attached["node"].clone())
}

async fn selector_chain(
    rdp: &RdpClient,
    walker: &str,
    accessible: &str,
    nodes: &mut HashMap<String, Value>,
) -> Result<Vec<String>, String> {
    let mut node = attached_node(
        rdp,
        walker,
        accessible,
        json!(["rawAccessible", "DOMNode"]),
        nodes,
    )
    .await?;
    let actor = node["actor"].as_str().ok_or("Missing DOM actor")?;
    let selector = rdp.request(actor, "getUniqueSelector", json!({})).await?;
    let mut chain = vec![selector["value"]
        .as_str()
        .ok_or("Firefox returned no unique selector")?
        .to_string()];
    let mut visited = HashSet::new();
    while node["nodeType"] != 9 {
        let parent = if node["isShadowRoot"] == true {
            node["host"].as_str()
        } else {
            node["parent"].as_str()
        }
        .ok_or("Firefox returned an incomplete DOM ancestry")?
        .to_string();
        if !visited.insert(parent.clone()) {
            return Err("Firefox returned a cyclic DOM ancestry".to_string());
        }
        let host = node["isShadowRoot"] == true;
        node = match nodes.get(&parent) {
            Some(node) => node.clone(),
            None => attached_node(rdp, walker, &parent, json!(["rawNode"]), nodes).await?,
        };
        if host {
            let selector = rdp.request(&parent, "getUniqueSelector", json!({})).await?;
            chain.push(
                selector["value"]
                    .as_str()
                    .ok_or("Firefox returned no shadow-host selector")?
                    .to_string(),
            );
        }
    }
    chain.reverse();
    Ok(chain)
}

async fn resolve_collisions(
    ff: &FirefoxSession,
    context: &str,
    doc: &mut Value,
    source: &AccessibleSource,
    closed: &[(String, String)],
    results: &mut [Value],
) -> Result<(), String> {
    if !results.iter().any(|result| result[3] == true) {
        return Ok(());
    }
    let walker = ff
        .rdp
        .request(&source.inspector, "getWalker", json!({}))
        .await?;
    let walker = walker["walker"]["actor"]
        .as_str()
        .ok_or("Firefox DevTools returned no inspector walker")?;
    let mut paths = Vec::new();
    resolution_paths(doc, &mut Vec::new(), &mut paths);
    let mut children = HashMap::new();
    let mut nodes = HashMap::new();
    for (path, result) in paths.iter().zip(results.iter_mut()) {
        if result[3] != true {
            continue;
        }
        let actor = accessible_at(&ff.rdp, source, path, &mut children).await?;
        let chain = selector_chain(&ff.rdp, walker, &actor, &mut nodes).await?;
        let role = node_at(doc, path)["role"].clone();
        *result = ff
            .bidi
            .call_function_in_sandbox(
                context,
                SANDBOX,
                RESOLVE_CHAIN_JS,
                vec![
                    json!({"type": "string", "value": json!([chain, role]).to_string()}),
                    closed_shadow_pairs_arg(closed),
                ],
            )
            .await?;
    }
    Ok(())
}

fn apply(
    node: &mut Value,
    results: &mut std::vec::IntoIter<Value>,
    context: &str,
    path: &mut Vec<usize>,
    frames: &mut Vec<(Vec<usize>, String)>,
) {
    let result = results.next().unwrap_or(Value::Null);
    if let Some(shared_id) = result[0]["sharedId"].as_str() {
        node["abSid"] = json!(shared_id);
        node["abCtx"] = json!(context);
        node["abShadow"] = json!(result[2] == true);
    }
    if let Some(window) = result[1].as_str() {
        frames.push((path.clone(), window.to_string()));
    }
    if node["role"] == "internal frame" {
        return;
    }
    if let Some(children) = node["children"].as_array_mut() {
        for (i, child) in children.iter_mut().enumerate() {
            path.push(i);
            apply(child, results, context, path, frames);
            path.pop();
        }
    }
}

fn node_at<'a>(node: &'a mut Value, path: &[usize]) -> &'a mut Value {
    path.iter().fold(node, |n, i| &mut n["children"][*i])
}

fn find_node<'a>(node: &'a Value, context: &str, shared_id: &str) -> Option<&'a Value> {
    if node["abSid"] == shared_id && node["abCtx"] == context {
        return Some(node);
    }
    node["children"]
        .as_array()?
        .iter()
        .find_map(|c| find_node(c, context, shared_id))
}

/// Pre-order position of `target` in a snapshot tree, matching `ax_nodes_from_snapshot` node ids.
fn snapshot_node_index(root: &Value, target: &Value) -> Option<usize> {
    fn walk(node: &Value, target: &Value, next: &mut usize) -> Option<usize> {
        let index = *next;
        *next += 1;
        if std::ptr::eq(node, target) {
            return Some(index);
        }
        for child in node["children"].as_array().into_iter().flatten() {
            if let Some(found) = walk(child, target, next) {
                return Some(found);
            }
        }
        None
    }
    let mut next = 0;
    walk(root, target, &mut next)
}

fn find_context_root<'a>(node: &'a Value, context: &str) -> Option<&'a Value> {
    if node["abCtx"] == context {
        return Some(node);
    }
    node["children"]
        .as_array()?
        .iter()
        .find_map(|c| find_context_root(c, context))
}

/// Runs the shared cursor detection over the document and its shadow roots, keyed by BiDi `sharedId`.
async fn cursor_detections(
    ff: &FirefoxSession,
    context: &str,
    closed: &[(String, String)],
) -> HashMap<String, Value> {
    let js = format!(
        r#"(closedRoots) => {{
      const scopes = document.body ? [document.body, ...(closedRoots || [])] : [...(closedRoots || [])];
      for (let i = 0; i < scopes.length; i++)
        for (const el of scopes[i].querySelectorAll('*')) if (el.shadowRoot) scopes.push(el.shadowRoot);
      return scopes.flatMap(scope => ({CURSOR_DETECTION_JS})(scope, null, true));
    }}"#
    );
    let closed_roots = json!({
        "type": "array",
        "value": closed
            .iter()
            .map(|(_, root)| json!({"sharedId": root}))
            .collect::<Vec<_>>(),
    });
    ff.bidi
        .call_function(context, &js, None, vec![closed_roots])
        .await
        .ok()
        .and_then(|found| found.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| Some((item["element"]["sharedId"].as_str()?.to_string(), item)))
        .collect()
}

/// Copies each detected element's cursor info onto the node that resolved to it.
fn attach_cursor(node: &mut Value, detected: &HashMap<String, Value>) {
    if let Some(info) = node["abSid"].as_str().and_then(|sid| detected.get(sid)) {
        node["abCursor"] = info.clone();
    }
    if let Some(children) = node["children"].as_array_mut() {
        for child in children {
            attach_cursor(child, detected);
        }
    }
}

/// Tags every node of `doc` with its BiDi `abSid`/`abCtx`, then does the same inside each frame's own context.
async fn annotate(
    ff: &mut FirefoxSession,
    context: &str,
    document_ids: &HashMap<String, String>,
    doc: &mut Value,
    source: &AccessibleSource,
    tab: &str,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    let closed = closed_shadow_roots(ff, context).await?;
    let arg = json!({"type": "string", "value": shape(doc).to_string()});
    let resolved = ff
        .bidi
        .call_function_in_sandbox(
            context,
            SANDBOX,
            RESOLVE_JS,
            vec![arg, closed_shadow_pairs_arg(&closed)],
        )
        .await?;
    let mut results = resolved.as_array().cloned().unwrap_or_default();
    resolve_collisions(ff, context, doc, source, &closed, &mut results).await?;
    let mut frames = Vec::new();
    apply(
        doc,
        &mut results.into_iter(),
        context,
        &mut Vec::new(),
        &mut frames,
    );
    let annotated = doc["abSid"].as_str();
    if annotated.is_none() || document_ids.get(context).map(String::as_str) != annotated {
        return Err("The page changed during the snapshot. Run snapshot again.".into());
    }
    attach_cursor(doc, &cursor_detections(ff, context, &closed).await);
    if !frames.is_empty() {
        ff.refresh_frame_tree().await?;
    }
    for (path, window) in frames {
        if !ff.contexts.is_child_of(&window, context) {
            return Err(
                "The page's frames changed during the snapshot. Run snapshot again.".into(),
            );
        }
        let child_source = if node_at(doc, &path)["useChildTargetToFetchChildren"] == true {
            let target = frame_actor(ff, tab, &window, deadline).await?;
            let (snapshot, source) = document_snapshot(&ff.rdp, &target).await?;
            node_at(doc, &path)["children"] = json!([snapshot]);
            source
        } else {
            let mut child_source = source.clone();
            child_source.path.extend_from_slice(&path);
            child_source.path.push(0);
            child_source
        };
        if let Some(child) = node_at(doc, &path)["children"].get_mut(0) {
            Box::pin(annotate(
                ff,
                &window,
                document_ids,
                child,
                &child_source,
                tab,
                deadline,
            ))
            .await?;
        }
    }
    Ok(())
}

/// Ref tracking captured before a snapshot so it can be rolled back.
pub(crate) struct SnapshotCheckpoint {
    refs: HashMap<(String, String, String), i64>,
    next_node_id: i64,
    shadow_ids: HashSet<i64>,
}

impl SnapshotCheckpoint {
    pub(crate) fn capture(ff: &FirefoxSession) -> Self {
        Self {
            refs: ff.refs.clone(),
            next_node_id: ff.next_node_id,
            shadow_ids: ff.shadow_ids.clone(),
        }
    }

    pub(crate) fn restore(self, ff: &mut FirefoxSession) {
        ff.refs = self.refs;
        ff.next_node_id = self.next_node_id;
        ff.shadow_ids = self.shadow_ids;
    }
}

fn recover_failed_capture(ff: &mut FirefoxSession, checkpoint: SnapshotCheckpoint) {
    checkpoint.restore(ff);
}

pub(crate) async fn capture_tree(ff: &mut FirefoxSession, context: &str) -> Result<Value, String> {
    let deadline = tokio::time::Instant::now() + SNAPSHOT_DEADLINE;
    let top = ff.contexts.active_tab().to_string();
    let tree = ff.refresh_frame_tree().await?;
    let mut pending = tree["contexts"].as_array().cloned().unwrap_or_default();
    let mut document_ids = HashMap::new();
    while let Some(info) = pending.pop() {
        if let Some(context) = info["context"].as_str() {
            if let Some(document_id) = current_document_id(ff, context).await {
                document_ids.insert(context.to_string(), document_id);
            }
        }
        pending.extend(info["children"].as_array().into_iter().flatten().cloned());
    }
    let _ = tokio::time::timeout(
        PAINT_WAIT,
        ff.bidi.call_function(&top, SETTLE_JS, None, vec![]),
    )
    .await;
    let tabs = ff.rdp.tabs().await?;
    let (tab, target) = active_tab_target(ff, &top, &tabs, deadline).await?;
    let (mut doc, source) = document_snapshot(&ff.rdp, &target["frame"]).await?;
    Box::pin(annotate(
        ff,
        &top,
        &document_ids,
        &mut doc,
        &source,
        &tab,
        deadline,
    ))
    .await?;
    if context == top {
        return Ok(doc);
    }
    find_context_root(&doc, context)
        .cloned()
        .ok_or_else(|| "The selected frame is no longer in the page. Run frame again.".to_string())
}

/// Renders the active tab as a Chrome-format snapshot, including iframes and shadow roots.
pub async fn take_snapshot(
    ff: &mut FirefoxSession,
    options: &SnapshotOptions,
    ref_map: &mut RefMap,
) -> Result<SnapshotOutput, String> {
    let context = ff.contexts.active().to_string();
    let frame_root = capture_tree(ff, &context).await?;
    // Resolve the selector to a node of the full capture; refs are still assigned over the
    // whole tree below, so narrowing for rendering never drops live refs.
    let scope_ids: Option<Vec<String>> = match &options.selector {
        None => None,
        Some(selector) => {
            let shared_id = match find_element(ff, &context, selector).await {
                Ok(Some(shared_id)) => shared_id,
                Ok(None) => {
                    return Err(format!("Selector '{selector}' did not match any element"));
                }
                Err(FindError::Script(error)) => {
                    return Err(format!("Invalid selector '{selector}': {error}"));
                }
                Err(FindError::Transport(error)) => return Err(error),
            };
            let scoped = find_node(&frame_root, &context, &shared_id)
                .ok_or_else(|| format!("No accessibility node found for selector '{selector}'"))?;
            let index = snapshot_node_index(&frame_root, scoped)
                .ok_or_else(|| format!("No accessibility node found for selector '{selector}'"))?;
            Some(vec![index.to_string()])
        }
    };
    let mut urls = HashMap::new();
    let mut cursor_elements = HashMap::new();
    let mut node_contexts = HashMap::new();
    let mut shared_ids = HashMap::new();
    let bidi = ff.bidi.clone();
    let FirefoxSession {
        refs,
        next_node_id,
        shadow_ids,
        ..
    } = ff;
    let mut durable_id = |n: &Value| {
        let context = n["abCtx"].as_str()?.to_string();
        let document_id = find_context_root(&frame_root, &context)?["abSid"]
            .as_str()?
            .to_string();
        let key = (
            context.clone(),
            n["abSid"].as_str()?.to_string(),
            document_id,
        );
        let id = *refs.entry(key).or_insert_with(|| {
            *next_node_id += 1;
            *next_node_id
        });
        node_contexts.insert(id, context);
        shared_ids.insert(id, n["abSid"].clone());
        if n["abShadow"] == true {
            shadow_ids.insert(id);
        }
        if n["abCursor"].is_object() {
            cursor_elements.insert(id, cursor_info_from_value(&n["abCursor"]));
        }
        if let Some(href) = n["value"]
            .as_str()
            .filter(|h| n["role"] == "link" && !h.is_empty())
        {
            urls.insert(id, href.to_string());
        }
        Some(id)
    };
    let nodes = ax_nodes_from_snapshot(&frame_root, &mut durable_id);
    // Firefox has no CDP loaderId; the document root's sharedId scopes durable refs.
    let document_id = frame_root["abSid"].as_str();
    let known = ref_map.observe_document(&context, None, document_id);
    Ok(snapshot_from_ax_nodes_scoped(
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
        scope_ids.as_deref(),
        |targets| async {
            let calls = targets.into_iter().map(|(idx, id)| {
                let (bidi, node_contexts, shared_ids) = (&bidi, &node_contexts, &shared_ids);
                async move {
                    let this = json!({"sharedId": shared_ids.get(&id)?});
                    let hint = bidi
                        .call_function(node_contexts.get(&id)?, HINT_FUNCTION, Some(this), vec![])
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
    .await)
}

/// Handles the `snapshot` action.
pub async fn snapshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let options = chrome::snapshot_options(cmd);
    let ff = state.firefox.as_mut().ok_or("Browser not launched")?;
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
        .firefox
        .as_ref()
        .ok_or("Browser not launched")?
        .contexts
        .active_tab()
        .to_string();
    let scope = chrome::diff_snapshot_scope(cmd, state, &session_id)?;
    let options = scope.options();
    let ff = state.firefox.as_mut().ok_or("Browser not launched")?;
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
        if let Some(ff) = state.firefox.as_mut() {
            recover_failed_capture(ff, checkpoint);
        }
    }
    result
}

/// Returns the tab's target when the page behind it holds `secret` under `marker`, or `None` when it does not.
/// A page decides what its own globals return, so only a secret no other page can read identifies it.
async fn probe_tab(
    rdp: &RdpClient,
    actor: &str,
    marker: &str,
    secret: &str,
) -> Result<Option<Value>, String> {
    let target = rdp.request(actor, "getTarget", json!({})).await?;
    let console = target["frame"]["consoleActor"]
        .as_str()
        .ok_or("Firefox DevTools returned no console actor for the tab")?
        .to_string();
    let text = format!("window[{}]", json!(marker));
    let mut events = rdp.subscribe();
    let pending = rdp
        .request(&console, "evaluateJSAsync", json!({"text": text}))
        .await?;
    let result_id = pending["resultID"]
        .as_str()
        .ok_or("Firefox DevTools returned no evaluation id")?;
    loop {
        let event = events.recv().await.map_err(|e| e.to_string())?;
        if event["from"] == console.as_str()
            && event["type"] == "evaluationResult"
            && event["resultID"] == result_id
        {
            if !event["exception"].is_null() {
                return Err("Firefox DevTools could not inspect the tab".to_string());
            }
            return Ok((event["result"] == secret).then_some(target));
        }
    }
}

async fn active_tab_target(
    ff: &FirefoxSession,
    top: &str,
    tabs: &[Tab],
    deadline: tokio::time::Instant,
) -> Result<(String, Value), String> {
    let marker = format!("agent-browser-{}", uuid::Uuid::new_v4());
    let secret = uuid::Uuid::new_v4().to_string();
    ff.bidi.call_function(
        top,
        "function(key, secret) { Object.defineProperty(window, key, { value: secret, configurable: true }); }",
        None,
        vec![json!(marker), json!(secret)],
    ).await?;
    let result = tokio::time::timeout_at(deadline, async {
        let (marker, secret) = (marker.as_str(), secret.as_str());
        let mut loaded: Vec<&Tab> = tabs.iter().filter(|tab| tab.loaded).collect();
        if let Some(index) = loaded.iter().position(|tab| tab.selected) {
            let selected = loaded.remove(index);
            loaded.insert(0, selected);
        }
        let mut unasked = loaded
            .into_iter()
            .map(|tab| async move { (tab, probe_tab(&ff.rdp, &tab.actor, marker, secret).await) });
        let mut probes = FuturesUnordered::new();
        probes.extend(unasked.next());
        let mut failure = None;
        let mut answered = tokio::time::timeout(SELECTED_TAB_HEAD_START, probes.next())
            .await
            .ok()
            .flatten();
        loop {
            match answered {
                Some((tab, Ok(Some(target)))) => return Ok((tab.actor.clone(), target)),
                Some((_, Err(error))) if !actor_is_gone(&error) => {
                    failure.get_or_insert(error);
                }
                _ => {}
            }
            probes.extend(unasked.by_ref());
            answered = match probes.next().await {
                None => break,
                answer => answer,
            };
        }
        Err(failure.unwrap_or_else(|| "Firefox DevTools could not find the active tab".to_string()))
    })
    .await
    .unwrap_or_else(|_| Err("Firefox DevTools evaluation timed out".to_string()));
    let _ = ff
        .bidi
        .call_function(
            top,
            "function(key) { delete window[key]; }",
            None,
            vec![json!(marker)],
        )
        .await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::element::RefMap;
    use crate::native::snapshot::{snapshot_from_ax_nodes, SnapshotOptions, SnapshotRefContext};
    use futures_util::FutureExt;
    use std::collections::{HashMap, HashSet};

    fn leaf(role: &str, name: &str, sel: &str, states: &[&str]) -> Value {
        json!({"role": role, "name": name, "nodeCssSelector": sel, "states": states, "children": []})
    }

    fn page(children: Vec<Value>) -> Value {
        json!({"role": "document", "name": "", "nodeCssSelector": "", "states": [], "children": children})
    }

    #[tokio::test]
    async fn lagged_frame_events_do_not_abort_wait() {
        let (mut ff, _, _) = crate::native::bidi::session::tests::fake_session().await;
        let (tx, events) = broadcast::channel(1024);
        ff.frames = Some(FrameWatch {
            events,
            actors: HashMap::new(),
            tabs: HashSet::from(["tab".to_string()]),
        });
        let sender = tokio::spawn(async move {
            tokio::task::yield_now().await;
            for _ in 0..1024 {
                tx.send(json!({})).unwrap();
            }
            tx.send(json!({
                "target": {"browsingContextID": 42, "accessibilityActor": "frame-actor"}
            }))
            .unwrap();
        });

        let actor = frame_actor(
            &mut ff,
            "tab",
            "42",
            tokio::time::Instant::now() + Duration::from_secs(1),
        )
        .await
        .unwrap();
        sender.await.unwrap();

        assert_eq!(actor["accessibilityActor"], "frame-actor");
    }

    #[tokio::test]
    async fn frame_actor_reports_deadline_and_closed_stream() {
        let (mut ff, _, _) = crate::native::bidi::session::tests::fake_session().await;
        ff.frames = Some(FrameWatch {
            events: ff.rdp.subscribe(),
            actors: HashMap::new(),
            tabs: HashSet::from(["tab".to_string()]),
        });

        let error = frame_actor(
            &mut ff,
            "tab",
            "child-context",
            tokio::time::Instant::now() + Duration::from_millis(5),
        )
        .await
        .unwrap_err();

        assert!(error.contains("child-context"), "{error}");
        assert!(error.contains("snapshot deadline"), "{error}");
        let (tx, events) = broadcast::channel(1024);
        drop(tx);
        ff.frames = Some(FrameWatch {
            events,
            actors: HashMap::new(),
            tabs: HashSet::from(["tab".to_string()]),
        });

        let error = frame_actor(
            &mut ff,
            "tab",
            "child-context",
            tokio::time::Instant::now() + Duration::from_secs(1),
        )
        .await
        .unwrap_err();

        assert!(error.contains("event stream closed"), "{error}");
    }

    /// A session whose DevTools peer lists a console per tab and lets `answer` decide what each
    /// console evaluates the marker to, given the secret the daemon placed. `None` never answers.
    async fn tab_lookup_session(
        answer: impl Fn(&str, &str) -> Option<Value> + Send + 'static,
    ) -> FirefoxSession {
        use crate::native::bidi::firefox_devtools::tests::{get, pair, put};

        let secret = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let placed = secret.clone();
        let (mut ff, _, _) =
            crate::native::bidi::session::tests::fake_session_with(move |v: &Value| {
                if let Some(value) = v["params"]["arguments"][1]["value"].as_str() {
                    *placed.lock().unwrap() = value.to_string();
                }
                json!({})
            })
            .await;
        let (rdp, mut peer) = pair().await;
        ff.rdp = rdp;
        tokio::spawn(async move {
            loop {
                let request = get(&mut peer).await;
                let to = request["to"].as_str().unwrap().to_string();
                match request["type"].as_str().unwrap() {
                    "getTarget" => {
                        let console = format!("console-{to}");
                        put(
                            &mut peer,
                            json!({"from": to, "frame": {"consoleActor": console}}),
                        )
                        .await;
                    }
                    "evaluateJSAsync" => {
                        put(&mut peer, json!({"from": to, "resultID": "result"})).await;
                        let secret = secret.lock().unwrap().clone();
                        if let Some(result) = answer(&to, &secret) {
                            put(
                                &mut peer,
                                json!({"from": to, "type": "evaluationResult", "resultID": "result", "result": result}),
                            )
                            .await;
                        }
                    }
                    other => panic!("unexpected DevTools request {other}"),
                }
            }
        });
        ff
    }

    async fn looked_up_tab(ff: &FirefoxSession, tabs: &[Tab]) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let (tab, target) = active_tab_target(ff, "ctx-active", tabs, deadline)
            .await
            .unwrap();
        assert_eq!(target["frame"]["consoleActor"], format!("console-{tab}"));
        tab
    }

    #[tokio::test]
    async fn a_stalled_tab_does_not_block_finding_the_active_tab() {
        let ff = tab_lookup_session(|console, secret| {
            (console == "console-active").then(|| json!(secret))
        })
        .await;
        let tabs = [
            Tab {
                actor: "blocked".into(),
                selected: true,
                loaded: true,
            },
            Tab {
                actor: "active".into(),
                selected: false,
                loaded: true,
            },
        ];

        assert_eq!(looked_up_tab(&ff, &tabs).await, "active");
    }

    #[tokio::test]
    async fn a_tab_that_forges_the_marker_reply_is_not_taken_for_the_active_tab() {
        let ff = tab_lookup_session(|console, secret| {
            Some(if console == "console-active" {
                json!(secret)
            } else {
                json!(true)
            })
        })
        .await;
        let tabs = [
            Tab {
                actor: "forged".into(),
                selected: true,
                loaded: true,
            },
            Tab {
                actor: "active".into(),
                selected: false,
                loaded: true,
            },
        ];

        assert_eq!(looked_up_tab(&ff, &tabs).await, "active");
    }

    fn tag_snapshot_nodes(node: &mut Value, context: &str, document_id: &str, is_root: bool) {
        let shared_id = if is_root {
            document_id.to_string()
        } else {
            format!(
                "{document_id}:{}",
                node["nodeCssSelector"].as_str().unwrap_or("")
            )
        };
        node["abCtx"] = json!(context);
        node["abSid"] = json!(shared_id);
        if let Some(children) = node["children"].as_array_mut() {
            for child in children {
                tag_snapshot_nodes(child, context, document_id, false);
            }
        }
    }

    fn render_with(
        root: &Value,
        ref_map: &mut RefMap,
        ids: &mut HashMap<(String, String), i64>,
        document_id: &str,
    ) -> String {
        let mut root = root.clone();
        tag_snapshot_nodes(&mut root, "s", document_id, true);
        let mut id = |n: &Value| {
            let key = (
                n["abCtx"].as_str()?.to_string(),
                n["abSid"].as_str()?.to_string(),
            );
            let next = ids.len() as i64 + 1;
            Some(*ids.entry(key).or_insert(next))
        };
        let nodes = ax_nodes_from_snapshot(&root, &mut id);
        let options = SnapshotOptions {
            selector: None,
            interactive: false,
            compact: false,
            depth: None,
            urls: false,
        };
        let known = ref_map.observe_document("s", None, Some(document_id));
        snapshot_from_ax_nodes(
            &nodes,
            &HashMap::new(),
            &HashMap::new(),
            &options,
            ref_map,
            SnapshotRefContext {
                node_contexts: &HashMap::new(),
                session_id: "s",
                frame_id: None,
                document_is_known: known,
            },
            |targets| async move {
                targets
                    .into_iter()
                    .map(|(idx, id)| (idx, json!({ "key": format!("id:{id}") })))
                    .collect::<Vec<_>>()
            },
        )
        .now_or_never()
        .unwrap()
        .tree
    }

    #[test]
    fn renders_chrome_format() {
        let mut email = leaf(
            "textbox",
            "Email",
            "body > input:nth-child(5)",
            &["editable"],
        );
        email["value"] = json!("a@b.c");
        let root = page(vec![
            leaf("button", "OK", "body > button:nth-child(2)", &["focusable"]),
            email,
            leaf(
                "checkbox",
                "Agree",
                "body > input:nth-child(6)",
                &["checked", "focusable"],
            ),
            leaf(
                "button",
                "Send",
                "body > button:nth-child(7)",
                &["unavailable"],
            ),
            leaf("text leaf", "hello", "body > p", &[]),
        ]);
        let out = render_with(&root, &mut RefMap::new(), &mut HashMap::new(), "loader");
        assert!(out.contains("button \"OK\" [ref=e1]"), "{out}");
        assert!(out.contains("textbox \"Email\" [ref=e2]: a@b.c"), "{out}");
        assert!(
            out.contains("checkbox \"Agree\" [checked=true, ref=e3]"),
            "{out}"
        );
        assert!(out.contains("button \"Send\" [disabled, ref=e4]"), "{out}");
        assert!(out.contains("StaticText \"hello\""), "{out}");
    }

    #[test]
    fn duplicate_buttons_get_distinct_refs_with_nth() {
        let root = page(vec![
            leaf("button", "OK", "body > button:nth-child(2)", &[]),
            leaf("button", "OK", "body > button:nth-child(3)", &[]),
        ]);
        let mut map = RefMap::new();
        let out = render_with(&root, &mut map, &mut HashMap::new(), "loader");
        assert_eq!(map.get("e1").unwrap().nth, Some(0));
        assert_eq!(map.get("e2").unwrap().nth, Some(1));
        assert!(out.contains(r#"button "OK" [ref=e1] hint="id:2""#), "{out}");
        assert!(out.contains(r#"button "OK" [ref=e2] hint="id:3""#), "{out}");
    }

    #[test]
    fn duplicate_names_in_different_frames_do_not_get_nth() {
        let mut root = page(vec![
            leaf("button", "OK", "#top", &[]),
            leaf("button", "OK", "#child", &[]),
        ]);
        tag_snapshot_nodes(&mut root, "top", "document", true);
        root["children"][1]["abCtx"] = json!("child");
        let mut contexts = HashMap::new();
        let mut next_id = 0;
        let mut durable_id = |node: &Value| {
            next_id += 1;
            contexts.insert(next_id, node["abCtx"].as_str()?.to_string());
            Some(next_id)
        };
        let nodes = ax_nodes_from_snapshot(&root, &mut durable_id);
        let mut refs = RefMap::new();

        snapshot_from_ax_nodes(
            &nodes,
            &HashMap::new(),
            &HashMap::new(),
            &SnapshotOptions::default(),
            &mut refs,
            SnapshotRefContext {
                node_contexts: &contexts,
                session_id: "top",
                frame_id: None,
                document_is_known: false,
            },
            |_| async { Vec::new() },
        )
        .now_or_never()
        .unwrap();

        assert_eq!(refs.get("e1").unwrap().nth, None);
        assert_eq!(refs.get("e2").unwrap().nth, None);
    }

    #[test]
    fn refs_survive_insertion() {
        let ok = || leaf("button", "OK", "body > button:nth-child(2)", &[]);
        let mut map = RefMap::new();
        let mut ids = HashMap::new();
        render_with(&page(vec![ok()]), &mut map, &mut ids, "loader");
        map.begin_snapshot();
        let out = render_with(
            &page(vec![
                leaf("button", "New", "body > button:nth-child(1)", &[]),
                ok(),
            ]),
            &mut map,
            &mut ids,
            "loader",
        );
        assert!(out.contains("button \"OK\" [ref=e1]"), "{out}");
        assert!(out.contains("button \"New\" [ref=e2]"), "{out}");
    }

    #[tokio::test]
    async fn changed_document_allocates_new_refs_and_rejects_stale_refs() {
        let root = page(vec![leaf("button", "OK", "#ok", &[])]);
        let mut map = RefMap::new();
        let mut ids = HashMap::new();

        let first = render_with(&root, &mut map, &mut ids, "loader-a");
        assert!(first.contains("button \"OK\" [ref=e1]"), "{first}");
        let stale_ref = map.entries_sorted()[0].0.clone();

        map.begin_snapshot();
        let changed = render_with(&root, &mut map, &mut ids, "loader-b");

        assert!(changed.contains("button \"OK\" [ref=e2]"), "{changed}");
        assert!(map.get(&stale_ref).is_none());
        let mut state = DaemonState::new();
        state.ref_map = map;
        let error =
            crate::native::bidi::target::resolve_target(&mut state, &format!("@{stale_ref}"))
                .await
                .unwrap_err();
        assert_eq!(error, format!("Unknown ref: {stale_ref}"));
    }

    #[test]
    fn frame_contents_are_resolved_in_their_own_context() {
        let mut tree = page(vec![
            leaf("button", "Top", "body > button:nth-child(1)", &[]),
            json!({"role": "internal frame", "nodeCssSelector": "#f", "children": [
                page(vec![leaf("button", "Inner", "body > button:nth-child(1)", &[])])
            ]}),
        ]);
        assert_eq!(
            shape(&tree)[3][1][3],
            json!([]),
            "frame children are pruned"
        );
        let results = vec![
            json!([{"sharedId": "doc"}, null]),
            json!([{"sharedId": "top"}, null]),
            json!([{"sharedId": "frame"}, "child-ctx"]),
        ];
        let mut frames = Vec::new();
        apply(
            &mut tree,
            &mut results.into_iter(),
            "main",
            &mut Vec::new(),
            &mut frames,
        );
        assert_eq!(frames, vec![(vec![1], "child-ctx".to_string())]);
        assert_eq!(tree["children"][0]["abSid"], "top");
        assert_eq!(tree["children"][1]["abCtx"], "main");
        assert!(tree["children"][1]["children"][0]["children"][0]["abSid"].is_null());
        assert_eq!(node_at(&mut tree, &[1])["nodeCssSelector"], "#f");
    }

    #[test]
    fn link_targets_show_only_with_urls_and_never_as_values() {
        let mut link = leaf("link", "Docs", "body > a", &[]);
        link["value"] = json!("https://x.test/docs");
        let root = page(vec![link]);
        let render = |urls: bool| {
            let mut id = |_: &Value| Some(5);
            let nodes = ax_nodes_from_snapshot(&root, &mut id);
            let options = SnapshotOptions {
                urls,
                ..Default::default()
            };
            let hrefs = HashMap::from([(5, "https://x.test/docs".to_string())]);
            let mut map = RefMap::new();
            snapshot_from_ax_nodes(
                &nodes,
                &hrefs,
                &HashMap::new(),
                &options,
                &mut map,
                SnapshotRefContext {
                    node_contexts: &HashMap::new(),
                    session_id: "s",
                    frame_id: None,
                    document_is_known: false,
                },
                |_| async { Vec::new() },
            )
            .now_or_never()
            .unwrap()
            .tree
        };
        assert_eq!(render(false), "- link \"Docs\" [ref=e1]");
        assert_eq!(
            render(true),
            "- link \"Docs\" [ref=e1, url=https://x.test/docs]"
        );
    }

    /// A capture cancelled from outside never reaches the error path, so the
    /// checkpoint must be restorable on its own.
    #[tokio::test]
    async fn a_cancelled_capture_restores_refs_ids_and_shadow_ids() {
        let (mut ff, tx, _) = crate::native::bidi::session::tests::fake_session().await;
        std::mem::forget(tx);
        ff.refs
            .insert(("ctx-active".into(), "node-1".into(), "doc-1".into()), 7);
        ff.next_node_id = 7;
        ff.shadow_ids.insert(7);

        let checkpoint = SnapshotCheckpoint::capture(&ff);
        ff.refs
            .insert(("ctx-active".into(), "node-2".into(), "doc-1".into()), 8);
        ff.next_node_id = 8;
        ff.shadow_ids.insert(8);
        checkpoint.restore(&mut ff);

        assert_eq!(ff.refs.len(), 1);
        assert_eq!(
            ff.refs[&(
                "ctx-active".to_string(),
                "node-1".to_string(),
                "doc-1".to_string()
            )],
            7
        );
        assert_eq!(ff.next_node_id, 7);
        assert_eq!(ff.shadow_ids, HashSet::from([7]));
    }

    #[tokio::test]
    async fn failed_capture_without_a_document_change_rolls_back_tracking() {
        let (mut ff, tx, _) = crate::native::bidi::session::tests::fake_session().await;
        std::mem::forget(tx);
        ff.refs
            .insert(("ctx-active".into(), "node-1".into(), "doc-1".into()), 7);
        ff.next_node_id = 7;
        ff.shadow_ids.insert(7);

        let checkpoint = SnapshotCheckpoint::capture(&ff);
        ff.refs
            .insert(("ctx-active".into(), "node-2".into(), "doc-1".into()), 8);
        ff.next_node_id = 8;
        ff.shadow_ids.insert(8);

        recover_failed_capture(&mut ff, checkpoint);

        assert_eq!(ff.refs.len(), 1);
        assert_eq!(
            ff.refs[&(
                "ctx-active".to_string(),
                "node-1".to_string(),
                "doc-1".to_string()
            )],
            7
        );
        assert_eq!(ff.next_node_id, 7);
        assert_eq!(ff.shadow_ids, HashSet::from([7]));
    }

    fn tab_descriptor(actor: &str, selected: bool, loaded: bool) -> Value {
        json!({"actor": actor, "selected": selected, "isZombieTab": !loaded})
    }

    #[tokio::test]
    async fn tab_lookup_skips_unloaded_tabs_and_asks_the_selected_tab_first() {
        let (ff, messages) = crate::native::bidi::session::tests::fake_session_with_rdp_replies(
            |v: &Value| match (v["to"].as_str().unwrap(), v["type"].as_str().unwrap()) {
                ("root", "listTabs") => json!({"from": "root", "tabs": [
                    tab_descriptor("tab-unloaded", false, false),
                    tab_descriptor("tab-other", false, true),
                    tab_descriptor("tab-selected", true, true),
                ]}),
                ("tab-selected", "getTarget") => {
                    json!({"from": "tab-selected", "frame": {"consoleActor": "console-selected"}})
                }
                ("console-selected", "evaluateJSAsync") => {
                    json!({"from": "console-selected", "resultID": "r1", "result": true})
                }
                ("tab-other", "getTarget") => {
                    json!({"from": "tab-other", "frame": {"consoleActor": "console-other"}})
                }
                ("console-other", "evaluateJSAsync") => {
                    json!({"from": "console-other", "resultID": "r2", "result": false})
                }
                _ => json!({"from": v["to"]}),
            },
        )
        .await;

        let tabs = ff.rdp.tabs().await.unwrap();
        let (actor, target) = active_tab_target(
            &ff,
            "ctx-active",
            &tabs,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();

        assert_eq!(actor, "tab-selected");
        assert_eq!(target["frame"]["consoleActor"], "console-selected");
        let asked: Vec<String> = messages
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["type"] == "getTarget")
            .map(|m| m["to"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(asked, vec!["tab-selected".to_string()], "{asked:?}");
    }

    #[tokio::test]
    async fn tab_lookup_continues_past_a_tab_that_closed_mid_lookup() {
        let (ff, _messages) = crate::native::bidi::session::tests::fake_session_with_rdp_replies(
            |v: &Value| match (v["to"].as_str().unwrap(), v["type"].as_str().unwrap()) {
                ("root", "listTabs") => json!({"from": "root", "tabs": [
                    tab_descriptor("tab-selected", true, true),
                    tab_descriptor("tab-closed", false, true),
                    tab_descriptor("tab-marker", false, true),
                ]}),
                ("tab-selected", "getTarget") => {
                    json!({"from": "tab-selected", "frame": {"consoleActor": "console-selected"}})
                }
                ("console-selected", "evaluateJSAsync") => {
                    json!({"from": "console-selected", "resultID": "r1", "result": false})
                }
                ("tab-closed", "getTarget") => json!({
                    "from": "tab-closed",
                    "error": "noSuchActor",
                    "message": "No such actor for ID: tab-closed",
                }),
                ("tab-marker", "getTarget") => {
                    json!({"from": "tab-marker", "frame": {"consoleActor": "console-marker"}})
                }
                ("console-marker", "evaluateJSAsync") => {
                    json!({"from": "console-marker", "resultID": "r2", "result": true})
                }
                _ => json!({"from": v["to"]}),
            },
        )
        .await;

        let tabs = ff.rdp.tabs().await.unwrap();
        let (actor, _) = active_tab_target(
            &ff,
            "ctx-active",
            &tabs,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();

        assert_eq!(actor, "tab-marker");
    }

    #[tokio::test]
    async fn failed_capture_after_a_document_change_restores_document_scoped_refs() {
        let (mut ff, tx, _) = crate::native::bidi::session::tests::fake_session().await;
        std::mem::forget(tx);
        ff.refs
            .insert(("ctx-active".into(), "node-1".into(), "loader-1".into()), 7);
        ff.shadow_ids.insert(7);

        let checkpoint = SnapshotCheckpoint::capture(&ff);
        ff.refs
            .insert(("ctx-active".into(), "node-2".into(), "loader-2".into()), 8);
        ff.shadow_ids.insert(8);
        recover_failed_capture(&mut ff, checkpoint);

        assert_eq!(ff.refs.len(), 1);
        assert!(ff.refs.contains_key(&(
            "ctx-active".to_string(),
            "node-1".to_string(),
            "loader-1".to_string()
        )));
        assert!(!ff.refs.contains_key(&(
            "ctx-active".to_string(),
            "node-2".to_string(),
            "loader-2".to_string()
        )));
        assert_eq!(ff.shadow_ids, HashSet::from([7]));
    }

    #[tokio::test]
    async fn annotation_rejects_a_document_change_since_capture() {
        let (mut ff, _tx, _) =
            crate::native::bidi::session::tests::fake_session_with_script(|params| {
                if params["functionDeclaration"] != RESOLVE_JS {
                    return json!({});
                }
                json!({"result": {"type": "array", "value": [
                    {"type": "array", "value": [{"type": "node", "sharedId": "replacement-doc"}]}
                ]}})
            })
            .await;
        let document_ids = HashMap::from([("ctx-active".to_string(), "captured-doc".to_string())]);
        let source = AccessibleSource {
            actor: "a".into(),
            inspector: "i".into(),
            path: Vec::new(),
        };
        let mut doc = page(vec![]);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);

        let error = annotate(
            &mut ff,
            "ctx-active",
            &document_ids,
            &mut doc,
            &source,
            "tab",
            deadline,
        )
        .await
        .unwrap_err();

        assert_eq!(
            error,
            "The page changed during the snapshot. Run snapshot again."
        );
        assert!(ff.refs.is_empty());
    }

    fn closed_root(host: &str, root: &str) -> Value {
        json!({
            "type": "node",
            "sharedId": host,
            "value": {
                "nodeType": 1,
                "shadowRoot": {"type": "node", "sharedId": root, "value": {"nodeType": 11, "mode": "closed"}},
            },
        })
    }

    fn open_root(host: &str, root: &str) -> Value {
        json!({
            "type": "node",
            "sharedId": host,
            "value": {
                "nodeType": 1,
                "shadowRoot": {"type": "node", "sharedId": root, "value": {"nodeType": 11, "mode": "open"}},
            },
        })
    }

    #[test]
    fn shape_keeps_node_type_for_an_element_and_a_text_leaf() {
        let mut button = leaf("button", "Press", "#text", &[]);
        button["nodeType"] = json!(1);
        let mut text = leaf("text leaf", "Press", "#text#text", &[]);
        text["nodeType"] = json!(3);

        let shaped = shape(&page(vec![button, text]));

        assert_eq!(shaped[3][0], json!(["#text", "button", 1, []]));
        assert_eq!(shaped[3][1], json!(["#text#text", "text leaf", 3, []]));
    }

    #[tokio::test]
    async fn closed_shadow_roots_finds_nested_closed_roots_and_skips_open_ones() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let log = calls.clone();
        let level = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (ff, _tx, _methods) =
            crate::native::bidi::session::tests::fake_session_with_script(move |params| {
                log.lock().unwrap().push(params.clone());
                let hosts = match level.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => json!([closed_root("host-1", "sr-1"), open_root("open-host", "sr-open")]),
                    1 => json!([closed_root("host-2", "sr-2"), closed_root("host-1", "sr-1")]),
                    _ => json!([]),
                };
                json!({"type": "success", "result": {"type": "array", "value": hosts}, "realm": "r"})
            })
            .await;

        let roots = closed_shadow_roots(&ff, "ctx-active").await.unwrap();

        assert_eq!(
            roots,
            vec![
                ("host-1".to_string(), "sr-1".to_string()),
                ("host-2".to_string(), "sr-2".to_string()),
            ]
        );
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0]["serializationOptions"]["includeShadowTree"], "all");
        assert_eq!(calls[0]["arguments"][0]["value"], json!([]));
        assert_eq!(
            calls[1]["arguments"][0]["value"][0]["value"][1]["sharedId"],
            "sr-1"
        );
    }

    #[tokio::test]
    async fn annotate_resolves_collisions_through_closed_shadow_roots() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let log = calls.clone();
        let (mut ff, _tx, _methods) =
            crate::native::bidi::session::tests::fake_session_with_script(move |params| {
                log.lock().unwrap().push(params.clone());
                let value = match params["functionDeclaration"].as_str().unwrap_or("") {
                    CLOSED_SHADOW_HOSTS_JS => json!([closed_root("host-1", "sr-1")]),
                    RESOLVE_JS => json!([
                        {"type": "array", "value": [
                            {"type": "node", "sharedId": "doc"},
                            {"type": "null"},
                            {"type": "boolean", "value": false},
                            {"type": "boolean", "value": false},
                            {"type": "null"},
                            {"type": "null"}
                        ]},
                        {"type": "array", "value": [
                            {"type": "null"},
                            {"type": "null"},
                            {"type": "boolean", "value": false},
                            {"type": "boolean", "value": true},
                            {"type": "null"},
                            {"type": "null"}
                        ]}
                    ]),
                    RESOLVE_CHAIN_JS => json!([
                        {"type": "node", "sharedId": "closed-btn"},
                        {"type": "null"},
                        {"type": "boolean", "value": true}
                    ]),
                    _ => json!([]),
                };
                json!({"type": "success", "result": {"type": "array", "value": value}, "realm": "r"})
            })
            .await;
        let (rdp, mut peer) = crate::native::bidi::firefox_devtools::tests::pair().await;
        tokio::spawn(async move {
            use crate::native::bidi::firefox_devtools::tests::{get, put};
            loop {
                let request = get(&mut peer).await;
                let reply = match (request["to"].as_str(), request["type"].as_str()) {
                    (Some("i"), Some("getWalker")) => {
                        json!({"from": "i", "walker": {"actor": "w"}})
                    }
                    (Some("a"), Some("children")) => {
                        json!({"from": "a", "children": [{"actor": "n0"}]})
                    }
                    (Some("w"), Some("getNodeFromActor")) => {
                        json!({"from": "w", "node": {
                            "node": {"actor": "d0", "nodeType": 1, "parent": "sr0"},
                            "newParents": [
                                {"actor": "sr0", "nodeType": 11, "isShadowRoot": true, "host": "h0"},
                                {"actor": "h0", "nodeType": 1, "parent": "doc0"},
                                {"actor": "doc0", "nodeType": 9}
                            ]
                        }})
                    }
                    (Some("d0"), Some("getUniqueSelector")) => {
                        json!({"from": "d0", "value": ".btn"})
                    }
                    (Some("h0"), Some("getUniqueSelector")) => {
                        json!({"from": "h0", "value": "#host"})
                    }
                    _ => json!({"from": request["to"]}),
                };
                let last = request["to"] == "h0" && request["type"] == "getUniqueSelector";
                put(&mut peer, reply).await;
                if last {
                    break;
                }
            }
        });
        ff.rdp = rdp;
        let document_ids = HashMap::from([("ctx-active".to_string(), "doc".to_string())]);
        let source = AccessibleSource {
            actor: "a".into(),
            inspector: "i".into(),
            path: Vec::new(),
        };
        let mut doc = page(vec![leaf("button", "Shadow", ".btn", &[])]);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);

        annotate(
            &mut ff,
            "ctx-active",
            &document_ids,
            &mut doc,
            &source,
            "tab",
            deadline,
        )
        .await
        .unwrap();

        assert_eq!(doc["abSid"], "doc");
        assert_eq!(doc["children"][0]["abSid"], "closed-btn");
        assert_eq!(doc["children"][0]["abShadow"], true);
        let calls = calls.lock().unwrap();
        let resolved = calls
            .iter()
            .find(|call| call["functionDeclaration"] == RESOLVE_JS)
            .unwrap();
        assert_eq!(
            resolved["arguments"][1]["value"][0]["value"][1]["sharedId"],
            "sr-1"
        );
        let chained = calls
            .iter()
            .find(|call| call["functionDeclaration"] == RESOLVE_CHAIN_JS)
            .unwrap();
        assert_eq!(
            chained["arguments"][1]["value"][0]["value"][1]["sharedId"],
            "sr-1"
        );
    }

    /// `snapshot_node_index` must number nodes exactly like `ax_nodes_from_snapshot`, including
    /// unnamed nodes, text leaves, shadow roots and iframe subtrees; any drift makes a selector
    /// snapshot render the wrong subtree or fail with "No accessibility node found".
    #[test]
    fn snapshot_node_index_matches_ax_nodes_from_snapshot() {
        let tree = page(vec![
            json!({"role": "heading", "name": "Title", "level": "1", "children": []}),
            json!({"role": "generic", "name": "", "children": [
                json!({"role": "text leaf", "name": "Body text", "children": []}),
                json!({"role": "button", "name": "", "states": ["focusable"], "children": []}),
                json!({"role": "generic", "name": "", "children": [
                    json!({"role": "generic", "name": "", "shadow": true, "children": [
                        json!({"role": "text leaf", "name": "in shadow", "children": []})
                    ]})
                ]}),
            ]}),
            json!({"role": "internal frame", "name": "", "children": [
                json!({"role": "button", "name": "Framed", "children": []})
            ]}),
            json!({"role": "list", "name": "", "children": [
                json!({"role": "listitem", "name": "", "children": [
                    json!({"role": "link", "name": "One", "children": []})
                ]})
            ]}),
        ]);
        let mut next = 0_i64;
        let nodes = ax_nodes_from_snapshot(&tree, &mut |_| {
            next += 1;
            Some(next)
        });

        fn preorder<'a>(node: &'a Value, out: &mut Vec<&'a Value>) {
            out.push(node);
            for child in node["children"].as_array().into_iter().flatten() {
                preorder(child, out);
            }
        }
        let mut ordered = Vec::new();
        preorder(&tree, &mut ordered);
        assert_eq!(
            ordered.len(),
            nodes.len(),
            "every captured node becomes one AX node"
        );

        for (index, node) in ordered.iter().enumerate() {
            assert_eq!(nodes[index].node_id, index.to_string());
            assert_eq!(nodes[index].backend_d_o_m_node_id, Some(index as i64 + 1));
            assert_eq!(
                snapshot_node_index(&tree, node),
                Some(index),
                "node {index} ({}) must keep its pre-order position",
                node["role"]
            );
        }
        assert_eq!(
            snapshot_node_index(&tree, &json!({"role": "button", "name": "Elsewhere"})),
            None,
            "a node outside the capture has no index"
        );
    }
}
