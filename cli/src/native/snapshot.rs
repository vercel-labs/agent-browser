use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::cdp::client::CdpClient;
use super::cdp::types::{AXNode, AXProperty, AXValue, GetFullAXTreeResult};
use super::dom_walk::DOM_ACCESS_JS;
use super::element::{normalize_ax_role, parse_ref, resolve_ax_session, unrendered_ref, RefMap};

#[cfg(test)]
mod document_identity_regressions {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    async fn observe_documents(documents: &[Option<&str>], sessions: &[&str]) -> Vec<String> {
        let document = Arc::new(Mutex::new(None::<String>));
        let server_document = document.clone();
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
                let result = match request["method"].as_str().unwrap() {
                    "Page.getFrameTree" => json!({"frameTree": {"frame": {
                        "id": "child", "loaderId": server_document.lock().unwrap().clone()
                    }}}),
                    "Accessibility.getFullAXTree" => json!({"nodes": [{
                        "nodeId": "1", "role": {"type": "role", "value": "button"},
                        "name": {"type": "string", "value": "Buy"}, "backendDOMNodeId": 42
                    }]}),
                    "Runtime.evaluate" => json!({"result": {"type": "object", "value": []}}),
                    _ => json!({}),
                };
                ws.send(tokio_tungstenite::tungstenite::Message::Text(
                    json!({"id": request["id"], "result": result}).to_string(),
                ))
                .await
                .unwrap();
            }
        });
        let client = CdpClient::connect(&url).await.unwrap();
        let mut refs = RefMap::new();
        let mut observations = Vec::new();
        for (loader, session) in documents.iter().zip(sessions) {
            *document.lock().unwrap() = loader.map(str::to_string);
            refs.begin_snapshot();
            take_snapshot(
                &client,
                "parent-session",
                &SnapshotOptions::default(),
                &RefMap::new(),
                &mut refs,
                Some("child"),
                &HashMap::from([("child".into(), session.to_string())]),
            )
            .await
            .unwrap();
            observations.push(refs.entries_sorted()[0].0.clone());
        }
        server.abort();
        observations
    }

    #[tokio::test]
    async fn durable_refs_invalidate_replaced_iframe_document() {
        let refs =
            observe_documents(&[Some("a"), Some("a"), Some("b")], &["child-session"; 3]).await;
        assert_eq!(refs[0], refs[1], "same document should preserve refs");
        assert_ne!(
            refs[1], refs[2],
            "replacement document must not reuse a ref for backend ID 42"
        );
    }

    #[tokio::test]
    async fn durable_refs_survive_iframe_session_rebinding() {
        let refs = observe_documents(
            &[Some("a"), Some("a"), Some("b")],
            &["session-a", "session-b", "session-b"],
        )
        .await;
        assert_eq!(refs[0], refs[1], "same frame and loader preserve refs");
        assert_ne!(refs[1], refs[2], "replaced loader invalidates refs");
    }

    #[tokio::test]
    async fn durable_refs_do_not_share_unknown_document() {
        let refs = observe_documents(
            &[None, None, Some("a"), None, Some("a")],
            &["child-session"; 5],
        )
        .await;
        let unique: std::collections::HashSet<_> = refs.iter().collect();
        assert_eq!(
            unique.len(),
            refs.len(),
            "unknown identity must break continuity: {refs:?}"
        );
    }
}

pub(crate) const INTERACTIVE_ROLES: &[&str] = &[
    "button",
    "link",
    "textbox",
    "checkbox",
    "radio",
    "combobox",
    "listbox",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "option",
    "searchbox",
    "slider",
    "spinbutton",
    "switch",
    "tab",
    "treeitem",
    "DisclosureTriangle",
    "ColorWell",
    "Iframe",
];

pub(crate) const TABLE_CELL_ROLES: &[&str] = &["cell", "gridcell", "columnheader", "rowheader"];

pub(crate) const CONTENT_ROLES: &[&str] = &[
    "heading",
    "listitem",
    "article",
    "region",
    "main",
    "navigation",
];

const STRUCTURAL_ROLES: &[&str] = &[
    "generic",
    "group",
    "list",
    "table",
    "row",
    "rowgroup",
    "grid",
    "treegrid",
    "menu",
    "menubar",
    "toolbar",
    "tablist",
    "tree",
    "directory",
    "document",
    "application",
    "presentation",
    "none",
    "WebArea",
    "RootWebArea",
];

const ZERO_WIDTH_CHARS: &[char] = &[
    '\u{FEFF}', // BOM / Zero Width No-Break Space
    '\u{200B}', // Zero Width Space
    '\u{200C}', // Zero Width Non-Joiner
    '\u{200D}', // Zero Width Joiner
    '\u{2060}', // Word Joiner
];

fn normalize_snapshot_name(name: &str) -> String {
    name.chars()
        .filter_map(|ch| match ch {
            '\u{00A0}' => Some(' '),
            ch if ZERO_WIDTH_CHARS.contains(&ch) => None,
            ch => Some(ch),
        })
        .collect()
}

/// Whether two accessibility strings show the same non-whitespace text.
fn same_snapshot_text(left: &str, right: &str) -> bool {
    let compact = |text: &str| {
        normalize_snapshot_name(text)
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect::<String>()
    };
    let left = compact(left);
    !left.is_empty() && left == compact(right)
}

/// Longest displayed length of one hint component, in Unicode scalars.
const HINT_COMPONENT_MAX: usize = 48;
/// How much of a control's row text the hint keeps for collision resolution.
const HINT_ROW_SAMPLE_MAX: usize = 512;
/// Longest row window inside an `in:` component so the whole component stays within
/// `HINT_COMPONENT_MAX` once the `in:` prefix is added.
const HINT_ROW_WINDOW_MAX: usize = HINT_COMPONENT_MAX - "in:".len();
/// How many neighbouring windows `unique_window` tries before it hashes the row.
const MAX_NEIGHBOR_STEPS: usize = 48;

/// Keeps at most `max` Unicode scalars, never splitting a scalar.
fn clip_scalars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The structured pieces of a control hint. The row sample stays separate from the joined
/// display string so colliding hints are resolved on the row text itself rather than on a
/// `"; "` split of page-controlled words.
#[derive(Clone, Default)]
struct HintParts {
    icon: String,
    img: String,
    key: String,
    row: String,
}

impl HintParts {
    /// Reads the object `HINT_FUNCTION` returns. Returns `None` when every piece is empty.
    fn from_value(value: &Value) -> Option<Self> {
        let field = |name: &str| {
            value
                .get(name)
                .and_then(Value::as_str)
                .map(|text| clip_scalars(text.trim(), HINT_ROW_SAMPLE_MAX))
                .unwrap_or_default()
        };
        let parts = Self {
            icon: field("icon"),
            img: field("img"),
            key: field("key"),
            row: field("row"),
        };
        parts.has_any().then_some(parts)
    }

    fn has_any(&self) -> bool {
        !(self.icon.is_empty() && self.img.is_empty() && self.key.is_empty() && self.row.is_empty())
    }

    /// The printed hint, using the stored row sample.
    fn display(&self) -> Option<String> {
        self.display_with_row(&self.row)
    }

    /// The printed hint with `row` in place of the stored sample.
    fn display_with_row(&self, row: &str) -> Option<String> {
        let components = [
            (!self.icon.is_empty()).then(|| format!("icon:{}", self.icon)),
            (!self.img.is_empty()).then(|| format!("img:{}", self.img)),
            (!self.key.is_empty()).then(|| self.key.clone()),
            (!row.is_empty()).then(|| format!("in:{row}")),
        ]
        .into_iter()
        .flatten()
        .map(|component| clip_scalars(&component, HINT_COMPONENT_MAX))
        .collect::<Vec<_>>();
        (!components.is_empty()).then(|| components.join("; "))
    }
}

/// Fills each hint from its structured pieces, then disambiguates the groups that would print
/// the same `in:` window. Groups are built once from the base hints, so a rewritten window can
/// never feed back into another pass.
fn apply_hint_displays(nodes: &mut [TreeNode]) {
    let hinted: Vec<usize> = nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.hint_parts.is_some())
        .map(|(idx, _)| idx)
        .collect();
    if hinted.is_empty() {
        return;
    }
    for &idx in &hinted {
        let node = &mut nodes[idx];
        node.hint = node.hint_parts.as_ref().and_then(HintParts::display);
    }

    // Every hint a (role, name) already prints stays reserved, so a rewritten window can never
    // land on a row that was distinct before this pass. Mutate each bucket's set in place (never
    // cloning the set per collision group) and skip groups whose samples are all identical so
    // adversarial pages with many colliding pairs stay strictly O(N).
    let mut bucket_hints: HashMap<(String, String), HashSet<String>> = HashMap::new();
    for &idx in &hinted {
        let node = &nodes[idx];
        if let Some(hint) = node.hint.as_ref() {
            bucket_hints
                .entry((node.role.clone(), node.name.clone()))
                .or_default()
                .insert(hint.clone());
        }
    }
    for group in &hint_collision_groups(nodes, &hinted) {
        let first_row = nodes[group[0]]
            .hint_parts
            .as_ref()
            .map(|parts| parts.row.as_str())
            .unwrap_or_default();
        if group.iter().skip(1).all(|&idx| {
            nodes[idx]
                .hint_parts
                .as_ref()
                .map(|parts| parts.row.as_str())
                .unwrap_or_default()
                == first_row
        }) {
            continue;
        }
        let key = (nodes[group[0]].role.clone(), nodes[group[0]].name.clone());
        let own_hint = nodes[group[0]].hint.clone().unwrap_or_default();
        let used = bucket_hints.entry(key).or_default();
        used.remove(&own_hint);
        disambiguate_hint_group(nodes, group, used);
    }
}

/// Indices of hinted nodes that share a printed hint and carry a row sample, grouped by role,
/// name and hint.
fn hint_collision_groups(nodes: &[TreeNode], hinted: &[usize]) -> Vec<Vec<usize>> {
    let mut groups: HashMap<(String, String, String), Vec<usize>> = HashMap::new();
    for &idx in hinted {
        let node = &nodes[idx];
        let (Some(parts), Some(hint)) = (&node.hint_parts, node.hint.as_ref()) else {
            continue;
        };
        if parts.row.is_empty() {
            continue;
        }
        groups
            .entry((node.role.clone(), node.name.clone(), hint.clone()))
            .or_default()
            .push(idx);
    }
    let mut groups: Vec<Vec<usize>> = groups
        .into_values()
        .filter(|group| group.len() > 1)
        .collect();
    groups.sort();
    groups
}

/// Gives every distinct row in a collision group its own bounded `in:` window, chosen so no two
/// distinct samples share one. Rows with an identical sample keep one shared hint. `used` starts
/// with the hints the same (role, name) already prints elsewhere and is extended with each pick.
fn disambiguate_hint_group(nodes: &mut [TreeNode], group: &[usize], used: &mut HashSet<String>) {
    let mut sample_of: Vec<usize> = Vec::with_capacity(group.len());
    let mut windows: Vec<String> = Vec::new();
    {
        let mut samples: Vec<&str> = Vec::new();
        let mut sample_node: Vec<usize> = Vec::new();
        let mut index: HashMap<&str, usize> = HashMap::with_capacity(group.len());
        for &idx in group {
            let row = nodes[idx]
                .hint_parts
                .as_ref()
                .map(|parts| parts.row.as_str())
                .unwrap_or_default();
            let sample = match index.get(row) {
                Some(&sample) => sample,
                None => {
                    let sample = samples.len();
                    samples.push(row);
                    sample_node.push(idx);
                    index.insert(row, sample);
                    sample
                }
            };
            sample_of.push(sample);
        }
        if samples.len() < 2 {
            return;
        }

        windows.reserve(samples.len());
        for (position, sample) in samples.iter().enumerate() {
            let row: Vec<char> = sample.chars().collect();
            let reference: Vec<char> = samples[if position == 0 { 1 } else { 0 }].chars().collect();
            let differing = first_difference(&row, &reference).unwrap_or(0);
            let parts = nodes[sample_node[position]]
                .hint_parts
                .as_ref()
                .expect("hinted node");
            let window = unique_window(parts, &row, differing, used);
            used.insert(hint_display(parts, &window));
            windows.push(window);
        }
    }

    for (&idx, &sample) in group.iter().zip(&sample_of) {
        let Some(parts) = nodes[idx].hint_parts.as_ref() else {
            continue;
        };
        nodes[idx].hint = parts.display_with_row(&windows[sample]);
    }
}

/// The printed hint a window produces, used to compare candidates against hints already in use.
fn hint_display(parts: &HintParts, window: &str) -> String {
    parts.display_with_row(window).unwrap_or_default()
}

/// The first scalar where two rows differ, or where the shorter row ends.
fn first_difference(row: &[char], other: &[char]) -> Option<usize> {
    row.iter()
        .zip(other)
        .position(|(left, right)| left != right)
        .or_else(|| (row.len() != other.len()).then_some(row.len().min(other.len())))
}

/// Start of the window centered on `differing`. The window starts inside the current word only
/// when backing up to a word boundary would drop the differing scalar, so long unbroken words
/// still show what sets the row apart.
fn differing_window_start(row: &[char], differing: usize) -> usize {
    let mut start = differing.saturating_sub(HINT_ROW_WINDOW_MAX / 2);
    if start > 0 && !row[start - 1].is_whitespace() {
        let mut candidate = start;
        while candidate < differing && !row[candidate].is_whitespace() {
            candidate += 1;
        }
        if candidate < differing {
            while candidate < differing && row[candidate].is_whitespace() {
                candidate += 1;
            }
            start = candidate;
        }
    }
    start.min(row.len().saturating_sub(HINT_ROW_WINDOW_MAX))
}

/// Row text from `start`, bounded to `HINT_ROW_WINDOW_MAX` scalars.
fn row_window(row: &[char], start: usize) -> String {
    let start = start.min(row.len());
    let end = (start + HINT_ROW_WINDOW_MAX).min(row.len());
    row[start..end]
        .iter()
        .collect::<String>()
        .trim()
        .to_string()
}

/// A window for `row` whose printed hint is not already in use. Tries the preferred start first,
/// then expands outward in a bounded neighborhood around it before falling back to a short
/// hashed window, avoiding per-sample sorting of every offset on adversarial pages.
fn unique_window(
    parts: &HintParts,
    row: &[char],
    differing: usize,
    used: &HashSet<String>,
) -> String {
    if row.is_empty() {
        return String::new();
    }
    let preferred = differing_window_start(row, differing);
    let last_start = row.len().saturating_sub(HINT_ROW_WINDOW_MAX);
    let try_start = |start: usize| -> Option<String> {
        let window = row_window(row, start);
        (!used.contains(&hint_display(parts, &window))).then_some(window)
    };
    if let Some(window) = try_start(preferred) {
        return window;
    }
    for delta in 1..=MAX_NEIGHBOR_STEPS {
        if let Some(left) = preferred.checked_sub(delta) {
            if let Some(window) = try_start(left) {
                return window;
            }
        }
        let right = preferred + delta;
        if right <= last_start {
            if let Some(window) = try_start(right) {
                return window;
            }
        }
    }
    hashed_window(parts, row, preferred, used)
}

/// Last-resort window for a sample whose every candidate hint is already taken. Bounded so the
/// whole `in:` component still fits the hint cap, and salted until the hint is unused.
fn hashed_window(parts: &HintParts, row: &[char], start: usize, used: &HashSet<String>) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    row.hash(&mut hasher);
    let hash = hasher.finish() & 0xffff_ffff;
    let base = clip_scalars(&row_window(row, start), HINT_ROW_WINDOW_MAX - 14);
    for salt in 0..=used.len() {
        let window = format!("{base}#{hash:08x}{salt:02x}");
        if !used.contains(&hint_display(parts, &window)) {
            return window;
        }
    }
    format!("{base}#{hash:08x}{:02x}", used.len() + 1)
}

#[derive(Clone, Default)]
pub struct SnapshotOptions {
    pub selector: Option<String>,
    pub interactive: bool,
    pub compact: bool,
    pub depth: Option<usize>,
    pub urls: bool,
}

pub struct SnapshotRefContext<'a> {
    pub node_contexts: &'a HashMap<i64, String>,
    pub session_id: &'a str,
    pub frame_id: Option<&'a str>,
    pub document_is_known: bool,
}

/// A rendered snapshot and the refs its text actually shows.
pub struct SnapshotOutput {
    pub tree: String,
    pub refs: Vec<String>,
}

struct TreeNode {
    role: String,
    name: String,
    display_name: Option<String>,
    level: Option<i64>,
    checked: Option<String>,
    expanded: Option<bool>,
    selected: Option<bool>,
    disabled: Option<bool>,
    required: Option<bool>,
    value_text: Option<String>,
    backend_node_id: Option<i64>,
    children: Vec<usize>,
    parent_idx: Option<usize>,
    has_ref: bool,
    ref_id: Option<String>,
    depth: usize,
    cursor_info: Option<CursorElementInfo>,
    url: Option<String>,
    hint: Option<String>,
    hint_parts: Option<HintParts>,
}

impl TreeNode {
    // Create an empty node
    fn empty() -> Self {
        Self {
            role: String::new(),
            name: String::new(),
            display_name: None,
            level: None,
            checked: None,
            expanded: None,
            selected: None,
            disabled: None,
            required: None,
            value_text: None,
            backend_node_id: None,
            children: Vec::new(),
            parent_idx: None,
            has_ref: false,
            ref_id: None,
            depth: 0,
            cursor_info: None,
            url: None,
            hint: None,
            hint_parts: None,
        }
    }

    fn clear(&mut self) {
        self.role = String::new();
        self.name = String::new();
        self.display_name = None;
        self.level = None;
        self.checked = None;
        self.expanded = None;
        self.selected = None;
        self.disabled = None;
        self.required = None;
        self.value_text = None;
        self.backend_node_id = None;
        self.children.clear();
        self.parent_idx = None;
        self.has_ref = false;
        self.url = None;
        self.ref_id = None;
        self.depth = 0;
        self.cursor_info = None;
    }

    /// The name an interactive snapshot prints: the accessible name, or the cursor-interactive text when that is empty.
    fn label(&self) -> &str {
        match &self.cursor_info {
            Some(cursor_info) if self.name.is_empty() => &cursor_info.text,
            _ => &self.name,
        }
    }
}

/// How a ref's printed role and label identify it among the refs of one snapshot.
enum LabelState {
    Unique,
    Shared,
    Empty,
}

/// The type of a hidden form input found inside a cursor-interactive element.
#[derive(Clone, Copy)]
enum HiddenInputKind {
    Radio,
    Checkbox,
}

impl HiddenInputKind {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "radio" => Some(Self::Radio),
            "checkbox" => Some(Self::Checkbox),
            _ => None,
        }
    }

    fn as_role(&self) -> &str {
        match self {
            Self::Radio => "radio",
            Self::Checkbox => "checkbox",
        }
    }
}

/// Information about a cursor-interactive element (elements with cursor:pointer, onclick, tabindex, etc.)
#[derive(Clone)]
pub(crate) struct CursorElementInfo {
    kind: String, // "clickable", "focusable", "editable"
    hints: Vec<String>,
    text: String, // textContent from the DOM element (fallback when ARIA name is empty)
    hidden_input_kind: Option<HiddenInputKind>,
    hidden_input_checked: Option<String>, // "true", "false", or "mixed" (tristate)
    native: bool, // native tag (a, summary, ...): dropped when the AX pass already gives it an interactive role
}

struct RoleNameTracker {
    counts: HashMap<String, usize>,
    entries: Vec<(usize, String)>,
}

impl RoleNameTracker {
    fn new() -> Self {
        Self {
            counts: HashMap::new(),
            entries: Vec::new(),
        }
    }

    /// The tracker key for a role and accessible name, normalized to match AX role lookup.
    fn key(role: &str, name: &str) -> String {
        format!(
            "{}:{}",
            super::actions::normalize_ax_role(role),
            super::actions::normalize_ws(name)
        )
    }

    fn track(&mut self, role: &str, name: &str, node_idx: usize) -> usize {
        let key = Self::key(role, name);
        let count = self.counts.entry(key.clone()).or_insert(0);
        let nth = *count;
        *count += 1;
        self.entries.push((node_idx, key));
        nth
    }

    fn get_duplicates(&self) -> HashMap<String, usize> {
        self.counts
            .iter()
            .filter(|(_, &count)| count > 1)
            .map(|(key, &count)| (key.clone(), count))
            .collect()
    }
}

