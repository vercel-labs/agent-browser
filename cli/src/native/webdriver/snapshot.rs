//! Accessibility snapshots for WebDriver sessions, built by walking each frame's DOM in the page.

use std::collections::HashMap;

use serde_json::{json, Value};

use super::backend::{ElementHandle, WebDriverBackend, MAX_RETAINED_ELEMENTS};
use super::client::ELEMENT_KEY;
use crate::native::cdp::types::{AXNode, AXProperty, AXValue};
use crate::native::element::RefMap;
use crate::native::snapshot::{
    cursor_info_from_value, snapshot_from_ax_nodes_scoped, SnapshotOptions, SnapshotOutput,
    SnapshotRefContext, CONTENT_ROLES, HINT_FUNCTION, INTERACTIVE_ROLES, MAX_IFRAME_SNAPSHOT_DEPTH,
    MAX_SNAPSHOT_TREE_DEPTH, TABLE_CELL_ROLES,
};

const MAX_WALKED_NODES: usize = 100_000;

/// Walks the composed tree of the current frame, including open shadow roots, and returns
/// `{nodes, doc}`. Each node is `[parent, role, name, element, properties, value, cursor, href]`
/// in Chrome accessibility-tree terms. `element` is set only on nodes that can take a ref, so the
/// browser returns its own element reference for them. Iframes are returned as leaves.
/// Arguments: selector or null, whether to collect link URLs, and the roles that take refs.
const WALKER_JS: &str = r#"
const [selector, withUrls, refRoles, contentRoles] = arguments;
const REF = new Set(refRoles), CONTENT = new Set(contentRoles);
const FROM_CONTENT = new Set(['button', 'link', 'heading', 'cell', 'gridcell', 'columnheader', 'rowheader', 'option', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'checkbox', 'radio', 'switch', 'treeitem', 'DisclosureTriangle', 'tooltip']);
const SKIP = new Set(['script', 'style', 'noscript', 'template', 'head', 'meta', 'link', 'title', 'base']);
const LEAF = new Set(['input', 'textarea', 'select', 'iframe', 'frame', 'img', 'svg']);
const NATIVE = new Set(['a', 'button', 'input', 'select', 'textarea', 'details', 'summary']);
const MOUSE_BUTTON_EVENTS = ['click', 'mousedown', 'mouseup'];
const hasMouseButtonListener = (el) => MOUSE_BUTTON_EVENTS.some((type) => el.hasAttribute('on' + type) || el['on' + type] != null);
const ARIA_INTERACTIVE = new Set(['button', 'link', 'textbox', 'checkbox', 'radio', 'combobox', 'listbox', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'option', 'searchbox', 'slider', 'spinbutton', 'switch', 'tab', 'treeitem']);
const MARKERS = { disc: '• ', circle: '◦ ', square: '▪ ' };
const styles = new Map();
const style = (el) => { let s = styles.get(el); if (!s) { s = getComputedStyle(el); styles.set(el, s); } return s; };
const ws = (s) => (s || '').replace(/\s+/g, ' ').trim();
const kids = (n) => {
  if (n.shadowRoot) return [...n.shadowRoot.childNodes];
  if (n.localName === 'slot') { const a = n.assignedNodes({ flatten: true }); if (a.length) return a; }
  return [...n.childNodes];
};
const hidden = (el) => el.hidden || el.getAttribute('aria-hidden') === 'true' || style(el).display === 'none';
const invisible = (el) => /^(hidden|collapse)$/.test(style(el).visibility);
const text = (n, skip, depth = 0) => {
  if (depth > 512) return '';
  let out = '';
  const own = n.nodeType !== 1 || !invisible(n);
  for (const c of kids(n)) {
    if (c === skip) continue;
    if (c.nodeType === 3) { if (own) out += c.data; continue; }
    if (c.nodeType !== 1 || SKIP.has(c.localName) || hidden(c)) continue;
    const here = !invisible(c);
    const t = c.localName;
    if (t === 'textarea' || (t === 'input' && !['checkbox', 'radio', 'image'].includes(c.type))) { if (here && !['hidden', 'password'].includes(c.type)) out += c.value; continue; }
    if (t === 'select') { if (here) out += (c.selectedOptions[0] || {}).text || ''; continue; }
    const label = c.getAttribute('aria-label');
    if (label && label.trim()) { if (here) out += ' ' + label + ' '; continue; }
    if (t === 'img' || t === 'input') { if (here) out += c.getAttribute('alt') || ''; continue; }
    if (t === 'svg') { const title = c.querySelector(':scope > title'); if (here) out += title ? ws(title.textContent) : ''; continue; }
    if (t === 'br') { if (here) out += ' '; continue; }
    const inner = text(c, skip, depth + 1);
    out += /^inline/.test(style(c).display) ? inner : ' ' + inner + ' ';
  }
  return out;
};
const byIds = (el, ids) => ids.split(/\s+/)
  .map((id) => (el.getRootNode().getElementById ? el.getRootNode().getElementById(id) : null) || document.getElementById(id))
  .filter(Boolean)
  .map((r) => r.getAttribute('aria-label') || text(r))
  .join(' ');
