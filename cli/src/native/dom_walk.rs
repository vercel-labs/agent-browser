//! Shared DOM walker that flattens a frame's accessibility tree for any protocol backend.
//! WebDriver Classic runs the body through `execute/sync`; BiDi wraps the same body in a function.

use std::fmt;

use serde_json::{json, Value};

use crate::native::cdp::types::{AXNode, AXProperty, AXValue};
use crate::native::snapshot::{cursor_info_from_value, CursorElementInfo, MAX_SNAPSHOT_TREE_DEPTH};
use crate::native::webdriver::client::ELEMENT_KEY;

/// Maximum number of nodes one walked frame may return.
pub const MAX_WALKED_NODES: usize = 100_000;

const SHARED_ID_KEY: &str = "sharedId";

/// Walks the composed tree of the current frame, including open and closed shadow roots, and
/// returns `{nodes, doc, scoped}`. Each node is
/// `[parent, role, name, element, properties, value, cursor, href, inShadow, window]`, and
/// `arguments` are the selector, the URL flag, the ref roles, the content roles, the closed shadow
/// roots, whether iframe nodes return their window, the nodes a non-CSS selector matched, and
/// whether every visible node keeps its element instead of only the nodes that can take a ref.
const WALKER_BODY: &str = r#"
const [selector, withUrls, refRoles, contentRoles, closedPairs, withWindows, scopeNodes, keepAllElements] = arguments;
const closedRoots = new Map(closedPairs || []);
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
const shadowRootOf = (n) => (n.nodeType === 1 ? n.shadowRoot || closedRoots.get(n) : (n.nodeType === 11 && n.host ? n : null));
const kids = (n) => {
  const shadow = shadowRootOf(n);
  if (shadow) return [...shadow.childNodes];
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
const push = (parent, r, n, el, props, val, c, href, inShadow, win) => {
  if (nodes.length >= MAX_NODES) return -1;
  if (props && !Object.keys(props).length) props = null;
  const raw = [parent, r, n, el, props, val, c, href, !!inShadow, win];
  let end = raw.length;
  while (end > 0 && (raw[end - 1] == null || raw[end - 1] === false)) end--;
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
    const childInShadow = c.getRootNode() instanceof ShadowRoot;
    if (c.nodeType === 1 && !SKIP.has(c.localName)) { visit(c, parent, depth, domDepth + 1, childInShadow); continue; }
    if (c.nodeType !== 3 || !shown) continue;
    let t = c.data.replace(/\s+/g, ' ');
    if (!inline(list[i - 1])) t = t.replace(/^ /, '');
    if (!inline(list[i + 1])) t = t.replace(/ $/, '');
    if (t) push(parent, 'StaticText', t, null, null, null, null, null, childInShadow, null);
  }
};
const visit = (el, parent, depth, domDepth, inShadow) => {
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
  const win = withWindows && r === 'Iframe' ? el.contentWindow : null;
  const idx = push(parent, r, n, keepAllElements || wantsRef ? el : null, properties(el, r, depth), value(el, r), c, href, inShadow, win);
  if (idx < 0) return;
  if (matched && matched.has(el) && !withinMatch(el)) scoped.push(idx);
  if (r === 'listitem') {
    const type = s.listStyleType;
    const marker = MARKERS[type] || (type === 'decimal' ? ([...el.parentElement.children].filter((k) => k.localName === 'li').indexOf(el) + (el.parentElement.start || 1)) + '. ' : null);
    if (marker) push(idx, 'ListMarker', marker, null, null, null, null, null, inShadow, null);
  }
  if (el.localName === 'select') {
    const holder = r === 'combobox' ? push(idx, 'MenuListPopup', '', null, null, null, null, null, inShadow, null) : idx;
    if (holder < 0) return;
    for (const o of el.options) {
      if (push(holder, 'option', ws(o.label || o.text), o, { selected: o.selected, ...(o.disabled ? { disabled: true } : {}) }, null, null, null, inShadow, null) < 0) break;
    }
    return;
  }
  if (LEAF.has(el.localName)) return;
  if (el.localName === 'details' && !el.open) {
    const summary = el.querySelector(':scope > summary');
    if (summary) visit(summary, idx, depth, domDepth + 1, inShadow);
    return;
  }
  walk(el, idx, r === 'list' ? depth + 1 : depth, domDepth);
};
const root = push(-1, 'RootWebArea', ws(document.title), document.documentElement, null, null, null, null);
const rootEl = document.body || document.documentElement;
if (selector) {
  const scope = Array.isArray(scopeNodes) ? scopeNodes.filter((el) => el && el.nodeType === 1) : null;
  matched = new Set((scope || [...document.querySelectorAll(selector)]).slice(0, MAX_NODES));
  if (!matched.size) return null;
  if (matched.has(document.documentElement) || (rootEl && matched.has(rootEl))) {
    scoped.push(root);
    matched = null;
  }
}
walk(rootEl, root, 0, 1);
return { nodes, doc: withWindows ? document : document.documentElement, scoped };

"#;