/// Builds a replacement snapshot and ref map without changing the live map.
pub async fn stage_snapshot(
    client: &CdpClient,
    session_id: &str,
    options: &SnapshotOptions,
    ref_map: &RefMap,
    frame_id: Option<&str>,
    iframe_sessions: &HashMap<String, String>,
) -> Result<(SnapshotOutput, RefMap), String> {
    let mut staged = ref_map.for_snapshot();
    let tree = take_snapshot(
        client,
        session_id,
        options,
        ref_map,
        &mut staged,
        frame_id,
        iframe_sessions,
    )
    .await?;
    Ok((tree, staged))
}

pub(crate) const MAX_IFRAME_SNAPSHOT_DEPTH: usize = 4;
pub(crate) const MAX_SNAPSHOT_TREE_DEPTH: usize = 512;

/// Renders the page, or the subtree `options.selector` names, and records its refs in `ref_map`.
/// A `-s @ref` scope is looked up in `issued` and always walks from the main frame, so the
/// refs outside it stay issued.
pub async fn take_snapshot(
    client: &CdpClient,
    session_id: &str,
    options: &SnapshotOptions,
    issued: &RefMap,
    ref_map: &mut RefMap,
    frame_id: Option<&str>,
    iframe_sessions: &HashMap<String, String>,
) -> Result<SnapshotOutput, String> {
    client
        .send_command_no_params("DOM.enable", Some(session_id))
        .await?;
    client
        .send_command_no_params("Accessibility.enable", Some(session_id))
        .await?;

    let scope_ref = options.selector.as_deref().and_then(parse_ref);
    let selector_scope = match (options.selector.as_deref(), &scope_ref) {
        (Some(selector), Some(ref_id)) => Some(SelectorScope {
            frame: issued.resolve_entry(session_id, ref_id)?.frame_id.clone(),
            ids: ref_backend_ids(client, session_id, issued, selector, iframe_sessions).await?,
        }),
        (Some(selector), None) => {
            let resolved = resolve_selector_backend_ids(client, session_id, selector).await;
            let _ = client
                .send_command(
                    "Runtime.releaseObjectGroup",
                    Some(serde_json::json!({ "objectGroup": SELECTOR_SCOPE_GROUP })),
                    Some(session_id),
                )
                .await;
            Some(SelectorScope {
                frame: frame_id.map(str::to_string),
                ids: resolved?,
            })
        }
        (None, _) => None,
    };
    let frame_id = if scope_ref.is_some() { None } else { frame_id };

    let mut visited = HashSet::new();
    let parent_session = match frame_id {
        Some(fid) => {
            if let Ok(top_tree) = client
                .send_command_no_params("Page.getFrameTree", Some(session_id))
                .await
            {
                if let Some(top_id) = top_tree
                    .pointer("/frameTree/frame/id")
                    .and_then(Value::as_str)
                {
                    ref_map.set_main_frame(session_id, top_id);
                }
                let top_loader = frame_loader(&top_tree["frameTree"], None);
                ref_map.observe_document(session_id, None, top_loader);
            }
            visited.insert(fid.to_string());
            super::element::find_frame_host_session(client, session_id, fid, iframe_sessions)
                .await
                .unwrap_or_else(|_| session_id.to_string())
        }
        None => session_id.to_string(),
    };
    let lines = take_snapshot_inner(
        client,
        session_id,
        &parent_session,
        options,
        selector_scope.as_ref(),
        ref_map,
        frame_id,
        iframe_sessions,
        0,
        &mut visited,
    )
    .await?;
    Ok(finish_snapshot(lines, options))
}

/// The DOM subtrees a `-s` scope renders, in the frame whose document holds them.
struct SelectorScope {
    frame: Option<String>,
    ids: HashMap<i64, usize>,
}

/// Whether a modal dialog candidate is on screen. Chrome drops the dialogs it hides with
/// `display: none` or `aria-hidden="true"`, but it keeps a closed, transparent, off-canvas,
/// clipped, or sizeless one in the accessibility tree, so the element, its composited style,
/// and the viewport decide together. A dialog that cannot be seen must never hide the page, so
/// every ambiguous case answers "not visible".
pub(crate) const MODAL_VISIBLE_BODY: &str = r#"
    if (get(this, 'localName') === 'dialog' && !get(this, 'open')) return false;
    const style = window.getComputedStyle(this);
    if (style.display === 'none') return false;
    if (style.visibility === 'hidden' || style.visibility === 'collapse') return false;
    const self = this;
    const check = get(self, 'checkVisibility');
    if (typeof check === 'function') {
        const options = { opacityProperty: true, visibilityProperty: true, contentVisibilityAuto: true };
        if (!check.call(self, options)) return false;
    } else {
        for (let el = self; el; el = get(el, 'parentElement')) {
            if (parseFloat(window.getComputedStyle(el).opacity) === 0) return false;
        }
    }
    const rect = call(self, 'getBoundingClientRect');
    if (!(rect.width > 0) || !(rect.height > 0)) return false;
    const docEl = get(document, 'documentElement');
    const viewWidth = get(docEl, 'clientWidth') || window.innerWidth;
    const viewHeight = get(docEl, 'clientHeight') || window.innerHeight;
    const screen = {
        left: Math.max(rect.left, 0),
        top: Math.max(rect.top, 0),
        right: Math.min(rect.right, viewWidth),
        bottom: Math.min(rect.bottom, viewHeight),
    };
    if (!(screen.right > screen.left) || !(screen.bottom > screen.top)) return false;
    if (style.clipPath !== 'none' || style.clip !== 'auto') {
        if (style.pointerEvents === 'none') return false;
    }
    let clipped = false;
    let unsettled = false;
    let visible = screen;
    for (let el = self; el; el = get(el, 'parentElement') || get(call(el, 'getRootNode'), 'host')) {
        const elStyle = window.getComputedStyle(el);
        const clipsItsBox = elStyle.clipPath !== 'none' || elStyle.clip !== 'auto';
        const clipsOverflow = elStyle.overflowX !== 'visible' || elStyle.overflowY !== 'visible';
        if (!clipsItsBox && !clipsOverflow) continue;
        const box = call(el, 'getBoundingClientRect');
        visible = {
            left: Math.max(visible.left, box.left),
            top: Math.max(visible.top, box.top),
            right: Math.min(visible.right, box.right),
            bottom: Math.min(visible.bottom, box.bottom),
        };
        if (!(visible.right > visible.left) || !(visible.bottom > visible.top)) {
            if (clipsItsBox) return false;
            unsettled = true;
            break;
        }
        clipped = clipped || clipsItsBox;
    }
    if (!clipped && !unsettled) return true;
    const point = unsettled ? screen : visible;
    const cx = (point.left + point.right) / 2;
    const cy = (point.top + point.bottom) / 2;
    const root = call(self, 'getRootNode');
    const hits = typeof get(root, 'elementsFromPoint') === 'function'
        ? call(root, 'elementsFromPoint', cx, cy)
        : call(document, 'elementsFromPoint', cx, cy);
    return hits.some(function(el) { return el === self || call(self, 'contains', el); });
"#;

/// The standalone visibility probe for the CDP path, with the shared accessors in scope.
pub(crate) fn modal_visible_function() -> String {
    ["function() {\n", DOM_ACCESS_JS, MODAL_VISIBLE_BODY, "\n}"].concat()
}

/// Render root for the topmost visible `aria-modal` dialog, if one is open. Content outside an
/// open modal dialog is as unreachable for a screen reader as it is for the user, so it leaves
/// the snapshot. A dialog that is closed or hidden never hides the page.
async fn modal_dialog_scope(
    client: &CdpClient,
    session_id: &str,
    nodes: &[AXNode],
) -> Option<usize> {
    let targets: Vec<(usize, i64)> = modal_dialog_candidates(nodes)
        .into_iter()
        .filter_map(|idx| {
            nodes[idx]
                .backend_d_o_m_node_id
                .map(|backend_node_id| (idx, backend_node_id))
        })
        .collect();
    if targets.is_empty() {
        return None;
    }
    let mut visible = HashSet::new();
    let probe = modal_visible_function();
    for (idx, shown) in call_on_nodes(client, session_id, &targets, &probe).await {
        if shown.as_bool() == Some(true) {
            visible.insert(idx);
        }
    }
    // One visible dialog needs no ranking, and the paint order capture walks the whole document,
    // so it only pays for itself once a page really stacks two dialogs.
    if visible.len() < 2 {
        return visible.into_iter().next();
    }
    let paint_orders = modal_dialog_paint_orders(client, session_id).await;
    topmost_modal_dialog(nodes, &visible, &paint_orders)
}

/// Accessibility nodes that declare an open modal dialog, by position in the capture.
fn modal_dialog_candidates(nodes: &[AXNode]) -> Vec<usize> {
    nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| {
            !node.ignored.unwrap_or(false)
                && matches!(
                    normalize_ax_role(extract_ax_string(&node.role)).as_str(),
                    "dialog" | "alertdialog"
                )
                && node.properties.iter().flatten().any(|property| {
                    property.name == "modal" && property.value.value == Some(Value::Bool(true))
                })
        })
        .map(|(idx, _)| idx)
        .collect()
}

/// Paint order of every layout node in the frame, keyed by `backendNodeId`. `DOMSnapshot` lists
/// the layout tree in paint order, so a node's place in that list is the browser's own answer to
/// which element the user sees on top, whatever the DOM nesting or the `z-index` says. Empty when
/// the capture is unavailable, which leaves the ranking its document order fallback.
async fn modal_dialog_paint_orders(client: &CdpClient, session_id: &str) -> HashMap<i64, i64> {
    let snapshot = client
        .send_command(
            "DOMSnapshot.captureSnapshot",
            Some(serde_json::json!({ "computedStyles": [], "includePaintOrder": true })),
            Some(session_id),
        )
        .await;
    let Ok(snapshot) = snapshot else {
        return HashMap::new();
    };
    let mut orders: HashMap<i64, i64> = HashMap::new();
    for document in snapshot["documents"].as_array().into_iter().flatten() {
        let Some(backend_ids) = document
            .pointer("/nodes/backendNodeId")
            .and_then(Value::as_array)
        else {
            continue;
        };
        let layout = document.get("layout");
        let node_indices = layout
            .and_then(|layout| layout.get("nodeIndex"))
            .and_then(Value::as_array);
        let paint_orders = layout
            .and_then(|layout| layout.get("paintOrders"))
            .and_then(Value::as_array);
        let (Some(node_indices), Some(paint_orders)) = (node_indices, paint_orders) else {
            continue;
        };
        for (entry, node_index) in node_indices.iter().enumerate() {
            let backend_node_id = node_index
                .as_u64()
                .and_then(|index| backend_ids.get(index as usize))
                .and_then(Value::as_i64);
            let paint_order = paint_orders.get(entry).and_then(Value::as_i64);
            let (Some(backend_node_id), Some(paint_order)) = (backend_node_id, paint_order) else {
                continue;
            };
            orders
                .entry(backend_node_id)
                .and_modify(|known| *known = (*known).max(paint_order))
                .or_insert(paint_order);
        }
    }
    orders
}

/// The visible candidate painted last, which is the one the user sees on top. Paint order comes
/// from the browser's layout tree, so a dialog nested deep in the DOM, a later sibling with a
/// lower `z-index`, and a dialog portaled to `<body>` all rank the way they render. A candidate
/// without a paint order (the capture failed, or the node has no layout box) leaves the last
/// candidate in document order, the same tie-break a stack of equal `z-index` dialogs follows.
fn topmost_modal_dialog(
    nodes: &[AXNode],
    candidates: &HashSet<usize>,
    paint_orders: &HashMap<i64, i64>,
) -> Option<usize> {
    let mut painted: Option<(i64, usize)> = None;
    let mut last_in_document = None;
    for idx in ax_document_order(nodes) {
        if !candidates.contains(&idx) {
            continue;
        }
        last_in_document = Some(idx);
        let order = nodes[idx]
            .backend_d_o_m_node_id
            .and_then(|backend_node_id| paint_orders.get(&backend_node_id).copied());
        let Some(order) = order else {
            continue;
        };
        if painted.is_none_or(|(best, _)| order >= best) {
            painted = Some((order, idx));
        }
    }
    painted.map(|(_, idx)| idx).or(last_in_document)
}

/// Every accessibility node in document order. A capture lists parents before children but not
/// in document order, so the child ids decide the walk.
fn ax_document_order(nodes: &[AXNode]) -> Vec<usize> {
    let id_to_idx = ax_node_index_by_id(nodes);
    let mut is_child = vec![false; nodes.len()];
    for node in nodes {
        for child in node.child_ids.iter().flatten() {
            if let Some(&idx) = id_to_idx.get(child.as_str()) {
                is_child[idx] = true;
            }
        }
    }
    let mut order = Vec::with_capacity(nodes.len());
    let mut seen = vec![false; nodes.len()];
    let mut stack: Vec<usize> = (0..nodes.len())
        .rev()
        .filter(|&idx| !is_child[idx])
        .collect();
    while let Some(idx) = stack.pop() {
        if seen[idx] {
            continue;
        }
        seen[idx] = true;
        order.push(idx);
        for child in nodes[idx].child_ids.iter().flatten().rev() {
            if let Some(&child_idx) = id_to_idx.get(child.as_str()) {
                stack.push(child_idx);
            }
        }
    }
    order
}

/// Renders one frame and the iframes below it. A frame above the one `selector_scope` belongs to
/// renders nothing itself and returns the scoped lines from the frame below it that holds them.
#[allow(clippy::too_many_arguments)]
async fn take_snapshot_inner(
    client: &CdpClient,
    session_id: &str,
    parent_session_id: &str,
    options: &SnapshotOptions,
    selector_scope: Option<&SelectorScope>,
    ref_map: &mut RefMap,
    frame_id: Option<&str>,
    iframe_sessions: &HashMap<String, String>,
    depth: usize,
    visited: &mut HashSet<String>,
) -> Result<Vec<RenderedLine>, String> {
    let selector_backend_ids = selector_scope
        .filter(|scope| scope.frame.as_deref() == frame_id)
        .map(|scope| &scope.ids);
    let pass_through = selector_scope.is_some() && selector_backend_ids.is_none();
    let (ax_params, effective_session_id) =
        resolve_ax_session(frame_id, parent_session_id, iframe_sessions);
    // Same-origin children share a CDP session but have separate loaders;
    // out-of-process children also have their own effective session identity.
    let frame_tree = client
        .send_command_no_params("Page.getFrameTree", Some(effective_session_id))
        .await
        .ok();
    if frame_id.is_none() {
        if let Some(main_id) = frame_tree
            .as_ref()
            .and_then(|tree| tree["frameTree"]["frame"]["id"].as_str())
        {
            ref_map.set_main_frame(session_id, main_id);
        }
    }
    let loader = frame_tree
        .as_ref()
        .and_then(|tree| frame_loader(&tree["frameTree"], frame_id));
    let document_is_known = ref_map.observe_document(session_id, frame_id, loader);
    // Ensure domains are enabled on the iframe session (defensive fallback
    // in case the attach-time enable in execute_command was missed).
    if effective_session_id != session_id {
        let _ = client
            .send_command_no_params("DOM.enable", Some(effective_session_id))
            .await;
        let _ = client
            .send_command_no_params("Accessibility.enable", Some(effective_session_id))
            .await;
    }
    // The full tree of a large page runs to megabytes, so the response is
    // parsed once, straight from its text, instead of through a Value.
    let ax_tree: GetFullAXTreeResult = client
        .send_command_typed_raw(
            "Accessibility.getFullAXTree",
            &ax_params,
            Some(effective_session_id),
        )
        .await?;

    // A navigation that committed while the tree was fetched leaves a tree
    // whose document is unknown, so none of its refs may be handed out.
    if let Some(recorded) = loader.filter(|_| document_is_known) {
        let after = client
            .send_command_no_params("Page.getFrameTree", Some(effective_session_id))
            .await
            .ok();
        if after
            .as_ref()
            .is_some_and(|tree| loader_replaced(recorded, &tree["frameTree"], frame_id))
        {
            return Err(
                "The document changed while the snapshot was being captured (the page navigated or the frame was removed). Take the snapshot again."
                    .to_string(),
            );
        }
    }

    // When a selector is given, only the matched scope roots keep their own inline
    // `StaticText` boundary, exactly like the scoped BiDi and WebDriver capture. Text
    // inside their subtrees still merges and deduplicates as in an unscoped snapshot.
    let scope: Option<(HashSet<usize>, HashSet<usize>)> = selector_backend_ids.map(|id_set| {
        let in_subtree: HashSet<usize> = ax_tree
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| {
                let role = normalize_ax_role(extract_ax_string(&node.role));
                if (node.ignored.unwrap_or(false) && role != "RootWebArea")
                    || role == "InlineTextBox"
                {
                    return false;
                }
                node.backend_d_o_m_node_id
                    .is_some_and(|bid| id_set.contains_key(&bid))
            })
            .map(|(idx, _)| idx)
            .collect();

        // The scope roots are the outermost matched nodes. The parent links come from
        // the capture's own child ids, so a wrapper between two matched nodes cannot
        // turn every descendant into an extra root and render it twice.
        let id_to_idx = ax_node_index_by_id(&ax_tree.nodes);
        let mut parent_of = vec![None; ax_tree.nodes.len()];
        for (idx, node) in ax_tree.nodes.iter().enumerate() {
            for child_id in node.child_ids.iter().flatten() {
                if let Some(&child_idx) = id_to_idx.get(child_id.as_str()) {
                    parent_of[child_idx] = Some(idx);
                }
            }
        }
        let matched_roots = in_subtree
            .iter()
            .copied()
            .filter(|&idx| {
                let mut ancestor = parent_of[idx];
                let mut steps = 0;
                while let Some(ancestor_idx) = ancestor {
                    if in_subtree.contains(&ancestor_idx) {
                        return false;
                    }
                    if steps >= parent_of.len() {
                        break;
                    }
                    steps += 1;
                    ancestor = parent_of[ancestor_idx];
                }
                true
            })
            .collect();
        (in_subtree, matched_roots)
    });
    let (mut tree_nodes, root_indices) = build_tree_scoped(
        &ax_tree.nodes,
        scope.as_ref().map(|(_, matched_roots)| matched_roots),
    );

    // Chrome prunes the page for a native `<dialog>.showModal()` but not for `aria-modal="true"`
    // on another element, so an open modal dialog scopes the snapshot itself. An explicit
    // selector keeps its own scope: a child frame keeps `options.selector` while its own
    // `selector_backend_ids` are resolved per document, so the selector itself has to decide.
    let modal_root = if options.selector.is_some() {
        None
    } else {
        modal_dialog_scope(client, effective_session_id, &ax_tree.nodes).await
    };

    // When a selector is given, render from the matched scope roots in page order.
    let effective_roots = if let Some((_, matched_roots)) = scope.as_ref() {
        let id_set = selector_backend_ids.expect("selector scope keeps its backend ids");
        let mut roots: Vec<usize> = (0..tree_nodes.len())
            .filter(|idx| matched_roots.contains(idx))
            .collect();
        // Page order of the selector matches, not AX-tree index order.
        roots.sort_by_key(|&idx| {
            tree_nodes[idx]
                .backend_node_id
                .and_then(|bid| id_set.get(&bid).copied())
        });

        if roots.is_empty() {
            let selector = options.selector.as_deref().unwrap_or("");
            return Err(match parse_ref(selector) {
                Some(_) => unrendered_ref(selector),
                None => format!("No accessibility node found for selector '{selector}'"),
            });
        }
        roots
    } else if pass_through {
        Vec::new()
    } else if let Some(root) = modal_root {
        vec![root]
    } else {
        root_indices
    };

    // Pre-collect cursor-interactive elements for the top document only;
    // child frames don't share the top document's DOM or backendNodeIds.
    let mut cursor_elements: HashMap<i64, CursorElementInfo> = if frame_id.is_none() {
        find_cursor_interactive_elements(client, session_id)
            .await
            .unwrap_or_default()
    } else {
        HashMap::new()
    };
    drop_natively_interactive(&mut cursor_elements, &tree_nodes);

    promote_hidden_inputs(&mut tree_nodes, &cursor_elements);

    assign_refs(
        &mut tree_nodes,
        &cursor_elements,
        &HashMap::new(),
        ref_map,
        session_id,
        frame_id,
        document_is_known,
    );

    let rendered = (selector_scope.is_some() || modal_root.is_some())
        .then(|| reachable_indices(&tree_nodes, &effective_roots));
    let hint_nodes = hint_targets(&tree_nodes, rendered.as_deref());
    for (idx, hint) in call_on_nodes(client, effective_session_id, &hint_nodes, HINT_FUNCTION).await
    {
        if let Some(parts) = HintParts::from_value(&hint) {
            tree_nodes[idx].hint_parts = Some(parts);
        }
    }
    apply_hint_displays(&mut tree_nodes);

    if options.urls {
        let link_nodes: Vec<(usize, i64)> = tree_nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.role == "link" && n.has_ref)
            .filter_map(|(i, n)| n.backend_node_id.map(|bid| (i, bid)))
            .collect();
        let href = "function() { return this.href || ''; }";
        for (idx, url) in call_on_nodes(client, effective_session_id, &link_nodes, href).await {
            tree_nodes[idx].url = url.as_str().map(str::to_string);
        }
    }

    let iframe_nodes: Vec<(usize, i64, bool)> = tree_nodes
        .iter()
        .enumerate()
        .filter_map(|(node_idx, node)| {
            (node.role == "Iframe" && node.has_ref).then_some((
                node_idx,
                node.backend_node_id?,
                node.name.is_empty(),
            ))
        })
        .collect();
    let iframe_results = futures_util::future::join_all(
        iframe_nodes
            .iter()
            .map(|&(_, bid, _)| resolve_iframe_frame(client, effective_session_id, bid)),
    )
    .await;
    let mut iframe_metadata: Vec<(usize, IframeMetadata)> = Vec::new();
    for ((node_idx, _, name_is_empty), result) in iframe_nodes.into_iter().zip(iframe_results) {
        if let Ok(metadata) = result {
            if name_is_empty {
                tree_nodes[node_idx].display_name = metadata.name.clone();
            }
            iframe_metadata.push((node_idx, metadata));
        }
    }

    let mut lines: Vec<RenderedLine> = Vec::new();
    render_roots(&tree_nodes, &effective_roots, &mut lines, options);
    let rendered_iframes: HashMap<String, usize> = lines
        .iter()
        .filter_map(|line| Some((line.iframe_ref.clone()?, line.indent)))
        .collect();

    // Recurse into every child iframe so its refs stay assigned in the page-wide ref table even
    // when the Iframe line is filtered out of this view. Only frames whose Iframe line rendered
    // and fit the remaining depth budget are inlined and reported in `SnapshotOutput::refs`.
    let mut scoped_below = None;
    if depth < MAX_IFRAME_SNAPSHOT_DEPTH {
        let mut insertions: Vec<(String, Vec<RenderedLine>)> = Vec::new();
        for (node_idx, metadata) in iframe_metadata {
            let Some(child_fid) = metadata.frame_id else {
                continue;
            };
            let Some(ref_id) = tree_nodes[node_idx].ref_id.clone() else {
                continue;
            };
            if !visited.insert(child_fid.clone()) {
                continue;
            }
            let iframe_indent = rendered_iframes.get(&ref_id).copied().unwrap_or(0);
            let mut child_options = options.clone();
            if !pass_through {
                child_options.depth = options
                    .depth
                    .map(|max| max.saturating_sub(iframe_indent + 1));
            }
            // Snapshot the child frame; errors are silently ignored
            // (e.g. cross-origin iframes)
            if let Ok(child_lines) = Box::pin(take_snapshot_inner(
                client,
                session_id,
                effective_session_id,
                &child_options,
                selector_scope.filter(|_| pass_through),
                ref_map,
                Some(&child_fid),
                iframe_sessions,
                depth + 1,
                visited,
            ))
            .await
            {
                if pass_through {
                    scoped_below = Some(child_lines);
                } else if rendered_iframes.contains_key(&ref_id) && !child_lines.is_empty() {
                    insertions.push((ref_id, child_lines));
                }
            }
        }

        lines = inline_iframe_lines(lines, insertions, options.depth);
    }

    if pass_through {
        return scoped_below
            .ok_or_else(|| unrendered_ref(options.selector.as_deref().unwrap_or("")));
    }
    Ok(lines)
}