const role = (el) => {
  const explicit = (el.getAttribute('role') || '').trim().split(/\s+/)[0].toLowerCase();
  if (explicit) return explicit === 'presentation' || explicit === 'none' ? null : explicit;
  const t = el.localName;
  switch (t) {
    case 'a': return el.hasAttribute('href') || hasMouseButtonListener(el) ? 'link' : 'generic';
    case 'area': return el.hasAttribute('href') ? 'link' : 'generic';
    case 'button': return 'button';
    case 'input': {
      const type = (el.getAttribute('type') || 'text').toLowerCase();
      if (type === 'hidden') return 'hidden';
      if (['button', 'submit', 'reset', 'image', 'file'].includes(type)) return 'button';
      if (type === 'checkbox' || type === 'radio') return type;
      if (type === 'range') return 'slider';
      if (type === 'number') return 'spinbutton';
      if (type === 'color') return 'ColorWell';
      if (el.list) return 'combobox';
      return type === 'search' ? 'searchbox' : 'textbox';
    }
    case 'textarea': return 'textbox';
    case 'select': return el.multiple || el.size > 1 ? 'listbox' : 'combobox';
    case 'h1': case 'h2': case 'h3': case 'h4': case 'h5': case 'h6': return 'heading';
    case 'p': return 'paragraph';
    case 'ul': case 'ol': case 'menu': return 'list';
    case 'li': return 'listitem';
    case 'nav': return 'navigation';
    case 'main': return 'main';
    case 'aside': return 'complementary';
    case 'article': return 'article';
    case 'section': return el.hasAttribute('aria-label') || el.hasAttribute('aria-labelledby') ? 'region' : 'generic';
    case 'header': return el.closest('article, aside, main, nav, section') ? 'generic' : 'banner';
    case 'footer': return el.closest('article, aside, main, nav, section') ? 'generic' : 'contentinfo';
    case 'form': return 'form';
    case 'fieldset': case 'details': case 'optgroup': return 'group';
    case 'legend': return 'Legend';
    case 'label': return 'LabelText';
    case 'summary': return el.parentElement && el.parentElement.localName === 'details' && el.parentElement.querySelector(':scope > summary') === el ? 'DisclosureTriangle' : 'generic';
    case 'table': return 'table';
    case 'tr': return 'row';
    case 'thead': case 'tfoot': return 'rowgroup';
    case 'tbody': return null;
    case 'td': return el.closest('table') && el.closest('table').getAttribute('role') === 'grid' ? 'gridcell' : 'cell';
    case 'th': {
      const scope = (el.getAttribute('scope') || '').toLowerCase();
      if (scope === 'row' || scope === 'rowgroup') return 'rowheader';
      if (scope === 'col' || scope === 'colgroup') return 'columnheader';
      return el.parentElement && el.parentElement.querySelector(':scope > td') ? 'rowheader' : 'columnheader';
    }
    case 'img': return el.getAttribute('alt') === '' ? null : 'image';
    case 'svg': return 'image';
    case 'iframe': case 'frame': return 'Iframe';
    case 'dialog': return 'dialog';
    case 'hr': return 'separator';
    case 'progress': return 'progressbar';
    case 'meter': return 'meter';
    case 'output': return 'status';
    case 'blockquote': return 'blockquote';
    case 'figure': return 'figure';
    case 'code': return 'code';
    case 'strong': return 'strong';
    case 'em': return 'emphasis';
    case 'dl': return 'DescriptionList';
    case 'dt': return 'term';
    case 'dd': return 'definition';
    default: return 'generic';
  }
};
const name = (el, r) => {
  const labelledby = el.getAttribute('aria-labelledby');
  if (labelledby) { const v = ws(byIds(el, labelledby)); if (v) return v; }
  const label = el.getAttribute('aria-label');
  if (label && label.trim()) return ws(label);
  const t = el.localName;
  if (t === 'input' && ['button', 'submit', 'reset'].includes(el.type)) return ws(el.value || { submit: 'Submit', reset: 'Reset' }[el.type] || '');
  if (t === 'img' || t === 'area' || (t === 'input' && el.type === 'image')) return ws(el.getAttribute('alt') || el.title);
  if (el.labels && el.labels.length) { const v = ws([...el.labels].map((l) => text(l, el)).join(' ')); if (v) return v; }
  if (t === 'fieldset') { const legend = [...el.children].find((c) => c.localName === 'legend'); if (legend) return ws(text(legend)); }
  if (t === 'table' && el.caption) return ws(text(el.caption));
  if (t === 'figure') { const caption = [...el.children].find((c) => c.localName === 'figcaption'); if (caption) return ws(text(caption)); }
  if (t === 'iframe' || t === 'frame') return ws(el.title);
  if (t === 'svg') { const title = el.querySelector(':scope > title'); if (title) return ws(title.textContent); }
  if (FROM_CONTENT.has(r)) { const v = ws(text(el)); if (v) return v; }
  if ((t === 'input' || t === 'textarea') && el.placeholder) return ws(el.placeholder);
  return ws(el.title);
};
const properties = (el, r, depth) => {
  const p = {};
  if (r === 'heading') p.level = +el.getAttribute('aria-level') || +el.localName.slice(1) || 2;
  if (r === 'listitem') p.level = depth;
  if (['checkbox', 'radio', 'switch', 'menuitemcheckbox', 'menuitemradio'].includes(r)) {
    p.checked = el.getAttribute('aria-checked') || (el.indeterminate ? 'mixed' : String(!!el.checked));
  }
  const expanded = el.getAttribute('aria-expanded');
  if (expanded === 'true' || expanded === 'false') p.expanded = expanded === 'true';
  else if (r === 'combobox' && el.localName === 'select') p.expanded = false;
  else if (r === 'DisclosureTriangle') p.expanded = el.parentElement.open;
  if (r === 'option') p.selected = el.localName === 'option' ? el.selected : el.getAttribute('aria-selected') === 'true';
  else if (el.getAttribute('aria-selected') === 'true') p.selected = true;
  if (el.matches(':disabled') || el.getAttribute('aria-disabled') === 'true') p.disabled = true;
  if (el.required || el.getAttribute('aria-required') === 'true') p.required = true;
  return p;
};
const value = (el, r) => {
  if (el.localName === 'select') return r === 'combobox' ? ((el.selectedOptions[0] || {}).text || null) : null;
  if (['textbox', 'searchbox', 'spinbutton', 'slider', 'combobox'].includes(r) && 'value' in el && el.type !== 'password') return el.value || null;
  return null;
};
const cursor = (el, s, r) => {
  if (NATIVE.has(el.localName) && r !== 'generic') return null;
  if (ARIA_INTERACTIVE.has((el.getAttribute('role') || '').toLowerCase())) return null;
  const hasCursorPointer = s.cursor === 'pointer';
  const hasOnClick = el.hasAttribute('onclick') || el.onclick !== null;
  const tabIndex = el.getAttribute('tabindex');
  const hasTabIndex = tabIndex !== null && tabIndex !== '-1';
  const ce = el.getAttribute('contenteditable');
  const isEditable = ce === '' || ce === 'true';
  if (!hasCursorPointer && !hasOnClick && !hasTabIndex && !isEditable) return null;
  if (hasCursorPointer && !hasOnClick && !hasTabIndex && !isEditable && el.parentElement && style(el.parentElement).cursor === 'pointer') return null;
  const rect = el.getBoundingClientRect();
  if (rect.width === 0 || rect.height === 0) return null;
  let hiddenInputType = null, hiddenInputChecked = null;
  const input = el.querySelector('input[type="radio"], input[type="checkbox"]');
  if (input) {
    const is = style(input);
    if (is.display === 'none' || is.visibility === 'hidden' || input.hidden) {
      hiddenInputType = input.type;
      hiddenInputChecked = input.indeterminate ? 'mixed' : String(input.checked);
    }
  }
  return { text: (el.textContent || '').trim().slice(0, 100), tagName: el.localName, hasOnClick, hasCursorPointer, hasTabIndex, isEditable, hiddenInputType, hiddenInputChecked };
};
const MAX_NODES = 100000, MAX_DEPTH = 512;
const nodes = [];
const push = (parent, r, n, el, props, val, c, href) => {
  if (nodes.length >= MAX_NODES) return -1;
  if (props && !Object.keys(props).length) props = null;
  const raw = [parent, r, n, el, props, val, c, href];
  let end = raw.length;
  while (end > 0 && raw[end - 1] == null) end--;
  const node = [];
  for (let i = 0; i < end; i++) node[i] = raw[i];
  const idx = nodes.length;
  nodes[idx] = node;
  return idx;
};
const inline = (n) => !!n && (n.nodeType === 3 ? /\S/.test(n.data) : n.nodeType === 1 && !SKIP.has(n.localName) && /^inline/.test(style(n).display));
let matched = null;
const scoped = [];
const withinMatch = (el) => {
  if (!matched) return false;
  for (let n = el.parentNode || el.host; n; n = n.parentNode || n.host) {
    if (n.nodeType === 1 && matched.has(n)) return true;
  }
  return false;
};
const walk = (n, parent, depth, domDepth) => {
  if (nodes.length >= MAX_NODES || domDepth > MAX_DEPTH) return;
  const list = kids(n);
  const shown = n.nodeType !== 1 || !/^(hidden|collapse)$/.test(style(n).visibility);
  for (let i = 0; i < list.length; i++) {
    if (nodes.length >= MAX_NODES) return;
    const c = list[i];
    if (c.nodeType === 1 && !SKIP.has(c.localName)) { visit(c, parent, depth, domDepth + 1); continue; }
    if (c.nodeType !== 3 || !shown) continue;
    let t = c.data.replace(/\s+/g, ' ');
    if (!inline(list[i - 1])) t = t.replace(/^ /, '');
    if (!inline(list[i + 1])) t = t.replace(/ $/, '');
    if (t) push(parent, 'StaticText', t, null, null, null, null, null);
  }
};
const visit = (el, parent, depth, domDepth) => {
  if (nodes.length >= MAX_NODES || domDepth > MAX_DEPTH) return;
  const s = style(el);
  if (el.hidden || el.getAttribute('aria-hidden') === 'true' || s.display === 'none') return;
  let r = role(el);
  if (r === 'hidden') return;
  const visible = s.visibility !== 'hidden' && s.visibility !== 'collapse';
  const c = visible ? cursor(el, s, r) : null;
  const n = r && visible ? name(el, r) : '';
  if (!visible || (r === 'generic' && !n && !c && /^(inline|contents)$/.test(s.display))) r = null;
  if (!r) { if (!LEAF.has(el.localName)) { const before = nodes.length; walk(el, parent, depth, domDepth); if (matched && matched.has(el) && !withinMatch(el)) { for (let i = before; i < nodes.length; i++) if (nodes[i][0] === parent) scoped.push(i); } } return; }
  const wantsRef = REF.has(r) || !!c || (CONTENT.has(r) && !!n);
  const href = withUrls && r === 'link' ? el.href || null : null;
  const idx = push(parent, r, n, wantsRef ? el : null, properties(el, r, depth), value(el, r), c, href);
  if (idx < 0) return;
  if (matched && matched.has(el) && !withinMatch(el)) scoped.push(idx);
  if (r === 'listitem') {
    const type = s.listStyleType;
    const marker = MARKERS[type] || (type === 'decimal' ? ([...el.parentElement.children].filter((k) => k.localName === 'li').indexOf(el) + (el.parentElement.start || 1)) + '. ' : null);
    if (marker) push(idx, 'ListMarker', marker, null, null, null, null, null);
  }
  if (el.localName === 'select') {
    const holder = r === 'combobox' ? push(idx, 'MenuListPopup', '', null, null, null, null, null) : idx;
    if (holder < 0) return;
    for (const o of el.options) {
      if (push(holder, 'option', ws(o.label || o.text), o, { selected: o.selected, ...(o.disabled ? { disabled: true } : {}) }, null, null, null) < 0) break;
    }
    return;
  }
  if (LEAF.has(el.localName)) return;
  if (el.localName === 'details' && !el.open) {
    const summary = el.querySelector(':scope > summary');
    if (summary) visit(summary, idx, depth, domDepth + 1);
    return;
  }
  walk(el, idx, r === 'list' ? depth + 1 : depth, domDepth);
};
const root = push(-1, 'RootWebArea', ws(document.title), document.documentElement, null, null, null, null);
const rootEl = document.body || document.documentElement;
if (selector) {
  matched = new Set([...document.querySelectorAll(selector)].slice(0, MAX_NODES));
  if (!matched.size) return null;
  if (matched.has(document.documentElement) || (rootEl && matched.has(rootEl))) {
    scoped.push(root);
    matched = null;
  }
}
walk(rootEl, root, 0, 1);
return { nodes, doc: document.documentElement, scoped };
"#;

