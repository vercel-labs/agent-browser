use std::collections::{HashMap, VecDeque};

use serde_json::Value;

use super::cdp::client::CdpClient;
use super::cdp::types::*;
use super::click_point::{
    overlay_hit_press_handlers, place_label_in_dispatch_viewport, place_with_relation, ClickPoint,
    Delivery, PressHandlers, Relation,
};
use super::dom_walk::DOM_ACCESS_JS;

const BFCACHE_LRU_CAPACITY: usize = 6;

#[derive(Debug, Clone)]
pub struct RefEntry {
    pub backend_node_id: Option<i64>,
    pub role: String,
    pub name: String,
    pub nth: Option<usize>,
    pub selector: Option<String>,
    pub frame_id: Option<String>,
    allow_role_fallback: bool,
    loader_id: Option<String>,
}

#[derive(Clone)]
struct DocumentRefs {
    loader: String,
    refs: HashMap<i64, String>,
}

#[derive(Clone)]
struct CachedDocument {
    main_frame_id: Option<String>,
    main_loader: String,
    map: HashMap<String, RefEntry>,
    documents: HashMap<Option<String>, DocumentRefs>,
}

#[derive(Clone, Default)]
struct PageHistory {
    main_frames: HashMap<String, String>,
    bfcache: HashMap<String, VecDeque<CachedDocument>>,
    active_page: Option<String>,
}

#[derive(Clone)]
pub struct RefMap {
    map: HashMap<String, RefEntry>,
    documents: HashMap<(String, Option<String>), DocumentRefs>,
    history: Box<PageHistory>,
    next_ref: usize,
}

impl RefMap {
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
            documents: HashMap::new(),
            history: Box::default(),
            next_ref: 1,
        }
    }

    pub fn add(
        &mut self,
        ref_id: String,
        backend_node_id: Option<i64>,
        role: &str,
        name: &str,
        nth: Option<usize>,
    ) {
        self.add_with_frame(ref_id, backend_node_id, role, name, nth, None);
    }

    pub fn add_with_frame(
        &mut self,
        ref_id: String,
        backend_node_id: Option<i64>,
        role: &str,
        name: &str,
        nth: Option<usize>,
        frame_id: Option<&str>,
    ) {
        self.map.insert(
            ref_id,
            RefEntry {
                backend_node_id,
                role: role.to_string(),
                name: name.to_string(),
                nth,
                selector: None,
                frame_id: frame_id.map(str::to_string),
                allow_role_fallback: true,
                loader_id: None,
            },
        );
    }

    /// Add a ref that must keep resolving to this exact backend node.
    pub fn add_exact_backend_node(&mut self, ref_id: String, backend_node_id: i64) {
        self.add_exact_backend_node_in_frame(ref_id, backend_node_id, None);
    }

    /// Add a ref that must keep resolving to this exact backend node in `frame_id`.
    pub fn add_exact_backend_node_in_frame(
        &mut self,
        ref_id: String,
        backend_node_id: i64,
        frame_id: Option<&str>,
    ) {
        self.map.insert(
            ref_id,
            RefEntry {
                backend_node_id: Some(backend_node_id),
                role: String::new(),
                name: String::new(),
                nth: None,
                selector: None,
                frame_id: frame_id.map(str::to_string),
                allow_role_fallback: false,
                loader_id: None,
            },
        );
    }

    /// Bind a ref to the document currently recorded for its page and frame.
    pub fn bind_recorded_document(
        &mut self,
        ref_id: &str,
        page_session: &str,
        frame: Option<&str>,
    ) {
        let loader = self
            .recorded_loader(page_session, frame)
            .map(str::to_string);
        if let Some(entry) = self.map.get_mut(ref_id) {
            entry.loader_id = loader;
        }
    }

    /// Bind a ref to a document observed when the ref was created.
    pub fn bind_document(&mut self, ref_id: &str, loader: &str) {
        if let Some(entry) = self.map.get_mut(ref_id) {
            entry.loader_id = Some(loader.to_string());
        }
    }

    pub fn get(&self, ref_id: &str) -> Option<&RefEntry> {
        self.map.get(ref_id)
    }

    pub fn resolve_entry(&self, page_session: &str, ref_id: &str) -> Result<&RefEntry, String> {
        if let Some(entry) = self.map.get(ref_id) {
            return Ok(entry);
        }
        if self
            .history
            .bfcache
            .get(page_session)
            .is_some_and(|cached| {
                cached
                    .iter()
                    .any(|document| document.map.contains_key(ref_id))
            })
        {
            return Err(stale_document_error(ref_id));
        }
        Err(format!("Unknown ref: {ref_id}"))
    }

    pub fn entries_sorted(&self) -> Vec<(String, RefEntry)> {
        let mut entries = self
            .map
            .iter()
            .map(|(ref_id, entry)| (ref_id.clone(), entry.clone()))
            .collect::<Vec<_>>();

        entries.sort_by_key(|(ref_id, _)| {
            ref_id
                .strip_prefix('e')
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(usize::MAX)
        });

        entries
    }

    pub fn ref_ids(&self) -> std::collections::HashSet<String> {
        self.map.keys().cloned().collect()
    }

    pub fn remove(&mut self, ref_id: &str) {
        self.map.remove(ref_id);
    }

    pub fn begin_snapshot(&mut self) {
        self.map.clear();
    }

    /// Start a replacement map while preserving durable identities and the ref counter.
    pub fn for_snapshot(&self) -> Self {
        Self {
            map: HashMap::new(),
            documents: self.documents.clone(),
            history: self.history.clone(),
            next_ref: self.next_ref,
        }
    }

    pub fn commit_snapshot(&mut self, mut staged: Self, page_session: &str) {
        if self.has_active_refs(page_session) {
            if let Some(old_loader) = self.recorded_loader(page_session, None) {
                if Some(old_loader) != staged.recorded_loader(page_session, None) {
                    self.archive_document_into(page_session, &mut staged.history.bfcache);
                }
            }
        }
        staged.history.active_page = Some(page_session.to_string());
        *self = staged;
    }

    /// Observe the loader behind a page and frame, discarding refs when it changes.
    pub fn observe_document(
        &mut self,
        page_session: &str,
        frame: Option<&str>,
        loader: Option<&str>,
    ) -> bool {
        if frame.is_none() {
            self.history.active_page = Some(page_session.to_string());
        }
        let key = (page_session.to_string(), frame.map(str::to_string));
        let Some(loader) = loader.filter(|id| !id.is_empty()) else {
            self.invalidate_frame(page_session, frame);
            return false;
        };
        let changed = self
            .documents
            .get(&key)
            .is_none_or(|document| document.loader != loader);
        if changed {
            if frame.is_none() {
                self.documents
                    .retain(|(entry_page, _), _| entry_page != page_session);
            }
            self.documents.insert(
                key,
                DocumentRefs {
                    loader: loader.to_string(),
                    refs: HashMap::new(),
                },
            );
        }
        true
    }

    fn invalidate_frame(&mut self, page_session: &str, frame: Option<&str>) {
        if frame.is_none() {
            self.documents
                .retain(|(entry_page, _), _| entry_page != page_session);
        } else {
            self.documents
                .remove(&(page_session.to_string(), frame.map(str::to_string)));
        }
    }

    fn recorded_loader(&self, page_session: &str, frame: Option<&str>) -> Option<&str> {
        self.documents
            .get(&(page_session.to_string(), frame.map(str::to_string)))
            .map(|document| document.loader.as_str())
    }

    pub fn set_main_frame(&mut self, page_session: &str, frame_id: &str) {
        if !frame_id.is_empty() {
            self.history
                .main_frames
                .insert(page_session.to_string(), frame_id.to_string());
        }
    }

    pub fn main_frame(&self, page_session: &str) -> Option<&str> {
        self.history
            .main_frames
            .get(page_session)
            .map(String::as_str)
    }

    pub fn durable_ref(
        &self,
        page_session: &str,
        frame: Option<&str>,
        backend_node_id: i64,
    ) -> Option<&str> {
        self.documents
            .get(&(page_session.to_string(), frame.map(str::to_string)))?
            .refs
            .get(&backend_node_id)
            .map(String::as_str)
    }

    pub fn remember_durable_ref(
        &mut self,
        page_session: &str,
        frame: Option<&str>,
        backend_node_id: i64,
        ref_id: &str,
    ) {
        if let Some(document) = self
            .documents
            .get_mut(&(page_session.to_string(), frame.map(str::to_string)))
        {
            document.refs.insert(backend_node_id, ref_id.to_string());
        }
    }

    /// Drops durable refs whose node id no longer resolves, keeping the ref counter.
    pub fn retain_durable_refs(
        &mut self,
        page_session: &str,
        frame: Option<&str>,
        keep: impl Fn(i64) -> bool,
    ) {
        if let Some(document) = self
            .documents
            .get_mut(&(page_session.to_string(), frame.map(str::to_string)))
        {
            document.refs.retain(|id, _| keep(*id));
        }
    }

    fn archive_document_into(
        &self,
        page_session: &str,
        bfcache: &mut HashMap<String, VecDeque<CachedDocument>>,
    ) {
        if !self.has_active_refs(page_session) {
            return;
        }
        let Some(main_loader) = self.recorded_loader(page_session, None) else {
            return;
        };
        let cached = CachedDocument {
            main_frame_id: self.history.main_frames.get(page_session).cloned(),
            main_loader: main_loader.to_string(),
            map: self.map.clone(),
            documents: self
                .documents
                .iter()
                .filter(|((page, _), _)| page == page_session)
                .map(|((_, frame), document)| (frame.clone(), document.clone()))
                .collect(),
        };
        let entries = bfcache.entry(page_session.to_string()).or_default();
        entries.retain(|entry| entry.main_loader != cached.main_loader);
        entries.push_back(cached);
        while entries.len() > BFCACHE_LRU_CAPACITY {
            entries.pop_front();
        }
    }

    fn archive_document(&mut self, page_session: &str) {
        let mut bfcache = std::mem::take(&mut self.history.bfcache);
        self.archive_document_into(page_session, &mut bfcache);
        self.history.bfcache = bfcache;
    }

    pub fn on_frame_navigated(
        &mut self,
        page_session: &str,
        frame_id: &str,
        loader_id: &str,
        is_bfcache_restore: bool,
    ) -> bool {
        if self.has_active_refs(page_session)
            && self.recorded_loader(page_session, None) == Some(loader_id)
        {
            if is_bfcache_restore {
                for entry in self.map.values_mut() {
                    entry.allow_role_fallback = false;
                }
            }
            self.set_main_frame(page_session, frame_id);
            return true;
        }
        self.archive_document(page_session);
        if self.history.active_page.as_deref() == Some(page_session) {
            self.map.clear();
            self.history.active_page = None;
        }
        self.documents
            .retain(|(entry_page, _), _| entry_page != page_session);
        self.set_main_frame(page_session, frame_id);
        if self
            .history
            .active_page
            .as_deref()
            .is_some_and(|page| page != page_session)
        {
            return false;
        }
        if is_bfcache_restore {
            if let Some(entries) = self.history.bfcache.get_mut(page_session) {
                if let Some(index) = entries.iter().position(|cached| {
                    cached.main_loader == loader_id
                        && cached
                            .main_frame_id
                            .as_deref()
                            .is_none_or(|id| id == frame_id)
                }) {
                    let mut cached = entries.remove(index).unwrap();
                    for entry in cached.map.values_mut() {
                        entry.allow_role_fallback = false;
                    }
                    self.map = cached.map;
                    for (frame, document) in cached.documents {
                        self.documents
                            .insert((page_session.to_string(), frame), document);
                    }
                    self.history.active_page = Some(page_session.to_string());
                    return !self.map.is_empty();
                }
            }
        }
        false
    }

    pub fn on_page_leave(&mut self, page_session: &str) {
        self.archive_document(page_session);
        if self.history.active_page.is_none()
            || self.history.active_page.as_deref() == Some(page_session)
        {
            self.map.clear();
            self.history.active_page = None;
        }
        self.documents
            .retain(|(entry_page, _), _| entry_page != page_session);
    }

    pub fn on_page_closed(&mut self, page_session: &str) {
        self.history.bfcache.remove(page_session);
        self.history.main_frames.remove(page_session);
        self.documents
            .retain(|(entry_page, _), _| entry_page != page_session);
        if self.history.active_page.is_none()
            || self.history.active_page.as_deref() == Some(page_session)
        {
            self.map.clear();
            self.history.active_page = None;
        }
    }

    /// Retire the document identities and frame history a page session owned.
    /// Unlike [`Self::on_page_closed`], the shared ref table is cleared only
    /// when that page owned it, so closing a background tab keeps the active
    /// tab's snapshot usable.
    pub fn forget_page(&mut self, page_session: &str) {
        self.history.bfcache.remove(page_session);
        self.history.main_frames.remove(page_session);
        self.documents
            .retain(|(entry_page, _), _| entry_page != page_session);
        if self.history.active_page.as_deref() == Some(page_session) {
            self.map.clear();
            self.history.active_page = None;
        }
    }

    pub fn has_active_refs(&self, page_session: &str) -> bool {
        self.history.active_page.as_deref() == Some(page_session) && !self.map.is_empty()
    }

    pub fn is_active_document(&self, page_session: &str, loader_id: &str) -> bool {
        self.has_active_refs(page_session)
            && self.recorded_loader(page_session, None) == Some(loader_id)
    }

    pub fn invalidate_page(&mut self, page_session: &str) {
        if let Some(active_loader) = self.recorded_loader(page_session, None).map(str::to_string) {
            if let Some(entries) = self.history.bfcache.get_mut(page_session) {
                entries.retain(|entry| entry.main_loader != active_loader);
            }
        }
        self.documents
            .retain(|(entry_page, _), _| entry_page != page_session);
        if self.history.active_page.is_none()
            || self.history.active_page.as_deref() == Some(page_session)
        {
            self.map.clear();
            self.history.active_page = None;
        }
    }

    /// Drop all document identities while preserving the monotonic ref counter.
    pub fn invalidate_all_documents(&mut self) {
        self.documents.clear();
        self.map.clear();
        self.history.bfcache.clear();
        self.history.main_frames.clear();
        self.history.active_page = None;
    }

    pub fn next_ref_num(&self) -> usize {
        self.next_ref
    }

    pub fn set_next_ref_num(&mut self, n: usize) {
        self.next_ref = n;
    }
}

pub fn parse_ref(input: &str) -> Option<String> {
    let trimmed = input.trim();

    if let Some(stripped) = trimmed.strip_prefix('@') {
        if stripped.starts_with('e') && stripped[1..].chars().all(|c| c.is_ascii_digit()) {
            return Some(stripped.to_string());
        }
    }

    if let Some(stripped) = trimmed.strip_prefix("ref=") {
        if stripped.starts_with('e') && stripped[1..].chars().all(|c| c.is_ascii_digit()) {
            return Some(stripped.to_string());
        }
    }

    if trimmed.starts_with('e')
        && trimmed.len() > 1
        && trimmed[1..].chars().all(|c| c.is_ascii_digit())
    {
        return Some(trimmed.to_string());
    }

    None
}

/// Mirror of DaemonState.active_frame_id, refreshed before every command
/// (commands are serialized by the daemon's state lock, so this cannot
/// race). It lets CSS-selector resolution honor `frame <sel>` without
/// threading a parameter through every interaction signature; snapshot refs
/// already carry their frame through the ref map.
static ACTIVE_FRAME: std::sync::OnceLock<std::sync::Mutex<Option<String>>> =
    std::sync::OnceLock::new();

pub fn set_active_frame(frame_id: Option<&str>) {
    *ACTIVE_FRAME
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap() = frame_id.map(String::from);
}

fn active_frame() -> Option<String> {
    ACTIVE_FRAME.get().and_then(|m| m.lock().unwrap().clone())
}