/// Picks ref'd controls whose printed label is empty or shared with another ref, as (tree index, backend id).
/// `rendered` limits the returned targets to the subtree a scoped view draws; label counts stay
/// page-wide so a hint never depends on what the current scope happens to show.
fn hint_targets(tree_nodes: &[TreeNode], rendered: Option<&[bool]>) -> Vec<(usize, i64)> {
    let mut label_counts: HashMap<(&str, &str), usize> = HashMap::new();
    for node in tree_nodes.iter().filter(|node| node.has_ref) {
        *label_counts
            .entry((node.role.as_str(), node.label()))
            .or_default() += 1;
    }
    tree_nodes
        .iter()
        .enumerate()
        .filter(|(idx, node)| node.has_ref && rendered.is_none_or(|shown| shown[*idx]))
        .filter_map(|(idx, node)| {
            let is_control = node.cursor_info.is_some()
                || (INTERACTIVE_ROLES.contains(&node.role.as_str()) && node.role != "Iframe");
            let state = match (
                node.label(),
                label_counts[&(node.role.as_str(), node.label())],
            ) {
                ("", _) => LabelState::Empty,
                (_, 1) => LabelState::Unique,
                _ => LabelState::Shared,
            };
            let needs_hint = match state {
                LabelState::Unique => false,
                LabelState::Shared | LabelState::Empty => true,
            };
            node.backend_node_id
                .filter(|_| is_control && needs_hint)
                .map(|bid| (idx, bid))
        })
        .collect()
}

/// Allocates or reuses refs for interactive and named content nodes and records them in `ref_map`.
fn assign_refs(
    tree_nodes: &mut [TreeNode],
    cursor_elements: &HashMap<i64, CursorElementInfo>,
    node_contexts: &HashMap<i64, String>,
    ref_map: &mut RefMap,
    session_id: &str,
    frame_id: Option<&str>,
    document_is_known: bool,
) {
    let mut trackers = HashMap::<String, RoleNameTracker>::new();
    let mut next_ref: usize = ref_map.next_ref_num();

    let mut nodes_with_refs: Vec<(usize, usize)> = Vec::new();

    for (idx, node) in tree_nodes.iter().enumerate() {
        let role = node.role.as_str();
        if role.is_empty() {
            continue;
        }
        let context = node
            .backend_node_id
            .and_then(|id| node_contexts.get(&id))
            .cloned()
            .unwrap_or_default();
        let nth = trackers
            .entry(context)
            .or_insert_with(RoleNameTracker::new)
            .track(role, &node.name, idx);
        let mut should_ref =
            if INTERACTIVE_ROLES.contains(&role) || TABLE_CELL_ROLES.contains(&role) {
                true
            } else if CONTENT_ROLES.contains(&role) {
                !node.name.is_empty()
            } else {
                false
            };

        if node
            .backend_node_id
            .is_some_and(|bid| cursor_elements.contains_key(&bid))
        {
            // ref elements that are cursor-interactive
            should_ref = true;
        }

        if should_ref {
            nodes_with_refs.push((idx, nth));
        }
    }

    let duplicates: HashMap<String, HashMap<String, usize>> = trackers
        .into_iter()
        .map(|(context, tracker)| (context, tracker.get_duplicates()))
        .collect();

    for (idx, nth) in &nodes_with_refs {
        let node = &tree_nodes[*idx];
        let key = RoleNameTracker::key(&node.role, &node.name);
        let context = node
            .backend_node_id
            .and_then(|id| node_contexts.get(&id))
            .map(String::as_str)
            .unwrap_or_default();
        let actual_nth = if duplicates
            .get(context)
            .is_some_and(|context_duplicates| context_duplicates.contains_key(&key))
        {
            Some(*nth)
        } else {
            None
        };

        let ref_id = if let Some(backend_node_id) = tree_nodes[*idx]
            .backend_node_id
            .filter(|_| document_is_known)
        {
            if let Some(existing) = ref_map.durable_ref(session_id, frame_id, backend_node_id) {
                existing.to_string()
            } else {
                let allocated = format!("e{}", next_ref);
                next_ref += 1;
                ref_map.remember_durable_ref(session_id, frame_id, backend_node_id, &allocated);
                allocated
            }
        } else {
            let allocated = format!("e{}", next_ref);
            next_ref += 1;
            allocated
        };

        let node_frame = tree_nodes[*idx]
            .backend_node_id
            .and_then(|id| node_contexts.get(&id))
            .map(String::as_str)
            .or(frame_id);
        ref_map.add_with_frame(
            ref_id.clone(),
            tree_nodes[*idx].backend_node_id,
            &tree_nodes[*idx].role,
            &tree_nodes[*idx].name,
            actual_nth,
            node_frame,
        );

        if document_is_known {
            ref_map.bind_recorded_document(&ref_id, session_id, frame_id);
        }

        tree_nodes[*idx].has_ref = true;
        tree_nodes[*idx].ref_id = Some(ref_id);
    }

    // Populate cursor_info for ref-bearing nodes
    for (idx, _) in &nodes_with_refs {
        if let Some(bid) = tree_nodes[*idx].backend_node_id {
            if let Some(cursor_info) = cursor_elements.get(&bid) {
                tree_nodes[*idx].cursor_info = Some((*cursor_info).clone());
            }
        }
    }

    ref_map.set_next_ref_num(next_ref);
}

/// Runs the shared tree, ref and render pipeline on prebuilt accessibility nodes.
/// `urls` maps a node's `backend_d_o_m_node_id` to its link target and is used when `options.urls` is set.
/// `cursor_elements` maps that same id to the element's cursor-interactive info.
/// `hints` runs `HINT_FUNCTION` on the controls that need a hint and returns the non-empty results by tree index.
pub async fn snapshot_from_ax_nodes<F: std::future::Future<Output = Vec<(usize, Value)>>>(
    nodes: &[AXNode],
    urls: &HashMap<i64, String>,
    cursor_elements: &HashMap<i64, CursorElementInfo>,
    options: &SnapshotOptions,
    ref_map: &mut RefMap,
    refs: SnapshotRefContext<'_>,
    hints: impl FnOnce(Vec<(usize, i64)>) -> F,
) -> SnapshotOutput {
    snapshot_from_ax_nodes_scoped(
        nodes,
        urls,
        cursor_elements,
        options,
        ref_map,
        refs,
        None,
        hints,
    )
    .await
}

/// Like [`snapshot_from_ax_nodes`], but renders only the AX nodes named by `scope_node_ids`.
/// Refs are still assigned over the whole capture, so nodes outside the rendered scope keep
/// their page-wide refs and never show up as removed.
#[allow(clippy::too_many_arguments)]
pub async fn snapshot_from_ax_nodes_scoped<F: std::future::Future<Output = Vec<(usize, Value)>>>(
    nodes: &[AXNode],
    urls: &HashMap<i64, String>,
    cursor_elements: &HashMap<i64, CursorElementInfo>,
    options: &SnapshotOptions,
    ref_map: &mut RefMap,
    refs: SnapshotRefContext<'_>,
    scope_node_ids: Option<&[String]>,
    hints: impl FnOnce(Vec<(usize, i64)>) -> F,
) -> SnapshotOutput {
    let id_to_idx = ax_node_index_by_id(nodes);
    let scope_indices: Option<Vec<usize>> = scope_node_ids.map(|ids| {
        ids.iter()
            .filter_map(|id| id_to_idx.get(id.as_str()).copied())
            .collect()
    });
    let protected: Option<HashSet<usize>> = scope_indices
        .as_ref()
        .map(|indices| indices.iter().copied().collect());
    let (mut tree_nodes, default_roots) =
        build_tree_with_index(nodes, protected.as_ref(), &id_to_idx);
    let roots = scope_indices.unwrap_or(default_roots);
    promote_hidden_inputs(&mut tree_nodes, cursor_elements);
    assign_refs(
        &mut tree_nodes,
        cursor_elements,
        refs.node_contexts,
        ref_map,
        refs.session_id,
        refs.frame_id,
        refs.document_is_known,
    );
    let rendered = scope_node_ids.map(|_| reachable_indices(&tree_nodes, &roots));
    for (idx, hint) in hints(hint_targets(&tree_nodes, rendered.as_deref())).await {
        if let Some(parts) = HintParts::from_value(&hint) {
            tree_nodes[idx].hint_parts = Some(parts);
        }
    }
    apply_hint_displays(&mut tree_nodes);
    if options.urls {
        for node in tree_nodes
            .iter_mut()
            .filter(|n| n.role == "link" && n.has_ref)
        {
            node.url = node.backend_node_id.and_then(|id| urls.get(&id).cloned());
        }
    }
    let mut lines: Vec<RenderedLine> = Vec::new();
    render_roots(&tree_nodes, &roots, &mut lines, options);
    finish_snapshot(lines, options)
}

/// Marks every tree node reachable from `roots`, so a scoped view only pays for the hint lookups
/// of the subtree it actually renders.
fn reachable_indices(tree_nodes: &[TreeNode], roots: &[usize]) -> Vec<bool> {
    let mut reachable = vec![false; tree_nodes.len()];
    let mut stack: Vec<usize> = roots.to_vec();
    while let Some(idx) = stack.pop() {
        if idx >= tree_nodes.len() || reachable[idx] {
            continue;
        }
        reachable[idx] = true;
        stack.extend(tree_nodes[idx].children.iter().copied());
    }
    reachable
}

/// Describes a control from its icon, image file, stable attribute, and nearest row.
/// Returns the pieces separately and bounds the row sample so collisions can be resolved
/// on the row text instead of on the joined hint string.
pub(crate) const HINT_FUNCTION: &str = r#"function() {
    const tail = (s, sep) => (s || '').split(sep).pop();
    const clip = (s) => {
        let out = '', count = 0;
        for (const ch of s || '') {
            if (count === 512) break;
            out += ch;
            count += 1;
        }
        return out;
    };
    const use = this.querySelector('svg use');
    const svg = this.querySelector('svg[id], svg[data-icon]');
    const mark = this.querySelector('svg[class], i[class]');
    const img = this.querySelector('img[src]:not([src^="data:"])');
    const icon = use ? tail(use.getAttribute('href') || use.getAttribute('xlink:href'), '#')
        : svg ? svg.id || svg.dataset.icon
        : mark ? mark.getAttribute('class').split(/\s+/).filter((c) => /^(lucide|fa|bi|mdi|ri|ti|icon)-/.test(c)).join(' ')
        : '';
    const file = img ? tail(img.getAttribute('src').split(/[?#]/)[0], '/').replace(/\.\w+$/, '') : '';
    const key = ['data-testid', 'name', 'id'].find((k) => /^(?!.*\d{3})[a-z][\w-]*$/i.test(this.getAttribute(k) || ''));
    const row = this.closest('tr, li, article, [role=row], [role=listitem]');
    const near = row ? row.innerText.replace(this.innerText, '').replace(/\s+/g, ' ').trim() : '';
    return {
        icon: clip(icon),
        img: clip(file),
        key: clip(key ? key + ':' + this.getAttribute(key) : ''),
        row: clip(near),
    };
}"#;

/// Calls `function` on each DOM node in parallel and returns the values it produced.
async fn call_on_nodes(
    client: &CdpClient,
    session_id: &str,
    nodes: &[(usize, i64)],
    function: &str,
) -> Vec<(usize, Value)> {
    let calls = nodes.iter().map(|&(idx, bid)| async move {
        let node = client
            .send_command(
                "DOM.resolveNode",
                Some(serde_json::json!({ "backendNodeId": bid })),
                Some(session_id),
            )
            .await
            .ok()?;
        let result = client
            .send_command(
                "Runtime.callFunctionOn",
                Some(serde_json::json!({
                    "objectId": node["object"]["objectId"],
                    "functionDeclaration": function,
                    "returnByValue": true,
                })),
                Some(session_id),
            )
            .await
            .ok()?;
        let value = result.get("result")?.get("value")?.clone();
        (!value.is_null() && value.as_str() != Some("")).then_some((idx, value))
    });
    futures_util::future::join_all(calls)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// Loader of the document currently shown in a frame of a `Page.getFrameTree` result.
pub(super) fn frame_loader<'a>(tree: &'a Value, frame_id: Option<&str>) -> Option<&'a str> {
    let frame = &tree["frame"];
    if frame_id.is_none() || frame["id"].as_str() == frame_id {
        return frame["loaderId"].as_str().filter(|id| !id.is_empty());
    }
    tree["childFrames"]
        .as_array()?
        .iter()
        .find_map(|child| frame_loader(child, frame_id))
}

/// Whether the frame now shows a different document than `recorded`.
fn loader_replaced(recorded: &str, tree: &Value, frame_id: Option<&str>) -> bool {
    frame_loader(tree, frame_id) != Some(recorded)
}

struct IframeMetadata {
    frame_id: Option<String>,
    name: Option<String>,
}

/// Resolve the child frame ID and presentation-only label fallback for an
/// iframe element. URLs are intentionally ignored.
async fn resolve_iframe_frame(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
) -> Result<IframeMetadata, String> {
    // depth: 1 ensures contentDocument is included in the response
    let describe: Value = client
        .send_command(
            "DOM.describeNode",
            Some(serde_json::json!({ "backendNodeId": backend_node_id, "depth": 1 })),
            Some(session_id),
        )
        .await?;

    let node = describe
        .get("node")
        .ok_or_else(|| "Could not resolve iframe node".to_string())?;

    let frame_id = node
        .get("contentDocument")
        .and_then(|cd| cd.get("frameId"))
        .and_then(|v| v.as_str())
        .or_else(|| node.get("frameId").and_then(|v| v.as_str()))
        .map(str::to_string);

    let name = dom_attribute(node, "title")
        .or_else(|| dom_attribute(node, "name"))
        .map(str::to_string);

    Ok(IframeMetadata { frame_id, name })
}

fn dom_attribute<'a>(node: &'a Value, attribute_name: &str) -> Option<&'a str> {
    node.get("attributes")
        .and_then(Value::as_array)
        .and_then(|attrs| {
            attrs.as_chunks::<2>().0.iter().find_map(|pair| {
                pair[0]
                    .as_str()
                    .filter(|name| name.eq_ignore_ascii_case(attribute_name))
                    .and_then(|_| pair[1].as_str())
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
            })
        })
}

/// Runs inside a scope root and reports the elements that behave as controls without an interactive role.
/// `tag` names an attribute that receives each match's index for a caller that only gets values back;
/// `withElement` adds the matched `element`, for a caller that receives node handles instead.
pub(crate) const CURSOR_DETECTION_JS: &str = r#"
(root, tag, withElement) => {
    var results = [];
    if (!root) return results;

    var interactiveRoles = {
        'button':1, 'link':1, 'textbox':1, 'checkbox':1, 'radio':1, 'combobox':1, 'listbox':1,
        'menuitem':1, 'menuitemcheckbox':1, 'menuitemradio':1, 'option':1, 'searchbox':1,
        'slider':1, 'spinbutton':1, 'switch':1, 'tab':1, 'treeitem':1
    };
    var interactiveTags = {
        'a':1, 'button':1, 'input':1, 'select':1, 'textarea':1, 'details':1, 'summary':1
    };

    var allElements = root.querySelectorAll('*');
    for (var i = 0; i < allElements.length; i++) {
        var el = allElements[i];

        if (el.closest && el.closest('[hidden], [aria-hidden="true"]')) continue;

        var tagName = el.tagName.toLowerCase();
        if (interactiveTags[tagName]) continue;

        var role = el.getAttribute('role');
        if (role && interactiveRoles[role.toLowerCase()]) continue;

        var computedStyle = getComputedStyle(el);
        var hasCursorPointer = computedStyle.cursor === 'pointer';
        var hasOnClick = el.hasAttribute('onclick') || el.onclick !== null;
        var tabIndex = el.getAttribute('tabindex');
        var hasTabIndex = tabIndex !== null && tabIndex !== '-1';
        var ce = el.getAttribute('contenteditable');
        var isEditable = ce === '' || ce === 'true';

        if (!hasCursorPointer && !hasOnClick && !hasTabIndex && !isEditable) continue;

        // Skip elements that only inherit cursor:pointer from an ancestor
        if (hasCursorPointer && !hasOnClick && !hasTabIndex && !isEditable) {
            var parent = el.parentElement;
            if (parent && getComputedStyle(parent).cursor === 'pointer') continue;
        }

        var text = (el.textContent || '').trim().slice(0, 100);

        var rect = el.getBoundingClientRect();
        if (rect.width === 0 || rect.height === 0) continue;

        // Detect hidden radio/checkbox inputs inside this element (common pattern:
        // <label> wrapping a display:none <input type="radio"> styled as a card).
        // Note: we only check display/visibility/hidden, NOT opacity:0 or sr-only,
        // because those inputs remain in Chrome's AX tree and already appear as
        // role="radio" without promotion.
        var hiddenInputType = null;
        var hiddenInputChecked = null;
        var hiddenInput = el.querySelector('input[type="radio"], input[type="checkbox"]');
        if (hiddenInput) {
            var hiddenInputStyle = getComputedStyle(hiddenInput);
            var isInputHidden = hiddenInputStyle.display === 'none' || hiddenInputStyle.visibility === 'hidden' || hiddenInput.hidden;
            if (isInputHidden) {
                hiddenInputType = hiddenInput.type;
                hiddenInputChecked = hiddenInput.indeterminate ? 'mixed' : String(hiddenInput.checked);
            }
        }

        if (tag) el.setAttribute(tag, String(results.length));
        var item = {
            text: text,
            tagName: tagName,
            hasOnClick: hasOnClick,
            hasCursorPointer: hasCursorPointer,
            hasTabIndex: hasTabIndex,
            isEditable: isEditable,
            hiddenInputType: hiddenInputType,
            hiddenInputChecked: hiddenInputChecked
        };
        if (withElement) item.element = el;
        results.push(item);
    }
    return results;
}
"#;