/// One walked node, with the element it came from when it can take a ref.
struct WalkedNode {
    parent: Option<usize>,
    role: String,
    name: String,
    element: Option<ElementHandle>,
    properties: Value,
    value: Option<String>,
    cursor: Value,
    href: Option<String>,
}

impl WebDriverBackend {
    /// Renders the page as a Chrome-format snapshot, descending into iframes and open shadow
    /// roots, and records the refs it hands out in `ref_map`.
    pub async fn snapshot(
        &mut self,
        options: &SnapshotOptions,
        ref_map: &mut RefMap,
    ) -> Result<(SnapshotOutput, String), String> {
        self.client.switch_to_frame(None).await?;
        let (mut walked, document, scoped) = self.walk_frame(&[], options).await?;
        let mut frames = 0;
        let result = self
            .walk_child_frames(&mut walked, 0, 0, &mut frames, options)
            .await;
        if frames > 0 {
            let _ = self.client.switch_to_frame(None).await;
        }
        result?;
        validate_walked_graph(&walked)?;
        self.generation += 1;
        if self.document.as_deref() != Some(document.as_str()) {
            self.reset_elements();
            self.document = Some(document.clone());
        }

        let session = self.session_key()?;
        let mut urls = HashMap::new();
        let mut cursor_elements = HashMap::new();
        let mut node_contexts = HashMap::new();
        let mut ids = Vec::with_capacity(walked.len());
        for node in &walked {
            let id = node.element.as_ref().map(|handle| self.durable_id(handle));
            if let (Some(id), Some(handle)) = (id, &node.element) {
                if !handle.frames.is_empty() {
                    node_contexts.insert(id, handle.frames.join("/"));
                }
                if node.cursor.is_object() {
                    cursor_elements.insert(id, cursor_info_from_value(&node.cursor));
                }
                if let Some(href) = &node.href {
                    urls.insert(id, href.clone());
                }
            }
            ids.push(id);
        }
        let nodes = ax_nodes(&walked, &ids);
        let scope_ids: Option<Vec<String>> =
            scoped.map(|indices| indices.into_iter().map(|index| index.to_string()).collect());
        let known = ref_map.observe_document(&session, None, Some(&document));
        let handles = &self.handles;
        let client = &self.client;
        let tree = snapshot_from_ax_nodes_scoped(
            &nodes,
            &urls,
            &cursor_elements,
            options,
            ref_map,
            SnapshotRefContext {
                node_contexts: &node_contexts,
                session_id: &session,
                frame_id: None,
                document_is_known: known,
            },
            scope_ids.as_deref(),
            |targets| async move {
                let mut by_frame: HashMap<&[String], Vec<(usize, &str)>> = HashMap::new();
                for (idx, id) in targets {
                    if let Some(retained) = handles.get(&id) {
                        let handle = &retained.handle;
                        by_frame
                            .entry(handle.frames.as_slice())
                            .or_default()
                            .push((idx, handle.id.as_str()));
                    }
                }
                let script = format!(
                    "return arguments[0].map((e) => ({}).call(e));",
                    HINT_FUNCTION
                );
                let mut hints = Vec::new();
                for (frames, targets) in by_frame {
                    let args = targets
                        .iter()
                        .map(|(_, id)| json!({ ELEMENT_KEY: id }))
                        .collect();
                    if WebDriverBackend::enter(client, frames).await.is_ok() {
                        if let Ok(Value::Array(values)) = client
                            .execute_script(&script, vec![Value::Array(args)])
                            .await
                        {
                            for ((idx, _), hint) in targets.iter().zip(values) {
                                if hint.is_object() {
                                    hints.push((*idx, hint));
                                }
                            }
                        }
                    }
                    if !frames.is_empty() {
                        let _ = client.switch_to_frame(None).await;
                    }
                }
                hints
            },
        )
        .await;
        let root = self
            .client
            .execute_script(
                "return { doc: document.documentElement, url: location.href };",
                vec![],
            )
            .await?;
        if root["doc"][ELEMENT_KEY].as_str() != Some(document.as_str()) {
            return Err("The page changed during the snapshot. Run snapshot again.".to_string());
        }
        self.prune_elements(ref_map, &session, MAX_RETAINED_ELEMENTS);
        Ok((tree, root["url"].as_str().unwrap_or_default().to_string()))
    }