/// Create an isolated execution world for `frame_id` on `session_id`.
/// Works for both same-origin and same-site cross-origin in-process frames
/// without relying on `contentDocument`.
pub(super) async fn create_frame_isolated_world(
    client: &CdpClient,
    session_id: &str,
    frame_id: &str,
) -> Result<i64, String> {
    let result = client
        .send_command(
            "Page.createIsolatedWorld",
            Some(serde_json::json!({
                "frameId": frame_id,
                "worldName": "agent-browser-frame",
                "grantUniveralAccess": false,
            })),
            Some(session_id),
        )
        .await?;
    result
        .get("executionContextId")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| format!("Could not create isolated world for frame {}", frame_id))
}

/// Find the CDP session that owns `frame_id` within the active tab's frame tree.
/// Rejects frames belonging to background tabs even if their OOPIF sessions are
/// retained in `iframe_sessions`.
pub(super) async fn find_frame_host_session(
    client: &CdpClient,
    top_session: &str,
    frame_id: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<String, String> {
    let active = super::a11y::active_frame_sessions(client, top_session, iframe_sessions).await?;
    active
        .get(frame_id)
        .cloned()
        .ok_or_else(|| format!("Frame {} not found in active tab", frame_id))
}

/// Find a selector inside a same-process iframe (same-origin or same-site
/// cross-origin) and return its click point in the host session's viewport,
/// verified with the receiver checks in `click_point`.
async fn resolve_center_in_same_process_frame(
    client: &CdpClient,
    host_session: &str,
    frame_id: &str,
    selector: &str,
    require_actionable: bool,
    allow_overlay: bool,
) -> Result<PlacedClickPoint, String> {
    let object_id =
        resolve_object_in_same_process_frame(client, host_session, frame_id, selector).await?;

    let result = async {
        let describe: Value = client
            .send_command(
                "DOM.describeNode",
                Some(serde_json::json!({ "objectId": object_id, "depth": 0 })),
                Some(host_session),
            )
            .await?;
        let backend_node_id = describe
            .pointer("/node/backendNodeId")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| format!("Element not found in the selected frame: {}", selector))?;

        placed_node_click_point(
            client,
            host_session,
            Some(frame_id),
            backend_node_id,
            &object_id,
            selector,
            require_actionable,
            Relation::Element,
            allow_overlay,
        )
        .await?
        .ok_or_else(|| format!("Element not found in the selected frame: {}", selector))
    }
    .await;

    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(serde_json::json!({ "objectId": object_id })),
            Some(host_session),
        )
        .await;

    result
}

async fn extract_object_id_checking_exception(
    client: &CdpClient,
    session_id: &str,
    result: &Value,
) -> Result<Option<String>, String> {
    let object_id = result
        .pointer("/result/objectId")
        .and_then(|v| v.as_str())
        .map(String::from);
    if let Some(details) = result.get("exceptionDetails") {
        if let Some(oid) = object_id {
            let _ = client
                .send_command(
                    "Runtime.releaseObject",
                    Some(serde_json::json!({ "objectId": oid })),
                    Some(session_id),
                )
                .await;
        }
        let msg = details
            .pointer("/exception/description")
            .or_else(|| details.get("text"))
            .and_then(|v| v.as_str())
            .unwrap_or("selector lookup failed");
        return Err(format!("Evaluation error: {}", msg));
    }
    Ok(object_id)
}

/// Resolve a CSS/XPath selector to `(objectId, host_session)` in the active
/// frame (or top document when `active_frame_id` is `None`). Returns `Ok(None)`
/// only when the selector matches nothing; propagates CDP and evaluation errors.
pub(super) async fn query_selector_object_in_frame(
    client: &CdpClient,
    top_session: &str,
    active_frame_id: Option<&str>,
    selector: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<Option<(String, String)>, String> {
    let js = build_find_element_js(selector);
    let (host_session, context_id) = match active_frame_id {
        Some(fid) => {
            let host = find_frame_host_session(client, top_session, fid, iframe_sessions).await?;
            if iframe_sessions.get(fid).map(String::as_str) == Some(host.as_str()) {
                (host, None)
            } else {
                let ctx = create_frame_isolated_world(client, &host, fid).await?;
                (host, Some(ctx))
            }
        }
        None => (top_session.to_string(), None),
    };
    let mut params = serde_json::json!({
        "expression": js,
        "returnByValue": false,
        "awaitPromise": false,
    });
    if let Some(ctx) = context_id {
        params["contextId"] = serde_json::json!(ctx);
    }
    let result = client
        .send_command("Runtime.evaluate", Some(params), Some(&host_session))
        .await?;
    Ok(
        extract_object_id_checking_exception(client, &host_session, &result)
            .await?
            .map(|oid| (oid, host_session)),
    )
}

/// Find a selector inside a same-process iframe (same-origin or same-site
/// cross-origin) and return its object handle in `host_session`.
async fn resolve_object_in_same_process_frame(
    client: &CdpClient,
    host_session: &str,
    frame_id: &str,
    selector: &str,
) -> Result<String, String> {
    let ctx_id = create_frame_isolated_world(client, host_session, frame_id).await?;
    let js = build_find_element_js(selector);
    let result = client
        .send_command(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": js,
                "contextId": ctx_id,
                "returnByValue": false,
                "awaitPromise": false,
            })),
            Some(host_session),
        )
        .await?;
    extract_object_id_checking_exception(client, host_session, &result)
        .await?
        .ok_or_else(|| format!("Element not found in the selected frame: {}", selector))
}

const STALE_DOCUMENT_MARKER: &str = "is from a document that is no longer loaded";

fn stale_document_error(ref_id: &str) -> String {
    format!("Ref @{ref_id} {STALE_DOCUMENT_MARKER} (the page navigated or the frame was removed). Take a new snapshot and use a fresh ref.")
}

/// Reported when an action ran but the document it acted on was replaced
/// before its effect could be read back.
pub const STATE_NOT_VERIFIED: &str = "page navigated after the action; state not verified";

/// Whether an error says the document a ref points into is gone: the stale-ref
/// guard, or the browser reporting a destroyed context.
pub(crate) fn document_gone(error: &str) -> bool {
    error.contains(STALE_DOCUMENT_MARKER)
        || error.contains("Cannot find context with specified id")
        || error.contains("Inspected target navigated or closed")
        || error.contains("Execution context was destroyed")
}

/// Fail a ref whose document has been replaced since it was issued: the page
/// navigated (a click, script or redirect), or the iframe it lives in did.
/// Same-document changes keep the loader, so their refs stay valid.
pub(super) async fn ensure_ref_document_current(
    client: &CdpClient,
    session_id: &str,
    ref_id: &str,
    entry: &RefEntry,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(), String> {
    let frame = entry.frame_id.as_deref();
    let Some(issued_loader) = entry.loader_id.as_deref() else {
        return Ok(());
    };
    let stale = || stale_document_error(ref_id);
    let effective_session_id = match frame {
        Some(fid) => find_frame_host_session(client, session_id, fid, iframe_sessions)
            .await
            .map_err(|_| stale())?,
        None => session_id.to_string(),
    };
    let Ok(tree) = client
        .send_command_no_params("Page.getFrameTree", Some(effective_session_id.as_str()))
        .await
    else {
        return Ok(());
    };
    // A document was recorded, so one that can no longer be read (frame gone,
    // loader missing) is not the document the ref was issued in.
    match super::snapshot::frame_loader(&tree["frameTree"], frame) {
        Some(current) if current == issued_loader => Ok(()),
        _ => Err(stale()),
    }
}

/// Loader of the document currently shown in a frame.
pub(super) async fn current_document(
    client: &CdpClient,
    session_id: &str,
    frame: Option<&str>,
    iframe_sessions: &HashMap<String, String>,
) -> Option<String> {
    let effective_session_id = match frame {
        Some(fid) => find_frame_host_session(client, session_id, fid, iframe_sessions)
            .await
            .ok()?,
        None => session_id.to_string(),
    };
    let tree = client
        .send_command_no_params("Page.getFrameTree", Some(effective_session_id.as_str()))
        .await
        .ok()?;
    let loader = super::snapshot::frame_loader(&tree["frameTree"], frame)?;
    Some(loader.to_string())
}

#[allow(clippy::too_many_arguments)]
async fn resolve_ref_center(
    client: &CdpClient,
    session_id: &str,
    entry: &RefEntry,
    ref_id: &str,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
    require_actionable: bool,
    allow_overlay: bool,
) -> Result<ElementPress, String> {
    let effective_session_id = match entry.frame_id.as_deref() {
        Some(fid) => find_frame_host_session(client, session_id, fid, iframe_sessions).await?,
        None => session_id.to_string(),
    };
    let effective_session_id = effective_session_id.as_str();
    let frame_id = entry.frame_id.clone();
    let press = |placed: PlacedClickPoint| ElementPress {
        point: placed.point,
        session: effective_session_id.to_string(),
        delivery: placed.delivery,
        cover: placed.cover,
        backend_node_id: placed.backend_node_id,
        frame_id: frame_id.clone(),
    };

    // Try cached backend_node_id first (fast path)
    if let Some(backend_node_id) = entry.backend_node_id {
        if let Some(object_id) =
            resolve_node_object_id(client, effective_session_id, backend_node_id).await
        {
            if let Some(placed) = placed_node_click_point(
                client,
                effective_session_id,
                entry.frame_id.as_deref(),
                backend_node_id,
                &object_id,
                selector_or_ref,
                require_actionable,
                Relation::Element,
                allow_overlay,
            )
            .await?
            {
                return Ok(press(placed));
            }
        }
        // backend_node_id is stale; re-query the accessibility tree below
    }
    if !entry.allow_role_fallback {
        return Err(format!("Element ref {ref_id} is stale"));
    }

    // Fallback: re-query the accessibility tree to find a fresh node by role/name
    let fresh_id = find_node_id_by_role_name(
        client,
        session_id,
        &entry.role,
        &entry.name,
        entry.nth,
        entry.frame_id.as_deref(),
        iframe_sessions,
    )
    .await?;
    let object_id = resolve_node_object_id(client, effective_session_id, fresh_id)
        .await
        .ok_or_else(|| format!("Element not found: {}", selector_or_ref))?;
    let placed = placed_node_click_point(
        client,
        effective_session_id,
        entry.frame_id.as_deref(),
        fresh_id,
        &object_id,
        selector_or_ref,
        require_actionable,
        Relation::Element,
        allow_overlay,
    )
    .await?
    .ok_or_else(|| format!("Element not found: {}", selector_or_ref))?;
    Ok(press(placed))
}

/// Where a press on an element goes, and how the browser delivers it there.
pub struct ElementPress {
    pub point: ClickPoint,
    pub session: String,
    pub delivery: Delivery,
    /// The face covering the point, when only the keyboard can reach it.
    pub cover: Option<String>,
    /// The node the press is meant for, so a keyboard activation focuses it.
    pub backend_node_id: i64,
    /// The element's own frame; `None` means the session's root frame.
    pub frame_id: Option<String>,
}

/// Resolves where a press on `selector_or_ref` goes. `allow_overlay` lets a
/// plain left click pass an overlay link to the element's own destination;
/// every other caller keeps refusing a covered element.
pub async fn resolve_element_center(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
    require_actionable: bool,
    allow_overlay: bool,
) -> Result<ElementPress, String> {
    if let Some(ref_id) = parse_ref(selector_or_ref) {
        let entry = ref_map.resolve_entry(session_id, &ref_id)?;
        ensure_ref_document_current(client, session_id, &ref_id, entry, iframe_sessions).await?;
        let point = resolve_ref_center(
            client,
            session_id,
            entry,
            &ref_id,
            selector_or_ref,
            iframe_sessions,
            require_actionable,
            allow_overlay,
        )
        .await;
        // A document replaced during resolution explains a failure here and
        // would have been re-queried by the fallback on success.
        ensure_ref_document_current(client, session_id, &ref_id, entry, iframe_sessions).await?;
        return point;
    }

    // CSS selector: honor an active `frame <sel>` selection.
    if let Some(frame_id) = active_frame() {
        let host_session =
            find_frame_host_session(client, session_id, &frame_id, iframe_sessions).await?;
        // Cross-process iframe: its dedicated session's main frame IS the
        // iframe, so plain document-rooted resolution works there.
        if iframe_sessions.get(&frame_id).map(String::as_str) == Some(host_session.as_str()) {
            let placed = resolve_by_selector(
                client,
                &host_session,
                selector_or_ref,
                require_actionable,
                allow_overlay,
            )
            .await?;
            return Ok(ElementPress {
                point: placed.point,
                session: host_session,
                delivery: placed.delivery,
                cover: placed.cover,
                backend_node_id: placed.backend_node_id,
                frame_id: None,
            });
        }
        let placed = resolve_center_in_same_process_frame(
            client,
            &host_session,
            &frame_id,
            selector_or_ref,
            require_actionable,
            allow_overlay,
        )
        .await?;
        return Ok(ElementPress {
            point: placed.point,
            session: host_session,
            delivery: placed.delivery,
            cover: placed.cover,
            backend_node_id: placed.backend_node_id,
            frame_id: Some(frame_id),
        });
    }
    let placed = resolve_by_selector(
        client,
        session_id,
        selector_or_ref,
        require_actionable,
        allow_overlay,
    )
    .await?;
    Ok(ElementPress {
        point: placed.point,
        session: session_id.to_string(),
        delivery: placed.delivery,
        cover: placed.cover,
        backend_node_id: placed.backend_node_id,
        frame_id: None,
    })
}

/// Origin of a CDP session's viewport in the recorded page's CSS coordinates.
/// Input sent to an OOPIF is local to that session; cursor history is page-local.
/// Walk owner sessions for nested OOPIFs. Content quads include iframe borders
/// and scrolling in the owning viewport.
pub async fn session_viewport_offset(
    client: &CdpClient,
    page_session: &str,
    target_session: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(f64, f64), String> {
    let mut current = target_session.to_string();
    let mut offset = (0.0, 0.0);
    for _ in 0..=iframe_sessions.len() {
        if current == page_session {
            return Ok(offset);
        }
        let frame = iframe_sessions
            .iter()
            .find(|(_, session)| **session == current)
            .map(|(frame, _)| frame)
            .ok_or("Cannot locate recording cursor frame")?;
        let mut owner = None;
        for candidate in
            std::iter::once(page_session).chain(iframe_sessions.values().map(String::as_str))
        {
            if candidate == current {
                continue;
            }
            let Ok(node) = client
                .send_command(
                    "DOM.getFrameOwner",
                    Some(serde_json::json!({"frameId": frame})),
                    Some(candidate),
                )
                .await
            else {
                continue;
            };
            let Some(backend_id) = node["backendNodeId"].as_i64() else {
                continue;
            };
            let model = client
                .send_command(
                    "DOM.getBoxModel",
                    Some(serde_json::json!({"backendNodeId": backend_id})),
                    Some(candidate),
                )
                .await?;
            let quad = model
                .pointer("/model/content")
                .and_then(Value::as_array)
                .ok_or("Cannot locate recording cursor frame bounds")?;
            let x = quad
                .first()
                .and_then(Value::as_f64)
                .ok_or("Missing frame content x")?;
            let y = quad
                .get(1)
                .and_then(Value::as_f64)
                .ok_or("Missing frame content y")?;
            offset.0 += x;
            offset.1 += y;
            owner = Some(candidate.to_string());
            break;
        }
        current = owner.ok_or("Cannot locate recording cursor frame owner")?;
    }
    Err("Cyclic recording cursor frame ownership".to_string())
}

/// Resolve a backend node id to an object handle, or None when the node is
/// gone so the caller can fall back to the accessibility tree.
async fn resolve_node_object_id(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
) -> Option<String> {
    let resolved: DomResolveNodeResult = client
        .send_command_typed(
            "DOM.resolveNode",
            &DomResolveNodeParams {
                backend_node_id: Some(backend_node_id),
                node_id: None,
                object_group: Some("agent-browser".to_string()),
            },
            Some(session_id),
        )
        .await
        .ok()?;
    resolved.object.object_id
}

/// Press point for a resolved node: scroll it in, wait for the page to settle,
/// and report why the point cannot be pressed before input is dispatched.
async fn node_click_point(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
    target: &str,
    require_actionable: bool,
) -> Result<Option<ClickPoint>, String> {
    let click_point = click_point_js();
    let actionability = actionability_js();
    let function = format!(
        r#"async function() {{
            {DOM_ACCESS_JS}
            if (!get(this, 'isConnected')) return {{ connected: false }};
            const doc = get(this, 'ownerDocument') || document;
            const clickPoint = {click_point};
            const point = await clickPoint(this, doc);
            const notActionable = {actionability};
            return {{ connected: true, x: point.x, y: point.y, reason: notActionable(this, point.inView) }};
        }}"#,
    );
    let result = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": object_id,
                "functionDeclaration": function,
                "returnByValue": true,
                "awaitPromise": true,
            })),
            Some(session_id),
        )
        .await?;
    let value = result.get("result").and_then(|r| r.get("value"));
    if value
        .and_then(|v| v.get("connected"))
        .and_then(|v| v.as_bool())
        == Some(false)
    {
        return Ok(None);
    }
    if require_actionable {
        if let Some(reason) = value.and_then(|v| v.get("reason")).and_then(|v| v.as_str()) {
            return Err(not_actionable_error(target, reason));
        }
    }
    match (
        value.and_then(|v| v.get("x")).and_then(|v| v.as_f64()),
        value.and_then(|v| v.get("y")).and_then(|v| v.as_f64()),
    ) {
        (Some(x), Some(y)) => Ok(Some(ClickPoint { x, y })),
        _ => Err(format!("Element not found: {}", target)),
    }
}