/// JS array of the elements matching `selector`, without matches nested in an earlier match.
pub(super) fn outermost_matches_expression(selector: &str) -> String {
    format!(
        "(function(){{ {DOM_ACCESS_JS} var last = null; \
         return Array.from(call(document, 'querySelectorAll', {selector})).filter(function(el){{ \
         if (last && call(last, 'contains', el)) return false; last = el; return true; }}); }})()",
        selector = serde_json::to_string(selector).unwrap_or_default()
    )
}

const SELECTOR_SCOPE_GROUP: &str = "ab-snapshot-scope";

/// backendNodeIds of the DOM subtrees under every element matching `selector`,
/// each mapped to the page-order index of its match. A match nested inside an
/// earlier match is skipped: its subtree is covered.
async fn resolve_selector_backend_ids(
    client: &CdpClient,
    session_id: &str,
    selector: &str,
) -> Result<HashMap<i64, usize>, String> {
    let js = outermost_matches_expression(selector);
    let evaluated: Value = client
        .send_command(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": js,
                "returnByValue": false,
                "awaitPromise": false,
                "objectGroup": SELECTOR_SCOPE_GROUP,
            })),
            Some(session_id),
        )
        .await?;

    // A throwing evaluation (e.g. an invalid CSS selector like a snapshot ref
    // "@e1") fails clearly instead of reaching DOM.describeNode with the
    // exception object.
    if let Some(exception) = evaluated.get("exceptionDetails") {
        let detail = exception["exception"]["description"]
            .as_str()
            .or_else(|| exception["text"].as_str())
            .unwrap_or("");
        return Err(format!("Invalid selector '{}': {}", selector, detail));
    }
    let array_id = evaluated["result"]["objectId"]
        .as_str()
        .ok_or_else(|| format!("Selector '{}' did not match any element", selector))?;

    let matches = array_element_object_ids(client, session_id, array_id).await?;
    if matches.is_empty() {
        return Err(format!("Selector '{}' did not match any element", selector));
    }
    subtree_backend_ids(client, session_id, &matches, selector).await
}

/// backendNodeIds of the DOM subtree under the element a snapshot ref points at, resolved the
/// way every ref command resolves it, so a gone element fails with `stale_ref`.
async fn ref_backend_ids(
    client: &CdpClient,
    session_id: &str,
    issued: &RefMap,
    selector: &str,
    iframe_sessions: &HashMap<String, String>,
) -> Result<HashMap<i64, usize>, String> {
    let (object_id, host_session) = super::element::resolve_element_object_id(
        client,
        session_id,
        issued,
        selector,
        iframe_sessions,
    )
    .await?;
    let ids = subtree_backend_ids(
        client,
        &host_session,
        std::slice::from_ref(&object_id),
        selector,
    )
    .await;
    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(serde_json::json!({ "objectId": object_id })),
            Some(&host_session),
        )
        .await;
    ids
}

/// backendNodeIds under each element in `object_ids`, mapped to that element's index.
async fn subtree_backend_ids(
    client: &CdpClient,
    session_id: &str,
    object_ids: &[String],
    selector: &str,
) -> Result<HashMap<i64, usize>, String> {
    // Request the full DOM subtree (depth: -1), including shadow roots
    // (pierce), so we can collect all backendNodeIds that live under each match.
    let describes = futures_util::future::join_all(object_ids.iter().map(|object_id| {
        client.send_command(
            "DOM.describeNode",
            Some(serde_json::json!({ "objectId": object_id, "depth": -1, "pierce": true })),
            Some(session_id),
        )
    }))
    .await;

    let mut ids: HashMap<i64, usize> = HashMap::new();
    for (match_index, describe) in describes.into_iter().enumerate() {
        if let Some(root_node) = describe?.get("node") {
            let mut subtree = std::collections::HashSet::new();
            collect_backend_node_ids(root_node, &mut subtree);
            for id in subtree {
                ids.entry(id).or_insert(match_index);
            }
        }
    }
    if ids.is_empty() {
        return Err(format!(
            "Could not resolve backendNodeId for selector '{}'",
            selector
        ));
    }
    Ok(ids)
}

/// Object ids of the elements held by a remote JS array, in index order.
async fn array_element_object_ids(
    client: &CdpClient,
    session_id: &str,
    array_id: &str,
) -> Result<Vec<String>, String> {
    let props: Value = client
        .send_command(
            "Runtime.getProperties",
            Some(serde_json::json!({ "objectId": array_id, "ownProperties": true })),
            Some(session_id),
        )
        .await?;
    let mut indexed: Vec<(usize, String)> = props["result"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let index = entry["name"].as_str()?.parse::<usize>().ok()?;
                    let object_id = entry["value"]["objectId"].as_str()?;
                    Some((index, object_id.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    indexed.sort_by_key(|(index, _)| *index);
    Ok(indexed.into_iter().map(|(_, id)| id).collect())
}

const CURSOR_SCAN_GROUP: &str = "ab-cursor-scan";

async fn find_cursor_interactive_elements(
    client: &CdpClient,
    session_id: &str,
) -> Result<HashMap<i64, CursorElementInfo>, String> {
    let scanned = scan_cursor_interactive_elements(client, session_id).await;
    let _ = client
        .send_command(
            "Runtime.releaseObjectGroup",
            Some(serde_json::json!({ "objectGroup": CURSOR_SCAN_GROUP })),
            Some(session_id),
        )
        .await;
    let (elements, backend_ids) = scanned?;

    let mut map: HashMap<i64, CursorElementInfo> = HashMap::new();
    for (i, elem) in elements.iter().enumerate() {
        if let Some(backend_node_id) = backend_ids.get(i).copied().flatten() {
            map.insert(backend_node_id, cursor_info_from_value(elem));
        }
    }
    Ok(map)
}

/// Parses one result item from `CURSOR_DETECTION_JS` into the info the snapshot pipeline renders.
pub(crate) fn cursor_info_from_value(element: &Value) -> CursorElementInfo {
    // Role differentiation: v0.19.0 uses 'clickable' for cursor:pointer or onclick,
    // 'focusable' for tabindex-only elements.
    let has_cursor_pointer = element
        .get("hasCursorPointer")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let has_on_click = element
        .get("hasOnClick")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let has_tab_index = element
        .get("hasTabIndex")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let is_editable = element
        .get("isEditable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let kind = if has_cursor_pointer || has_on_click {
        "clickable"
    } else if is_editable {
        "editable"
    } else {
        "focusable"
    };

    let mut hints: Vec<String> = Vec::new();
    if has_cursor_pointer {
        hints.push("cursor:pointer".to_string());
    }
    if has_on_click {
        hints.push("onclick".to_string());
    }
    if has_tab_index {
        hints.push("tabindex".to_string());
    }
    if is_editable {
        hints.push("contenteditable".to_string());
    }

    CursorElementInfo {
        kind: kind.to_string(),
        hints,
        text: element
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        hidden_input_kind: element
            .get("hiddenInputType")
            .and_then(|v| v.as_str())
            .and_then(HiddenInputKind::parse),
        hidden_input_checked: element
            .get("hiddenInputChecked")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        native: element
            .get("isNative")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    }
}

/// Scan results: one info object per candidate element and its backendNodeId.
type CursorScan = (Vec<Value>, Vec<Option<i64>>);

async fn scan_cursor_interactive_elements(
    client: &CdpClient,
    session_id: &str,
) -> Result<CursorScan, String> {
    // Walks the document and every open shadow root. An element is a candidate
    // when it has cursor:pointer, onclick, tabindex or contenteditable and no
    // explicit interactive role. Native controls whose implicit role is always
    // interactive are skipped here; the remaining native candidates are flagged
    // so the caller can drop the ones the AX pass already covers.
    let js = format!(
        "(function() {{\n{access}{body}}})()",
        access = DOM_ACCESS_JS,
        body = r#"
    var infos = [];
    var els = [];
    var result = { infos: infos, els: els };
    if (!get(document, 'body')) return result;

    var interactiveRoles = {
        'button':1, 'link':1, 'textbox':1, 'checkbox':1, 'radio':1, 'combobox':1, 'listbox':1,
        'menuitem':1, 'menuitemcheckbox':1, 'menuitemradio':1, 'option':1, 'searchbox':1,
        'slider':1, 'spinbutton':1, 'switch':1, 'tab':1, 'treeitem':1
    };
    var interactiveTags = {
        'a':1, 'button':1, 'input':1, 'select':1, 'textarea':1, 'details':1, 'summary':1
    };

    function hasInteractiveImplicitRole(el, tagName) {
        if (tagName === 'a') return call(el, 'hasAttribute', 'href');
        if (tagName === 'input') return get(el, 'type') !== 'hidden';
        return tagName === 'button' || tagName === 'select' || tagName === 'textarea';
    }

    var interactiveDescendant =
        'a[href], button, input:not([type="hidden"]), select, textarea, summary, ' +
        '[role="button"], [role="link"], [role="checkbox"], [role="radio"], [role="tab"], ' +
        '[role="menuitem"], [role="switch"], [role="textbox"], [role="combobox"]';

    function isVisible(el) {
        if (call(el, 'closest', '[hidden], [aria-hidden="true"]')) return false;
        var style = getComputedStyle(el);
        if (style.display === 'none' || style.visibility === 'hidden') return false;
        var rect;
        if (style.display === 'contents') {
            // Generates no box of its own; its rendered children decide.
            var range = call(document, 'createRange');
            range.selectNodeContents(el);
            rect = range.getBoundingClientRect();
        } else {
            rect = call(el, 'getBoundingClientRect');
        }
        return rect.width > 0 && rect.height > 0;
    }

    function hasVisibleControl(el) {
        var found = call(el, 'querySelectorAll', interactiveDescendant);
        for (var i = 0; i < found.length; i++) {
            if (isVisible(found[i])) return true;
        }
        return false;
    }

    function scan(root) {
        var all = call(root, 'querySelectorAll', '*');
        for (var i = 0; i < all.length; i++) {
            var el = all[i];
            if (get(el, 'shadowRoot')) scan(get(el, 'shadowRoot'));

            if (call(el, 'closest', '[hidden], [aria-hidden="true"]')) continue;

            var tagName = get(el, 'tagName').toLowerCase();
            var role = call(el, 'getAttribute', 'role');
            var explicitRole = role ? role.trim().toLowerCase() : '';
            if (explicitRole && interactiveRoles[explicitRole]) continue;

            // <details> is a container; its <summary> carries the control.
            if (tagName === 'details') continue;

            var isNative = !!interactiveTags[tagName];
            if (isNative && !explicitRole && hasInteractiveImplicitRole(el, tagName)) continue;

            // A link without href that wraps a control is covered by that control.
            if (tagName === 'a' && !explicitRole && hasVisibleControl(el)) continue;

            var computedStyle = getComputedStyle(el);
            var hasCursorPointer = computedStyle.cursor === 'pointer';
            var hasOnClick = call(el, 'hasAttribute', 'onclick') || get(el, 'onclick') !== null;
            var tabIndex = call(el, 'getAttribute', 'tabindex');
            var hasTabIndex = tabIndex !== null && tabIndex !== '-1';
            var ce = call(el, 'getAttribute', 'contenteditable');
            var isEditable = ce === '' || ce === 'true';

            if (!hasCursorPointer && !hasOnClick && !hasTabIndex && !isEditable) continue;

            // Skip elements that only inherit cursor:pointer from an ancestor
            if (hasCursorPointer && !hasOnClick && !hasTabIndex && !isEditable) {
                var parent = get(el, 'assignedSlot') || get(el, 'parentElement') ||
                    get(get(el, 'parentNode'), 'host');
                if (parent && getComputedStyle(parent).cursor === 'pointer') continue;
            }

            var text = (get(el, 'textContent') || '').trim().slice(0, 100);

            var rect = call(el, 'getBoundingClientRect');
            if (rect.width === 0 || rect.height === 0) continue;

            // Detect hidden radio/checkbox inputs inside this element (common pattern:
            // <label> wrapping a display:none <input type="radio"> styled as a card).
            // Note: we only check display/visibility/hidden, NOT opacity:0 or sr-only,
            // because those inputs remain in Chrome's AX tree and already appear as
            // role="radio" without promotion.
            var hiddenInputType = null;
            var hiddenInputChecked = null;
            var hiddenInput = call(el, 'querySelector', 'input[type="radio"], input[type="checkbox"]');
            if (hiddenInput) {
                var hiddenInputStyle = getComputedStyle(hiddenInput);
                var isInputHidden = hiddenInputStyle.display === 'none' || hiddenInputStyle.visibility === 'hidden' || get(hiddenInput, 'hidden');
                if (isInputHidden) {
                    hiddenInputType = get(hiddenInput, 'type');
                    hiddenInputChecked = get(hiddenInput, 'indeterminate') ? 'mixed' : String(get(hiddenInput, 'checked'));
                }
            }

            els.push(el);
            infos.push({
                text: text,
                tagName: tagName,
                isNative: isNative,
                hasOnClick: hasOnClick,
                hasCursorPointer: hasCursorPointer,
                hasTabIndex: hasTabIndex,
                isEditable: isEditable,
                hiddenInputType: hiddenInputType,
                hiddenInputChecked: hiddenInputChecked
            });
        }
    }

    scan(get(document, 'body'));
    return result;
"#,
    );

    // Matched elements stay in the page as a JS array. Their backendNodeIds are
    // resolved from remote object ids, so the DOM is left untouched.
    let evaluated: Value = client
        .send_command(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": js,
                "returnByValue": false,
                "awaitPromise": false,
                "objectGroup": CURSOR_SCAN_GROUP,
            })),
            Some(session_id),
        )
        .await?;
    let Some(result_id) = evaluated["result"]["objectId"].as_str() else {
        return Ok((Vec::new(), Vec::new()));
    };

    let infos: Value = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": result_id,
                "functionDeclaration": "function() { return this.infos; }",
                "returnByValue": true,
            })),
            Some(session_id),
        )
        .await?;
    let elements: Vec<Value> = infos["result"]["value"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if elements.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let els: Value = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": result_id,
                "functionDeclaration": "function() { return this.els; }",
                "returnByValue": false,
            })),
            Some(session_id),
        )
        .await?;
    let els_id = els["result"]["objectId"]
        .as_str()
        .ok_or("cursor scan returned no element list")?;
    let object_ids = array_element_object_ids(client, session_id, els_id).await?;

    let describes = futures_util::future::join_all(object_ids.iter().map(|object_id| {
        client.send_command(
            "DOM.describeNode",
            Some(serde_json::json!({ "objectId": object_id })),
            Some(session_id),
        )
    }))
    .await;
    let backend_ids: Vec<Option<i64>> = describes
        .into_iter()
        .map(|desc| desc.ok().and_then(|d| d["node"]["backendNodeId"].as_i64()))
        .collect();

    Ok((elements, backend_ids))
}

/// Native elements whose AX role is already interactive are ref'd by the AX
/// pass, so the cursor scan result for them is discarded. A native tag with any
/// other role (for example `<button role="menu">`) keeps its cursor entry.
fn drop_natively_interactive(
    cursor_elements: &mut HashMap<i64, CursorElementInfo>,
    tree_nodes: &[TreeNode],
) {
    let interactive: std::collections::HashSet<i64> = tree_nodes
        .iter()
        .filter(|n| INTERACTIVE_ROLES.contains(&n.role.as_str()) && n.role != "Iframe")
        .filter_map(|n| n.backend_node_id)
        .collect();
    cursor_elements.retain(|bid, info| !(info.native && interactive.contains(bid)));
}

/// Promote LabelText/generic nodes that wrap a hidden radio/checkbox input.
/// When a `<label>` contains a `display:none` `<input type="radio">`, the browser leaves the input
/// out of its accessibility tree and exposes only the label with role="LabelText" and an empty name.
/// We detect these via cursor-interactive scanning and promote the label to the correct input role
/// so consumers see role="radio" in data.refs.
fn promote_hidden_inputs(
    tree_nodes: &mut [TreeNode],
    cursor_elements: &HashMap<i64, CursorElementInfo>,
) {
    for node in tree_nodes.iter_mut() {
        if !matches!(node.role.as_str(), "LabelText" | "generic") {
            continue;
        }
        let cursor_info = match node
            .backend_node_id
            .and_then(|bid| cursor_elements.get(&bid))
        {
            Some(info) => info,
            None => continue,
        };
        if let Some(input_kind) = cursor_info.hidden_input_kind {
            node.role = input_kind.as_role().to_string();
            if node.name.is_empty() && !cursor_info.text.is_empty() {
                node.name = cursor_info.text.clone();
            }
            if let Some(ref checked) = cursor_info.hidden_input_checked {
                node.checked = Some(checked.clone());
            }
        }
    }
}

fn build_tree(nodes: &[AXNode]) -> (Vec<TreeNode>, Vec<usize>) {
    build_tree_scoped(nodes, None)
}

fn build_tree_scoped(
    nodes: &[AXNode],
    protected: Option<&HashSet<usize>>,
) -> (Vec<TreeNode>, Vec<usize>) {
    let id_to_idx = ax_node_index_by_id(nodes);
    build_tree_with_index(nodes, protected, &id_to_idx)
}

/// Position of every accessibility node by `node_id`, in one pass over the capture.
fn ax_node_index_by_id(nodes: &[AXNode]) -> HashMap<&str, usize> {
    nodes
        .iter()
        .enumerate()
        .map(|(idx, node)| (node.node_id.as_str(), idx))
        .collect()
}