/// Returns the walker body, which WebDriver Classic runs directly through `execute/sync`.
pub fn classic_script() -> &'static str {
    WALKER_BODY
}

/// Returns the walker body wrapped in a function for BiDi `script.callFunction`.
pub fn bidi_function() -> String {
    format!("function() {{{WALKER_BODY}}}")
}

/// One walked node, with the element it came from when it can take a ref.
#[derive(Clone)]
pub struct WalkedNode<E> {
    pub parent: i64,
    pub role: String,
    pub name: String,
    pub element: Option<E>,
    pub properties: Vec<(String, Value)>,
    pub value: Option<String>,
    pub cursor: Option<CursorElementInfo>,
    pub href: Option<String>,
    pub in_shadow: bool,
    pub frame_context: Option<String>,
}

impl<E: fmt::Debug> fmt::Debug for WalkedNode<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WalkedNode")
            .field("parent", &self.parent)
            .field("role", &self.role)
            .field("name", &self.name)
            .field("element", &self.element)
            .field("properties", &self.properties)
            .field("value", &self.value)
            .field("cursor", &self.cursor.as_ref().map(|_| "CursorElementInfo"))
            .field("href", &self.href)
            .field("in_shadow", &self.in_shadow)
            .field("frame_context", &self.frame_context)
            .finish()
    }
}

/// One walked frame: its nodes, the document element id, and the nodes the selector matched.
#[derive(Debug)]
pub struct WalkedFrame<E> {
    pub nodes: Vec<WalkedNode<E>>,
    pub document_id: Option<String>,
    pub scoped: Option<Vec<usize>>,
}