/// A press point and how the browser would deliver it there: to the element
/// itself, through a label, or only through the keyboard when the control's own
/// drawn face covers the point.
pub(crate) struct PlacedClickPoint {
    pub point: ClickPoint,
    pub delivery: Delivery,
    /// The face covering the point, when only the keyboard can reach it.
    pub cover: Option<String>,
    /// The node the press is meant for, so a keyboard activation focuses it.
    pub backend_node_id: i64,
}

/// The press point for a resolved node, placed in `session_id`'s viewport.
/// `None` means the node is gone from the page. A native checkbox or radio is
/// held to the strict form relation (never a wrapper that only shares a label),
/// and a zero-area or clipped one is pressed through its associated label
/// instead; that point is validated against this same node.
#[allow(clippy::too_many_arguments)]
async fn placed_node_click_point(
    client: &CdpClient,
    session_id: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    object_id: &str,
    target: &str,
    require_actionable: bool,
    relation: Relation,
    allow_overlay: bool,
) -> Result<Option<PlacedClickPoint>, String> {
    let relation = match relation {
        Relation::Element
            if require_actionable
                && is_native_check_control(client, session_id, object_id).await =>
        {
            Relation::FormControl
        }
        relation => relation,
    };
    let mut point =
        match node_click_point(client, session_id, object_id, target, require_actionable).await {
            Ok(Some(point)) => point,
            Ok(None) => return Ok(None),
            Err(error) if require_actionable => {
                return label_geometry_point(
                    client,
                    session_id,
                    frame_id,
                    backend_node_id,
                    object_id,
                    target,
                    error,
                )
                .await
                .map(|point| {
                    Some(PlacedClickPoint {
                        point,
                        delivery: Delivery::Label,
                        cover: None,
                        backend_node_id,
                    })
                });
            }
            Err(error) => return Err(error),
        };
    match place_with_relation(
        client,
        session_id,
        frame_id,
        backend_node_id,
        &mut point,
        target,
        relation,
        allow_overlay,
    )
    .await
    {
        Ok(placed) => Ok(Some(PlacedClickPoint {
            point,
            delivery: placed.delivery,
            cover: placed.cover,
            backend_node_id,
        })),
        Err(error) if require_actionable => label_geometry_point(
            client,
            session_id,
            frame_id,
            backend_node_id,
            object_id,
            target,
            error,
        )
        .await
        .map(|point| {
            Some(PlacedClickPoint {
                point,
                delivery: Delivery::Label,
                cover: None,
                backend_node_id,
            })
        }),
        Err(error) => Err(error),
    }
}

/// Whether the resolved node is a native checkbox or radio, whose presses only
/// the strict form relation may accept.
async fn is_native_check_control(client: &CdpClient, session_id: &str, object_id: &str) -> bool {
    client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": object_id,
                "functionDeclaration": NATIVE_CHECK_CONTROL_JS,
                "returnByValue": true,
                "awaitPromise": false,
            })),
            Some(session_id),
        )
        .await
        .ok()
        .and_then(|result| result.pointer("/result/value").and_then(Value::as_bool))
        .unwrap_or(false)
}

const NATIVE_CHECK_CONTROL_JS: &str = "function() { return Boolean(this && this.nodeType === 1 && this.localName === 'input' && (this.type === 'checkbox' || this.type === 'radio')); }";

/// A zero-area or clipped native checkbox or radio is pressed through its
/// associated label's geometry, and the browser must still deliver the press to
/// the control. `original` is the refusal this replaces when the element is not
/// such a control.
#[allow(clippy::too_many_arguments)]
async fn label_geometry_point(
    client: &CdpClient,
    session_id: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    object_id: &str,
    target: &str,
    original: String,
) -> Result<ClickPoint, String> {
    match hidden_control_label_point(
        client,
        session_id,
        frame_id,
        backend_node_id,
        object_id,
        target,
    )
    .await
    {
        Ok(Some(point)) => Ok(point),
        Ok(None) => Err(original),
        Err(error) => Err(error),
    }
}

/// Press point on the associated label of a hidden native checkbox or radio, or
/// `None` when `object_id` is not one (or has no usable label). `backend_node_id`
/// is the control's own node, so the label can only ever supply geometry. The
/// label candidate is scrolled into view and the point is accepted only when the
/// browser would deliver the press to the control.
pub(crate) async fn hidden_control_label_point(
    client: &CdpClient,
    session_id: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    object_id: &str,
    target: &str,
) -> Result<Option<ClickPoint>, String> {
    let label = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": object_id,
                "functionDeclaration": HIDDEN_CONTROL_LABEL_JS,
                "returnByValue": false,
                "awaitPromise": true,
            })),
            Some(session_id),
        )
        .await?;
    let Some(label_object) = label
        .pointer("/result/objectId")
        .and_then(Value::as_str)
        .map(String::from)
    else {
        return Ok(None);
    };
    let result = async {
        let label_node = object_backend_node(client, session_id, &label_object).await?;
        place_label_in_dispatch_viewport(
            client,
            session_id,
            frame_id,
            backend_node_id,
            label_node,
            target,
        )
        .await
        .map(Some)
    }
    .await;
    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(serde_json::json!({ "objectId": label_object })),
            Some(session_id),
        )
        .await;
    result
}

/// The backend node id of a resolved object handle.
pub(super) async fn object_backend_node(
    client: &CdpClient,
    session_id: &str,
    object_id: &str,
) -> Result<i64, String> {
    let described = client
        .send_command(
            "DOM.describeNode",
            Some(serde_json::json!({ "objectId": object_id, "depth": 0 })),
            Some(session_id),
        )
        .await?;
    described
        .pointer("/node/backendNodeId")
        .and_then(Value::as_i64)
        .ok_or_else(|| "Element not found: the browser named no node".to_string())
}

/// Finds the label of a hidden native checkbox or radio: the first associated
/// `<label>` whose `control` is this input and that takes the pointer after
/// being scrolled into view the way a click scrolls (ancestor frames included,
/// then a double frame wait so the hit test reads current coordinates).
/// `sr-only` labels are skipped: their box is a 1px stub, so a press on it
/// would land on the wrapper instead of the control. A whole-box clip such as
/// `clip-path: inset(0)` still paints, so it does not disqualify a label.
/// `null` for anything else, so the caller keeps refusing.
const HIDDEN_CONTROL_LABEL_JS: &str = r#"async function() {
    const el = this;
    if (!el || el.nodeType !== 1 || el.localName !== 'input') return null;
    const type = (el.type || '').toLowerCase();
    if (type !== 'checkbox' && type !== 'radio') return null;
    if (el.disabled || (el.matches && el.matches(':disabled'))) return null;
    const rect = el.getBoundingClientRect();
    const zeroArea = rect.width === 0 || rect.height === 0;
    const style = getComputedStyle(el);
    const clippedBox = (boxStyle) =>
        (boxStyle.clip && boxStyle.clip !== 'auto' && boxStyle.clip !== 'none')
        || (boxStyle.clipPath && boxStyle.clipPath !== 'none');
    if (!zeroArea && !clippedBox(style)) return null;
    // Only a 1px stub is unpressedable: `clip-path: inset(0)` or a shaping
    // polygon still paints the whole box, so the label's own box decides.
    const stubBox = (box) => box.width <= 1 && box.height <= 1;
    const visible = (label) => {
        const box = label.getBoundingClientRect();
        if (!(box.width > 0 && box.height > 0) || stubBox(box)) return false;
        const labelStyle = getComputedStyle(label);
        return labelStyle.display !== 'none' && labelStyle.visibility !== 'hidden'
            && parseFloat(labelStyle.opacity) !== 0 && labelStyle.pointerEvents !== 'none';
    };
    const settle = async () => {
        await new Promise((resolve) => {
            requestAnimationFrame(() => requestAnimationFrame(resolve));
            setTimeout(resolve, 100);
        });
    };
    const scroll = (label) => {
        if (label.scrollIntoViewIfNeeded) label.scrollIntoViewIfNeeded(true);
        else if (label.scrollIntoView) label.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
        const doc = label.ownerDocument || document;
        let win = doc.defaultView || window;
        const frames = [];
        while (win && win.frameElement) {
            frames.push(win.frameElement);
            win = win.parent;
        }
        for (const frame of frames.reverse()) {
            if (frame.scrollIntoView) frame.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
        }
    };
    const labels = [];
    for (const label of (el.labels || [])) {
        if (!label || label.tagName !== 'LABEL' || label.control !== el) continue;
        labels.push(label);
    }
    for (const label of labels) {
        if (!visible(label)) continue;
        scroll(label);
        await settle();
        if (visible(label)) return label;
    }
    return null;
}"#;

async fn resolve_ref_object_id(
    client: &CdpClient,
    session_id: &str,
    entry: &RefEntry,
    ref_id: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(String, String), String> {
    let effective_session_id = match entry.frame_id.as_deref() {
        Some(fid) => find_frame_host_session(client, session_id, fid, iframe_sessions).await?,
        None => session_id.to_string(),
    };
    let effective_session_id = effective_session_id.as_str();

    // Try cached backend_node_id first (fast path)
    if let Some(backend_node_id) = entry.backend_node_id {
        let result: Result<DomResolveNodeResult, String> = client
            .send_command_typed(
                "DOM.resolveNode",
                &DomResolveNodeParams {
                    backend_node_id: Some(backend_node_id),
                    node_id: None,
                    object_group: Some("agent-browser".to_string()),
                },
                Some(effective_session_id),
            )
            .await;

        if let Ok(r) = result {
            if let Some(object_id) = r.object.object_id {
                if !is_detached(client, effective_session_id, &object_id).await {
                    return Ok((object_id, effective_session_id.to_string()));
                }
            }
        }
        // backend_node_id is stale; re-query the accessibility tree below
    }
    if !entry.allow_role_fallback {
        return Err(format!("Element ref {ref_id} is stale"));
    }

    // Fallback: re-query the accessibility tree to find a fresh node by role/name
    let fresh_id = find_node_id_by_role_name(
        client,
        session_id,
        &entry.role,
        &entry.name,
        entry.nth,
        entry.frame_id.as_deref(),
        iframe_sessions,
    )
    .await?;
    let result: DomResolveNodeResult = client
        .send_command_typed(
            "DOM.resolveNode",
            &DomResolveNodeParams {
                backend_node_id: Some(fresh_id),
                node_id: None,
                object_group: Some("agent-browser".to_string()),
            },
            Some(effective_session_id),
        )
        .await?;
    let object_id = result
        .object
        .object_id
        .ok_or_else(|| format!("No objectId for ref {}", ref_id))?;
    Ok((object_id, effective_session_id.to_string()))
}

pub async fn resolve_element_object_id(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(String, String), String> {
    if let Some(ref_id) = parse_ref(selector_or_ref) {
        let entry = ref_map.resolve_entry(session_id, &ref_id)?;
        ensure_ref_document_current(client, session_id, &ref_id, entry, iframe_sessions).await?;
        let object =
            resolve_ref_object_id(client, session_id, entry, &ref_id, iframe_sessions).await;
        ensure_ref_document_current(client, session_id, &ref_id, entry, iframe_sessions).await?;
        return object;
    }

    // Selector fallback (CSS or XPath): honor an active `frame <sel>` selection.
    if let Some(frame_id) = active_frame() {
        let host_session =
            find_frame_host_session(client, session_id, &frame_id, iframe_sessions).await?;
        if iframe_sessions.get(&frame_id).map(String::as_str) == Some(host_session.as_str()) {
            let js = build_find_element_js(selector_or_ref);
            let result: EvaluateResult = client
                .send_command_typed(
                    "Runtime.evaluate",
                    &EvaluateParams {
                        expression: js,
                        return_by_value: Some(false),
                        await_promise: Some(false),
                    },
                    Some(host_session.as_str()),
                )
                .await?;
            let object_id = result
                .result
                .object_id
                .ok_or_else(|| format!("Element not found: {}", selector_or_ref))?;
            return Ok((object_id, host_session));
        }
        let object_id =
            resolve_object_in_same_process_frame(client, &host_session, &frame_id, selector_or_ref)
                .await?;
        return Ok((object_id, host_session));
    }

    let js = build_find_element_js(selector_or_ref);
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression: js,
                return_by_value: Some(false),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await?;

    let object_id = result
        .result
        .object_id
        .ok_or_else(|| format!("Element not found: {}", selector_or_ref))?;
    Ok((object_id, session_id.to_string()))
}

pub(crate) const IS_CONNECTED_JS: &str = "function() { return this.isConnected; }";

/// Reports whether a resolved node has been removed from its document, releasing it if so.
async fn is_detached(client: &CdpClient, session_id: &str, object_id: &str) -> bool {
    let result: Result<EvaluateResult, String> = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: IS_CONNECTED_JS.to_string(),
                object_id: Some(object_id.to_string()),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(session_id),
        )
        .await;
    let detached = matches!(result, Ok(r) if r.result.value == Some(Value::Bool(false)));
    if detached {
        let _ = client
            .send_command(
                "Runtime.releaseObject",
                Some(serde_json::json!({ "objectId": object_id })),
                Some(session_id),
            )
            .await;
    }
    detached
}

/// Determine which CDP session and parameters to use for an AX tree query.
/// Cross-origin iframes have a dedicated session (no frameId needed);
/// same-origin iframes use the parent session with a frameId parameter.
pub(super) fn resolve_ax_session<'a>(
    frame_id: Option<&str>,
    session_id: &'a str,
    iframe_sessions: &'a HashMap<String, String>,
) -> (serde_json::Value, &'a str) {
    if let Some(frame_id) = frame_id {
        if let Some(iframe_sid) = iframe_sessions.get(frame_id) {
            (serde_json::json!({}), iframe_sid.as_str())
        } else {
            (serde_json::json!({ "frameId": frame_id }), session_id)
        }
    } else {
        (serde_json::json!({}), session_id)
    }
}

#[cfg(test)]
fn resolve_frame_session<'a>(
    frame_id: Option<&str>,
    session_id: &'a str,
    iframe_sessions: &'a HashMap<String, String>,
) -> &'a str {
    frame_id
        .and_then(|fid| iframe_sessions.get(fid))
        .map(|s| s.as_str())
        .unwrap_or(session_id)
}