/// Builds the tree from a capture whose `node_id` index the caller already holds, so a scoped
/// snapshot resolves its roots without scanning the capture again per matched id.
fn build_tree_with_index(
    nodes: &[AXNode],
    protected: Option<&HashSet<usize>>,
    id_to_idx: &HashMap<&str, usize>,
) -> (Vec<TreeNode>, Vec<usize>) {
    let mut tree_nodes: Vec<TreeNode> = Vec::with_capacity(nodes.len());

    for node in nodes.iter() {
        let role = normalize_ax_role(extract_ax_string(&node.role));
        let name = extract_ax_string(&node.name);
        let value_text = extract_ax_string_opt(&node.value);

        let (level, checked, expanded, selected, disabled, required) =
            extract_properties(&node.properties);

        if (node.ignored.unwrap_or(false) && role != "RootWebArea") || role == "InlineTextBox" {
            tree_nodes.push(TreeNode::empty());
            continue;
        }

        tree_nodes.push(TreeNode {
            role,
            name,
            display_name: None,
            level,
            checked,
            expanded,
            selected,
            disabled,
            required,
            value_text,
            backend_node_id: node.backend_d_o_m_node_id,
            children: Vec::new(),
            parent_idx: None,
            has_ref: false,
            ref_id: None,
            depth: 0,
            cursor_info: None,
            url: None,
            hint: None,
            hint_parts: None,
        });
    }

    // Build parent-child relationships
    for (i, node) in nodes.iter().enumerate() {
        if let Some(ref child_ids) = node.child_ids {
            for cid in child_ids {
                if let Some(&child_idx) = id_to_idx.get(cid.as_str()) {
                    tree_nodes[i].children.push(child_idx);
                    tree_nodes[child_idx].parent_idx = Some(i);
                }
            }
        }
    }

    // Process StaticText aggregation
    for i in 0..tree_nodes.len() {
        if tree_nodes[i].role.is_empty() || tree_nodes[i].children.is_empty() {
            continue;
        }

        let children_indices: Vec<usize> = tree_nodes[i].children.clone();

        // Continuous StaticText nodes at the same level are an artifact of HTML structure rather than semantic meaning.
        // They typically represent a single continuous piece of text on the page that was split due to inline elements, formatting tags, or other structural reasons.
        // Thus, continuous StaticText children are aggregated into the first one, without merging across
        // explicit selector scope boundaries (`protected`) so selecting an inline text wrapper never
        // clears it or absorbs neighboring text.
        let is_protected = |idx: usize| protected.is_some_and(|set| set.contains(&idx));
        let mut start = 0;
        while start < children_indices.len() {
            // Skip non-StaticText nodes
            if tree_nodes[children_indices[start]].role != "StaticText" {
                start += 1;
                continue;
            }
            if is_protected(children_indices[start]) {
                start += 1;
                continue;
            }

            // Find the end of the current StaticText sequence
            let mut end = start + 1;
            while end < children_indices.len()
                && tree_nodes[children_indices[end]].role == "StaticText"
                && !is_protected(children_indices[end])
            {
                end += 1;
            }

            // If we have a sequence of at least two StaticText
            if end > start + 1 {
                // Collect and aggregate all names from the sequence
                let aggregated_name: String = (start..end)
                    .map(|idx| tree_nodes[children_indices[idx]].name.clone())
                    .collect();
                // Always aggregate into the first node of the sequence
                tree_nodes[children_indices[start]].name = aggregated_name;
                // Clear the rest of the nodes in the sequence (from start+1 to end-1)
                for j in (start + 1)..end {
                    tree_nodes[children_indices[j]].clear();
                }
            }
            start = end;
        }

        // Deduplicate redundant StaticText
        if children_indices.len() == 1
            && tree_nodes[children_indices[0]].role == "StaticText"
            && !is_protected(children_indices[0])
            && tree_nodes[i].name == tree_nodes[children_indices[0]].name
        {
            tree_nodes[children_indices[0]].clear();
        }
    }

    // Set depths
    let mut root_indices = Vec::new();
    let children_exist: Vec<bool> = nodes.iter().map(|_| false).collect();
    let mut is_child = children_exist;
    for node in &tree_nodes {
        for &child in &node.children {
            is_child[child] = true;
        }
    }
    for (i, &is_c) in is_child.iter().enumerate() {
        if !is_c {
            root_indices.push(i);
        }
    }

    let mut visited = vec![false; tree_nodes.len()];
    let mut stack: Vec<(usize, usize)> = root_indices.iter().rev().map(|&r| (r, 0)).collect();
    while let Some((idx, depth)) = stack.pop() {
        if idx >= tree_nodes.len() || visited[idx] || depth > MAX_SNAPSHOT_TREE_DEPTH {
            continue;
        }
        visited[idx] = true;
        tree_nodes[idx].depth = depth;
        for &child_idx in tree_nodes[idx].children.iter().rev() {
            stack.push((child_idx, depth + 1));
        }
    }

    (tree_nodes, root_indices)
}

/// One rendered snapshot line plus the renderer metadata later stages must not re-parse.
struct RenderedLine {
    indent: usize,
    text: String,
    ref_id: Option<String>,
    /// Set when this line prints the Iframe node with this ref.
    iframe_ref: Option<String>,
    /// Ref of the iframe whose inlined snapshot contains this line.
    iframe_parent: Option<String>,
}

fn lines_to_text(lines: &[RenderedLine]) -> String {
    let mut output = String::new();
    for line in lines {
        output.push_str(&"  ".repeat(line.indent));
        output.push_str(&line.text);
        output.push('\n');
    }
    output
}

fn render_roots(
    nodes: &[TreeNode],
    roots: &[usize],
    lines: &mut Vec<RenderedLine>,
    options: &SnapshotOptions,
) {
    let mut visited = vec![false; nodes.len()];
    for &root in roots {
        render_tree(nodes, root, 0, &mut visited, lines, options);
    }
}

fn render_tree(
    nodes: &[TreeNode],
    root_idx: usize,
    indent: usize,
    visited: &mut [bool],
    lines: &mut Vec<RenderedLine>,
    options: &SnapshotOptions,
) {
    let mut stack = vec![(root_idx, indent)];

    while let Some((idx, indent)) = stack.pop() {
        if idx >= nodes.len() || visited[idx] || indent > MAX_SNAPSHOT_TREE_DEPTH {
            continue;
        }
        visited[idx] = true;
        let node = &nodes[idx];

        if node.role.is_empty()
            || (node.role == "generic" && !node.has_ref && node.children.len() <= 1)
            || (node.role == "StaticText" && normalize_snapshot_name(&node.name).trim().is_empty())
        {
            for &child in node.children.iter().rev() {
                stack.push((child, indent));
            }
            continue;
        }

        if let Some(max_depth) = options.depth {
            if indent > max_depth {
                continue;
            }
        }

        let role = &node.role;

        if role == "RootWebArea" || role == "WebArea" {
            for &child in node.children.iter().rev() {
                stack.push((child, indent));
            }
            continue;
        }

        if options.interactive && !node.has_ref {
            for &child in node.children.iter().rev() {
                stack.push((child, indent));
            }
            continue;
        }

        let mut line = format!("- {}", role);

        let unescaped_display_name = if !node.name.is_empty() {
            node.name.as_str()
        } else if node.role == "Iframe" {
            node.display_name.as_deref().unwrap_or("")
        } else if options.interactive {
            node.label()
        } else {
            ""
        };
        if !unescaped_display_name.is_empty() {
            if let Ok(display_name) =
                serde_json::to_string(&normalize_snapshot_name(unescaped_display_name))
            {
                line.push_str(&format!(" {}", display_name));
            }
        }

        let mut attrs = Vec::new();

        if let Some(level) = node.level {
            attrs.push(format!("level={}", level));
        }
        if let Some(ref checked) = node.checked {
            attrs.push(format!("checked={}", checked));
        }
        if let Some(expanded) = node.expanded {
            attrs.push(format!("expanded={}", expanded));
        }
        if let Some(selected) = node.selected {
            if selected {
                attrs.push("selected".to_string());
            }
        }
        if let Some(disabled) = node.disabled {
            if disabled {
                attrs.push("disabled".to_string());
            }
        }
        if let Some(required) = node.required {
            if required {
                attrs.push("required".to_string());
            }
        }

        if let Some(ref ref_id) = node.ref_id {
            attrs.push(format!("ref={}", ref_id));
        }

        if let Some(ref url) = node.url {
            attrs.push(format!("url={}", url));
        }

        if !attrs.is_empty() {
            line.push_str(&format!(" [{}]", attrs.join(", ")));
        }

        if let Some(ref hint) = node.hint {
            line.push_str(&format!(" hint={:?}", hint));
        }

        if let Some(ref cursor_info) = node.cursor_info {
            line.push_str(&format!(
                " {} [{}]",
                cursor_info.kind,
                cursor_info.hints.join(", ")
            ));
        }

        if let Some(ref val) = node.value_text {
            if !val.is_empty() && val != &node.name {
                line.push_str(&format!(": {}", val));
            }
        }

        lines.push(RenderedLine {
            indent,
            text: line,
            ref_id: node.ref_id.clone(),
            iframe_ref: (role == "Iframe").then(|| node.ref_id.clone()).flatten(),
            iframe_parent: None,
        });

        for &child in node.children.iter().rev() {
            stack.push((child, indent + 1));
        }
    }
}

/// Retain matching content and its direct ancestor chain, including visible text in noninteractive snapshots.
fn compact_lines(lines: Vec<RenderedLine>, interactive: bool) -> Vec<RenderedLine> {
    if lines.is_empty() {
        return lines;
    }

    let mut keep = vec![false; lines.len()];
    // Index and indent of the open ancestors, outermost first. Keeping them in
    // a stack lets a kept line mark its ancestors once instead of walking back
    // over every earlier line, which made compact mode quadratic on big tables.
    let mut ancestors: Vec<(usize, usize)> = Vec::new();

    for (i, line) in lines.iter().enumerate() {
        let indent = line.indent;
        while let Some(&(_, ancestor_indent)) = ancestors.last() {
            if ancestor_indent < indent {
                break;
            }
            ancestors.pop();
        }

        if line.text.contains("ref=")
            || line.text.contains(": ")
            || (!interactive && line.text.contains(" \""))
        {
            keep[i] = true;
            for &(ancestor, _) in &ancestors {
                keep[ancestor] = true;
            }
        }

        ancestors.push((i, indent));
    }

    lines
        .into_iter()
        .enumerate()
        .filter(|(i, _)| keep[*i])
        .map(|(_, line)| line)
        .collect()
}

#[cfg(test)]
fn compact_tree(tree: &str, interactive: bool) -> String {
    if tree.lines().next().is_none() {
        return String::new();
    }
    let lines: Vec<RenderedLine> = tree
        .lines()
        .map(|line| RenderedLine {
            indent: count_indent(line),
            text: line.trim_start().to_string(),
            ref_id: None,
            iframe_ref: None,
            iframe_parent: None,
        })
        .collect();
    let output = lines_to_text(&compact_lines(lines, interactive))
        .trim_end_matches('\n')
        .to_string();
    if output.trim().is_empty() && interactive {
        return "(no interactive elements)".to_string();
    }
    output
}

#[cfg(test)]
fn count_indent(line: &str) -> usize {
    let trimmed = line.trim_start();
    (line.len() - trimmed.len()) / 2
}

/// Adds already rendered children after the Iframe lines the renderer recorded for them.
/// A child block whose Iframe line falls outside the depth budget is dropped with it.
fn inline_iframe_lines(
    lines: Vec<RenderedLine>,
    insertions: Vec<(String, Vec<RenderedLine>)>,
    max_depth: Option<usize>,
) -> Vec<RenderedLine> {
    let mut by_parent: HashMap<String, Vec<RenderedLine>> = HashMap::new();
    let mut total = lines.len();
    for (iframe_ref, child_lines) in insertions {
        total += child_lines.len();
        by_parent.entry(iframe_ref).or_default().extend(child_lines);
    }

    let mut output: Vec<RenderedLine> = Vec::with_capacity(total);
    for line in lines {
        let iframe_ref = line.iframe_ref.clone();
        let indent = line.indent;
        output.push(line);
        let Some(iframe_ref) = iframe_ref else {
            continue;
        };
        if max_depth.is_some_and(|max| indent + 1 > max) {
            continue;
        }
        let Some(children) = by_parent.remove(&iframe_ref) else {
            continue;
        };
        // Every line of the child snapshot belongs to the iframe: if filtering later drops
        // the Iframe line, the whole block goes with it.
        output.extend(children.into_iter().map(|mut child| {
            child.indent += indent + 1;
            child.iframe_parent = Some(iframe_ref.clone());
            child
        }));
    }
    output
}

/// Whether the Iframe lines owning this line were all printed.
fn line_visible(ref_id: &str, owners: &HashMap<&str, Option<&str>>) -> bool {
    let mut current = ref_id;
    for _ in 0..=MAX_IFRAME_SNAPSHOT_DEPTH {
        let Some(owner) = owners.get(current).copied().flatten() else {
            return true;
        };
        if !owners.contains_key(owner) {
            return false;
        }
        current = owner;
    }
    false
}

/// Ref IDs the final lines print, in render order.
fn visible_ref_ids(lines: &[RenderedLine]) -> Vec<String> {
    let owners: HashMap<&str, Option<&str>> = lines
        .iter()
        .filter_map(|line| Some((line.ref_id.as_deref()?, line.iframe_parent.as_deref())))
        .collect();
    lines
        .iter()
        .filter_map(|line| line.ref_id.as_deref())
        .filter(|ref_id| line_visible(ref_id, &owners))
        .map(str::to_string)
        .collect()
}

/// Decodes the JSON-quoted accessible name a rendered line prints after its role.
fn rendered_line_name(text: &str) -> Option<String> {
    let rest = text.strip_prefix("- ")?;
    let (role, rest) = rest.split_once(' ')?;
    if role.is_empty() || !rest.starts_with('"') {
        return None;
    }
    let mut escaped = false;
    let mut end = None;
    for (offset, ch) in rest.char_indices().skip(1) {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            end = Some(offset + 1);
            break;
        }
    }
    serde_json::from_str::<String>(&rest[..end?]).ok()
}

/// Role token of a rendered line.
fn rendered_line_role(text: &str) -> &str {
    text.strip_prefix("- ")
        .map(|rest| rest.split_once(' ').map_or(rest, |(role, _)| role))
        .unwrap_or("")
}

/// Removes rendered `StaticText` lines that only repeat the accessible name already printed on
/// their parent line, then collapses single-child `generic` wrappers left with one visible child.
fn elide_duplicate_text(lines: &mut Vec<RenderedLine>) {
    if lines.is_empty() {
        return;
    }
    let mut parent: Vec<Option<usize>> = vec![None; lines.len()];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); lines.len()];
    let mut stack: Vec<usize> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        while stack
            .last()
            .is_some_and(|&top| lines[top].indent >= line.indent)
        {
            stack.pop();
        }
        parent[idx] = stack.last().copied();
        if let Some(&owner) = stack.last() {
            children[owner].push(idx);
        }
        stack.push(idx);
    }

    let mut removed = vec![false; lines.len()];
    let names: Vec<Option<String>> = lines
        .iter()
        .map(|line| rendered_line_name(&line.text))
        .collect();
    for owner in 0..lines.len() {
        if rendered_line_role(&lines[owner].text) == "StaticText" {
            continue;
        }
        let Some(owner_name) = names[owner].as_deref() else {
            continue;
        };
        if normalize_snapshot_name(owner_name).trim().is_empty() {
            continue;
        }
        let text_children: Vec<usize> = children[owner]
            .iter()
            .copied()
            .filter(|&child| {
                rendered_line_role(&lines[child].text) == "StaticText"
                    && children[child].is_empty()
                    && !removed[child]
            })
            .collect();
        if text_children.is_empty() {
            continue;
        }
        let joined: String = text_children
            .iter()
            .map(|&child| names[child].as_deref().unwrap_or_default())
            .collect();
        if same_snapshot_text(&joined, owner_name) {
            for child in text_children {
                removed[child] = true;
            }
        } else {
            for child in text_children {
                if same_snapshot_text(names[child].as_deref().unwrap_or_default(), owner_name) {
                    removed[child] = true;
                }
            }
        }
    }

    fn emit(
        idx: usize,
        indent: usize,
        lines: &[RenderedLine],
        children: &[Vec<usize>],
        removed: &[bool],
        out: &mut Vec<RenderedLine>,
    ) {
        if removed[idx] {
            return;
        }
        let line = &lines[idx];
        let kids: Vec<usize> = children[idx]
            .iter()
            .copied()
            .filter(|&child| !removed[child])
            .collect();
        if rendered_line_role(&line.text) == "generic"
            && !line.text.contains("[ref=")
            && kids.len() <= 1
        {
            for child in kids {
                emit(child, indent, lines, children, removed, out);
            }
            return;
        }
        out.push(RenderedLine {
            indent,
            text: line.text.clone(),
            ref_id: line.ref_id.clone(),
            iframe_ref: line.iframe_ref.clone(),
            iframe_parent: line.iframe_parent.clone(),
        });
        for child in kids {
            emit(child, indent + 1, lines, children, removed, out);
        }
    }

    let mut kept = Vec::with_capacity(lines.len());
    for (idx, owner) in parent.iter().enumerate() {
        if owner.is_none() {
            emit(idx, 0, lines, &children, &removed, &mut kept);
        }
    }
    *lines = kept;
}

/// Compacts the rendered lines when asked and substitutes the empty-page messages.
fn finish_snapshot(mut lines: Vec<RenderedLine>, options: &SnapshotOptions) -> SnapshotOutput {
    elide_duplicate_text(&mut lines);
    let lines = if options.compact {
        compact_lines(lines, options.interactive)
    } else {
        lines
    };
    let refs = visible_ref_ids(&lines);
    let tree = lines_to_text(&lines).trim().to_string();
    let tree = if tree.is_empty() {
        if options.interactive {
            "(no interactive elements)".to_string()
        } else {
            "(empty page)".to_string()
        }
    } else {
        tree
    };
    SnapshotOutput { tree, refs }
}