    /// Runs the walker in the frame the session is switched to and returns its nodes, the
    /// element id of its document root, and the node indices the selector matched.
    async fn walk_frame(
        &self,
        frames: &[String],
        options: &SnapshotOptions,
    ) -> Result<(Vec<WalkedNode>, String, Option<Vec<usize>>), String> {
        let selector = if frames.is_empty() {
            options.selector.as_deref()
        } else {
            None
        };
        let result = self
            .client
            .execute_script(
                WALKER_JS,
                vec![
                    json!(selector),
                    json!(options.urls),
                    json!([INTERACTIVE_ROLES, TABLE_CELL_ROLES].concat()),
                    json!(CONTENT_ROLES),
                ],
            )
            .await?;
        if result.is_null() {
            return Err(format!(
                "Selector '{}' did not match any element",
                selector.unwrap_or_default()
            ));
        }
        let element_id = |v: &Value| v[ELEMENT_KEY].as_str().map(String::from);
        let document = element_id(&result["doc"]).ok_or("The snapshot returned no document")?;
        let raw_nodes = result["nodes"]
            .as_array()
            .ok_or("The snapshot returned no nodes")?;
        let nodes = parse_walked_nodes(raw_nodes, frames)?;
        // The walker always captures the whole frame; `scoped` names the nodes the selector
        // matched so rendering can narrow without shrinking the ref table.
        let scoped = selector.map(|_| {
            result["scoped"]
                .as_array()
                .map(|indices| {
                    indices
                        .iter()
                        .filter_map(Value::as_u64)
                        .map(|index| index as usize)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        });
        Ok((nodes, document, scoped))
    }

    /// Walks every iframe found from `start` on, at most `MAX_IFRAME_SNAPSHOT_DEPTH` levels down,
    /// and appends each frame's nodes under its Iframe node. The session ends in a child frame
    /// when `frames` was incremented, so the caller switches back to the top.
    async fn walk_child_frames(
        &self,
        walked: &mut Vec<WalkedNode>,
        start: usize,
        depth: usize,
        frames: &mut usize,
        options: &SnapshotOptions,
    ) -> Result<(), String> {
        if depth >= MAX_IFRAME_SNAPSHOT_DEPTH {
            return Ok(());
        }
        let end = walked.len();
        for idx in start..end {
            let Some(frame) = walked[idx]
                .element
                .clone()
                .filter(|_| walked[idx].role == "Iframe")
            else {
                continue;
            };
            *frames += 1;
            if self.client.switch_to_frame(Some(&frame.id)).await.is_err() {
                continue;
            }
            let mut path = frame.frames.clone();
            path.push(frame.id.clone());
            if let Ok((child, _, _)) = self.walk_frame(&path, options).await {
                if walked.len() + child.len() <= MAX_WALKED_NODES {
                    let offset = walked.len();
                    walked.extend(child.into_iter().map(|mut node| {
                        node.parent = Some(node.parent.map_or(idx, |p| p + offset));
                        node
                    }));
                    Box::pin(self.walk_child_frames(walked, offset, depth + 1, frames, options))
                        .await?;
                }
            }
            self.client.switch_to_parent_frame().await?;
        }
        Ok(())
    }
}

/// Parses raw walked node arrays from the page script and validates the resulting frame graph.
fn parse_walked_nodes(raw_nodes: &[Value], frames: &[String]) -> Result<Vec<WalkedNode>, String> {
    if raw_nodes.len() > MAX_WALKED_NODES {
        return Err(format!(
            "The snapshot exceeded the maximum of {MAX_WALKED_NODES} nodes"
        ));
    }
    let element_id = |v: &Value| v[ELEMENT_KEY].as_str().map(String::from);
    let mut nodes = Vec::with_capacity(raw_nodes.len());
    for n in raw_nodes {
        let arr = n
            .as_array()
            .ok_or("The snapshot returned an invalid node")?;
        let parent = match arr.first() {
            Some(v) if v.as_i64() == Some(-1) => None,
            Some(v) => {
                let p = v
                    .as_u64()
                    .and_then(|p| usize::try_from(p).ok())
                    .ok_or("The snapshot returned an invalid parent index")?;
                Some(p)
            }
            None => return Err("The snapshot returned a node without a parent".to_string()),
        };
        let get = |i: usize| arr.get(i).unwrap_or(&Value::Null);
        nodes.push(WalkedNode {
            parent,
            role: get(1).as_str().unwrap_or_default().to_string(),
            name: get(2).as_str().unwrap_or_default().to_string(),
            element: element_id(get(3)).map(|id| ElementHandle {
                frames: frames.to_vec(),
                id,
            }),
            properties: get(4).clone(),
            value: get(5).as_str().map(String::from),
            cursor: get(6).clone(),
            href: get(7).as_str().map(String::from),
        });
    }
    validate_walked_graph(&nodes)?;
    Ok(nodes)
}

/// Validates graph size, parent bounds, acyclicity, and maximum depth before AX conversion.
fn validate_walked_graph(walked: &[WalkedNode]) -> Result<(), String> {
    if walked.len() > MAX_WALKED_NODES {
        return Err(format!(
            "The snapshot exceeded the maximum of {MAX_WALKED_NODES} nodes"
        ));
    }
    for (idx, node) in walked.iter().enumerate() {
        if let Some(parent) = node.parent {
            if parent >= walked.len() || parent == idx {
                return Err("The snapshot returned an invalid parent index".to_string());
            }
        }
    }
    let mut depths = vec![0usize; walked.len()];
    let mut state = vec![0u8; walked.len()];
    let mut chain = Vec::new();
    for start in 0..walked.len() {
        if state[start] == 2 {
            continue;
        }
        chain.clear();
        let mut cur = Some(start);
        while let Some(u) = cur {
            if state[u] == 2 {
                break;
            }
            if state[u] == 1 {
                return Err("The snapshot graph contains a cycle".to_string());
            }
            state[u] = 1;
            chain.push(u);
            if chain.len() > MAX_SNAPSHOT_TREE_DEPTH + 1 {
                return Err(format!(
                    "The snapshot depth exceeds the maximum of {MAX_SNAPSHOT_TREE_DEPTH}"
                ));
            }
            cur = walked[u].parent;
        }
        let mut depth = cur.map_or(0, |u| depths[u] + 1);
        while let Some(u) = chain.pop() {
            if depth > MAX_SNAPSHOT_TREE_DEPTH {
                return Err(format!(
                    "The snapshot depth exceeds the maximum of {MAX_SNAPSHOT_TREE_DEPTH}"
                ));
            }
            depths[u] = depth;
            state[u] = 2;
            depth += 1;
        }
    }
    Ok(())
}

/// Converts walked nodes to accessibility nodes for the shared snapshot pipeline.
fn ax_nodes(walked: &[WalkedNode], ids: &[Option<i64>]) -> Vec<AXNode> {
    let ax_value = |kind: &str, value: Value| AXValue {
        value_type: kind.to_string(),
        value: Some(value),
    };
    let mut children: Vec<Vec<String>> = vec![Vec::new(); walked.len()];
    for (idx, node) in walked.iter().enumerate() {
        if let Some(parent) = node.parent {
            children[parent].push(idx.to_string());
        }
    }
    walked
        .iter()
        .zip(ids)
        .zip(children)
        .enumerate()
        .map(|(idx, ((node, id), child_ids))| {
            let properties = node
                .properties
                .as_object()
                .map(|props| {
                    props
                        .iter()
                        .map(|(name, value)| AXProperty {
                            name: name.clone(),
                            value: ax_value("", value.clone()),
                        })
                        .collect()
                })
                .unwrap_or_default();
            AXNode {
                node_id: idx.to_string(),
                role: Some(ax_value("role", json!(node.role))),
                name: Some(ax_value("string", json!(node.name))),
                value: node.value.as_ref().map(|v| ax_value("string", json!(v))),
                description: None,
                properties: Some(properties),
                child_ids: Some(child_ids),
                backend_d_o_m_node_id: *id,
                ignored: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::client::WebDriverClient;
    use super::*;

    #[test]
    fn test_parse_walked_nodes_rejects_out_of_bounds_parent() {
        let raw = vec![json!([-1, "RootWebArea", ""]), json!([99, "button", "Ok"])];
        let err = parse_walked_nodes(&raw, &[]).err().unwrap();
        assert!(err.contains("invalid parent index"), "got: {err}");
    }

    #[test]
    fn test_parse_walked_nodes_rejects_cycles_and_self_loops() {
        let self_loop = vec![json!([0, "button", "Ok"])];
        assert!(parse_walked_nodes(&self_loop, &[]).is_err());

        let cycle = vec![json!([1, "generic", ""]), json!([0, "generic", ""])];
        let err = parse_walked_nodes(&cycle, &[]).err().unwrap();
        assert!(err.contains("cycle"), "got: {err}");
    }

    #[test]
    fn test_parse_walked_nodes_rejects_excessive_depth() {
        let mut raw = Vec::with_capacity(MAX_SNAPSHOT_TREE_DEPTH + 3);
        raw.push(json!([-1, "RootWebArea", ""]));
        for i in 1..=(MAX_SNAPSHOT_TREE_DEPTH + 1) {
            raw.push(json!([i - 1, "generic", ""]));
        }
        let err = parse_walked_nodes(&raw, &[]).err().unwrap();
        assert!(err.contains("depth exceeds"), "got: {err}");
    }

    #[test]
    fn test_parse_walked_nodes_rejects_non_integer_parent() {
        let raw = vec![
            json!([-1, "RootWebArea", ""]),
            json!(["bad", "button", "Ok"]),
        ];
        assert!(parse_walked_nodes(&raw, &[]).is_err());
    }

    const KEY: &str = "element-6066-11e4-a52e-4f735466cecf";

    fn element(id: &str) -> Value {
        json!({ KEY: id })
    }

    /// Serves one HTTP response per request and records the request line and JSON body.
    async fn mock_webdriver(responses: Vec<Value>) -> (u16, tokio::task::JoinHandle<Vec<Value>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0_u8; 4096];
                loop {
                    let n = stream.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(hdr_end) = text.find("\r\n\r\n") {
                        let content_len = text[..hdr_end]
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if buf.len() >= hdr_end + 4 + content_len {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&buf).to_string();
                let (headers, body) = text.split_once("\r\n\r\n").unwrap();
                let request_line = headers.lines().next().unwrap().to_string();
                let payload: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                requests.push(json!({ "line": request_line, "body": payload }));
                let reply_body = response.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_body}",
                    reply_body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            requests
        });
        (port, handle)
    }

    /// Node arrays as the walker returns them: document order, parent index first.
    fn walk_response(scoped: Value) -> Value {
        json!({"value": {
            "nodes": [
                [-1, "RootWebArea", "Fixture", element("doc")],
                [0, "generic", "", Value::Null],
                [1, "button", "Keep", element("el-keep")],
                [1, "button", "Other", element("el-other")],
            ],
            "scoped": scoped,
            "doc": element("doc"),
        }})
    }

    /// `snapshot` must send the selector to the walker and render only the nodes the walker
    /// scoped, while the refs of the nodes outside the scope keep resolving.
    #[tokio::test]
    async fn snapshot_with_selector_renders_the_scoped_subtree_only() {
        for (selector, scoped) in [
            ("body", json!([0])),
            ("html", json!([0])),
            ("*", json!([0])),
            ("#keep", json!([2])),
        ] {
            let (port, server) = mock_webdriver(vec![
                json!({"value": Value::Null}),
                walk_response(scoped),
                json!({"value": {
                    "doc": element("doc"),
                    "url": "https://example.test/",
                }}),
            ])
            .await;
            let mut backend =
                WebDriverBackend::new(WebDriverClient::new_with_session(port, "s1".into()));
            let options = SnapshotOptions {
                selector: Some(selector.to_string()),
                ..SnapshotOptions::default()
            };
            let mut ref_map = RefMap::new();
            let (output, url) = backend.snapshot(&options, &mut ref_map).await.unwrap();
            assert_eq!(url, "https://example.test/");

            let requests = server.await.unwrap();
            assert_eq!(requests.len(), 3, "{selector}: {requests:?}");
            assert!(requests[0]["line"].as_str().unwrap().contains("/frame"));
            let walker = &requests[1]["body"];
            assert_eq!(
                walker["args"][0],
                json!(selector),
                "the walker must receive the selector"
            );
            assert!(walker["script"]
                .as_str()
                .unwrap()
                .contains("scoped.push(root)"));

            let entries = ref_map.entries_sorted();
            let ref_of = |name: &str| {
                entries
                    .iter()
                    .find(|(_, entry)| entry.name == name)
                    .map(|(ref_id, _)| ref_id.clone())
                    .unwrap_or_else(|| panic!("no {name} ref: {entries:?}"))
            };
            let keep = ref_of("Keep");
            let other = ref_of("Other");
            if selector == "#keep" {
                assert_eq!(
                    output.refs,
                    vec![keep.clone()],
                    "{selector}: {}",
                    output.tree
                );
                assert!(
                    output.tree.contains("Keep") && !output.tree.contains("Other"),
                    "{selector}: {}",
                    output.tree
                );
                assert!(!output.refs.contains(&other));
            } else {
                assert!(
                    output.tree.contains("Keep") && output.tree.contains("Other"),
                    "{selector}: {}",
                    output.tree
                );
                assert_eq!(output.refs.len(), 2, "{selector}: {:?}", output.refs);
            }
            assert!(
                ref_map.resolve_entry("s1", &other).is_ok(),
                "{selector}: an out-of-scope ref must keep resolving"
            );
        }
    }
}