/// Finds a stale ref's replacement by role and name, refusing any match that could be ambiguous.
async fn find_node_id_by_role_name(
    client: &CdpClient,
    session_id: &str,
    role: &str,
    name: &str,
    nth: Option<usize>,
    frame_id: Option<&str>,
    iframe_sessions: &HashMap<String, String>,
) -> Result<i64, String> {
    if nth.is_some() {
        return Err(format!(
            "Stale ref for role={} name={} cannot be recovered: the snapshot had several matching elements. Run snapshot again and use a fresh ref.",
            role, name
        ));
    }
    let host_session = match frame_id {
        Some(fid) => find_frame_host_session(client, session_id, fid, iframe_sessions).await?,
        None => session_id.to_string(),
    };
    let (ax_params, effective_session_id) =
        resolve_ax_session(frame_id, &host_session, iframe_sessions);
    let ax_tree: GetFullAXTreeResult = client
        .send_command_typed_raw(
            "Accessibility.getFullAXTree",
            &ax_params,
            Some(effective_session_id),
        )
        .await?;

    select_unique_node_id(&ax_tree.nodes, role, name)
}

/// Returns the backendDOMNodeId of the only non-ignored node matching role and name.
fn select_unique_node_id(nodes: &[AXNode], role: &str, name: &str) -> Result<i64, String> {
    let mut found: Option<&AXNode> = None;

    for node in nodes {
        if node.ignored.unwrap_or(false) {
            continue;
        }
        if normalize_ax_role(extract_ax_string(&node.role)) == role
            && extract_ax_string(&node.name) == name
        {
            if found.is_some() {
                return Err(format!(
                    "Stale ref for role={} name={} cannot be recovered: several elements now match. Run snapshot again and use a fresh ref.",
                    role, name
                ));
            }
            found = Some(node);
        }
    }

    match found {
        Some(node) => node.backend_d_o_m_node_id.ok_or_else(|| {
            format!(
                "AX node has no backendDOMNodeId for role={} name={}",
                role, name
            )
        }),
        None => Err(format!(
            "Could not locate element with role={} name={}",
            role, name
        )),
    }
}

/// Use the same iframe role for snapshot refs and stale-ref recovery.
pub(super) fn normalize_ax_role(role: String) -> String {
    if role == "IframePresentational" {
        "Iframe".to_string()
    } else {
        role
    }
}

pub(super) fn extract_ax_string(value: &Option<AXValue>) -> String {
    match value {
        Some(v) => match &v.value {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            _ => String::new(),
        },
        None => String::new(),
    }
}

/// The needle of a `text=` selector, or `None` when the selector is not one or
/// the needle is empty or only whitespace: those match nothing.
pub(crate) fn text_selector_needle(selector: &str) -> Option<&str> {
    let needle = selector.strip_prefix("text=")?;
    (!needle.trim().is_empty()).then_some(needle)
}

/// The raw needle of any `text=` selector, blank included. A caller that answers
/// "nothing matches" instead of falling through to CSS uses this to tell a blank
/// `text=` selector from a non-text one.
pub(crate) fn split_text_selector(selector: &str) -> Option<&str> {
    selector.strip_prefix("text=")
}

/// JS arrow function `(root) => Element[]` returning, in document order, the
/// leaf elements whose text contains `needle` literally (case-sensitive).
/// Elements whose text is not page content (`script`, `style`, `noscript`,
/// `template`) are skipped, matching on the lowercase local name so SVG ones are
/// skipped too. The needle is JSON-encoded, never spliced into the script as
/// source.
pub(crate) fn text_matcher_js(needle: &str) -> String {
    format!(
        r#"(root) => {{
{DOM_ACCESS_JS}
            const needle = {needle};
            const nonContent = {{ script: true, style: true, noscript: true, template: true }};
            const found = [];
            for (const el of call(root, 'querySelectorAll', '*')) {{
                if (get(el, 'children').length > 0) continue;
                if (nonContent[(get(el, 'localName') || '').toLowerCase()]) continue;
                if ((get(el, 'textContent') || '').includes(needle)) found.push(el);
            }}
            return found;
        }}"#,
        needle = serde_json::to_string(needle).unwrap_or_default(),
    )
}

/// The JS expression that finds a `text=` selector in `root`, or `None` when the
/// selector is not a `text=` one. A blank needle is `null`: it never falls
/// through to a CSS `querySelector` that would throw.
pub(crate) fn text_selector_lookup_js(root: &str, selector: &str) -> Option<String> {
    split_text_selector(selector)?;
    Some(match text_selector_needle(selector) {
        Some(needle) => format!("({})({root})[0] || null", text_matcher_js(needle)),
        None => "null".to_string(),
    })
}

/// The JS expression that counts a `text=` selector, or `None` when the selector
/// is not a `text=` one. A blank needle counts zero.
pub(crate) fn text_selector_count_js(selector: &str) -> Option<String> {
    split_text_selector(selector)?;
    Some(match text_selector_needle(selector) {
        Some(needle) => format!("({})(document).length", text_matcher_js(needle)),
        None => "0".to_string(),
    })
}

/// Build a JS expression that finds a DOM element by CSS selector, XPath or the
/// documented `text=` selector.
pub(crate) fn build_find_element_js(selector: &str) -> String {
    build_find_element_js_in("document", selector)
}

/// Same as build_find_element_js but rooted at an arbitrary Document
/// expression (e.g. an iframe's contentDocument).
fn build_find_element_js_in(root: &str, selector: &str) -> String {
    if let Some(lookup) = text_selector_lookup_js(root, selector) {
        return lookup;
    }
    let lookup = if let Some(xpath) = selector.strip_prefix("xpath=") {
        format!(
            "call({root}, 'evaluate', {xpath}, {root}, null, XPathResult.FIRST_ORDERED_NODE_TYPE, null).singleNodeValue",
            xpath = serde_json::to_string(xpath).unwrap_or_default(),
        )
    } else {
        format!(
            "call({root}, 'querySelector', {selector})",
            selector = serde_json::to_string(selector).unwrap_or_default(),
        )
    };
    format!("(() => {{\n{DOM_ACCESS_JS}return {lookup}; }})()")
}

/// Build a JS expression that counts matching DOM elements by CSS selector,
/// XPath or the documented `text=` selector.
pub(crate) fn build_count_elements_js(selector: &str) -> String {
    if let Some(count) = text_selector_count_js(selector) {
        return count;
    }
    let count = if let Some(xpath) = selector.strip_prefix("xpath=") {
        format!(
            "call(document, 'evaluate', {}, document, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null).snapshotLength",
            serde_json::to_string(xpath).unwrap_or_default()
        )
    } else {
        format!(
            "call(document, 'querySelectorAll', {}).length",
            serde_json::to_string(selector).unwrap_or_default()
        )
    };
    format!("(() => {{\n{DOM_ACCESS_JS}return {count}; }})()")
}

/// JS function source for `blockerAt(doc, el, x, y)`: returns a short
/// description of the element that would actually receive a click at (x, y)
/// when that element is unrelated to `el`, or null when the click would land
/// on `el` (or something that activates it). Relations that count as "lands
/// on el": shadow-including ancestors/descendants in either direction,
/// label/control association (custom checkboxes hide the input under a styled
/// sibling inside the same label), and a link covered by an overlay link to the
/// same destination.
/// Returns a CSS-like description of the element blocking `(x, y)` for `el`, or `null` if clear.
/// When `rejectInteractiveDescendant` is true, an interactive control strictly inside `el` also blocks.
/// The one overlay-link comparator, shared unchanged with `click_point` so the
/// selector path and the hit-test path accept exactly the same overlay links.
fn overlay_rules() -> String {
    format!(
        "{}{}",
        crate::native::click_point::SAME_DESTINATION_JS,
        crate::native::click_point::OVERLAY_REACHES_JS
    )
}

/// Names what covers the click point at `(x, y)`, or null when the press
/// reaches `el`. With `allowOverlay`, a plain left click may pass an overlay
/// link to the element's own destination; the `/*OVERLAY_RULES*/` marker is
/// replaced with the comparator shared with `click_point`, and the accepted
/// link and the node the point hit-tested inside it are written to the caller's
/// `accepted.overlay` and `accepted.hit`, so the caller checks that exact node
/// and its press path instead of hit-testing again.
const BLOCKER_BODY: &str = r#"
    // Descend from the given document through same-origin iframes so a point
    // over a frame resolves to the element inside it, in that frame's space.
    let d = doc, lx = x, ly = y;
    let hit = call(d, 'elementFromPoint', lx, ly);
    while (hit && (get(hit, 'tagName') === 'IFRAME' || get(hit, 'tagName') === 'FRAME') && get(hit, 'contentDocument') && hit !== el) {
        const r = call(hit, 'getBoundingClientRect');
        const ownerWin = get(get(hit, 'ownerDocument'), 'defaultView');
        const style = ownerWin ? ownerWin.getComputedStyle(hit) : null;
        const scaleX = get(hit, 'offsetWidth') > 0 ? r.width / get(hit, 'offsetWidth') : 1;
        const scaleY = get(hit, 'offsetHeight') > 0 ? r.height / get(hit, 'offsetHeight') : 1;
        const borderLeft = style ? (parseFloat(style.borderLeftWidth) || 0) : get(hit, 'clientLeft');
        const borderTop = style ? (parseFloat(style.borderTopWidth) || 0) : get(hit, 'clientTop');
        const padLeft = style ? (parseFloat(style.paddingLeft) || 0) : 0;
        const padTop = style ? (parseFloat(style.paddingTop) || 0) : 0;
        const padRight = style ? (parseFloat(style.paddingRight) || 0) : 0;
        const padBottom = style ? (parseFloat(style.paddingBottom) || 0) : 0;
        const contentLeft = r.x + (borderLeft + padLeft) * scaleX;
        const contentTop = r.y + (borderTop + padTop) * scaleY;
        const contentWidth = Math.max(0, get(hit, 'clientWidth') - padLeft - padRight);
        const contentHeight = Math.max(0, get(hit, 'clientHeight') - padTop - padBottom);
        const renderedWidth = contentWidth * scaleX;
        const renderedHeight = contentHeight * scaleY;
        if (
            renderedWidth <= 0 || renderedHeight <= 0 ||
            lx < contentLeft || lx >= contentLeft + renderedWidth ||
            ly < contentTop || ly >= contentTop + renderedHeight
        ) {
            break;
        }
        const childWin = get(get(hit, 'contentDocument'), 'defaultView');
        const vw = (childWin && childWin.innerWidth) || contentWidth;
        const vh = (childWin && childWin.innerHeight) || contentHeight;
        lx = (lx - contentLeft) * (vw / renderedWidth);
        ly = (ly - contentTop) * (vh / renderedHeight);
        d = get(hit, 'contentDocument');
        hit = call(d, 'elementFromPoint', lx, ly);
    }
    if (!hit || hit === el) return null;
    // Media with native controls owns the press, as in the ref path's list: a
    // press on <audio controls> operates the audio, not a link around it.
    const interactiveSel = 'button, a[href], area[href], input, select, textarea, summary, details, iframe, embed, object, video[controls], audio[controls], [role], [onclick], [tabindex]:not([tabindex="-1"]), [contenteditable=""], [contenteditable="true"]';
    const isInteractive = (n) => !!n && (call(n, 'matches', interactiveSel) || typeof get(n, 'onclick') === 'function');
    const up = (n) => get(n, 'parentNode') || get(n, 'host') || get(call(n, 'getRootNode'), 'host') || null;
    for (let n = hit; n; n = up(n)) {
        if (n === el) {
            if (rejectInteractiveDescendant) {
                let interactiveHit = null;
                for (let cur = hit; cur && cur !== el; cur = up(cur)) {
                    if (isInteractive(cur)) {
                        interactiveHit = cur;
                        break;
                    }
                }
                if (interactiveHit) {
                    hit = interactiveHit;
                    break;
                }
            }
            return null;
        }
    }
    for (let n = el; n; n = up(n)) { if (n === hit) return null; }
    const hitLabel = call(hit, 'closest', 'label');
    let hitInteractiveInsideLabel = false;
    if (hitLabel) {
        for (let cur = hit; cur && cur !== hitLabel; cur = up(cur)) {
            if (isInteractive(cur)) {
                hitInteractiveInsideLabel = true;
                break;
            }
        }
    }
    if (!hitInteractiveInsideLabel && hitLabel && (get(hitLabel, 'control') === el || call(hitLabel, 'contains', el))) return null;
    const elLabel = call(el, 'closest', 'label');
    if (!hitInteractiveInsideLabel && elLabel && call(elLabel, 'contains', hit)) return null;
    /*OVERLAY_RULES*/
    // A plain left click on a link covered by an overlay link to the same
    // destination opens the same page, so the press reaches the same place.
    // Right, middle, modified and double clicks pass allowOverlay false.
    if (allowOverlay && call(el, 'matches', 'a[href]')) {
        const overlay = call(hit, 'closest', 'a[href]');
        if (overlay && overlayReaches(hit, overlay) && sameDestination(overlay, el)) {
            // Hand back the link this check validated and the node the point
            // hit-tested inside it, both resolved through the same frames as
            // the press, so the caller inspects those nodes and not new ones.
            if (accepted) {
                accepted.overlay = overlay;
                accepted.hit = hit;
            }
            return null;
        }
    }
    const hitId = get(hit, 'id');
    let desc = get(hit, 'tagName').toLowerCase();
    if (hitId) desc += '#' + hitId;
    else if (typeof get(hit, 'className') === 'string' && get(hit, 'className').trim())
        desc += '.' + get(hit, 'className').trim().split(/\s+/).slice(0, 2).join('.');
    if (!hitId) {
        const anchored = call(hit, 'closest', '[id]');
        if (anchored && anchored !== hit)
            desc += ' inside ' + get(anchored, 'tagName').toLowerCase() + '#' + get(anchored, 'id');
    }
    return desc;
"#;

/// Describes the element that covers the point for `el`, or null when the point is clear.
/// With `allowOverlay`, a plain left click may pass an overlay link to the element's own
/// destination, and the accepted link and the node the point hit-tested inside it are
/// written to the caller's `accepted.overlay` and `accepted.hit`.
pub(crate) fn blocker_at_js() -> String {
    format!(
        "(doc, el, x, y, rejectInteractiveDescendant, allowOverlay, accepted) => {{\n{}{}\n}}",
        DOM_ACCESS_JS, BLOCKER_BODY
    )
    .replace("/*OVERLAY_RULES*/", &overlay_rules())
}