fn extract_ax_string(value: &Option<AXValue>) -> String {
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

fn extract_ax_string_opt(value: &Option<AXValue>) -> Option<String> {
    match value {
        Some(v) => match &v.value {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        },
        None => None,
    }
}

type NodeProperties = (
    Option<i64>,    // level
    Option<String>, // checked
    Option<bool>,   // expanded
    Option<bool>,   // selected
    Option<bool>,   // disabled
    Option<bool>,   // required
);

fn extract_properties(props: &Option<Vec<AXProperty>>) -> NodeProperties {
    let mut level = None;
    let mut checked = None;
    let mut expanded = None;
    let mut selected = None;
    let mut disabled = None;
    let mut required = None;

    if let Some(properties) = props {
        for prop in properties {
            match prop.name.as_str() {
                "level" => {
                    level = prop.value.value.as_ref().and_then(|v| v.as_i64());
                }
                "checked" => {
                    checked = prop.value.value.as_ref().map(|v| match v {
                        Value::String(s) => s.clone(),
                        Value::Bool(b) => b.to_string(),
                        _ => "false".to_string(),
                    });
                }
                "expanded" => {
                    expanded = prop.value.value.as_ref().and_then(|v| v.as_bool());
                }
                "selected" => {
                    selected = prop.value.value.as_ref().and_then(|v| v.as_bool());
                }
                "disabled" => {
                    disabled = prop.value.value.as_ref().and_then(|v| v.as_bool());
                }
                "required" => {
                    required = prop.value.value.as_ref().and_then(|v| v.as_bool());
                }
                _ => {}
            }
        }
    }

    (level, checked, expanded, selected, disabled, required)
}

/// Build the set of texts to de-duplicate cursor-interactive elements against.
///
/// All ref-bearing ARIA tree nodes have their names stored in `ref_map` during
/// tree construction, so the ref-map entries are the single source of truth.
/// This avoids fragile parsing of the rendered tree text.
fn build_dedup_set(ref_map: &RefMap) -> std::collections::HashSet<String> {
    ref_map
        .entries_sorted()
        .into_iter()
        .filter(|(_, entry)| !entry.name.is_empty())
        .map(|(_, entry)| entry.name.to_lowercase())
        .collect()
}

/// Recursively collect all `backendNodeId` values from a CDP DOM node tree
/// (as returned by `DOM.describeNode` with `depth: -1`).
fn collect_backend_node_ids(node: &Value, ids: &mut std::collections::HashSet<i64>) {
    if let Some(id) = node.get("backendNodeId").and_then(|v| v.as_i64()) {
        ids.insert(id);
    }
    if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
        for child in children {
            collect_backend_node_ids(child, ids);
        }
    }
    // Shadow DOM and content documents
    if let Some(shadow) = node.get("shadowRoots").and_then(|v| v.as_array()) {
        for child in shadow {
            collect_backend_node_ids(child, ids);
        }
    }
    if let Some(doc) = node.get("contentDocument") {
        collect_backend_node_ids(doc, ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loader_replaced_detects_a_document_swapped_during_capture() {
        let tree = serde_json::json!({
            "frame": { "id": "main", "loaderId": "L2" },
            "childFrames": [{ "frame": { "id": "child", "loaderId": "C1" } }]
        });
        assert!(loader_replaced("L1", &tree, None));
        assert!(!loader_replaced("L2", &tree, None));
        assert!(!loader_replaced("C1", &tree, Some("child")));
        assert!(loader_replaced("C0", &tree, Some("child")));
        // A frame that is gone no longer shows the recorded document.
        assert!(loader_replaced("C1", &tree, Some("removed")));
    }

    #[test]
    fn test_normalize_snapshot_name_preserves_word_boundaries() {
        assert_eq!(
            normalize_snapshot_name("Capital\u{00A0}Federal"),
            "Capital Federal"
        );
        assert_eq!(normalize_snapshot_name("zero\u{200B}width"), "zerowidth");
    }

    fn tree_node(role: &str, backend_node_id: i64) -> TreeNode {
        let mut node = TreeNode::empty();
        node.role = role.to_string();
        node.backend_node_id = Some(backend_node_id);
        node
    }

    fn cursor_entry(native: bool) -> CursorElementInfo {
        CursorElementInfo {
            kind: "clickable".to_string(),
            hints: Vec::new(),
            text: String::new(),
            hidden_input_kind: None,
            hidden_input_checked: None,
            native,
        }
    }

    #[test]
    fn test_cursor_scan_keeps_native_tags_without_interactive_role() {
        let nodes = [
            tree_node("button", 1),
            tree_node("menu", 2),
            tree_node("DisclosureTriangle", 3),
            tree_node("generic", 4),
        ];
        let mut entries: HashMap<i64, CursorElementInfo> =
            (1..=5).map(|bid| (bid, cursor_entry(true))).collect();
        entries.insert(6, cursor_entry(false));
        entries.insert(1, cursor_entry(false));
        drop_natively_interactive(&mut entries, &nodes);

        // Native entry on an interactive AX role is dropped; everything else stays.
        assert!(!entries.contains_key(&3));
        assert!(entries.contains_key(&2));
        assert!(entries.contains_key(&4));
        assert!(entries.contains_key(&5));
        assert!(entries.contains_key(&6));
        // A non-native entry is kept even when its AX role is interactive.
        assert!(entries.contains_key(&1));
    }

    #[test]
    fn test_interactive_roles() {
        assert!(INTERACTIVE_ROLES.contains(&"button"));
        assert!(INTERACTIVE_ROLES.contains(&"textbox"));
        assert!(INTERACTIVE_ROLES.contains(&"DisclosureTriangle"));
        assert!(INTERACTIVE_ROLES.contains(&"ColorWell"));
        assert!(!INTERACTIVE_ROLES.contains(&"heading"));
    }

    #[test]
    fn test_content_roles() {
        assert!(CONTENT_ROLES.contains(&"heading"));
        assert!(!CONTENT_ROLES.contains(&"button"));
    }

    #[test]
    fn test_compact_tree_basic() {
        let tree = "- navigation\n  - link \"Home\" [ref=e1]\n  - link \"About\" [ref=e2]\n- main\n  - heading \"Title\"\n  - paragraph\n    - text: Hello\n- status\n  - StaticText \"Saved successfully\"\n- empty\n  - paragraph\n";
        let result = compact_tree(tree, false);
        assert!(result.contains("[ref=e1]"));
        assert!(result.contains("[ref=e2]"));
        assert!(result.contains("Hello"));
        assert!(result.contains("- status\n  - StaticText \"Saved successfully\""));
        assert!(!result.contains("- empty"));

        let interactive = compact_tree(tree, true);
        assert!(!interactive.contains("Saved successfully"));
        assert!(interactive.contains("[ref=e1]"));
        assert!(interactive.contains("Hello"));
    }

    #[test]
    fn test_compact_tree_keeps_only_direct_ancestors() {
        for (interactive, content) in [
            (false, "StaticText \"Saved successfully\""),
            (true, "button \"Save\" [ref=e1]"),
        ] {
            let tree = format!(
                "- main\n  - empty-section\n    - empty-paragraph\n  - section\n    - empty-paragraph\n    - paragraph\n      - {content}\n  - trailing-section\n- empty-root\n"
            );
            assert_eq!(
                compact_tree(&tree, interactive),
                format!("- main\n  - section\n    - paragraph\n      - {content}")
            );
        }
    }

    #[test]
    fn test_compact_tree_radio_checkbox() {
        // Radio/checkbox lines have attributes before ref (e.g. [checked=false, ref=e1])
        // so "ref=" appears without a leading "[" — compact_tree must still keep them.
        let tree = "- form\n  - radio \"Single unit\" [checked=false, ref=e1]\n  - checkbox \"I agree\" [checked=false, ref=e2]\n  - button \"Submit\" [ref=e3]\n";
        let result = compact_tree(tree, true);
        assert!(
            result.contains("radio \"Single unit\""),
            "radio should be kept"
        );
        assert!(
            result.contains("checkbox \"I agree\""),
            "checkbox should be kept"
        );
        assert!(
            result.contains("button \"Submit\""),
            "button should be kept"
        );
    }

    #[test]
    fn test_compact_tree_empty_interactive() {
        let result = compact_tree("- generic\n", true);
        assert_eq!(result, "(no interactive elements)");
    }

    /// The original ancestor walk, kept as the reference the stack in
    /// `compact_tree` has to reproduce exactly.
    fn compact_tree_reference(tree: &str, interactive: bool) -> String {
        let lines: Vec<&str> = tree.lines().collect();
        let mut keep = vec![false; lines.len()];
        for (i, line) in lines.iter().enumerate() {
            if line.contains("ref=")
                || line.contains(": ")
                || (!interactive && line.contains(" \""))
            {
                keep[i] = true;
                let mut my_indent = count_indent(line);
                for j in (0..i).rev() {
                    let ancestor_indent = count_indent(lines[j]);
                    if ancestor_indent < my_indent {
                        keep[j] = true;
                        my_indent = ancestor_indent;
                        if ancestor_indent == 0 {
                            break;
                        }
                    }
                }
            }
        }
        let output = lines
            .iter()
            .enumerate()
            .filter(|(i, _)| keep[*i])
            .map(|(_, line)| *line)
            .collect::<Vec<_>>()
            .join("\n");
        if output.trim().is_empty() && interactive {
            return "(no interactive elements)".to_string();
        }
        output
    }

    #[test]
    fn test_compact_tree_matches_reference_on_generated_trees() {
        // Successive rounds shuffle indents, empty branches and kept lines so
        // the stack path is compared against the ancestor walk on many shapes.
        let lines = [
            "- root",
            "  - empty-section",
            "    - empty-paragraph",
            "  - section",
            "    - paragraph",
            "      - StaticText \"Saved\"",
            "      - text: Hello",
            "        - deeper",
            "  - button \"Save\" [ref=e1]",
            "    - StaticText \"Save\"",
            "- other-root",
            "",
            "      - jump",
            "        - jump-deeper",
            "          - checkbox [checked=false, ref=e2]",
            "- trailing",
        ];
        for len in 0..=lines.len() {
            for rotation in 0..4 {
                let mut rotated: Vec<&str> = lines[..len].to_vec();
                rotated.rotate_left(rotation % len.max(1));
                let tree = format!("{}\n", rotated.join("\n"));
                for interactive in [false, true] {
                    assert_eq!(
                        compact_tree(&tree, interactive),
                        compact_tree_reference(&tree, interactive),
                        "tree: {tree:?}, interactive: {interactive}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_count_indent() {
        assert_eq!(count_indent("- heading"), 0);
        assert_eq!(count_indent("  - link"), 1);
        assert_eq!(count_indent("    - text"), 2);
    }

    #[test]
    fn test_role_name_tracker() {
        let mut tracker = RoleNameTracker::new();
        assert_eq!(tracker.track("button", "Submit", 0), 0);
        assert_eq!(tracker.track("button", "Submit", 1), 1);
        assert_eq!(tracker.track("button", "Cancel", 2), 0);

        let dups = tracker.get_duplicates();
        assert!(dups.contains_key("button:Submit"));
        assert!(!dups.contains_key("button:Cancel"));
    }

    // -----------------------------------------------------------------------
    // Cursor-interactive text dedup (Issue #841 regression guard)
    // -----------------------------------------------------------------------

    #[test]
    fn test_dedup_set_from_ref_map_names() {
        let mut ref_map = RefMap::new();
        ref_map.add("e1".to_string(), Some(1), "link", "Example Link", None);
        ref_map.add("e2".to_string(), Some(2), "button", "Submit", None);

        let set = build_dedup_set(&ref_map);
        assert!(set.contains("example link"));
        assert!(set.contains("submit"));
        assert!(!set.contains("other text"));
    }

    #[test]
    fn test_dedup_set_case_insensitive() {
        let mut ref_map = RefMap::new();
        ref_map.add("e1".to_string(), Some(1), "button", "Submit Form", None);

        let set = build_dedup_set(&ref_map);
        assert!(set.contains("submit form"));
        assert!(!set.contains("Submit Form"));
    }

    #[test]
    fn test_dedup_set_empty_inputs() {
        let ref_map = RefMap::new();
        let set = build_dedup_set(&ref_map);
        assert!(set.is_empty());
    }

    #[test]
    fn test_dedup_set_skips_empty_names() {
        let mut ref_map = RefMap::new();
        ref_map.add("e1".to_string(), Some(1), "generic", "", None);
        ref_map.add("e2".to_string(), Some(2), "button", "OK", None);

        let set = build_dedup_set(&ref_map);
        assert_eq!(set.len(), 1);
        assert!(set.contains("ok"));
    }

    // -----------------------------------------------------------------------
    // resolve_ax_session tests (Issue #925 regression guard)
    // Cross-origin iframes must use a dedicated session without frameId.
    // Same-origin iframes must use the parent session with frameId.
    // -----------------------------------------------------------------------

    #[test]
    fn test_cross_origin_iframe_uses_dedicated_session() {
        let parent_session = "parent-session";
        let iframe_frame_id = "cross-origin-iframe-frame";
        let iframe_session = "cross-origin-iframe-session";

        let mut iframe_sessions = HashMap::new();
        iframe_sessions.insert(iframe_frame_id.to_string(), iframe_session.to_string());

        let (params, session) =
            resolve_ax_session(Some(iframe_frame_id), parent_session, &iframe_sessions);

        assert_eq!(session, iframe_session);
        assert_eq!(params, serde_json::json!({}));
    }

    #[test]
    fn test_same_origin_iframe_uses_parent_session_with_frame_id() {
        let parent_session = "parent-session";
        let iframe_frame_id = "same-origin-iframe-frame";
        let iframe_sessions = HashMap::new();

        let (params, session) =
            resolve_ax_session(Some(iframe_frame_id), parent_session, &iframe_sessions);

        assert_eq!(session, parent_session);
        assert_eq!(params, serde_json::json!({ "frameId": iframe_frame_id }));
    }

    #[test]
    fn test_main_frame_uses_parent_session() {
        let parent_session = "parent-session";
        let iframe_sessions = HashMap::new();

        let (params, session) = resolve_ax_session(None, parent_session, &iframe_sessions);

        assert_eq!(session, parent_session);
        assert_eq!(params, serde_json::json!({}));
    }

    // -----------------------------------------------------------------------
    // promote_hidden_inputs
    // -----------------------------------------------------------------------

    fn make_node(role: &str, name: &str, backend_node_id: Option<i64>) -> TreeNode {
        let mut node = TreeNode::empty();
        node.role = role.to_string();
        node.name = name.to_string();
        node.backend_node_id = backend_node_id;
        node
    }

    fn make_cursor_info(
        hidden_kind: Option<HiddenInputKind>,
        hidden_checked: Option<&str>,
        text: &str,
    ) -> CursorElementInfo {
        CursorElementInfo {
            kind: "clickable".to_string(),
            hints: vec!["cursor:pointer".to_string()],
            text: text.to_string(),
            hidden_input_kind: hidden_kind,
            hidden_input_checked: hidden_checked.map(|s| s.to_string()),
            native: false,
        }
    }

    #[test]
    fn test_promote_label_with_hidden_radio() {
        let mut nodes = vec![
            make_node("LabelText", "", Some(1)),
            make_node("LabelText", "", Some(2)),
            make_node("button", "Submit", Some(3)),
        ];
        let mut cursor_elements = HashMap::new();
        cursor_elements.insert(
            1,
            make_cursor_info(Some(HiddenInputKind::Radio), Some("false"), "Option A"),
        );
        cursor_elements.insert(
            2,
            make_cursor_info(Some(HiddenInputKind::Radio), Some("true"), "Option B"),
        );

        promote_hidden_inputs(&mut nodes, &cursor_elements);

        assert_eq!(nodes[0].role, "radio");
        assert_eq!(nodes[0].name, "Option A");
        assert_eq!(nodes[0].checked, Some("false".to_string()));
        assert_eq!(nodes[1].role, "radio");
        assert_eq!(nodes[1].name, "Option B");
        assert_eq!(nodes[1].checked, Some("true".to_string()));
        // button should be untouched
        assert_eq!(nodes[2].role, "button");
    }

    #[test]
    fn test_promote_preserves_existing_name() {
        // If AX tree already has a name, don't overwrite with textContent
        let mut nodes = vec![make_node("LabelText", "AX Name", Some(1))];
        let mut cursor_elements = HashMap::new();
        cursor_elements.insert(
            1,
            make_cursor_info(Some(HiddenInputKind::Radio), Some("false"), "Text Content"),
        );

        promote_hidden_inputs(&mut nodes, &cursor_elements);

        assert_eq!(nodes[0].role, "radio");
        assert_eq!(nodes[0].name, "AX Name"); // preserved, not overwritten
    }

    #[test]
    fn test_promote_skips_without_hidden_input() {
        // Cursor-interactive label WITHOUT a hidden input should not be promoted
        let mut nodes = vec![make_node("LabelText", "", Some(1))];
        let mut cursor_elements = HashMap::new();
        cursor_elements.insert(1, make_cursor_info(None, None, "Click me"));

        promote_hidden_inputs(&mut nodes, &cursor_elements);

        assert_eq!(nodes[0].role, "LabelText"); // unchanged
    }

    #[test]
    fn test_dom_attribute_reads_name_and_title_ignoring_blank_and_src() {
        let node = serde_json::json!({
            "attributes": ["NAME", " results ", "title", "   ", "src", "https://example.com/?token=abc"]
        });

        assert_eq!(dom_attribute(&node, "name"), Some("results"));
        assert_eq!(dom_attribute(&node, "title"), None);
        assert_eq!(dom_attribute(&node, "id"), None);
    }

    #[test]
    fn test_iframe_display_name_is_presentation_only() {
        let mut fallback = make_node("Iframe", "", Some(1));
        fallback.display_name = Some("results".to_string());
        fallback.has_ref = true;
        fallback.ref_id = Some("e1".to_string());

        let mut accessible = make_node("Iframe", "Accessible frame", Some(2));
        accessible.display_name = Some("dom-name".to_string());
        accessible.has_ref = true;
        accessible.ref_id = Some("e2".to_string());

        let mut unnamed = make_node("Iframe", "", Some(3));
        unnamed.has_ref = true;
        unnamed.ref_id = Some("e3".to_string());

        let nodes = vec![fallback, accessible, unnamed];
        for interactive in [false, true] {
            let options = SnapshotOptions {
                interactive,
                ..SnapshotOptions::default()
            };
            let mut lines = Vec::new();
            let mut visited = vec![false; nodes.len()];
            for idx in 0..nodes.len() {
                render_tree(&nodes, idx, 0, &mut visited, &mut lines, &options);
            }
            let output = lines_to_text(&lines);

            assert!(output.contains("- Iframe \"results\" [ref=e1]"), "{output}");
            assert!(
                output.contains("- Iframe \"Accessible frame\" [ref=e2]"),
                "{output}"
            );
            assert!(output.contains("- Iframe [ref=e3]"), "{output}");
            assert!(!output.contains("dom-name"), "{output}");
        }
    }

    #[test]
    fn test_build_and_render_deep_or_cyclic_ax_tree_is_bounded() {
        let depth = MAX_SNAPSHOT_TREE_DEPTH;
        let mut nodes = Vec::with_capacity(depth + 1);
        for i in 0..=depth {
            nodes.push(AXNode {
                node_id: i.to_string(),
                role: Some(AXValue {
                    value_type: "role".to_string(),
                    value: Some(serde_json::json!(if i == 0 {
                        "RootWebArea"
                    } else {
                        "group"
                    })),
                }),
                name: None,
                value: None,
                description: None,
                properties: None,
                child_ids: Some(if i < depth {
                    vec![(i + 1).to_string()]
                } else {
                    Vec::new()
                }),
                backend_d_o_m_node_id: None,
                ignored: None,
            });
        }
        let (tree, roots) = build_tree(&nodes);
        assert_eq!(tree[depth].depth, depth);
        let mut lines = Vec::new();
        render_roots(&tree, &roots, &mut lines, &SnapshotOptions::default());
        assert!(!lines.is_empty());

        nodes[depth].child_ids = Some(vec!["0".to_string()]);
        let (cyclic_tree, cyclic_roots) = build_tree(&nodes);
        let mut cyclic_lines = Vec::new();
        render_roots(
            &cyclic_tree,
            &cyclic_roots,
            &mut cyclic_lines,
            &SnapshotOptions::default(),
        );
    }

    // -----------------------------------------------------------------------
    // Snapshot hint collisions and scoped refs
    // -----------------------------------------------------------------------

    fn campaign_hint_node(role: &str, name: &str, row: &str) -> TreeNode {
        let mut node = make_node(role, name, None);
        node.has_ref = true;
        node.hint_parts = Some(HintParts {
            row: row.to_string(),
            ..HintParts::default()
        });
        node
    }

    fn campaign_ref_node(role: &str, name: &str, ref_id: &str) -> TreeNode {
        let mut node = make_node(role, name, None);
        node.has_ref = true;
        node.ref_id = Some(ref_id.to_string());
        node
    }

    #[test]
    fn campaign_hint_collision_windows() {
        let shared = "price column heading appears on every row of the table";
        assert!(shared.chars().count() > HINT_COMPONENT_MAX - "in:".len());
        let first = format!("{shared} alpha");
        let second = format!("{shared} beta");
        // A long unbroken word leaves no word boundary to back up to.
        let word = "x".repeat(180);
        let word_alpha = format!("{word}alpha");
        let word_beta = format!("{word}beta");
        // Multibyte scalars before the differing one must never split.
        let emoji_alpha = format!("{} alpha", "😀".repeat(60));
        let emoji_beta = format!("{} beta", "😀".repeat(60));
        // The literal separator shows up inside the row text itself.
        let literal_alpha = format!("{shared} ; in: alpha");
        let literal_beta = format!("{shared} ; in: beta");
        // One row is a prefix of the other.
        let prefix = "prefix row text that is shared between both controls";
        let prefix_long = format!("{prefix} and then some");
        // Three rows of one long word where the differing scalars sit 60 apart.
        let spans: Vec<String> = [None, Some(60), Some(120)]
            .into_iter()
            .map(|position| {
                let mut row = vec!['x'; 200];
                if let Some(position) = position {
                    row[position] = 'b';
                }
                row.into_iter().collect()
            })
            .collect();
        // The third sample already prints a hint the first two collide on, so their rewritten
        // windows must steer clear of it.
        let guard: Vec<String> = [
            vec!['x'; 200],
            {
                let mut row = vec!['x'; 200];
                row[60] = 'b';
                row
            },
            {
                let mut row = vec!['x'; 45];
                row[22] = 'b';
                row
            },
        ]
        .into_iter()
        .map(|row| row.into_iter().collect())
        .collect();

        let mut nodes = vec![
            campaign_hint_node("button", "Delete", &first),
            campaign_hint_node("button", "Delete", &second),
            campaign_hint_node("button", "Move", &word_alpha),
            campaign_hint_node("button", "Move", &word_beta),
            campaign_hint_node("button", "Emoji", &emoji_alpha),
            campaign_hint_node("button", "Emoji", &emoji_beta),
            campaign_hint_node("button", "Literal", &literal_alpha),
            campaign_hint_node("button", "Literal", &literal_beta),
            campaign_hint_node("button", "Prefix", prefix),
            campaign_hint_node("button", "Prefix", &prefix_long),
            campaign_hint_node("button", "Same", &first),
            campaign_hint_node("button", "Same", &first),
            campaign_hint_node("button", "Span", &spans[0]),
            campaign_hint_node("button", "Span", &spans[1]),
            campaign_hint_node("button", "Span", &spans[2]),
            campaign_hint_node("button", "Guard", &guard[0]),
            campaign_hint_node("button", "Guard", &guard[1]),
            campaign_hint_node("button", "Guard", &guard[2]),
        ];
        let unique = campaign_hint_node("button", "Unique", &format!("{shared} unique"));
        let unique_expected = unique.hint_parts.as_ref().unwrap().display().unwrap();
        nodes.push(unique);

        apply_hint_displays(&mut nodes);

        let hint = |idx: usize| nodes[idx].hint.clone().expect("hint");
        for (left, right) in [(0, 1), (2, 3), (4, 5), (6, 7)] {
            assert_ne!(hint(left), hint(right), "rows must stay distinguishable");
            assert!(hint(left).contains("alpha"), "{}", hint(left));
            assert!(hint(right).contains("beta"), "{}", hint(right));
        }
        assert_ne!(
            hint(8),
            hint(9),
            "a prefix row still differs from its longer row"
        );
        assert_eq!(hint(10), hint(11), "identical rows keep one hint");
        assert!(hint(13).contains('b'), "{}", hint(13));
        assert!(hint(14).contains('b'), "{}", hint(14));
        let span_hints = [hint(12), hint(13), hint(14)];
        assert_eq!(
            span_hints.iter().collect::<HashSet<_>>().len(),
            3,
            "three rows differing 60 scalars apart stay distinct: {span_hints:?}"
        );
        let guard_hints = [hint(15), hint(16), hint(17)];
        assert_eq!(
            guard_hints.iter().collect::<HashSet<_>>().len(),
            3,
            "a rewritten window must not land on an existing hint: {guard_hints:?}"
        );
        assert_eq!(hint(18), unique_expected, "a unique hint stays untouched");
        for idx in 0..nodes.len() {
            assert!(
                hint(idx).chars().count() <= HINT_COMPONENT_MAX,
                "hint {} exceeds the component cap: {}",
                idx,
                hint(idx)
            );
        }

        // Resolving again must be a no-op; windows never feed back into another pass.
        let first_pass: Vec<String> = nodes
            .iter()
            .map(|node| node.hint.clone().expect("hint"))
            .collect();
        apply_hint_displays(&mut nodes);
        let second_pass: Vec<String> = nodes
            .iter()
            .map(|node| node.hint.clone().expect("hint"))
            .collect();
        assert_eq!(
            first_pass, second_pass,
            "resolving twice must not change hints"
        );
    }

    fn campaign_render_roots(
        nodes: &[TreeNode],
        roots: &[usize],
        options: &SnapshotOptions,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        render_roots(nodes, roots, &mut lines, options);
        finish_snapshot(lines, options).refs
    }

    /// A scoped view only asks for hints on the controls it renders, while label counts stay
    /// page-wide.
    #[test]
    fn campaign_scoped_snapshot_hints_cover_only_rendered_roots() {
        let mut inside = make_node("button", "", None);
        inside.has_ref = true;
        inside.backend_node_id = Some(1);
        let mut outside = make_node("button", "", None);
        outside.has_ref = true;
        outside.backend_node_id = Some(2);
        let nodes = vec![inside, outside];

        assert_eq!(hint_targets(&nodes, None), vec![(0, 1), (1, 2)]);
        let rendered = reachable_indices(&nodes, &[0]);
        assert_eq!(
            hint_targets(&nodes, Some(&rendered)),
            vec![(0, 1)],
            "an unrendered control must not cost a hint lookup"
        );
    }

    /// Overlapping roots share one visited buffer, so a node reachable from an earlier root is
    /// neither rendered nor ref'd twice.
    #[test]
    fn campaign_snapshot_overlapping_roots_render_once() {
        // 0 RootWebArea > 1 generic > [2 button, 3 button]
        let mut root = TreeNode::empty();
        root.role = "RootWebArea".to_string();
        root.children = vec![1];
        let mut generic = make_node("generic", "", None);
        generic.children = vec![2, 3];
        let nodes = vec![
            root,
            generic,
            campaign_ref_node("button", "Child", "e1"),
            campaign_ref_node("button", "Sibling", "e2"),
        ];

        let refs = campaign_render_roots(&nodes, &[0, 1, 2], &SnapshotOptions::default());
        assert_eq!(refs, ["e1", "e2"], "a nested root must not render again");
    }

    fn campaign_child_line(ref_id: &str) -> RenderedLine {
        RenderedLine {
            indent: 0,
            text: format!("- button \"Inner\" [ref={ref_id}]"),
            ref_id: Some(ref_id.to_string()),
            iframe_ref: None,
            iframe_parent: None,
        }
    }

    #[test]
    fn campaign_scoped_snapshot_ref_metadata() {
        // 0 RootWebArea > 1 generic > [2 heading, 3 Iframe, 4 button].
        // The heading name quotes the actual Iframe ref, so text-based insertion would
        // put the child block before the real Iframe line.
        let mut root = TreeNode::empty();
        root.role = "RootWebArea".to_string();
        root.children = vec![1];
        let mut generic = make_node("generic", "", None);
        generic.children = vec![2, 3, 4];
        let mut heading = campaign_ref_node("heading", "Section [ref=e3]", "e1");
        heading.level = Some(1);
        let mut iframe = campaign_ref_node("Iframe", "Child frame", "e3");
        iframe.display_name = Some("child.html".to_string());
        let button = campaign_ref_node("button", "Save", "e2");
        let nodes = vec![root, generic, heading, iframe, button];

        let full = campaign_render_roots(&nodes, &[0], &SnapshotOptions::default());
        assert_eq!(full, ["e1", "e3", "e2"]);

        // --depth 0 keeps the container line, which carries no ref.
        let depth_zero = SnapshotOptions {
            depth: Some(0),
            ..SnapshotOptions::default()
        };
        assert!(campaign_render_roots(&nodes, &[0], &depth_zero).is_empty());
        let depth_one = SnapshotOptions {
            depth: Some(1),
            ..SnapshotOptions::default()
        };
        assert_eq!(campaign_render_roots(&nodes, &[0], &depth_one), full);

        // Compact keeps ref lines.
        let compact = SnapshotOptions {
            compact: true,
            ..SnapshotOptions::default()
        };
        assert_eq!(campaign_render_roots(&nodes, &[0], &compact), full);

        // A selector renders only the selected subtree.
        assert_eq!(
            campaign_render_roots(&nodes, &[4], &SnapshotOptions::default()),
            ["e2"]
        );

        // The Iframe line is shown: its child tree is inlined right after that line.
        let mut lines = Vec::new();
        render_roots(&nodes, &[0], &mut lines, &SnapshotOptions::default());
        let lines = inline_iframe_lines(
            lines,
            vec![("e3".to_string(), vec![campaign_child_line("e4")])],
            None,
        );
        let inlined = finish_snapshot(lines, &SnapshotOptions::default());
        assert_eq!(inlined.refs, ["e1", "e3", "e4", "e2"]);
        let text: Vec<&str> = inlined.tree.lines().collect();
        let heading_line = text
            .iter()
            .position(|line| line.contains("Section [ref=e3]"))
            .expect("quoted impostor line");
        let iframe_line = text
            .iter()
            .position(|line| line.trim_start().starts_with("- Iframe"))
            .expect("iframe line");
        assert!(heading_line < iframe_line, "{}", inlined.tree);
        assert!(text[iframe_line + 1].contains("ref=e4"), "{}", inlined.tree);
        assert!(
            !text[heading_line + 1].contains("ref=e4"),
            "{}",
            inlined.tree
        );

        // The Iframe line is filtered out: the child tree and its refs stay out too.
        let mut hidden_lines = Vec::new();
        render_roots(&nodes, &[0], &mut hidden_lines, &depth_zero);
        let hidden_lines = inline_iframe_lines(
            hidden_lines,
            vec![("e3".to_string(), vec![campaign_child_line("e4")])],
            depth_zero.depth,
        );
        let hidden = finish_snapshot(hidden_lines, &depth_zero);
        assert!(hidden.refs.is_empty());
        assert!(!hidden.tree.contains("e4"));

        // A visible Iframe line sitting on the depth limit never pulls child lines in at
        // depth 1. The Iframe line itself is depth 0 here.
        let mut budget_root = TreeNode::empty();
        budget_root.role = "RootWebArea".to_string();
        budget_root.children = vec![1];
        let budget_nodes = vec![
            budget_root,
            campaign_ref_node("Iframe", "Budget frame", "e7"),
        ];
        let mut budget_lines = Vec::new();
        render_roots(&budget_nodes, &[0], &mut budget_lines, &depth_zero);
        assert_eq!(budget_lines.len(), 1);
        let clipped = finish_snapshot(
            inline_iframe_lines(
                budget_lines,
                vec![("e7".to_string(), vec![campaign_child_line("e8")])],
                depth_zero.depth,
            ),
            &depth_zero,
        );
        assert_eq!(clipped.refs, ["e7"]);
        assert!(!clipped.tree.contains("e8"), "{}", clipped.tree);

        let mut budget_lines = Vec::new();
        render_roots(
            &budget_nodes,
            &[0],
            &mut budget_lines,
            &SnapshotOptions::default(),
        );
        let unclipped = finish_snapshot(
            inline_iframe_lines(
                budget_lines,
                vec![("e7".to_string(), vec![campaign_child_line("e8")])],
                None,
            ),
            &SnapshotOptions::default(),
        );
        assert_eq!(unclipped.refs, ["e7", "e8"]);
    }

    #[tokio::test]
    async fn campaign_backend_selector_scope_keeps_outside_refs() {
        // BiDi and WebDriver both render through this pipeline, so this covers their
        // full -> selector snapshots: the ref table stays page-wide, only rendering narrows.
        let node = |id: &str, role: &str, name: &str, children: Vec<&str>, backend: i64| AXNode {
            node_id: id.to_string(),
            role: Some(AXValue {
                value_type: "role".to_string(),
                value: Some(serde_json::json!(role)),
            }),
            name: Some(AXValue {
                value_type: "name".to_string(),
                value: Some(serde_json::json!(name)),
            }),
            value: None,
            description: None,
            properties: None,
            child_ids: Some(children.into_iter().map(str::to_string).collect()),
            backend_d_o_m_node_id: Some(backend),
            ignored: None,
        };
        // 0 RootWebArea > 1 generic > [2 button Keep, 3 button Other]
        let nodes = vec![
            node("0", "RootWebArea", "", vec!["1"], 0),
            node("1", "generic", "", vec!["2", "3"], 10),
            node("2", "button", "Keep", vec![], 20),
            node("3", "button", "Other", vec![], 30),
        ];
        let urls = HashMap::new();
        let cursors = HashMap::new();
        let node_contexts: HashMap<i64, String> = HashMap::new();
        let context = || SnapshotRefContext {
            node_contexts: &node_contexts,
            session_id: "s",
            frame_id: None,
            document_is_known: true,
        };
        let options = SnapshotOptions::default();
        let mut ref_map = RefMap::new();
        ref_map.observe_document("s", None, Some("loader-1"));

        let full = snapshot_from_ax_nodes(
            &nodes,
            &urls,
            &cursors,
            &options,
            &mut ref_map,
            context(),
            |_| async { Vec::new() },
        )
        .await;
        assert_eq!(full.refs.len(), 2, "{}", full.tree);
        let kept = full.refs[0].clone();
        let outside = full.refs[1].clone();

        let scope = vec!["2".to_string()];
        let mut staged = ref_map.for_snapshot();
        let scoped = snapshot_from_ax_nodes_scoped(
            &nodes,
            &urls,
            &cursors,
            &options,
            &mut staged,
            context(),
            Some(&scope),
            |_| async { Vec::new() },
        )
        .await;
        assert_eq!(scoped.refs, vec![kept], "{}", scoped.tree);
        assert!(
            scoped.tree.contains("Keep") && !scoped.tree.contains("Other"),
            "{}",
            scoped.tree
        );
        assert!(
            staged.resolve_entry("s", &outside).is_ok(),
            "a scoped backend snapshot must keep refs it does not render"
        );
        ref_map.commit_snapshot(staged, "s");

        let again = snapshot_from_ax_nodes(
            &nodes,
            &urls,
            &cursors,
            &options,
            &mut ref_map,
            context(),
            |_| async { Vec::new() },
        )
        .await;
        assert_eq!(again.refs, full.refs, "ref ids stay stable across scopes");
    }

    #[tokio::test]
    async fn duplicate_static_text_is_elided_through_ignored_ax_wrappers() {
        let node =
            |id: &str, role: &str, name: &str, children: Vec<&str>, backend: i64, ignored: bool| {
                AXNode {
                    node_id: id.to_string(),
                    role: Some(AXValue {
                        value_type: "role".to_string(),
                        value: Some(Value::String(role.to_string())),
                    }),
                    name: Some(AXValue {
                        value_type: "computedString".to_string(),
                        value: Some(Value::String(name.to_string())),
                    }),
                    description: None,
                    value: None,
                    properties: None,
                    child_ids: Some(children.into_iter().map(String::from).collect()),
                    backend_d_o_m_node_id: Some(backend),
                    ignored: Some(ignored),
                }
            };
        let nodes = vec![
            node("0", "RootWebArea", "", vec!["1", "5", "8", "10"], 0, false),
            node("1", "link", "agent-browser", vec!["2"], 10, false),
            node("2", "none", "", vec!["3", "4"], 11, true),
            node("3", "StaticText", "agent-", vec!["6"], 12, false),
            node("6", "InlineTextBox", "agent-", vec![], 13, false),
            node("4", "StaticText", "browser", vec![], 14, false),
            node("5", "button", "Save", vec!["7"], 20, false),
            node("7", "StaticText", "Save", vec![], 21, false),
            node("8", "paragraph", "", vec!["9"], 30, false),
            node("9", "StaticText", "Hello world", vec![], 31, false),
            node(
                "10",
                "heading",
                "Ship faster with AI agents",
                vec!["11"],
                40,
                false,
            ),
            node("11", "none", "", vec!["12", "13"], 41, true),
            node("12", "StaticText", "Ship faster with ", vec![], 42, false),
            node("13", "StaticText", "AI agents", vec![], 43, false),
        ];
        let urls = HashMap::new();
        let cursors = HashMap::new();
        let node_contexts: HashMap<i64, String> = HashMap::new();
        let context = SnapshotRefContext {
            node_contexts: &node_contexts,
            session_id: "s",
            frame_id: None,
            document_is_known: true,
        };
        let mut ref_map = RefMap::new();
        ref_map.observe_document("s", None, Some("loader-1"));
        let output = snapshot_from_ax_nodes(
            &nodes,
            &urls,
            &cursors,
            &SnapshotOptions::default(),
            &mut ref_map,
            context,
            |_| async { Vec::new() },
        )
        .await;
        let tree = &output.tree;
        assert!(tree.contains("- link \"agent-browser\" [ref="), "{tree}");
        assert!(tree.contains("- button \"Save\" [ref="), "{tree}");
        assert!(
            tree.contains("- heading \"Ship faster with AI agents\""),
            "{tree}"
        );
        assert!(tree.contains("- StaticText \"Hello world\""), "{tree}");
        for duplicate in [
            "StaticText \"agent-\"",
            "StaticText \"browser\"",
            "StaticText \"Save\"",
            "StaticText \"Ship faster with \"",
        ] {
            assert!(!tree.contains(duplicate), "{duplicate} kept in {tree}");
        }
    }

    #[tokio::test]
    async fn campaign_scoped_inline_text_does_not_merge_across_scope_boundary() {
        let node = |id: &str, role: &str, name: &str, children: Vec<&str>, backend: i64| AXNode {
            node_id: id.to_string(),
            role: Some(AXValue {
                value_type: "role".to_string(),
                value: Some(Value::String(role.to_string())),
            }),
            name: Some(AXValue {
                value_type: "computedString".to_string(),
                value: Some(Value::String(name.to_string())),
            }),
            description: None,
            value: None,
            properties: None,
            child_ids: Some(children.into_iter().map(String::from).collect()),
            backend_d_o_m_node_id: Some(backend),
            ignored: None,
        };
        // <div><span>Hello </span><span id="target">World</span></div>
        let nodes = vec![
            node("0", "RootWebArea", "", vec!["1"], 0),
            node("1", "generic", "", vec!["2", "3"], 10),
            node("2", "StaticText", "Hello ", vec![], 20),
            node("3", "StaticText", "World", vec![], 30),
        ];
        let urls = HashMap::new();
        let cursors = HashMap::new();
        let node_contexts: HashMap<i64, String> = HashMap::new();
        let context = || SnapshotRefContext {
            node_contexts: &node_contexts,
            session_id: "s",
            frame_id: None,
            document_is_known: true,
        };
        let options = SnapshotOptions::default();

        let mut ref_map = RefMap::new();
        let second = snapshot_from_ax_nodes_scoped(
            &nodes,
            &urls,
            &cursors,
            &options,
            &mut ref_map,
            context(),
            Some(&["3".to_string()]),
            |_| async { Vec::new() },
        )
        .await;
        assert!(
            second.tree.contains("World") && !second.tree.contains("Hello"),
            "selecting second inline span must keep only its text: {:?}",
            second.tree
        );

        let first = snapshot_from_ax_nodes_scoped(
            &nodes,
            &urls,
            &cursors,
            &options,
            &mut ref_map,
            context(),
            Some(&["2".to_string()]),
            |_| async { Vec::new() },
        )
        .await;
        assert!(
            first.tree.contains("Hello") && !first.tree.contains("World"),
            "selecting first inline span must not absorb neighbor text: {:?}",
            first.tree
        );
    }

    #[test]
    fn campaign_many_same_label_hint_collision_groups_stay_linear_and_distinct() {
        let mut nodes: Vec<TreeNode> = Vec::new();
        for group in 0..400usize {
            let shared_prefix = format!("group-{group:04}-{}", "a".repeat(52));
            for variant in ["alpha", "beta"] {
                let row = format!("{shared_prefix} {variant}");
                let mut tree_node = TreeNode::empty();
                tree_node.role = "button".to_string();
                tree_node.name = "Edit".to_string();
                tree_node.hint_parts = Some(HintParts {
                    icon: String::new(),
                    img: String::new(),
                    key: String::new(),
                    row,
                });
                nodes.push(tree_node);
            }
            // Identical-row colliding pair should be skipped without extra work.
            let identical = format!("ident-{group:04}-{}", "b".repeat(52));
            for _ in 0..2 {
                let mut tree_node = TreeNode::empty();
                tree_node.role = "button".to_string();
                tree_node.name = "Edit".to_string();
                tree_node.hint_parts = Some(HintParts {
                    icon: String::new(),
                    img: String::new(),
                    key: String::new(),
                    row: identical.clone(),
                });
                nodes.push(tree_node);
            }
        }
        apply_hint_displays(&mut nodes);
        let mut distinct_hints: HashSet<String> = HashSet::new();
        for chunk in nodes.chunks(4) {
            let a = chunk[0].hint.clone().expect("alpha hint");
            let b = chunk[1].hint.clone().expect("beta hint");
            assert_ne!(a, b);
            assert!(distinct_hints.insert(a));
            assert!(distinct_hints.insert(b));
            assert_eq!(chunk[2].hint, chunk[3].hint);
        }
    }

    /// Every neighbour window is already taken, so the hint must fall back to the salted hash
    /// while keeping the whole `in:` component inside the hint cap. The fixture also carries the
    /// icon, image and stable-key pieces, so the printed hint keeps all of them.
    #[test]
    fn campaign_snapshot_hint_hashed_fallback_salts_until_unique() {
        let parts = HintParts {
            icon: "lucide-trash-2".to_string(),
            img: "delete-row".to_string(),
            key: "data-testid:row-delete".to_string(),
            row: String::new(),
        };
        assert!(parts.has_any());
        let text = format!(
            "{} row variant {}",
            "cell text ".repeat(20),
            "x".repeat(200)
        );
        let row: Vec<char> = text.chars().collect();
        let differing = row.len() / 2;
        let preferred = differing_window_start(&row, differing);
        let last_start = row.len() - HINT_ROW_WINDOW_MAX;
        assert!(
            preferred >= MAX_NEIGHBOR_STEPS && preferred + MAX_NEIGHBOR_STEPS <= last_start,
            "the fixture needs a full neighbourhood on both sides of {preferred}"
        );

        let mut used: HashSet<String> = (0..=last_start)
            .map(|start| hint_display(&parts, &row_window(&row, start)))
            .collect();
        for delta in 1..=MAX_NEIGHBOR_STEPS {
            for start in [preferred.checked_sub(delta), Some(preferred + delta)] {
                let Some(start) = start.filter(|start| *start <= last_start) else {
                    continue;
                };
                let window = row_window(&row, start);
                assert!(
                    used.contains(&hint_display(&parts, &window)),
                    "neighbour {delta} at {start} must be reserved"
                );
            }
        }

        let mut hints: Vec<String> = Vec::new();
        for salt in 0..3 {
            let window = unique_window(&parts, &row, differing, &used);
            let hint = hint_display(&parts, &window);
            assert!(
                window.contains('#'),
                "an exhausted neighbourhood has to hash the window: {window:?}"
            );
            assert!(
                window.ends_with(&format!("{salt:02x}")),
                "the salt must step after each pick: {window:?}"
            );
            assert!(
                hint.starts_with(
                    "icon:lucide-trash-2; img:delete-row; data-testid:row-delete; in:"
                ),
                "{hint}"
            );
            assert!(
                window.chars().count() + "in:".len() <= HINT_COMPONENT_MAX,
                "the hashed window must stay inside the component cap: {window:?}"
            );
            assert!(
                used.insert(hint.clone()),
                "each salt prints a new hint: {hint}"
            );
            hints.push(hint);
        }
    }
}

#[cfg(test)]
mod cdp_scope_regressions {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    fn ax(id: &str, role: &str, name: &str, children: &[&str], backend: i64) -> Value {
        json!({
            "nodeId": id,
            "role": {"type": "role", "value": role},
            "name": {"type": "computedString", "value": name},
            "childIds": children,
            "backendDOMNodeId": backend,
        })
    }

    // 0 RootWebArea > 1 generic > [2 StaticText "Hello ", 3 StaticText "World", 4 Iframe]
    fn page_capture() -> Value {
        json!({"nodes": [
            ax("0", "RootWebArea", "", &["1"], 1),
            ax("1", "generic", "", &["2", "3", "4"], 10),
            ax("2", "StaticText", "Hello ", &[], 20),
            ax("3", "StaticText", "World", &[], 30),
            ax("4", "Iframe", "", &[], 400),
        ]})
    }

    fn child_capture() -> Value {
        json!({"nodes": [
            ax("10", "RootWebArea", "", &["11"], 900),
            ax("11", "button", "Inner", &[], 901),
        ]})
    }

    // 0 RootWebArea > 1 generic #card > [2 StaticText "Hello ", 3 StaticText "World",
    // 4 button "Submit" > 5 StaticText "Submit"]
    fn card_capture() -> Value {
        json!({"nodes": [
            ax("0", "RootWebArea", "", &["1"], 1),
            ax("1", "generic", "", &["2", "3", "4"], 10),
            ax("2", "StaticText", "Hello ", &[], 20),
            ax("3", "StaticText", "World", &[], 30),
            ax("4", "button", "Submit", &["5"], 40),
            ax("5", "StaticText", "Submit", &[], 41),
        ]})
    }

    /// Answers the frame tree, both AX captures and the iframe lookup, and records every request.
    async fn mock_cdp() -> (CdpClient, Arc<Mutex<Vec<(String, Value)>>>) {
        mock_cdp_with(page_capture()).await
    }

    /// Like [`mock_cdp`], serving `main` as the top-document capture.
    async fn mock_cdp_with(main: Value) -> (CdpClient, Arc<Mutex<Vec<(String, Value)>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let logged = requests.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let logged = logged.clone();
                let main = main.clone();
                tokio::spawn(async move {
                    while let Some(Ok(message)) = ws.next().await {
                        let Ok(text) = message.to_text() else {
                            continue;
                        };
                        let Ok(request) = serde_json::from_str::<Value>(text) else {
                            continue;
                        };
                        let method = request["method"].as_str().unwrap_or_default().to_string();
                        let params = request["params"].clone();
                        logged
                            .lock()
                            .unwrap()
                            .push((method.clone(), params.clone()));
                        let result = match method.as_str() {
                            "Page.getFrameTree" => json!({"frameTree": {
                                "frame": {"id": "main", "loaderId": "L1"},
                                "childFrames": [{"frame": {"id": "child", "loaderId": "C1"}}],
                            }}),
                            "Accessibility.getFullAXTree" => {
                                if params["frameId"] == json!("child") {
                                    child_capture()
                                } else {
                                    main.clone()
                                }
                            }
                            "DOM.describeNode" => json!({"node": {
                                "backendNodeId": params["backendNodeId"].clone(),
                                "contentDocument": {"frameId": "child"},
                            }}),
                            _ => json!({}),
                        };
                        let reply = json!({"id": request["id"], "result": result});
                        if ws
                            .send(tokio_tungstenite::tungstenite::Message::Text(
                                reply.to_string().into(),
                            ))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        (CdpClient::connect(&url).await.unwrap(), requests)
    }

    async fn snapshot_inner(
        client: &CdpClient,
        options: &SnapshotOptions,
        selector_backend_ids: Option<&HashMap<i64, usize>>,
    ) -> (SnapshotOutput, RefMap) {
        let mut ref_map = RefMap::new();
        let mut visited = HashSet::new();
        let scope = selector_backend_ids.map(|ids| SelectorScope {
            frame: None,
            ids: ids.clone(),
        });
        let lines = take_snapshot_inner(
            client,
            "session",
            "session",
            options,
            scope.as_ref(),
            &mut ref_map,
            None,
            &HashMap::new(),
            0,
            &mut visited,
        )
        .await
        .unwrap();
        (finish_snapshot(lines, options), ref_map)
    }

    fn ref_named(ref_map: &RefMap, name: &str) -> String {
        ref_map
            .entries_sorted()
            .into_iter()
            .find(|(_, entry)| entry.name == name)
            .map(|(ref_id, _)| ref_id)
            .unwrap_or_else(|| panic!("no ref named {name}"))
    }

    fn child_captures(requests: &Arc<Mutex<Vec<(String, Value)>>>) -> usize {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, params)| {
                method == "Accessibility.getFullAXTree" && params["frameId"] == json!("child")
            })
            .count()
    }

    /// An iframe that fits the depth budget is walked once with the remaining child budget, so
    /// its own refs reach the rendered view.
    #[tokio::test]
    async fn take_snapshot_inner_expands_an_iframe_inside_the_depth_budget() {
        let (client, requests) = mock_cdp().await;
        let options = SnapshotOptions {
            depth: Some(3),
            ..SnapshotOptions::default()
        };
        let (output, ref_map) = snapshot_inner(&client, &options, None).await;

        assert!(output.tree.contains("- Iframe"), "{}", output.tree);
        assert!(output.tree.contains("Inner"), "{}", output.tree);
        assert_eq!(
            child_captures(&requests),
            1,
            "the child frame is walked once"
        );
        let inner = ref_named(&ref_map, "Inner");
        assert!(
            output.refs.contains(&inner),
            "an inlined child ref belongs to the view: {:?}",
            output.refs
        );
    }

    /// A pruned iframe line hides the iframe and its child block from the view, while both the
    /// iframe ref and the child refs it captured stay in the page-wide ref table.
    #[tokio::test]
    async fn take_snapshot_inner_keeps_pruned_iframe_refs_out_of_the_view() {
        let pruned_by_depth = {
            let (client, requests) = mock_cdp().await;
            let options = SnapshotOptions {
                depth: Some(0),
                ..SnapshotOptions::default()
            };
            (snapshot_inner(&client, &options, None).await, requests)
        };
        let ((output, ref_map), requests) = pruned_by_depth;
        assert!(!output.tree.contains("Iframe"), "{}", output.tree);
        assert!(!output.tree.contains("Inner"), "{}", output.tree);
        assert_eq!(
            child_captures(&requests),
            1,
            "a hidden frame is still captured so its refs stay binding"
        );
        let iframe = ref_map
            .entries_sorted()
            .into_iter()
            .find(|(_, entry)| entry.role == "Iframe")
            .map(|(ref_id, _)| ref_id)
            .expect("the iframe still takes a page-wide ref");
        let inner = ref_named(&ref_map, "Inner");
        assert!(!output.refs.contains(&iframe), "{:?}", output.refs);
        assert!(!output.refs.contains(&inner), "{:?}", output.refs);
        assert!(ref_map.resolve_entry("session", &iframe).is_ok());
        assert!(ref_map.resolve_entry("session", &inner).is_ok());

        // A selector outside the iframe prunes it the same way.
        let (client, requests) = mock_cdp().await;
        let scope = HashMap::from([(30_i64, 0_usize)]);
        let (output, ref_map) =
            snapshot_inner(&client, &SnapshotOptions::default(), Some(&scope)).await;
        assert!(!output.tree.contains("Iframe"), "{}", output.tree);
        assert_eq!(child_captures(&requests), 1);
        let inner = ref_named(&ref_map, "Inner");
        assert!(!output.refs.contains(&inner), "{:?}", output.refs);
        assert!(ref_map.resolve_entry("session", &inner).is_ok());
    }

    /// A scope inside a child frame renders only that frame's subtree, unindented, while the
    /// main frame is still walked so its refs stay issued.
    #[tokio::test]
    async fn take_snapshot_inner_renders_a_child_frame_scope_from_the_main_frame() {
        let (client, requests) = mock_cdp().await;
        let mut ref_map = RefMap::new();
        let scope = SelectorScope {
            frame: Some("child".to_string()),
            ids: HashMap::from([(901_i64, 0_usize)]),
        };
        let options = SnapshotOptions {
            selector: Some("@e9".to_string()),
            depth: Some(0),
            ..SnapshotOptions::default()
        };
        let lines = take_snapshot_inner(
            &client,
            "session",
            "session",
            &options,
            Some(&scope),
            &mut ref_map,
            None,
            &HashMap::new(),
            0,
            &mut HashSet::new(),
        )
        .await
        .unwrap();
        let output = finish_snapshot(lines, &options);

        assert!(
            output.tree.starts_with("- button \"Inner\""),
            "{}",
            output.tree
        );
        assert!(!output.tree.contains("Iframe"), "{}", output.tree);
        assert_eq!(child_captures(&requests), 1);
        assert!(ref_map
            .entries_sorted()
            .iter()
            .any(|(_, entry)| entry.role == "Iframe" && entry.frame_id.is_none()));
    }

    /// The iframe line itself fits, but the inlined block would cross the depth limit, so the
    /// child refs are captured and kept out of the view.
    #[tokio::test]
    async fn take_snapshot_inner_keeps_child_refs_out_of_a_depth_limited_view() {
        let (client, requests) = mock_cdp().await;
        let options = SnapshotOptions {
            depth: Some(1),
            ..SnapshotOptions::default()
        };
        let (output, ref_map) = snapshot_inner(&client, &options, None).await;

        assert!(output.tree.contains("- Iframe"), "{}", output.tree);
        assert!(!output.tree.contains("Inner"), "{}", output.tree);
        assert_eq!(
            child_captures(&requests),
            1,
            "the child frame is still captured"
        );
        let inner = ref_named(&ref_map, "Inner");
        assert!(
            !output.refs.contains(&inner),
            "child refs stay out of a view that cannot inline them"
        );
        assert!(ref_map.resolve_entry("session", &inner).is_ok());
    }

    /// A CDP selector keeps the selected inline text from being merged into its siblings, the
    /// same protection BiDi and WebDriver get from the scoped tree builder.
    #[tokio::test]
    async fn take_snapshot_inner_protects_selected_inline_text() {
        let (client, _) = mock_cdp().await;
        let full = snapshot_inner(&client, &SnapshotOptions::default(), None)
            .await
            .0;
        assert!(full.tree.contains("Hello World"), "{}", full.tree);

        let (client, _) = mock_cdp().await;
        let scope = HashMap::from([(30_i64, 0_usize)]);
        let scoped = snapshot_inner(&client, &SnapshotOptions::default(), Some(&scope))
            .await
            .0;
        assert!(
            scoped.tree.contains("World") && !scoped.tree.contains("Hello"),
            "selecting the second inline span must keep only its text: {:?}",
            scoped.tree
        );
    }

    /// Selecting a container scopes the render without freezing text merging inside it, so
    /// inline text still stitches together and a label is not printed twice.
    #[tokio::test]
    async fn take_snapshot_inner_merges_inline_text_inside_a_selected_container() {
        let (client, _) = mock_cdp_with(card_capture()).await;
        let full = snapshot_inner(&client, &SnapshotOptions::default(), None)
            .await
            .0;
        assert!(full.tree.contains("Hello World"), "{}", full.tree);
        assert_eq!(full.tree.matches("Submit").count(), 1, "{}", full.tree);

        let (client, _) = mock_cdp_with(card_capture()).await;
        let scope = HashMap::from([(10_i64, 0_usize), (20, 0), (30, 0), (40, 0), (41, 0)]);
        let scoped = snapshot_inner(&client, &SnapshotOptions::default(), Some(&scope))
            .await
            .0;
        assert!(
            scoped.tree.contains("Hello World"),
            "inline text inside the selection still merges: {:?}",
            scoped.tree
        );
        assert_eq!(
            scoped.tree.matches("Submit").count(),
            1,
            "the button label prints once: {:?}",
            scoped.tree
        );
        assert_eq!(scoped.tree, full.tree);
    }

    /// Selecting an inline span still protects that matched root, so its text renders alone
    /// instead of merging into the neighbouring span.
    #[tokio::test]
    async fn take_snapshot_inner_protects_the_selected_root_span() {
        let (client, _) = mock_cdp().await;
        let scope = HashMap::from([(30_i64, 0_usize)]);
        let scoped = snapshot_inner(&client, &SnapshotOptions::default(), Some(&scope))
            .await
            .0;
        assert_eq!(scoped.tree.trim(), "- StaticText \"World\"");
    }
}

#[cfg(test)]
mod modal_dialog_scope_selection {
    use super::*;
    use serde_json::json;

    fn node(id: &str, role: &str, modal: Option<bool>, children: &[&str]) -> AXNode {
        AXNode {
            node_id: id.to_string(),
            role: Some(AXValue {
                value_type: "role".to_string(),
                value: Some(json!(role)),
            }),
            name: None,
            value: None,
            description: None,
            properties: modal.map(|modal| {
                vec![AXProperty {
                    name: "modal".to_string(),
                    value: AXValue {
                        value_type: "boolean".to_string(),
                        value: Some(json!(modal)),
                    },
                }]
            }),
            child_ids: Some(children.iter().map(|id| id.to_string()).collect()),
            backend_d_o_m_node_id: None,
            ignored: None,
        }
    }

    fn painted(mut node: AXNode, backend_node_id: i64) -> AXNode {
        node.backend_d_o_m_node_id = Some(backend_node_id);
        node
    }

    fn ignored(mut node: AXNode) -> AXNode {
        node.ignored = Some(true);
        node
    }

    fn all_visible(nodes: &[AXNode]) -> HashSet<usize> {
        modal_dialog_candidates(nodes).into_iter().collect()
    }

    fn paint(orders: &[(i64, i64)]) -> HashMap<i64, i64> {
        orders.iter().copied().collect()
    }

    #[test]
    fn single_modal_dialog_is_the_scope() {
        let nodes = vec![
            node("1", "RootWebArea", None, &["2"]),
            node("2", "main", None, &["3", "4"]),
            node("3", "button", None, &[]),
            node("4", "dialog", Some(true), &["5"]),
            node("5", "slider", None, &[]),
        ];
        assert_eq!(
            topmost_modal_dialog(&nodes, &all_visible(&nodes), &HashMap::new()),
            Some(3),
            "a visible aria-modal dialog is the render root"
        );
    }

    #[test]
    fn modal_alertdialog_is_the_scope() {
        let nodes = vec![
            node("1", "RootWebArea", None, &["2"]),
            node("2", "alertdialog", Some(true), &[]),
        ];
        assert_eq!(
            topmost_modal_dialog(&nodes, &all_visible(&nodes), &HashMap::new()),
            Some(1)
        );
    }

    #[test]
    fn a_dialog_without_the_modal_state_does_not_scope() {
        let nodes = vec![
            node("1", "RootWebArea", None, &["2"]),
            node("2", "dialog", None, &[]),
            node("3", "dialog", Some(false), &[]),
        ];
        assert!(modal_dialog_candidates(&nodes).is_empty());
        assert_eq!(
            topmost_modal_dialog(&nodes, &all_visible(&nodes), &HashMap::new()),
            None
        );
    }

    #[test]
    fn an_ignored_modal_dialog_does_not_scope() {
        let nodes = vec![
            node("1", "RootWebArea", None, &["2", "3"]),
            node("2", "button", None, &[]),
            ignored(node("3", "dialog", Some(true), &[])),
        ];
        assert!(modal_dialog_candidates(&nodes).is_empty());
        assert_eq!(
            topmost_modal_dialog(&nodes, &all_visible(&nodes), &HashMap::new()),
            None
        );
    }

    #[test]
    fn a_dialog_without_a_box_does_not_scope() {
        let nodes = vec![
            node("1", "RootWebArea", None, &["2", "3"]),
            node("2", "button", None, &[]),
            node("3", "dialog", Some(true), &[]),
        ];
        assert_eq!(
            modal_dialog_candidates(&nodes),
            vec![2],
            "the capture keeps a zero-size dialog, so only the DOM check rules it out"
        );
        let verified_nothing = HashSet::new();
        assert_eq!(
            topmost_modal_dialog(&nodes, &verified_nothing, &HashMap::new()),
            None
        );
    }

    #[test]
    fn a_dialog_inside_another_one_wins() {
        // The capture lists these in breadth-first order, not document order.
        let nodes = vec![
            node("1", "RootWebArea", None, &["2"]),
            node("2", "dialog", Some(true), &["4", "3"]),
            node("3", "dialog", Some(true), &[]),
            node("4", "button", None, &[]),
        ];
        assert_eq!(
            topmost_modal_dialog(&nodes, &all_visible(&nodes), &HashMap::new()),
            Some(2),
            "the inner dialog is painted above the one that contains it"
        );
    }

    #[test]
    fn the_later_of_two_sibling_dialogs_wins() {
        let nodes = vec![
            node("1", "RootWebArea", None, &["2", "3"]),
            node("2", "dialog", Some(true), &[]),
            node("3", "dialog", Some(true), &[]),
        ];
        assert_eq!(
            topmost_modal_dialog(&nodes, &all_visible(&nodes), &HashMap::new()),
            Some(2),
            "the dialog opened last is the one in front when nothing says otherwise"
        );
    }

    #[test]
    fn a_hidden_dialog_leaves_the_other_visible_one_in_scope() {
        let nodes = vec![
            node("1", "RootWebArea", None, &["2", "3"]),
            node("2", "dialog", Some(true), &[]),
            node("3", "dialog", Some(true), &[]),
        ];
        let visible = HashSet::from([1]);
        assert_eq!(
            topmost_modal_dialog(&nodes, &visible, &HashMap::new()),
            Some(1)
        );
    }

    #[test]
    fn a_deeply_nested_dialog_loses_to_the_higher_portaled_one() {
        // The confirm dialog is a child of <body> with z-index 20; the filters dialog sits four
        // levels down with z-index 10, so it is deeper but painted underneath.
        let nodes = vec![
            node("1", "RootWebArea", None, &["2", "6"]),
            node("2", "main", None, &["3"]),
            node("3", "div", None, &["4"]),
            node("4", "div", None, &["5"]),
            painted(node("5", "dialog", Some(true), &[]), 105),
            painted(node("6", "dialog", Some(true), &[]), 106),
        ];
        let orders = paint(&[(105, 7), (106, 9)]);
        assert_eq!(
            topmost_modal_dialog(&nodes, &all_visible(&nodes), &orders),
            Some(5),
            "paint order beats tree depth"
        );
    }

    #[test]
    fn an_earlier_dialog_wins_on_a_higher_z_index() {
        // The first dialog has z-index 10 and the later one z-index 1, so the later one is
        // painted underneath even though it arrives last in the tree.
        let nodes = vec![
            node("1", "RootWebArea", None, &["2", "3"]),
            painted(node("2", "dialog", Some(true), &[]), 20),
            painted(node("3", "dialog", Some(true), &[]), 21),
        ];
        let orders = paint(&[(20, 9), (21, 4)]);
        assert_eq!(
            topmost_modal_dialog(&nodes, &all_visible(&nodes), &orders),
            Some(1),
            "the higher z-index dialog is on top"
        );
    }

    #[test]
    fn the_one_candidate_with_a_paint_order_wins() {
        let nodes = vec![
            node("1", "RootWebArea", None, &["2", "3"]),
            painted(node("2", "dialog", Some(true), &[]), 30),
            node("3", "dialog", Some(true), &[]),
        ];
        let orders = paint(&[(30, 4)]);
        assert_eq!(
            topmost_modal_dialog(&nodes, &all_visible(&nodes), &orders),
            Some(1),
            "a candidate with no paint order cannot outrank one the browser placed"
        );
    }
}