/// Decodes and validates the walker output for one frame.
pub fn decode_walked_frame<E>(
    raw: &Value,
    extract_element: impl Fn(&Value) -> Option<E>,
    extract_frame_context: impl Fn(&Value) -> Option<String>,
) -> Result<WalkedFrame<E>, String> {
    let raw_nodes = raw
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or("The snapshot returned no nodes")?;
    if raw_nodes.len() > MAX_WALKED_NODES {
        return Err(format!(
            "The snapshot exceeded the maximum of {MAX_WALKED_NODES} nodes"
        ));
    }
    let mut nodes = Vec::with_capacity(raw_nodes.len());
    for n in raw_nodes {
        let arr = n
            .as_array()
            .ok_or("The snapshot returned an invalid node")?;
        let parent = match arr.first() {
            Some(v) if v.as_i64() == Some(-1) => -1,
            Some(v) => v
                .as_i64()
                .ok_or("The snapshot returned an invalid parent index")?,
            None => return Err("The snapshot returned a node without a parent".to_string()),
        };
        let get = |i: usize| arr.get(i).unwrap_or(&Value::Null);
        let properties: Vec<(String, Value)> = get(4)
            .as_object()
            .map(|props| {
                props
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let cursor = if get(6).is_object() {
            Some(cursor_info_from_value(get(6)))
        } else {
            None
        };
        let frame_context = match arr.get(9) {
            Some(value) if !value.is_null() => extract_frame_context(value),
            _ => None,
        };
        nodes.push(WalkedNode {
            parent,
            role: get(1).as_str().unwrap_or_default().to_string(),
            name: get(2).as_str().unwrap_or_default().to_string(),
            element: extract_element(get(3)),
            properties,
            value: get(5).as_str().map(String::from),
            cursor,
            href: get(7).as_str().map(String::from),
            in_shadow: get(8).as_bool().unwrap_or(false),
            frame_context,
        });
    }
    validate_walked_graph(&nodes)?;
    let document_id = raw
        .get("doc")
        .and_then(|doc| {
            doc.get(ELEMENT_KEY)
                .and_then(Value::as_str)
                .or_else(|| doc.get(SHARED_ID_KEY).and_then(Value::as_str))
        })
        .map(String::from);
    let scoped: Option<Vec<usize>> = raw.get("scoped").and_then(Value::as_array).map(|indices| {
        indices
            .iter()
            .filter_map(Value::as_u64)
            .map(|index| index as usize)
            .collect()
    });
    Ok(WalkedFrame {
        nodes,
        document_id,
        scoped,
    })
}

/// Validates graph size, parent bounds, acyclicity, and maximum depth before AX conversion.
pub fn validate_walked_graph<E>(walked: &[WalkedNode<E>]) -> Result<(), String> {
    if walked.len() > MAX_WALKED_NODES {
        return Err(format!(
            "The snapshot exceeded the maximum of {MAX_WALKED_NODES} nodes"
        ));
    }
    for (idx, node) in walked.iter().enumerate() {
        if node.parent < -1 {
            return Err("The snapshot returned an invalid parent index".to_string());
        }
        if node.parent >= 0 {
            let parent = node.parent as usize;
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
            cur = parent_index(&walked[u]);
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
pub fn build_ax_nodes<E>(nodes: &[WalkedNode<E>], backend_ids: &[Option<i64>]) -> Vec<AXNode> {
    let ax_value = |kind: &str, value: Value| AXValue {
        value_type: kind.to_string(),
        value: Some(value),
    };
    let mut children: Vec<Vec<String>> = vec![Vec::new(); nodes.len()];
    for (idx, node) in nodes.iter().enumerate() {
        if let Some(parent) = parent_index(node) {
            if let Some(child_ids) = children.get_mut(parent) {
                child_ids.push(idx.to_string());
            }
        }
    }
    nodes
        .iter()
        .zip(children)
        .enumerate()
        .map(|(idx, (node, child_ids))| {
            let properties: Vec<AXProperty> = node
                .properties
                .iter()
                .map(|(name, value)| AXProperty {
                    name: name.clone(),
                    value: ax_value("", value.clone()),
                })
                .collect();
            AXNode {
                node_id: idx.to_string(),
                role: Some(ax_value("role", json!(node.role))),
                name: Some(ax_value("string", json!(node.name))),
                value: node.value.as_ref().map(|v| ax_value("string", json!(v))),
                description: None,
                properties: Some(properties),
                child_ids: Some(child_ids),
                backend_d_o_m_node_id: backend_ids.get(idx).copied().flatten(),
                ignored: None,
            }
        })
        .collect()
}

fn parent_index<E>(node: &WalkedNode<E>) -> Option<usize> {
    if node.parent >= 0 {
        Some(node.parent as usize)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(raw: &[Value]) -> Result<WalkedFrame<String>, String> {
        decode_walked_frame(
            &json!({ "nodes": raw, "doc": { (ELEMENT_KEY): "doc-1" } }),
            |v| v.get(ELEMENT_KEY).and_then(Value::as_str).map(String::from),
            |v| v.as_str().map(String::from),
        )
    }

    #[test]
    fn test_decode_walked_frame_rejects_out_of_bounds_parent() {
        let raw = vec![json!([-1, "RootWebArea", ""]), json!([99, "button", "Ok"])];
        let err = decode(&raw).err().unwrap();
        assert!(err.contains("invalid parent index"), "got: {err}");
    }

    #[test]
    fn test_decode_walked_frame_rejects_cycles_and_self_loops() {
        let self_loop = vec![json!([0, "button", "Ok"])];
        assert!(decode(&self_loop).is_err());

        let cycle = vec![json!([1, "generic", ""]), json!([0, "generic", ""])];
        let err = decode(&cycle).err().unwrap();
        assert!(err.contains("cycle"), "got: {err}");
    }

    #[test]
    fn test_decode_walked_frame_rejects_excessive_depth() {
        let mut raw = Vec::with_capacity(MAX_SNAPSHOT_TREE_DEPTH + 3);
        raw.push(json!([-1, "RootWebArea", ""]));
        for i in 1..=(MAX_SNAPSHOT_TREE_DEPTH + 1) {
            raw.push(json!([i - 1, "generic", ""]));
        }
        let err = decode(&raw).err().unwrap();
        assert!(err.contains("depth exceeds"), "got: {err}");
    }

    #[test]
    fn test_decode_walked_frame_rejects_non_integer_parent() {
        let raw = vec![
            json!([-1, "RootWebArea", ""]),
            json!(["bad", "button", "Ok"]),
        ];
        assert!(decode(&raw).is_err());
    }

    #[test]
    fn test_decode_walked_frame_reads_shadow_frame_context_and_document() {
        let raw = vec![
            json!([-1, "RootWebArea", "Page"]),
            json!([0, "button", "Ok", { (ELEMENT_KEY): "el-1" }, null, null, null, null, true, "frame-1"]),
        ];
        let frame = decode(&raw).unwrap();
        assert_eq!(frame.document_id.as_deref(), Some("doc-1"));
        assert!(frame.scoped.is_none());
        assert!(!frame.nodes[0].in_shadow);
        assert!(frame.nodes[1].in_shadow);
        assert_eq!(frame.nodes[1].frame_context.as_deref(), Some("frame-1"));
        assert_eq!(frame.nodes[1].element.as_deref(), Some("el-1"));
    }

    #[test]
    fn test_decode_walked_frame_reads_bidi_document_shared_id() {
        let raw = json!({
            "nodes": [[-1, "RootWebArea", "Page"]],
            "doc": { "sharedId": "doc-shared" },
        });
        let frame = decode_walked_frame(&raw, |_| None::<String>, |_| None).unwrap();
        assert_eq!(frame.document_id.as_deref(), Some("doc-shared"));
    }

    #[test]
    fn test_build_ax_nodes_links_children_and_keeps_backend_ids() {
        let raw = vec![
            json!([-1, "RootWebArea", "Page"]),
            json!([0, "heading", "Title", null, { "level": 2 }]),
        ];
        let frame = decode(&raw).unwrap();
        let ax = build_ax_nodes(&frame.nodes, &[Some(7), Some(9)]);
        assert_eq!(ax.len(), 2);
        assert_eq!(ax[0].child_ids, Some(vec!["1".to_string()]));
        assert_eq!(ax[0].backend_d_o_m_node_id, Some(7));
        assert_eq!(ax[1].backend_d_o_m_node_id, Some(9));
        assert_eq!(ax[1].properties.as_ref().map(Vec::len), Some(1));
    }
}