const CLICK_POINT_BODY: &str = r#"
    const measure = () => {
        const r = call(el, 'getBoundingClientRect');
        const lx = r.x + r.width / 2;
        const ly = r.y + r.height / 2;
        let x = lx;
        let y = ly;
        const own = get(doc, 'defaultView') || window;
        let reachable = lx >= 0 && ly >= 0 && lx < own.innerWidth && ly < own.innerHeight;
        const frames = [];
        let win = own;
        while (win && win.frameElement) {
            const fe = win.frameElement;
            const frameRect = fe.getBoundingClientRect();
            const ownerWin = fe.ownerDocument.defaultView || win.parent;
            const style = ownerWin.getComputedStyle(fe);
            const scaleX = fe.offsetWidth > 0 ? frameRect.width / fe.offsetWidth : 1;
            const scaleY = fe.offsetHeight > 0 ? frameRect.height / fe.offsetHeight : 1;
            const borderLeft = parseFloat(style.borderLeftWidth) || 0;
            const borderTop = parseFloat(style.borderTopWidth) || 0;
            const padLeft = parseFloat(style.paddingLeft) || 0;
            const padTop = parseFloat(style.paddingTop) || 0;
            const padRight = parseFloat(style.paddingRight) || 0;
            const padBottom = parseFloat(style.paddingBottom) || 0;
            const contentLeft = frameRect.x + (borderLeft + padLeft) * scaleX;
            const contentTop = frameRect.y + (borderTop + padTop) * scaleY;
            const contentWidth = Math.max(0, fe.clientWidth - padLeft - padRight);
            const contentHeight = Math.max(0, fe.clientHeight - padTop - padBottom);
            const renderedWidth = contentWidth * scaleX;
            const renderedHeight = contentHeight * scaleY;
            const vw = win.innerWidth;
            const vh = win.innerHeight;
            x = contentLeft + (vw > 0 ? x * (renderedWidth / vw) : 0);
            y = contentTop + (vh > 0 ? y * (renderedHeight / vh) : 0);
            const parentWin = win.parent;
            reachable = reachable
                && renderedWidth > 0 && renderedHeight > 0
                && x >= contentLeft && x < contentLeft + renderedWidth
                && y >= contentTop && y < contentTop + renderedHeight
                && x >= 0 && y >= 0
                && x < parentWin.innerWidth && y < parentWin.innerHeight;
            frames.push(fe);
            win = parentWin;
        }
        const view = win || own;
        reachable = reachable && x >= 0 && y >= 0 && x < view.innerWidth && y < view.innerHeight;
        return { x: x, y: y, lx: lx, ly: ly, frames: frames, view: view, inView: reachable, box: r.width > 0 || r.height > 0 };
    };
    const settle = async (m) => {
        for (let i = 0; i < 5; i++) {
            await new Promise((resolve) => {
                requestAnimationFrame(() => requestAnimationFrame(resolve));
                setTimeout(resolve, 100);
            });
            const next = measure();
            const moved = next.x !== m.x || next.y !== m.y;
            m = next;
            if (!moved) break;
        }
        return m;
    };
    const scrollInstant = (target, block) => {
        try {
            call(target, 'scrollIntoView', { block: block, inline: block, behavior: 'instant' });
        } catch (e) {
            call(target, 'scrollIntoView', { block: block, inline: block });
        }
    };
    let m = measure();
    if (m.box && m.inView && typeof get(el, 'scrollIntoView') === 'function') {
        scrollInstant(el, 'nearest');
        const next = measure();
        m = next.x !== m.x || next.y !== m.y ? await settle(next) : next;
    }
    for (let scrolls = 0; scrolls < 2 && m.box && !m.inView; scrolls++) {
        scrollInstant(el, 'center');
        m = measure();
        if (!m.inView) {
            for (const frame of [...m.frames].reverse()) scrollInstant(frame, 'center');
            m = measure();
        }
        m = await settle(m);
    }
    return { x: m.x, y: m.y, lx: m.lx, ly: m.ly, view: m.view, inView: m.inView };
"#;

fn click_point_js() -> String {
    [
        "(async (el, doc) => {\n",
        DOM_ACCESS_JS,
        CLICK_POINT_BODY,
        "\n})",
    ]
    .concat()
}

/// Returns why a click at (x, y) cannot reach `el`, or null when it can.
/// It fails open when the engine lacks an API it needs.
const ACTIONABILITY_BODY: &str = r#"
    try {
        const rect = call(el, 'getBoundingClientRect');
        const view = get(get(el, 'ownerDocument'), 'defaultView');
        if ((rect.width <= 0 && rect.height <= 0) || ['hidden', 'collapse'].includes(view.getComputedStyle(el).visibility)) return 'not visible';
        if (get(el, 'disabled') || call(el, 'matches', ':disabled')) return 'disabled';
        if (!inView) return 'outside the viewport';
    } catch (e) {}
    return null;
"#;

pub(crate) fn actionability_js() -> String {
    [
        "(el, inView) => {\n",
        DOM_ACCESS_JS,
        ACTIONABILITY_BODY,
        "\n}",
    ]
    .concat()
}

/// Measures a resolved node by handle: its click point, why it cannot be
/// pressed, and what covers it. It never re-runs a selector, so the node
/// measured is the node that was resolved. `allow_overlay` lets a plain left
/// click pass an overlay link to the node's own destination, and the answer
/// carries that link and the node the point hit-tested inside it as handles, so
/// the listener check inspects the node this measurement validated and its
/// press path. The answer is an object handle because it can contain those
/// nodes.
fn measure_click_point_js(allow_overlay: bool) -> String {
    let blocker = blocker_at_js();
    let click_point = click_point_js();
    let actionability = actionability_js();
    format!(
        r#"async function() {{
            const el = this;
            const clickPoint = {click_point};
            const point = await clickPoint(el, document);
            const blockerAt = {blocker};
            const notActionable = {actionability};
            const topDoc = (point.view && point.view.document) || document;
            const allowOverlay = {allow_overlay};
            const accepted = {{ overlay: null, hit: null }};
            const reason = notActionable(el, point.inView);
            const blocker = blockerAt(document, el, point.lx, point.ly, false, allowOverlay, accepted)
                || blockerAt(topDoc, el, point.x, point.y, false, allowOverlay, accepted);
            return {{ x: point.x, y: point.y, reason: reason, blocker: blocker, overlay: blocker ? null : accepted.overlay, hit: blocker ? null : accepted.hit }};
        }}"#
    )
}

async fn resolve_by_selector(
    client: &CdpClient,
    session_id: &str,
    selector: &str,
    require_actionable: bool,
    allow_overlay: bool,
) -> Result<PlacedClickPoint, String> {
    // Resolve the selector once. Measurement scrolls the page, so re-running it
    // afterwards could name a different node; this handle is measured and, for a
    // hidden control, is the only node its label press may reach.
    let found = client
        .send_command(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": build_find_element_js(selector),
                "returnByValue": false,
                "awaitPromise": false,
            })),
            Some(session_id),
        )
        .await?;
    if found.get("exceptionDetails").is_some() {
        return Err(format!("Element not found: {}", selector));
    }
    let Some(object_id) = found
        .pointer("/result/objectId")
        .and_then(Value::as_str)
        .map(String::from)
    else {
        return Err(format!("Element not found: {}", selector));
    };

    // Every object this path creates is released once the answer is known,
    // including the measurement and the link and hit node it may hand back.
    let mut releases: Vec<String> = Vec::new();
    let result = async {
        let backend_node_id = object_backend_node(client, session_id, &object_id)
            .await
            .map_err(|_| format!("Element not found: {}", selector))?;
        // A native checkbox or radio must be validated with the strict form
        // relation: the page-script blocker check accepts a wrapper that only
        // surrounds the control, which a clipped nonzero-size input would turn
        // into a click on the wrapper.
        if is_native_check_control(client, session_id, &object_id).await {
            let placed = placed_node_click_point(
                client,
                session_id,
                None,
                backend_node_id,
                &object_id,
                selector,
                require_actionable,
                Relation::FormControl,
                allow_overlay,
            )
            .await?
            .ok_or_else(|| format!("Element not found: {}", selector))?;
            return Ok(placed);
        }
        let measured = client
            .send_command(
                "Runtime.callFunctionOn",
                Some(serde_json::json!({
                    "objectId": object_id,
                    "functionDeclaration": measure_click_point_js(allow_overlay),
                    // The measurement can carry the accepted link itself, so it
                    // comes back as a handle and its fields are read by name.
                    "returnByValue": false,
                    "awaitPromise": true,
                })),
                Some(session_id),
            )
            .await?;
        let Some(measurement) = measured
            .pointer("/result/objectId")
            .and_then(Value::as_str)
            .map(String::from)
        else {
            return Err(format!("Element not found: {}", selector));
        };
        let query = serde_json::json!({
            "objectId": measurement,
            "ownProperties": true,
        });
        releases.push(measurement);
        let properties = client
            .send_command("Runtime.getProperties", Some(query), Some(session_id))
            .await
            .map_err(|error| format!("Cannot read the click point: {}", error))?;
        if require_actionable {
            if let Some(reason) = own_value(&properties, "reason").and_then(Value::as_str) {
                return Err(not_actionable_error(selector, reason));
            }
        }
        if let Some(blocker) = own_value(&properties, "blocker").and_then(Value::as_str) {
            return Err(intercepted_error(selector, blocker));
        }
        // The measurement accepted a covering link only because that link opens
        // the same destination in the same document. The browser must then show
        // that the node the point hit-tested inside the link still sits inside
        // it, and that no press handler runs on the press path: a listener on the
        // hit node, on the link, or on any ancestor the press bubbles through,
        // or a report that never arrived, means the press would not be the same
        // press. The reply must name both nodes or say plainly that none covers
        // the element; any other shape leaves it unknown which link the click
        // would reach, so only a null RemoteObject or a node handle is accepted,
        // and everything else fails closed.
        let (overlay, hit) = accepted_overlay(selector, &properties)?;
        if let (Some(overlay), Some(hit)) = (overlay, hit) {
            releases.push(overlay.clone());
            releases.push(hit.clone());
            let overlay_backend = object_backend_node(client, session_id, &overlay)
                .await
                .map_err(|_| malformed_click_point_reply(selector))?;
            let hit_backend = object_backend_node(client, session_id, &hit)
                .await
                .map_err(|_| malformed_click_point_reply(selector))?;
            match overlay_hit_press_handlers(
                client,
                session_id,
                selector,
                hit_backend,
                overlay_backend,
                backend_node_id,
            )
            .await?
            {
                PressHandlers::None => {}
                PressHandlers::Present => {
                    return Err(intercepted_error(
                        selector,
                        "a[href] that runs its own press handler",
                    ))
                }
                PressHandlers::Unknown => {
                    return Err(format!(
                        "Element '{}' is covered by a link to the same destination, so the input could reach it only through that link, but the browser did not report whether the link runs a press handler of its own, so the click was refused.",
                        selector
                    ))
                }
            }
        }
        let x = own_value(&properties, "x").and_then(Value::as_f64);
        let y = own_value(&properties, "y").and_then(Value::as_f64);

        match (x, y) {
            // The page-script check accepts only a press on the element itself,
            // so the point is pressed with the pointer.
            (Some(x), Some(y)) => Ok(PlacedClickPoint {
                point: ClickPoint { x, y },
                delivery: Delivery::Pointer,
                cover: None,
                backend_node_id,
            }),
            _ => Err(format!("Element not found: {}", selector)),
        }
    }
    .await;

    for object in releases {
        let _ = client
            .send_command(
                "Runtime.releaseObject",
                Some(serde_json::json!({ "objectId": object })),
                Some(session_id),
            )
            .await;
    }
    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(serde_json::json!({ "objectId": object_id })),
            Some(session_id),
        )
        .await;
    result
}

/// The browser's description of one own property of an object it returned.
/// `None` for a property the object does not have, and for a property set to
/// null.
fn own_property<'a>(properties: &'a Value, name: &str) -> Option<&'a Value> {
    own_property_raw(properties, name)
        .filter(|value| value.get("subtype").and_then(Value::as_str) != Some("null"))
}

/// One own property of the object the browser returned, including an explicit
/// null, so a caller can tell a null reply from a missing property.
fn own_property_raw<'a>(properties: &'a Value, name: &str) -> Option<&'a Value> {
    properties
        .get("result")
        .and_then(Value::as_array)?
        .iter()
        .find(|property| property.get("name").and_then(Value::as_str) == Some(name))?
        .get("value")
}

/// The node a `Runtime.getProperties` reply names for `overlay` or `hit`:
/// `Some(None)` for the null RemoteObject that says no link covers the element,
/// `Some(Some(object_id))` for the node handle, and `None` for any other shape.
/// The null subtype must not carry an `objectId`, and only the node subtype may
/// name one, since any other object is not a node the measurement validated.
fn covered_node_reply(value: &Value) -> Option<Option<&str>> {
    if value.get("type").and_then(Value::as_str) != Some("object") {
        return None;
    }
    match value.get("subtype").and_then(Value::as_str) {
        Some("null") if value.get("objectId").is_none() => Some(None),
        Some("node") => value.get("objectId").and_then(Value::as_str).map(Some),
        _ => None,
    }
}

/// The covering link and the node the point hit-tested inside it, as a
/// click-point reply names them, or `(None, None)` when it says plainly that
/// nothing covers the element. Naming only one of the two, or anything other
/// than a null RemoteObject or a node handle, leaves the acceptance unknown, so
/// the reply is refused rather than inspected.
fn accepted_overlay(
    selector: &str,
    properties: &Value,
) -> Result<(Option<String>, Option<String>), String> {
    match (
        own_property_raw(properties, "overlay"),
        own_property_raw(properties, "hit"),
    ) {
        (Some(overlay), Some(hit)) => {
            match (covered_node_reply(overlay), covered_node_reply(hit)) {
                (Some(None), Some(None)) => Ok((None, None)),
                (Some(Some(overlay)), Some(Some(hit))) => {
                    Ok((Some(overlay.to_string()), Some(hit.to_string())))
                }
                _ => Err(malformed_click_point_reply(selector)),
            }
        }
        _ => Err(malformed_click_point_reply(selector)),
    }
}

/// The refusal for a click-point reply that names neither a covering link and
/// the node it hit-tested nor an explicit null, so the press cannot be placed on
/// a known node.
fn malformed_click_point_reply(selector: &str) -> String {
    format!(
        "Element '{}' was measured, but the browser's click-point reply did not say whether a link covers it and which node its point hit inside that link, so the click was refused.",
        selector
    )
}

/// The primitive of one own property of an object the browser returned.
fn own_value<'a>(properties: &'a Value, name: &str) -> Option<&'a Value> {
    own_property(properties, name)?.get("value")
}

pub(crate) fn intercepted_error(target: &str, blocker: &str) -> String {
    format!(
        "Element '{}' is covered by <{}> at its click point, so the input would land on that element instead. Dismiss or interact with the covering element first (it is often a dialog, banner, or sticky header).",
        target, blocker
    )
}

pub(crate) fn not_actionable_error(target: &str, reason: &str) -> String {
    format!(
        "Element '{}' is {}, so the click would not reach it",
        target, reason
    )
}

/// The JS function that reads the text a resolved element shows.
pub(crate) fn element_text_js() -> String {
    format!(
        "function() {{\n{DOM_ACCESS_JS}return get(this, 'innerText') || get(this, 'textContent') || '';\n}}"
    )
}

pub async fn get_element_text(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<String, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: element_text_js(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(result
        .result
        .value
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default())
}

pub(crate) const ELEMENT_VISIBLE_JS: &str = r#"function() {
                    const rect = this.getBoundingClientRect();
                    const style = window.getComputedStyle(this);
                    return rect.width > 0 && rect.height > 0 &&
                           style.visibility !== 'hidden' &&
                           style.display !== 'none' &&
                           parseFloat(style.opacity) > 0;
                }"#;

/// What a field says about itself, so a recording can tell a credential
/// from other input even when the field has no label.
pub async fn get_field_traits(
    client: &CdpClient,
    session_id: &str,
    ref_map: &RefMap,
    selector_or_ref: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<Value, String> {
    let (object_id, effective_session_id) = resolve_element_object_id(
        client,
        session_id,
        ref_map,
        selector_or_ref,
        iframe_sessions,
    )
    .await?;

    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.callFunctionOn",
            &CallFunctionOnParams {
                function_declaration: "function() { \
                    const label = (this.labels && this.labels[0] && this.labels[0].innerText) || ''; \
                    const attr = (n) => this.getAttribute && this.getAttribute(n) || ''; \
                    return { \
                        type: this.type || '', \
                        autocomplete: attr('autocomplete'), \
                        hint: [attr('name'), this.id, attr('aria-label'), attr('placeholder'), label] \
                            .filter(Boolean).join(' ') \
                    }; }"
                    .to_string(),
                object_id: Some(object_id),
                arguments: None,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            Some(&effective_session_id),
        )
        .await?;

    Ok(result.result.value.unwrap_or(Value::Null))
}

/// Whether `this` is enabled. Native `disabled` and `:disabled` are checked on
/// the element, plus an element-local `aria-disabled="true"` (ASCII
/// case-insensitive) for controls such as menu items that the page disables
/// only through ARIA.
pub(crate) const ELEMENT_ENABLED_JS: &str = "function() { const ariaDisabled = ((this.getAttribute && this.getAttribute('aria-disabled')) || '').trim(); return !this.disabled && !(this.matches && this.matches(':disabled')) && ariaDisabled.toLowerCase() !== 'true'; }";

/// Reads whether `this` is checked: a checkbox or radio, an element with a
/// checkbox-like role, a label's control, or a nested checkbox or radio.
pub(crate) const ELEMENT_CHECKED_JS: &str = r#"function() {
                    var el = this;
                    // Native checkbox/radio input
                    var tag = el.tagName && el.tagName.toUpperCase();
                    if (tag === 'INPUT' && (el.type === 'checkbox' || el.type === 'radio')) {
                        return el.checked;
                    }
                    // ARIA role-based checked state
                    var ariaCheckedRoles = ['checkbox','radio','switch','menuitemcheckbox','menuitemradio','option','treeitem'];
                    var role = ((el.getAttribute && el.getAttribute('role')) || '').split(/\s+/).filter(function(r) { return ariaCheckedRoles.indexOf(r) !== -1; })[0];
                    if (role) {
                        if ((role === 'option' || role === 'treeitem') && !el.hasAttribute('aria-checked')) {
                            return el.getAttribute('aria-selected') === 'true';
                        }
                        return el.getAttribute('aria-checked') === 'true';
                    }
                    // Follow label association (Playwright follow-label retarget)
                    var label = el;
                    if (tag !== 'LABEL') {
                        label = el.closest && el.closest('label');
                    }
                    if (label && label.tagName && label.tagName.toUpperCase() === 'LABEL' && label.control) {
                        var ctrl = label.control;
                        if (ctrl.type === 'checkbox' || ctrl.type === 'radio') {
                            return ctrl.checked;
                        }
                    }
                    // Check for nested native input
                    var input = el.querySelector && el.querySelector('input[type="checkbox"], input[type="radio"]');
                    if (input) return input.checked;
                    return false;
                }"#;

pub(crate) fn target_frame_id(ref_map: &RefMap, selector_or_ref: &str) -> Option<String> {
    if let Some(ref_id) = parse_ref(selector_or_ref) {
        ref_map.get(&ref_id).and_then(|e| e.frame_id.clone())
    } else {
        active_frame()
    }
}

/// Scrolls the element in, places its click point in `session_id`'s viewport
/// using browser geometry, and confirms how the browser hit-test delivers the
/// press to the element (or its activating label, or its own drawn face, which
/// only the keyboard can reach).
/// Scrolls the element in, places its click point in `session_id`'s viewport
/// using browser geometry, and confirms how the browser hit-test delivers the
/// press to the element (or its activating label, or its own drawn face, which
/// only the keyboard can reach).
pub(crate) async fn place_object_click_point(
    client: &CdpClient,
    session_id: &str,
    frame_id: Option<&str>,
    object_id: &str,
    target: &str,
) -> Result<(ClickPoint, Delivery, Option<String>), String> {
    let backend_node_id = object_backend_node(client, session_id, object_id)
        .await
        .map_err(|_| format!("Element not found: {target}"))?;
    let placed = placed_node_click_point(
        client,
        session_id,
        frame_id,
        backend_node_id,
        object_id,
        target,
        true,
        Relation::FormControl,
        // The form control's press is a plain left click.
        true,
    )
    .await?
    .ok_or_else(|| format!("Element not found: {target}"))?;
    Ok((placed.point, placed.delivery, placed.cover))
}

pub(crate) const ELEMENT_INNER_TEXT_JS: &str = "function() { return this.innerText || ''; }";

pub(crate) const ELEMENT_INNER_HTML_JS: &str = "function() { return this.innerHTML || ''; }";

pub(crate) const ELEMENT_INPUT_VALUE_JS: &str =
    "function() { return typeof this.value === 'string' ? this.value : ''; }";

pub(crate) const ELEMENT_BOUNDING_BOX_JS: &str = r#"function() {
                    const r = this.getBoundingClientRect();
                    return { x: r.x, y: r.y, width: r.width, height: r.height };
                }"#;

pub(crate) const ELEMENT_STYLES_ALL_JS: &str = r#"function() {
                    const s = window.getComputedStyle(this);
                    const result = {};
                    for (let i = 0; i < s.length; i++) {
                        const p = s[i];
                        result[p] = s.getPropertyValue(p);
                    }
                    return result;
                }"#;

/// Builds a function that returns the computed values of the given CSS properties.
pub(crate) fn styles_js(properties: &[String]) -> String {
    let props_json = serde_json::to_string(properties).unwrap_or("[]".to_string());
    format!(
        r#"function() {{
                    const s = window.getComputedStyle(this);
                    const props = {};
                    const result = {{}};
                    for (const p of props) result[p] = s.getPropertyValue(p);
                    return result;
                }}"#,
        props_json
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ax(role: &str, name: &str, id: Option<i64>, ignored: bool) -> AXNode {
        let val = |t: &str, v: &str| AXValue {
            value_type: t.into(),
            value: Some(serde_json::json!(v)),
        };
        AXNode {
            node_id: "1".into(),
            role: Some(val("role", role)),
            name: Some(val("computedString", name)),
            value: None,
            description: None,
            properties: None,
            child_ids: None,
            backend_d_o_m_node_id: id,
            ignored: Some(ignored),
        }
    }

    #[test]
    fn test_select_unique_node_id_returns_the_only_match() {
        let nodes = vec![
            ax("button", "Approve", Some(1), true),
            ax("button", "Approve", Some(7), false),
            ax("button", "Reject", Some(8), false),
        ];
        assert_eq!(select_unique_node_id(&nodes, "button", "Approve"), Ok(7));
    }

    #[test]
    fn test_select_unique_node_id_normalizes_presentational_iframes() {
        let mut nodes = vec![
            ax("IframePresentational", "", Some(1), true),
            ax("IframePresentational", "", Some(7), false),
            ax("Iframe", "Other", Some(8), false),
        ];
        assert_eq!(select_unique_node_id(&nodes, "Iframe", ""), Ok(7));

        nodes.push(ax("Iframe", "", Some(9), false));
        assert!(select_unique_node_id(&nodes, "Iframe", "")
            .unwrap_err()
            .contains("several elements now match"));
    }

    #[test]
    fn test_select_unique_node_id_rejects_multiple_matches() {
        let ambiguous = "Stale ref for role=button name=Approve cannot be recovered: several elements now match. Run snapshot again and use a fresh ref.";
        let two_valid = vec![
            ax("button", "Approve", Some(1), false),
            ax("button", "Approve", Some(2), false),
        ];
        assert_eq!(
            select_unique_node_id(&two_valid, "button", "Approve"),
            Err(ambiguous.to_string())
        );
        let one_without_id = vec![
            ax("button", "Approve", None, false),
            ax("button", "Approve", Some(2), false),
        ];
        assert_eq!(
            select_unique_node_id(&one_without_id, "button", "Approve"),
            Err(ambiguous.to_string())
        );
    }

    #[test]
    fn test_select_unique_node_id_keeps_not_found_and_missing_id_errors() {
        let nodes = vec![ax("button", "Reject", Some(1), false)];
        assert_eq!(
            select_unique_node_id(&nodes, "button", "Approve"),
            Err("Could not locate element with role=button name=Approve".to_string())
        );
        let nodes = vec![ax("button", "Approve", None, false)];
        assert_eq!(
            select_unique_node_id(&nodes, "button", "Approve"),
            Err("AX node has no backendDOMNodeId for role=button name=Approve".to_string())
        );
    }

    #[test]
    fn test_parse_ref_at_prefix() {
        assert_eq!(parse_ref("@e1"), Some("e1".to_string()));
        assert_eq!(parse_ref("@e123"), Some("e123".to_string()));
    }

    #[test]
    fn test_parse_ref_equals_prefix() {
        assert_eq!(parse_ref("ref=e1"), Some("e1".to_string()));
    }

    #[test]
    fn test_parse_ref_bare() {
        assert_eq!(parse_ref("e1"), Some("e1".to_string()));
        assert_eq!(parse_ref("e42"), Some("e42".to_string()));
    }

    #[test]
    fn test_parse_ref_invalid() {
        assert_eq!(parse_ref("button"), None);
        assert_eq!(parse_ref("e"), None);
        assert_eq!(parse_ref("1"), None);
        assert_eq!(parse_ref(""), None);
    }

    #[test]
    fn test_ref_map_basic() {
        let mut map = RefMap::new();
        map.add("e1".to_string(), Some(42), "button", "Submit", None);
        assert!(map.get("e1").is_some());
        assert_eq!(map.get("e1").unwrap().role, "button");
        assert!(map.get("e2").is_none());
    }

    #[test]
    fn test_ref_map_clear_preserves_monotonic_numbering() {
        let mut map = RefMap::new();
        map.add("e1".to_string(), Some(42), "button", "Submit", None);
        map.set_next_ref_num(2);

        map.begin_snapshot();

        assert!(map.get("e1").is_none());
        assert_eq!(map.next_ref_num(), 2);
    }

    #[test]
    fn refs_carry_the_document_they_were_issued_in() {
        let mut map = RefMap::new();
        assert!(map.observe_document("page-a", None, Some("loader-1")));
        map.add("e1".to_string(), Some(1), "button", "Go", None);
        map.bind_recorded_document("e1", "page-a", None);
        // A later temp ref for another document does not rebind the first.
        map.add("e2".to_string(), Some(2), "button", "Go", None);
        map.bind_document("e2", "loader-2");
        assert_eq!(
            map.get("e1").unwrap().loader_id,
            Some("loader-1".to_string())
        );
        assert_eq!(
            map.get("e2").unwrap().loader_id,
            Some("loader-2".to_string())
        );
        // Without a recorded document a ref carries none.
        map.add("e3".to_string(), Some(3), "button", "Go", None);
        map.bind_recorded_document("e3", "page-b", None);
        assert_eq!(map.get("e3").unwrap().loader_id, None);
    }

    #[test]
    fn document_identity_is_per_page_and_frame() {
        let mut map = RefMap::new();
        assert_eq!(map.recorded_loader("page-a", None), None);
        assert!(map.observe_document("page-a", None, Some("main-1")));
        assert!(map.observe_document("page-a", Some("f"), Some("frame-1")));
        assert_eq!(map.recorded_loader("page-a", None), Some("main-1"));
        assert_eq!(map.recorded_loader("page-a", Some("f")), Some("frame-1"));
        // A frame-only snapshot after a navigation records the frame alone.
        map.invalidate_page("page-a");
        assert!(map.observe_document("page-a", Some("f"), Some("frame-2")));
        assert_eq!(map.recorded_loader("page-a", None), None);
        assert_eq!(map.recorded_loader("page-a", Some("f")), Some("frame-2"));
    }

    #[test]
    fn test_durable_refs_are_scoped_by_document_and_frame() {
        let mut map = RefMap::new();
        assert!(map.observe_document("page-a", None, Some("loader-a")));
        assert!(map.observe_document("page-a", Some("frame-a"), Some("frame-loader")));
        map.remember_durable_ref("page-a", None, 42, "e1");
        map.remember_durable_ref("page-a", Some("frame-a"), 42, "e2");
        assert_eq!(map.durable_ref("page-a", None, 42), Some("e1"));
        assert_eq!(map.durable_ref("page-a", Some("frame-a"), 42), Some("e2"));
        assert_eq!(map.durable_ref("page-b", None, 42), None);

        map.invalidate_page("page-a");
        assert_eq!(map.durable_ref("page-a", None, 42), None);
        assert_eq!(map.next_ref_num(), 1);
    }

    #[test]
    fn invalidating_one_page_preserves_other_page_documents() {
        let mut map = RefMap::new();
        assert!(map.observe_document("page-a", None, Some("loader-a")));
        map.remember_durable_ref("page-a", None, 42, "e1");
        assert!(map.observe_document("page-b", None, Some("loader-b")));
        map.remember_durable_ref("page-b", None, 42, "e2");

        map.invalidate_page("page-b");

        assert_eq!(map.durable_ref("page-a", None, 42), Some("e1"));
        assert_eq!(map.durable_ref("page-b", None, 42), None);
    }

    fn add_document(map: &mut RefMap, page: &str, loader: &str, ref_id: &str) {
        map.set_main_frame(page, "main");
        assert!(map.observe_document(page, None, Some(loader)));
        map.add(ref_id.to_string(), Some(42), "button", "Go", None);
        map.bind_recorded_document(ref_id, page, None);
        map.remember_durable_ref(page, None, 42, ref_id);
    }

    #[test]
    fn bfcache_restores_documents_archived_on_navigation_and_leave() {
        let mut map = RefMap::new();
        add_document(&mut map, "page", "loader-1", "e1");
        assert!(map.observe_document("page", Some("child"), Some("child-loader")));
        map.remember_durable_ref("page", Some("child"), 43, "e2");
        assert!(!map.on_frame_navigated("page", "main", "loader-2", false));
        assert!(map
            .resolve_entry("page", "e1")
            .unwrap_err()
            .contains(STALE_DOCUMENT_MARKER));
        assert_eq!(
            map.resolve_entry("page", "missing").unwrap_err(),
            "Unknown ref: missing"
        );
        add_document(&mut map, "page", "loader-2", "e3");
        map.on_page_leave("page");
        assert!(map.on_frame_navigated("page", "main", "loader-1", true));
        assert!(!map.get("e1").unwrap().allow_role_fallback);
        assert_eq!(map.durable_ref("page", None, 42), Some("e1"));
        assert_eq!(map.durable_ref("page", Some("child"), 43), Some("e2"));
        assert!(map.is_active_document("page", "loader-1"));
        assert!(map.on_frame_navigated("page", "main", "loader-1", true));
        assert!(map.on_frame_navigated("page", "main", "loader-2", true));
        assert!(!map.get("e3").unwrap().allow_role_fallback);
        assert!(map.get("e1").is_none());
    }

    #[test]
    fn bfcache_is_a_per_page_lru() {
        let mut map = RefMap::new();
        for i in 1..=7 {
            add_document(&mut map, "page", &format!("loader-{i}"), &format!("e{i}"));
            map.on_page_leave("page");
        }
        assert_eq!(map.history.bfcache["page"].len(), BFCACHE_LRU_CAPACITY);
        assert_eq!(
            map.resolve_entry("page", "e1").unwrap_err(),
            "Unknown ref: e1"
        );
        assert!(map
            .resolve_entry("page", "e2")
            .unwrap_err()
            .contains(STALE_DOCUMENT_MARKER));

        let mut refreshed = RefMap::new();
        for i in 1..=6 {
            add_document(
                &mut refreshed,
                "page",
                &format!("loader-{i}"),
                &format!("e{i}"),
            );
            refreshed.on_page_leave("page");
        }
        assert!(refreshed.on_frame_navigated("page", "main", "loader-1", true));
        refreshed.on_page_leave("page");
        add_document(&mut refreshed, "page", "loader-7", "e7");
        refreshed.on_page_leave("page");
        assert_eq!(
            refreshed.resolve_entry("page", "e2").unwrap_err(),
            "Unknown ref: e2"
        );
        assert!(refreshed.on_frame_navigated("page", "main", "loader-1", true));
        assert!(refreshed.get("e1").is_some());
    }

    #[test]
    fn non_restore_navigation_does_not_reactivate_cached_refs() {
        let mut map = RefMap::new();
        add_document(&mut map, "page", "loader", "e1");
        map.on_page_leave("page");
        assert!(!map.on_frame_navigated("page", "main", "loader", false));
        assert!(map.get("e1").is_none());
        assert!(map
            .resolve_entry("page", "e1")
            .unwrap_err()
            .contains(STALE_DOCUMENT_MARKER));
    }

    #[test]
    fn closing_one_page_keeps_other_pages_cache_and_active_refs() {
        let mut map = RefMap::new();
        add_document(&mut map, "page-a", "loader-a", "e1");
        map.on_page_leave("page-a");
        add_document(&mut map, "page-b", "loader-b", "e2");
        map.on_page_leave("page-b");
        assert!(map.on_frame_navigated("page-b", "main", "loader-b", true));
        map.on_page_closed("page-a");
        assert_eq!(
            map.resolve_entry("page-a", "e1").unwrap_err(),
            "Unknown ref: e1"
        );
        assert!(map.has_active_refs("page-b"));
        map.on_page_leave("page-b");
        assert!(map.on_frame_navigated("page-b", "main", "loader-b", true));
    }

    #[test]
    fn background_restore_does_not_replace_active_page() {
        let mut map = RefMap::new();
        add_document(&mut map, "page-a", "loader-a", "e1");
        map.on_page_leave("page-a");
        add_document(&mut map, "page-b", "loader-b", "e2");
        assert!(!map.on_frame_navigated("page-a", "main", "loader-a", true));
        assert!(map.has_active_refs("page-b"));
        assert!(map.get("e2").is_some());
        assert!(map
            .resolve_entry("page-a", "e1")
            .unwrap_err()
            .contains(STALE_DOCUMENT_MARKER));
        map.on_page_leave("page-b");
        assert!(map.on_frame_navigated("page-a", "main", "loader-a", true));
        assert!(map.has_active_refs("page-a"));
        map.on_page_leave("page-a");
        assert!(map.on_frame_navigated("page-b", "main", "loader-b", true));
        assert!(map.has_active_refs("page-b"));
    }

    #[test]
    fn closing_page_clears_refs_without_active_page() {
        let mut map = RefMap::new();
        map.add("e1".to_string(), Some(42), "button", "Go", None);
        map.on_page_closed("page");
        assert!(map.get("e1").is_none());
    }

    #[test]
    fn committing_changed_snapshot_archives_prior_document() {
        let mut map = RefMap::new();
        assert!(map.observe_document("other-page", None, Some("other-loader")));
        map.remember_durable_ref("other-page", None, 43, "e3");
        add_document(&mut map, "page", "loader-1", "e1");
        let mut staged = map.for_snapshot();
        add_document(&mut staged, "page", "loader-2", "e2");
        map.commit_snapshot(staged, "page");
        assert!(map.has_active_refs("page"));
        assert_eq!(map.durable_ref("other-page", None, 43), Some("e3"));
        assert!(map.on_frame_navigated("page", "main", "loader-1", true));
        assert!(map.get("e1").is_some());
        assert!(!map.get("e1").unwrap().allow_role_fallback);
    }

    #[tokio::test]
    async fn document_guard_survives_oopif_session_rebinding() {
        use futures_util::{SinkExt, StreamExt};
        use serde_json::json;
        use std::sync::{Arc, Mutex};

        let loader = Arc::new(Mutex::new("loader-1".to_string()));
        let server_loader = loader.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = ws.next().await {
                let Ok(text) = message.to_text() else {
                    continue;
                };
                let request: Value = serde_json::from_str(text).unwrap();
                let tree = if request["sessionId"] == "page" {
                    json!({"frame": {"id": "main"}, "childFrames": [
                        {"frame": {"id": "child", "parentId": "main"}}
                    ]})
                } else {
                    json!({"frame": {"id": "child", "parentId": "main", "loaderId": server_loader.lock().unwrap().clone()}})
                };
                ws.send(tokio_tungstenite::tungstenite::Message::Text(
                    json!({"id": request["id"], "result": {"frameTree": tree}}).to_string(),
                ))
                .await
                .unwrap();
            }
        });
        let client = CdpClient::connect(&url).await.unwrap();
        let mut map = RefMap::new();
        map.add_with_frame(
            "e1".to_string(),
            Some(42),
            "button",
            "Go",
            None,
            Some("child"),
        );
        map.bind_document("e1", "loader-1");
        let entry = map.get("e1").unwrap();
        for session in ["old-session", "new-session"] {
            let sessions = HashMap::from([("child".to_string(), session.to_string())]);
            assert!(
                ensure_ref_document_current(&client, "page", "e1", entry, &sessions)
                    .await
                    .is_ok()
            );
        }
        *loader.lock().unwrap() = "loader-2".to_string();
        let sessions = HashMap::from([("child".to_string(), "new-session".to_string())]);
        let error = ensure_ref_document_current(&client, "page", "e1", entry, &sessions)
            .await
            .unwrap_err();
        assert!(error.contains(STALE_DOCUMENT_MARKER));
        server.abort();
    }

    #[test]
    fn test_build_find_element_js_css() {
        let js = build_find_element_js("#submit-btn");
        assert!(js.contains("call(document, 'querySelector', \"#submit-btn\")"));
        assert!(!js.contains("evaluate"));
    }

    #[test]
    fn test_build_find_element_js_xpath() {
        let js = build_find_element_js("xpath=//button[@id='ok']");
        assert!(js.contains("call(document, 'evaluate', \"//button[@id='ok']\", document, null, XPathResult.FIRST_ORDERED_NODE_TYPE, null)"));
        assert!(!js.contains("querySelector"));
    }

    #[test]
    fn test_build_find_element_js_xpath_empty() {
        let js = build_find_element_js("xpath=");
        assert!(js.contains("call(document, 'evaluate'"));
    }

    #[test]
    fn test_build_find_element_js_not_xpath_prefix() {
        // "xpath" without "=" should be treated as CSS selector
        let js = build_find_element_js("xpath//div");
        assert!(js.contains("call(document, 'querySelector'"));
    }

    #[test]
    fn test_build_count_elements_js_css() {
        let js = build_count_elements_js(".item");
        assert!(js.contains("call(document, 'querySelectorAll', \".item\").length"));
        assert!(!js.contains("evaluate"));
    }

    #[test]
    fn test_build_count_elements_js_xpath() {
        let js = build_count_elements_js("xpath=//li");
        assert!(js.contains("call(document, 'evaluate', \"//li\", document, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null).snapshotLength"));
        assert!(!js.contains("querySelectorAll"));
    }

    // -----------------------------------------------------------------------
    // resolve_frame_session tests (Issue #925)
    // Cross-origin iframe elements must resolve to the dedicated session.
    // -----------------------------------------------------------------------

    #[test]
    fn test_cross_origin_element_uses_dedicated_session() {
        let mut iframe_sessions = HashMap::new();
        iframe_sessions.insert(
            "cross-origin-frame".to_string(),
            "iframe-session".to_string(),
        );

        let session = resolve_frame_session(
            Some("cross-origin-frame"),
            "parent-session",
            &iframe_sessions,
        );

        assert_eq!(session, "iframe-session");
    }

    #[test]
    fn test_same_origin_element_uses_parent_session() {
        let iframe_sessions = HashMap::new();

        let session = resolve_frame_session(
            Some("same-origin-frame"),
            "parent-session",
            &iframe_sessions,
        );

        assert_eq!(session, "parent-session");
    }

    #[test]
    fn test_main_frame_element_uses_parent_session() {
        let iframe_sessions = HashMap::new();

        let session = resolve_frame_session(None, "parent-session", &iframe_sessions);

        assert_eq!(session, "parent-session");
    }

    // -----------------------------------------------------------------------
    // Campaign: click and element resolution
    // -----------------------------------------------------------------------

    #[test]
    fn campaign_text_selector_needle_rejects_empty_and_whitespace() {
        assert_eq!(text_selector_needle("text=Save"), Some("Save"));
        assert_eq!(text_selector_needle("text= Save "), Some(" Save "));
        assert_eq!(text_selector_needle("text="), None);
        assert_eq!(text_selector_needle("text=  \t\n"), None);
        assert_eq!(text_selector_needle("#save"), None);
        assert_eq!(text_selector_needle("xpath=//b"), None);
    }

    #[test]
    fn campaign_text_selector_encodes_the_needle() {
        let js = build_find_element_js("text=a\"b\\c</script>");
        assert!(
            js.contains(r#""a\"b\\c</script>""#),
            "the needle must be JSON encoded: {js}"
        );
        assert!(!js.contains(".querySelector("));
        assert!(!js.contains("document.evaluate"));
    }

    #[test]
    fn campaign_text_selector_matches_leaves_and_counts_the_same() {
        let matcher = text_matcher_js("Save");
        assert!(matcher.contains("script: true, style: true, noscript: true, template: true"));
        assert!(
            matcher.contains("nonContent[(get(el, 'localName') || '').toLowerCase()]"),
            "non-content filtering must use the lowercase local name so SVG matches too: {matcher}"
        );
        assert!(matcher.contains("get(el, 'children').length > 0"));
        assert!(matcher.contains(".includes(needle)"));

        let find = build_find_element_js("text=Save");
        assert!(find.contains("[0] || null"), "{find}");
        let count = build_count_elements_js("text=a\"b");
        assert!(count.ends_with(").length"), "{count}");
        assert_eq!(build_find_element_js("text=   "), "null");
        assert_eq!(build_count_elements_js("text="), "0");
    }

    #[test]
    fn campaign_css_and_xpath_selectors_are_unchanged() {
        assert!(
            build_find_element_js("#save").contains("call(document, 'querySelector', \"#save\")")
        );
        assert!(build_find_element_js("xpath=//b").contains("call(document, 'evaluate'"));
        assert!(build_count_elements_js(".x")
            .contains("call(document, 'querySelectorAll', \".x\").length"));
        assert!(build_count_elements_js("xpath=//li").contains("snapshotLength"));
    }

    #[test]
    fn campaign_hidden_control_label_is_geometry_only() {
        assert!(HIDDEN_CONTROL_LABEL_JS.contains("el.localName !== 'input'"));
        assert!(HIDDEN_CONTROL_LABEL_JS.contains("type !== 'checkbox' && type !== 'radio'"));
        assert!(HIDDEN_CONTROL_LABEL_JS.contains("el.disabled"));
        assert!(HIDDEN_CONTROL_LABEL_JS.contains("rect.width === 0 || rect.height === 0"));
        assert!(HIDDEN_CONTROL_LABEL_JS.contains("boxStyle.clip && boxStyle.clip !== 'auto'"));
        assert!(
            HIDDEN_CONTROL_LABEL_JS.contains("boxStyle.clipPath && boxStyle.clipPath !== 'none'")
        );
        assert!(HIDDEN_CONTROL_LABEL_JS.contains("clippedBox(style)"));
        assert!(HIDDEN_CONTROL_LABEL_JS.contains("for (const label of (el.labels || []))"));
        assert!(
            HIDDEN_CONTROL_LABEL_JS.contains("label.control !== el"),
            "only a label whose control is the input may supply geometry"
        );
        assert!(
            HIDDEN_CONTROL_LABEL_JS
                .contains("const stubBox = (box) => box.width <= 1 && box.height <= 1;"),
            "the sr-only stub is judged by the label's own box"
        );
        assert!(
            HIDDEN_CONTROL_LABEL_JS.contains("|| stubBox(box)) return false;"),
            "a 1px label stub is never a press target"
        );
        assert!(
            !HIDDEN_CONTROL_LABEL_JS.contains("!clippedBox(labelStyle)"),
            "a whole-box clip-path still paints, so it must not reject the label"
        );
        assert!(
            HIDDEN_CONTROL_LABEL_JS
                .contains("requestAnimationFrame(() => requestAnimationFrame(resolve))"),
            "the label scroll must wait a double frame like a click does"
        );
        assert!(HIDDEN_CONTROL_LABEL_JS.contains("win.frameElement"));
        assert!(HIDDEN_CONTROL_LABEL_JS.contains("return label;"));
        assert!(!HIDDEN_CONTROL_LABEL_JS.contains("return el;"));
    }

    #[test]
    fn campaign_exact_temp_ref_keeps_frame_and_has_no_fallback() {
        let mut map = RefMap::new();
        map.add_exact_backend_node_in_frame("e9".to_string(), 42, Some("frame-1"));
        let entry = map.get("e9").unwrap();
        assert_eq!(entry.backend_node_id, Some(42));
        assert_eq!(entry.frame_id.as_deref(), Some("frame-1"));
        assert!(!entry.allow_role_fallback);
        assert!(entry.loader_id.is_none());

        map.bind_document("e9", "loader-1");
        assert_eq!(
            map.get("e9").unwrap().loader_id.as_deref(),
            Some("loader-1")
        );
    }

    #[test]
    fn campaign_enabled_predicate_reads_aria_disabled_on_the_element() {
        assert!(ELEMENT_ENABLED_JS.contains("aria-disabled"));
        assert!(ELEMENT_ENABLED_JS.contains("toLowerCase() !== 'true'"));
        assert!(ELEMENT_ENABLED_JS.contains("!this.disabled"));
        assert!(ELEMENT_ENABLED_JS.contains(":disabled"));
        assert!(!ELEMENT_ENABLED_JS.contains("parentElement"));
        assert!(!ELEMENT_ENABLED_JS.contains("closest"));
        assert!(
            !actionability_js().contains("aria-disabled"),
            "click actionability must not change"
        );
    }

    // -----------------------------------------------------------------------
    // Campaign: a covering link the selector path accepted
    // -----------------------------------------------------------------------

    /// The backend node id the mock browser reports for one object handle.
    fn selector_mock_backend(object_id: &str) -> i64 {
        match object_id {
            "el-1" | "measurement-1" => 42,
            "hit-in-frame" | "iso-hit" | "main-77" => 77,
            "overlay-in-frame" | "iso-overlay" | "main-78" => 78,
            "chain-node-0" | "main-1000" => 1000,
            "chain-node-1" | "main-1001" => 1001,
            "chain-node-2" | "main-1002" => 1002,
            "cover-node-0" | "main-4200" => 4200,
            "cover-node-1" | "main-4201" => 4201,
            "cover-node-2" | "main-4202" => 4202,
            _ => 0,
        }
    }

    /// A node handle, the shape `Runtime.getProperties` reports for an element.
    fn node_handle(object_id: &str) -> Value {
        serde_json::json!({
            "type": "object",
            "subtype": "node",
            "className": "HTMLAnchorElement",
            "objectId": object_id,
        })
    }

    /// The null RemoteObject `Runtime.getProperties` reports for a null property.
    fn null_handle() -> Value {
        serde_json::json!({ "type": "object", "subtype": "null", "value": null })
    }

    /// Which node of the mocked press path answers with press handlers: every
    /// node, the hit-tested child inside the accepted link, or the ancestor the
    /// press bubbles through above that link.
    #[derive(Clone, Copy)]
    enum PathListener {
        EveryNode,
        HitChild,
        AboveOverlay,
        /// The covered element itself, the node the agent asked to press.
        CoveredElement,
    }

    /// The `DOMDebugger.getEventListeners` reply for one node of the press path:
    /// only the node `on` names carries `reply`, and every other node reports a
    /// complete list without a press handler.
    fn path_listener_reply(
        reply: &Result<Value, String>,
        on: PathListener,
        object_id: &str,
    ) -> Result<Value, String> {
        let carries = match on {
            PathListener::EveryNode => true,
            PathListener::HitChild => object_id == "main-1000",
            PathListener::AboveOverlay => object_id == "main-1002",
            PathListener::CoveredElement => object_id == "main-4200",
        };
        if carries {
            reply.clone()
        } else {
            Ok(serde_json::json!({ "listeners": [] }))
        }
    }

    /// Runs `resolve_by_selector` against a mock browser whose measurement
    /// reports a clear point and, when `overlay` names a link, the node its point
    /// hit inside that link. The mocked press path is the hit node, the accepted
    /// link above it, and one ancestor above the link. `listeners` is what
    /// `DOMDebugger.getEventListeners` answers for `on`, so one node of the path
    /// can run a handler while the rest stay passive, and a failed command or a
    /// malformed reply can be exercised. `inside` is the containment check's
    /// answer; `None` makes that command fail.
    async fn selector_measurement_full(
        overlay: Option<Value>,
        hit: Option<Value>,
        on: PathListener,
        listeners: Result<Value, String>,
        inside: Option<bool>,
    ) -> (
        Result<PlacedClickPoint, String>,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    ) {
        let mut properties = vec![
            serde_json::json!({ "name": "x", "value": { "type": "number", "value": 120, "description": "120" } }),
            serde_json::json!({ "name": "y", "value": { "type": "number", "value": 240, "description": "240" } }),
            serde_json::json!({ "name": "reason", "value": { "type": "object", "subtype": "null", "value": null } }),
            serde_json::json!({ "name": "blocker", "value": { "type": "object", "subtype": "null", "value": null } }),
        ];
        if let Some(overlay) = overlay {
            properties.push(serde_json::json!({ "name": "overlay", "value": overlay }));
        }
        if let Some(hit) = hit {
            properties.push(serde_json::json!({ "name": "hit", "value": hit }));
        }
        let properties = serde_json::json!({ "result": properties });
        let (client, calls) = crate::native::test_support::mock_cdp(move |request| {
            match request["method"].as_str().unwrap_or_default() {
                "Runtime.evaluate" => Ok(serde_json::json!({
                    "result": { "type": "object", "objectId": "el-1" }
                })),
                "DOM.describeNode" => {
                    let object_id = request["params"]["objectId"].as_str().unwrap_or_default();
                    Ok(serde_json::json!({
                        "node": { "backendNodeId": selector_mock_backend(object_id) }
                    }))
                }
                "Page.getFrameTree" => Ok(serde_json::json!({
                    "frameTree": { "frame": { "id": "root-frame" } }
                })),
                "Page.createIsolatedWorld" => Ok(serde_json::json!({ "executionContextId": 7 })),
                "DOM.resolveNode" => {
                    let backend = request["params"]["backendNodeId"]
                        .as_i64()
                        .unwrap_or_default();
                    let object_id = if request["params"]["executionContextId"].is_number() {
                        match backend {
                            77 => "iso-hit".to_string(),
                            78 => "iso-overlay".to_string(),
                            other => format!("iso-{}", other),
                        }
                    } else {
                        format!("main-{}", backend)
                    };
                    Ok(serde_json::json!({
                        "object": { "type": "object", "objectId": object_id }
                    }))
                }
                "Runtime.callFunctionOn" => {
                    let js = request["params"]["functionDeclaration"]
                        .as_str()
                        .unwrap_or_default();
                    let owner = request["params"]["objectId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    if js.contains("localName === 'input'") {
                        Ok(serde_json::json!({ "result": { "value": false } }))
                    } else if js.contains("return this.length;") {
                        Ok(serde_json::json!({ "result": { "value": 3 } }))
                    } else if js.contains("return this[index];") {
                        let index = request["params"]["arguments"][0]["value"]
                            .as_u64()
                            .unwrap_or_default();
                        let prefix = if owner == "chain-covered" {
                            "cover-node"
                        } else {
                            "chain-node"
                        };
                        Ok(serde_json::json!({
                            "result": { "type": "object", "objectId": format!("{}-{}", prefix, index) }
                        }))
                    } else if js.contains("chain.push(node)") {
                        // The covered element's own path is a second walk, so it
                        // gets its own nodes.
                        let handle = if owner == "iso-42" {
                            "chain-covered"
                        } else {
                            "chain-1"
                        };
                        Ok(serde_json::json!({
                            "result": { "type": "object", "objectId": handle }
                        }))
                    } else if js.contains("if (node === overlay) return true;") {
                        match inside {
                            Some(inside) => {
                                Ok(serde_json::json!({ "result": { "type": "boolean", "value": inside } }))
                            }
                            None => Err("the link could not be read".to_string()),
                        }
                    } else {
                        Ok(serde_json::json!({
                            "result": { "type": "object", "objectId": "measurement-1" }
                        }))
                    }
                }
                "Runtime.getProperties" => Ok(properties.clone()),
                "DOMDebugger.getEventListeners" => {
                    let object_id = request["params"]["objectId"].as_str().unwrap_or_default();
                    path_listener_reply(&listeners, on, object_id)
                }
                _ => Ok(serde_json::json!({})),
            }
        })
        .await;
        let placed = resolve_by_selector(&client, "session", "a.covered", true, true).await;
        (placed, calls)
    }

    /// A measurement that accepts a covering link (`overlay`) or says plainly
    /// that none covers the element, with the hit node the link acceptance hands
    /// back. `listeners` answers every node of the press path.
    async fn selector_measurement(
        overlay: bool,
        listeners: Result<Value, String>,
    ) -> (
        Result<PlacedClickPoint, String>,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    ) {
        if overlay {
            selector_measurement_full(
                Some(node_handle("overlay-in-frame")),
                Some(node_handle("hit-in-frame")),
                PathListener::EveryNode,
                listeners,
                Some(true),
            )
            .await
        } else {
            selector_measurement_full(
                Some(null_handle()),
                Some(null_handle()),
                PathListener::EveryNode,
                listeners,
                Some(true),
            )
            .await
        }
    }

    /// Like `selector_measurement`, but with control over the whole `overlay`
    /// property. `None` omits the property from the measurement reply, and the
    /// hit node stays valid so a refusal is attributable to the link alone.
    async fn selector_measurement_reply(
        overlay: Option<Value>,
        listeners: Result<Value, String>,
    ) -> (
        Result<PlacedClickPoint, String>,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    ) {
        selector_measurement_full(
            overlay,
            Some(node_handle("hit-in-frame")),
            PathListener::EveryNode,
            listeners,
            Some(true),
        )
        .await
    }

    /// The object ids whose listeners a set of recorded CDP calls read.
    fn inspected_nodes(calls: &std::sync::Arc<std::sync::Mutex<Vec<Value>>>) -> Vec<String> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call["method"] == "DOMDebugger.getEventListeners")
            .filter_map(|call| call["params"]["objectId"].as_str().map(String::from))
            .collect()
    }

    #[tokio::test]
    async fn campaign_click_selector_accepts_a_listener_free_overlay_from_a_frame() {
        let (placed, calls) =
            selector_measurement(true, Ok(serde_json::json!({ "listeners": [] }))).await;
        let placed = placed.expect("a listener-free covering link places the press");
        assert_eq!(placed.point, ClickPoint { x: 120.0, y: 240.0 });
        assert_eq!(placed.delivery, Delivery::Pointer);
        assert_eq!(placed.backend_node_id, 42);
        // The whole press path is inspected, not just the link: the hit-tested
        // child, the link above it, and the ancestor the press bubbles through,
        // then the covered element and its own ancestors, whose handlers would
        // run on the press the agent asked for.
        assert_eq!(
            inspected_nodes(&calls),
            vec![
                "main-1000".to_string(),
                "main-1001".to_string(),
                "main-1002".to_string(),
                "main-4200".to_string(),
                "main-4201".to_string(),
                "main-4202".to_string()
            ],
            "every node of both press paths is inspected"
        );
        // The measurement ran once and answered with the link it validated, so
        // nothing hit-tests the point again for a different node.
        let calls = calls.lock().unwrap();
        let measurements: Vec<&Value> = calls
            .iter()
            .filter(|call| call["method"] == "Runtime.callFunctionOn")
            .filter(|call| {
                call["params"]["functionDeclaration"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("const blockerAt = ")
            })
            .collect();
        assert_eq!(measurements.len(), 1, "one measurement");
        assert_eq!(measurements[0]["params"]["returnByValue"], false);
    }

    /// The refusal a placement returned, for a case that must not place.
    fn refusal(placed: Result<PlacedClickPoint, String>) -> String {
        match placed {
            Ok(_) => panic!("expected the press to be refused"),
            Err(error) => error,
        }
    }

    #[tokio::test]
    async fn campaign_click_selector_rejects_a_covering_link_that_runs_its_own_handler() {
        let (placed, calls) = selector_measurement(
            true,
            Ok(serde_json::json!({ "listeners": [{ "type": "click" }] })),
        )
        .await;
        let error = refusal(placed);
        assert!(error.contains("runs its own press handler"), "{error}");
        assert!(error.contains("a.covered"), "{error}");
        assert_eq!(inspected_nodes(&calls).len(), 1);
    }

    #[tokio::test]
    async fn campaign_click_selector_rejects_a_listener_on_the_hit_tested_child() {
        // The link itself is passive; the child the point actually hit runs the
        // handler, so a press would run that page code and the equivalence is
        // refused.
        let (placed, calls) = selector_measurement_full(
            Some(node_handle("overlay-in-frame")),
            Some(node_handle("hit-in-frame")),
            PathListener::HitChild,
            Ok(serde_json::json!({ "listeners": [{ "type": "mousedown" }] })),
            Some(true),
        )
        .await;
        let error = refusal(placed);
        assert!(error.contains("runs its own press handler"), "{error}");
        assert_eq!(
            inspected_nodes(&calls),
            vec!["main-1000".to_string()],
            "the hit-tested child is inspected first, and its handler refuses the press"
        );
    }

    #[tokio::test]
    async fn campaign_click_selector_rejects_a_covered_element_that_runs_its_own_handler() {
        // The overlay link and the node the point hit are passive, but the link
        // being covered runs a click handler added with `addEventListener`. That
        // handler would run on the press the agent asked for and not on the press
        // the overlay receives, so the two are not the same press.
        let (placed, calls) = selector_measurement_full(
            Some(node_handle("overlay-in-frame")),
            Some(node_handle("hit-in-frame")),
            PathListener::CoveredElement,
            Ok(serde_json::json!({ "listeners": [{ "type": "click" }] })),
            Some(true),
        )
        .await;
        let error = refusal(placed);
        assert!(error.contains("runs its own press handler"), "{error}");
        assert!(error.contains("a.covered"), "{error}");
        assert_eq!(
            inspected_nodes(&calls),
            vec![
                "main-1000".to_string(),
                "main-1001".to_string(),
                "main-1002".to_string(),
                "main-4200".to_string()
            ],
            "the covered element is read once the overlay's own path is quiet"
        );
    }

    #[tokio::test]
    async fn campaign_click_selector_rejects_a_listener_above_the_overlay_link() {
        // A delegated handler above the link sees the press the same way, so the
        // press path above the link is inspected too.
        let (placed, _) = selector_measurement_full(
            Some(node_handle("overlay-in-frame")),
            Some(node_handle("hit-in-frame")),
            PathListener::AboveOverlay,
            Ok(serde_json::json!({ "listeners": [{ "type": "pointerup" }] })),
            Some(true),
        )
        .await;
        let error = refusal(placed);
        assert!(error.contains("runs its own press handler"), "{error}");
    }

    #[tokio::test]
    async fn campaign_click_selector_refuses_a_hit_node_that_left_the_link() {
        // The link the measurement accepted must still hold the node the point
        // hit, or the press cannot be shown to reach the same place.
        for inside in [Some(false), None] {
            let (placed, _) = selector_measurement_full(
                Some(node_handle("overlay-in-frame")),
                Some(node_handle("hit-in-frame")),
                PathListener::EveryNode,
                Ok(serde_json::json!({ "listeners": [] })),
                inside,
            )
            .await;
            let error = refusal(placed);
            assert!(
                error.contains("no longer hit-tests inside that link"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn campaign_click_selector_refuses_when_listener_inspection_is_unavailable() {
        for unavailable in [
            Err("DOMDebugger.getEventListeners is not supported".to_string()),
            Ok(serde_json::json!({})),
            Ok(serde_json::json!({ "listeners": { "length": 0 } })),
            Ok(serde_json::json!({ "listeners": [{ "type": null }] })),
        ] {
            let (placed, _) = selector_measurement(true, unavailable).await;
            let error = refusal(placed);
            assert!(
                error.contains("did not report whether the link runs a press handler"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn campaign_click_selector_never_inspects_listeners_without_a_covering_link() {
        let (placed, calls) =
            selector_measurement(false, Ok(serde_json::json!({ "listeners": [] }))).await;
        assert!(placed.is_ok());
        assert!(inspected_nodes(&calls).is_empty());
    }

    #[tokio::test]
    async fn campaign_click_selector_requires_the_link_and_the_hit_node() {
        // The browser's null RemoteObjects are the only reply that lets valid
        // coordinates place the press without inspecting a path.
        let (placed, _) =
            selector_measurement(false, Ok(serde_json::json!({ "listeners": [] }))).await;
        assert!(placed.is_ok());

        // A missing property or anything that is neither a plain null
        // RemoteObject nor a node handle leaves the covering link unknown, so
        // the press is refused even though the reply carries usable coordinates.
        for reply in [
            None,
            // A bare JSON null is not the object the browser describes.
            Some(Value::Null),
            // The null subtype must be an object and carry no node handle.
            Some(serde_json::json!({ "type": "string", "subtype": "null", "value": null })),
            Some(
                serde_json::json!({ "type": "object", "subtype": "null", "value": null, "objectId": "overlay-in-frame" }),
            ),
            Some(
                serde_json::json!({ "type": "object", "subtype": "null", "value": null, "objectId": null }),
            ),
            // A non-node object is never the covering link, even with a handle.
            Some(
                serde_json::json!({ "type": "object", "subtype": "array", "objectId": "overlay-in-frame" }),
            ),
            Some(
                serde_json::json!({ "type": "object", "subtype": "date", "objectId": "overlay-in-frame" }),
            ),
            // The node subtype must be an object with a string handle.
            Some(
                serde_json::json!({ "type": "string", "subtype": "node", "objectId": "overlay-in-frame" }),
            ),
            Some(serde_json::json!({ "type": "object", "subtype": "node" })),
            Some(serde_json::json!({ "type": "object", "subtype": "node", "objectId": 7 })),
            Some(serde_json::json!({ "type": "object", "subtype": "node", "objectId": null })),
            Some(serde_json::json!({ "type": "undefined" })),
            Some(serde_json::json!({ "type": "string", "value": "overlay-in-frame" })),
            Some(serde_json::json!({ "type": "object", "objectId": 7 })),
        ] {
            let (placed, calls) =
                selector_measurement_reply(reply, Ok(serde_json::json!({ "listeners": [] }))).await;
            let error = refusal(placed);
            assert!(
                error.contains("did not say whether a link covers it"),
                "{error}"
            );
            assert!(
                inspected_nodes(&calls).is_empty(),
                "no listener check without a known link"
            );
        }
    }

    #[tokio::test]
    async fn campaign_click_selector_refuses_a_half_named_acceptance() {
        // A node handle for the link without the node the point hit, and the
        // reverse, both leave the press unattributable, so neither is inspected.
        for (overlay, hit) in [
            (Some(node_handle("overlay-in-frame")), Some(null_handle())),
            (Some(null_handle()), Some(node_handle("hit-in-frame"))),
            (Some(node_handle("overlay-in-frame")), None),
            (None, Some(node_handle("hit-in-frame"))),
        ] {
            let (placed, calls) = selector_measurement_full(
                overlay,
                hit,
                PathListener::EveryNode,
                Ok(serde_json::json!({ "listeners": [] })),
                Some(true),
            )
            .await;
            let error = refusal(placed);
            assert!(
                error.contains("did not say whether a link covers it"),
                "{error}"
            );
            assert!(
                inspected_nodes(&calls).is_empty(),
                "no listener check without both nodes"
            );
        }
    }

    #[test]
    fn campaign_click_blocker_hands_back_the_hit_node_it_validated() {
        // The selector path inspects the node the measurement hit, and the
        // comparator refuses a link in another document, so a link found by
        // descending into a same-origin iframe never stands in for a covered
        // link in the outer document.
        let blocker = blocker_at_js();
        assert!(blocker.contains("accepted.overlay = overlay;"));
        assert!(blocker.contains("accepted.hit = hit;"));
        assert!(blocker.contains("overlay.ownerDocument !== link.ownerDocument"));
        let measurement = measure_click_point_js(true);
        assert!(
            measurement.contains("const accepted = { overlay: null, hit: null };"),
            "{measurement}"
        );
        assert!(measurement.contains("hit: blocker ? null : accepted.hit"));
    }
}
