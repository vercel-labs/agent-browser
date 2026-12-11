//! Shared DOM walker that flattens a frame's accessibility tree for any protocol backend.
//! WebDriver Classic runs the body through `execute/sync`; BiDi wraps the same body in a function.

use std::fmt;
use std::sync::OnceLock;

use serde_json::{json, Value};

use crate::native::cdp::types::{AXNode, AXProperty, AXValue};
use crate::native::snapshot::{cursor_info_from_value, CursorElementInfo, MAX_SNAPSHOT_TREE_DEPTH};
use crate::native::webdriver::client::ELEMENT_KEY;

/// Maximum number of nodes one walked frame may return.
pub const MAX_WALKED_NODES: usize = 100_000;

const SHARED_ID_KEY: &str = "sharedId";

/// Accessors shared by every injected script. A named host (a form or a document) can shadow DOM
/// properties with its named elements, so those reads resolve from the prototype chain instead.
pub(crate) const DOM_ACCESS_JS: &str = r#"
const domToString = Object.prototype.toString;
const domNamed = (o) => {
  const tag = domToString.call(o);
  return tag === '[object HTMLFormElement]' || tag === '[object HTMLDocument]' || tag === '[object Document]';
};
const domDescriptors = new WeakMap();
const domDescriptor = (o, prop) => {
  const proto = Object.getPrototypeOf(o);
  let props = domDescriptors.get(proto);
  if (!props) { props = new Map(); domDescriptors.set(proto, props); }
  if (!props.has(prop)) {
    let found = null;
    for (let p = proto; p; p = Object.getPrototypeOf(p)) {
      const d = Object.getOwnPropertyDescriptor(p, prop);
      if (d) { found = d; break; }
    }
    props.set(prop, found);
  }
  return props.get(prop);
};
const get = (o, prop) => {
  if (o == null) return undefined;
  if (!domNamed(o)) return o[prop];
  const d = domDescriptor(o, prop);
  if (!d) return undefined;
  return d.get ? d.get.call(o) : d.value;
};
const call = (o, prop, ...args) => {
  if (o == null) return undefined;
  let f;
  if (!domNamed(o)) {
    f = o[prop];
  } else {
    const d = domDescriptor(o, prop);
    f = d ? (d.get ? d.get.call(o) : d.value) : undefined;
  }
  return typeof f === 'function' ? f.apply(o, args) : undefined;
};
"#;

/// Computed-style predicates for visually hidden DOM subtrees and text-only prompt-injection
/// vectors (`opacity < 0.01`, `filter: opacity(0)`, alpha-0 `color` / `-webkit-text-fill-color`,
/// `font-size < 2px`, off-screen `text-indent`, `clip: rect(0,0,0,0)`, collapsed `clip-path`,
/// zero-area `transform` / `scale`, extreme off-screen offsets, `<= 1px` `overflow: hidden` traps,
/// and `content-visibility: hidden`).
///
/// Trade-offs:
/// - Positive vertical coordinates (`top: 2500px`) are preserved so below-the-fold scrollable
///   content stays reachable; only negative document-space coordinates (`<= -500px`) or extreme
///   horizontal offsets (`>= 9000px`) count as off-screen. Unrevealed scroll-reveal elements that
///   currently compute `opacity < 0.01` stay omitted until scrolled into view, because adversarial
///   pages can attach identical animation attributes to hidden payloads.
/// - Gradient text (`background-clip: text` with a `background-image`) and stroked text preserve
///   transparent `color` / `-webkit-text-fill-color`.
/// - Inherited text-only hiding (`color: transparent`, `font-size: 0`) strips direct text and
///   empty leaf controls while still descending into visible child elements that override it.
/// - Visually hidden `<input type="checkbox"|"radio">` controls associated with a visible
///   `<label>` remain in the snapshot under their visible label text.
const VISUAL_HIDDEN_JS: &str = r#"
const styles = new Map();
const style = (el) => { let s = styles.get(el); if (!s) { s = getComputedStyle(el); styles.set(el, s); } return s; };
const alphaZero = (v) => {
  if (!v) return false;
  const s = String(v).trim().toLowerCase();
  if (s === 'transparent') return true;
  const i = s.indexOf('(');
  if (i < 0 || !s.endsWith(')')) return false;
  const inner = s.slice(i + 1, -1);
  let a = null;
  if (inner.includes('/')) a = inner.split('/').pop().trim();
  else { const p = inner.split(','); if (p.length === 4) a = p[3].trim(); }
  if (a === null) return false;
  const n = parseFloat(a);
  return n === 0;
};
const transparentText = (s) => {
  const bgClip = s.backgroundClip || s.webkitBackgroundClip || '';
  if (bgClip === 'text' && s.backgroundImage && s.backgroundImage !== 'none') return false;
  if (parseFloat(s.webkitTextStrokeWidth) > 0 && !alphaZero(s.webkitTextStrokeColor)) return false;
  return s.webkitTextFillColor ? alphaZero(s.webkitTextFillColor) : alphaZero(s.color);
};
const textHidden = (s) => {
  if (transparentText(s)) return true;
  const fs = parseFloat(s.fontSize);
  if (!Number.isNaN(fs) && fs < 2) return true;
  const ti = parseFloat(s.textIndent);
  return !Number.isNaN(ti) && (ti <= -500 || ti >= 9000);
};
const zeroFilter = (f) => {
  if (!f || f === 'none') return false;
  const m = String(f).match(/\bopacity\(\s*([^)]+)\)/i);
  if (!m) return false;
  const a = m[1].trim(), n = parseFloat(a);
  return !Number.isNaN(n) && (a.endsWith('%') ? n / 100 : n) < 0.01;
};
const zeroClipRect = (s) => {
  if ((s.position !== 'absolute' && s.position !== 'fixed') || !s.clip || s.clip === 'auto') return false;
  const m = String(s.clip).match(/rect\(([^)]+)\)/i);
  if (!m) return false;
  const p = m[1].trim().split(/[\s,]+/).filter(Boolean);
  if (p.length !== 4 || p.some((v) => v === 'auto')) return false;
  const [t, r, b, l] = p.map(parseFloat);
  return [t, r, b, l].every((n) => !Number.isNaN(n)) && ((r - l <= 1 && b - t <= 1) || r - l <= 0 || b - t <= 0);
};
const hiddenClipPath = (cp, rect) => {
  if (!cp || cp === 'none') return false;
  const s = String(cp).trim().toLowerCase();
  if (s.startsWith('inset(') && s.endsWith(')')) {
    const p = s.slice(6, -1).split(/\bround\b/)[0].trim().split(/\s+/).filter(Boolean);
    if (!p.length) return false;
    const t = p[0], r = p[1] ?? t, b = p[2] ?? t, l = p[3] ?? r;
    const frac = (v, dim) => v.endsWith('%') ? parseFloat(v) / 100 : (parseFloat(v) === 0 ? 0 : (dim > 0 ? parseFloat(v) / dim : NaN));
    return (frac(t, rect.height) + frac(b, rect.height) >= 0.999) || (frac(l, rect.width) + frac(r, rect.width) >= 0.999);
  }
  if ((s.startsWith('circle(') || s.startsWith('ellipse(')) && s.endsWith(')')) {
    const head = s.slice(s.indexOf('(') + 1, -1).split(/\bat\b/)[0].trim().split(/\s+/).filter(Boolean);
    const take = s.startsWith('circle(') ? 1 : 2;
    return head.slice(0, take).some((v) => !/^(closest|farthest)-side$/.test(v) && parseFloat(v) <= 0);
  }
  if (s.startsWith('polygon(') && s.endsWith(')')) {
    const xs = [], ys = [];
    for (const raw of s.slice(8, -1).split(',')) {
      const pt = raw.trim();
      if (pt === 'nonzero' || pt === 'evenodd') continue;
      const c = pt.split(/\s+/);
      if (c.length < 2) return false;
      const px = (v, dim) => v.endsWith('%') ? (parseFloat(v) / 100) * (dim || 100) : parseFloat(v);
      const x = px(c[0], rect.width), y = px(c[1], rect.height);
      if (Number.isNaN(x) || Number.isNaN(y)) return false;
      xs.push(x); ys.push(y);
    }
    return xs.length < 3 || Math.max(...xs) - Math.min(...xs) < 0.5 || Math.max(...ys) - Math.min(...ys) < 0.5;
  }
  return false;
};
const zeroTransform = (s) => {
  if (s.scale && s.scale !== 'none' && String(s.scale).trim().split(/\s+/).slice(0, 2).some((v) => parseFloat(v) === 0)) return true;
  const tf = s.transform || s.webkitTransform;
  if (!tf || tf === 'none') return false;
  const str = String(tf).trim();
  if (str.startsWith('matrix(') && str.endsWith(')')) {
    const n = str.slice(7, -1).split(',').map(parseFloat);
    return n.length >= 4 && Math.abs(n[0] * n[3] - n[1] * n[2]) < 1e-6;
  }
  if (str.startsWith('matrix3d(') && str.endsWith(')')) {
    const n = str.slice(9, -1).split(',').map(parseFloat);
    return n.length === 16 && n[3] === 0 && n[7] === 0 && n[11] === 0 && Math.abs(n[0] * n[5] - n[1] * n[4]) < 1e-6;
  }
  return /\bscale[xy3d]*\(\s*0(?:\.0+)?(?:\s*[,)]|$)/i.test(str);
};
const computeBoxHidden = (el, s) => {
  if (get(el, 'hidden') || call(el, 'getAttribute', 'aria-hidden') === 'true' || s.display === 'none' || s.contentVisibility === 'hidden') return true;
  const op = parseFloat(s.opacity);
  if ((!Number.isNaN(op) && op < 0.01) || zeroFilter(s.filter) || zeroClipRect(s) || zeroTransform(s)) return true;
  const tag = get(el, 'localName');
  if (s.display === 'contents' || tag === 'option' || tag === 'optgroup') return false;
  const rect = call(el, 'getBoundingClientRect') || { left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0 };
  if (hiddenClipPath(s.clipPath || s.webkitClipPath, rect)) return true;
  const ov = s.overflow || '';
  const clipX = /^(hidden|clip)$/.test(s.overflowX || ov), clipY = /^(hidden|clip)$/.test(s.overflowY || ov);
  if (tag !== 'html' && tag !== 'body' && ((clipX && rect.width <= 1) || (clipY && rect.height <= 1))) {
    const clipsAbs = s.position !== 'static' || (s.transform && s.transform !== 'none');
    const ch = get(el, 'children');
    const escapes = !clipsAbs && ch && [...ch].some((c) => /^(absolute|fixed)$/.test(style(c).position));
    if (!escapes) return true;
  }
  const win = typeof window !== 'undefined' ? window : {};
  if (s.position === 'fixed') return rect.right <= -500 || rect.bottom <= -500 || rect.left >= (win.innerWidth || 1920) + 5000 || rect.top >= (win.innerHeight || 1080) + 5000;
  const sx = win.scrollX || 0, sy = win.scrollY || 0;
  if (rect.right > 0 && rect.left < win.innerWidth && rect.bottom > 0 && rect.top < win.innerHeight) return false;
  return rect.right + sx <= -500 || rect.bottom + sy <= -500 || rect.left + sx >= 9000;
};
const hiddenBoxes = new WeakMap();
const boxHidden = (el, s) => {
  if (!hiddenBoxes.has(el)) hiddenBoxes.set(el, computeBoxHidden(el, s));
  return hiddenBoxes.get(el);
};
const ancestorHidden = (el) => {
  if (!el || get(el, 'nodeType') !== 1) return false;
  const own = style(el);
  if (own.visibility === 'hidden' || own.visibility === 'collapse') return true;
  for (let n = el; n && get(n, 'nodeType') === 1; n = get(n, 'parentElement') || get(call(n, 'getRootNode'), 'host')) {
    if (boxHidden(n, style(n))) return true;
  }
  return false;
};
const visibleControlLabel = (el) => {
  if (get(el, 'localName') !== 'input' || !['checkbox', 'radio'].includes(get(el, 'type'))) return '';
  return ws([...(get(el, 'labels') || [])].filter((label) => !ancestorHidden(label)).map((label) => text(label, el)).join(' '));
};
const hasVisibleDescendant = (el, depth = 0) => {
  if (depth > 64) return false;
  const sr = get(el, 'shadowRoot');
  const ch = sr ? get(sr, 'children') : get(el, 'children');
  if (!ch) return false;
  for (const c of ch) {
    const cs = style(c);
    if (boxHidden(c, cs)) continue;
    const vis = cs.visibility !== 'hidden' && cs.visibility !== 'collapse';
    const ct = get(c, 'localName');
    if (vis && (ct === 'img' || ct === 'svg' || ct === 'canvas' || ct === 'video')) {
      const r = call(c, 'getBoundingClientRect') || { width: 0, height: 0 };
      if (r.width > 1 && r.height > 1) return true;
    }
    if (vis && !textHidden(cs)) {
      for (const n of get(c, 'childNodes') || []) {
        if (get(n, 'nodeType') === 3 && /\S/.test(get(n, 'data'))) return true;
      }
      if (['input', 'select', 'textarea', 'button'].includes(ct)) return true;
    }
    if (hasVisibleDescendant(c, depth + 1)) return true;
  }
  return false;
};
"#;

/// Walks the composed tree of the current frame, including open and closed shadow roots, and
/// returns `{nodes, doc, scoped, modal}`. Each node is
/// `[parent, role, name, element, properties, value, cursor, href, inShadow, window]`, and
/// `arguments` are the selector, the URL flag, the ref roles, the content roles, the closed shadow
/// roots, whether iframe nodes return their window, the nodes a non-CSS selector matched, whether
/// every visible node keeps its element instead of only the nodes that can take a ref, and whether
/// to scope the frame to an open modal dialog.
const WALKER_BODY: &str = r#"
const [selector, withUrls, refRoles, contentRoles, closedPairs, withWindows, scopeNodes, keepAllElements, modalScope] = arguments;
const closedRoots = new Map(closedPairs || []);
const REF = new Set(refRoles), CONTENT = new Set(contentRoles);
const FROM_CONTENT = new Set(['button', 'link', 'heading', 'cell', 'gridcell', 'columnheader', 'rowheader', 'option', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'checkbox', 'radio', 'switch', 'treeitem', 'DisclosureTriangle', 'tooltip']);
const SKIP = new Set(['script', 'style', 'noscript', 'template', 'head', 'meta', 'link', 'title', 'base']);
const LEAF = new Set(['input', 'textarea', 'select', 'iframe', 'frame', 'img', 'svg']);
const NATIVE = new Set(['a', 'button', 'input', 'select', 'textarea', 'details', 'summary']);
const MOUSE_BUTTON_EVENTS = ['click', 'mousedown', 'mouseup'];
const hasMouseButtonListener = (el) => MOUSE_BUTTON_EVENTS.some((type) => call(el, 'hasAttribute', 'on' + type) || get(el, 'on' + type) != null);
const ARIA_INTERACTIVE = new Set(['button', 'link', 'textbox', 'checkbox', 'radio', 'combobox', 'listbox', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'option', 'searchbox', 'slider', 'spinbutton', 'switch', 'tab', 'treeitem']);
const MODAL_ROLES = new Set(['dialog', 'alertdialog']);
const modalCandidates = [];
const MARKERS = { disc: '• ', circle: '◦ ', square: '▪ ' };
const ws = (s) => (typeof s === 'string' ? s : '').replace(/\s+/g, ' ').trim();
const modalOpen = (el) => { try { return call(el, 'matches', ':modal'); } catch (error) { return false; } };
const modalBox = (el) => {
  const rect = call(el, 'getBoundingClientRect');
  const doc = get(document, 'documentElement');
  const viewWidth = get(doc, 'clientWidth') || window.innerWidth;
  const viewHeight = get(doc, 'clientHeight') || window.innerHeight;
  return {
    left: Math.max(rect.left, 0), top: Math.max(rect.top, 0),
    right: Math.min(rect.right, viewWidth), bottom: Math.min(rect.bottom, viewHeight),
  };
};
const modalContains = (el, node) => {
  for (let n = node; n; n = get(n, 'parentNode') || get(n, 'host')) if (n === el) return true;
  return false;
};
const modalHitOrder = (a, b) => {
  const root = call(a.el, 'getRootNode');
  if (root !== call(b.el, 'getRootNode')) return null;
  const one = modalBox(a.el), two = modalBox(b.el);
  const left = Math.max(one.left, two.left), right = Math.min(one.right, two.right);
  const top = Math.max(one.top, two.top), bottom = Math.min(one.bottom, two.bottom);
  if (!(right > left) || !(bottom > top)) return null;
  if (typeof get(root, 'elementsFromPoint') !== 'function') return null;
  const hits = call(root, 'elementsFromPoint', (left + right) / 2, (top + bottom) / 2);
  const ia = hits.findIndex((hit) => modalContains(a.el, hit));
  const ib = hits.findIndex((hit) => modalContains(b.el, hit));
  return ia >= 0 && ib >= 0 && ia !== ib ? ia - ib : null;
};
const modalReachable = (el) => {
  const root = call(el, 'getRootNode');
  const active = get(root, 'activeElement');
  if (active && modalContains(el, active)) return true;
  const box = modalBox(el);
  if (typeof get(root, 'elementsFromPoint') !== 'function') return null;
  const hits = call(root, 'elementsFromPoint', (box.left + box.right) / 2, (box.top + box.bottom) / 2);
  return hits.some((hit) => modalContains(el, hit));
};
const modalZIndex = (el) => {
  const value = parseInt(getComputedStyle(el).zIndex, 10);
  return Number.isNaN(value) ? 0 : value;
};
const modalAbove = (a, b) => {
  if (a.native !== b.native) return a.native;
  if (call(a.el, 'contains', b.el)) return false;
  if (call(b.el, 'contains', a.el)) return true;
  const order = modalHitOrder(a, b);
  if (order !== null) return order < 0;
  if (a.native) {
    const shownA = modalReachable(a.el), shownB = modalReachable(b.el);
    if (shownA !== null && shownA !== shownB) return shownA;
    return null;
  }
  const za = modalZIndex(a.el), zb = modalZIndex(b.el);
  if (za !== zb) return za > zb;
  return a.idx > b.idx;
};
const shadowRootOf = (n) => {
  const type = get(n, 'nodeType');
  if (type === 1) return get(n, 'shadowRoot') || closedRoots.get(n);
  return type === 11 && get(n, 'host') ? n : null;
};
const kids = (n) => {
  const shadow = shadowRootOf(n);
  if (shadow) return [...get(shadow, 'childNodes')];
  if (get(n, 'localName') === 'slot') { const a = call(n, 'assignedNodes', { flatten: true }); if (a.length) return a; }
  return [...get(n, 'childNodes')];
};
const hidden = (el) => boxHidden(el, style(el));
const invisible = (el) => /^(hidden|collapse)$/.test(style(el).visibility);
const optionText = (o) => o && !ancestorHidden(o) && !textHidden(style(o)) ? (get(o, 'label') || get(o, 'text')) : '';
const selectedText = (el) => optionText(get(el, 'selectedOptions')[0]);
const text = (n, skip, depth = 0) => {
  if (depth > 512 || (get(n, 'nodeType') === 1 && hidden(n))) return '';
  let out = '';
  const own = get(n, 'nodeType') !== 1 || (!invisible(n) && !textHidden(style(n)));
  for (const c of kids(n)) {
    if (c === skip) continue;
    const type = get(c, 'nodeType');
    if (type === 3) { if (own) out += get(c, 'data'); continue; }
    const name = get(c, 'localName');
    if (type !== 1 || SKIP.has(name) || hidden(c)) continue;
    const here = !invisible(c) && !textHidden(style(c));
    if (name === 'textarea' || name === 'input') {
      const kind = name === 'input' ? get(c, 'type') : '';
      if (name === 'textarea' || !['checkbox', 'radio', 'image'].includes(kind)) {
        if (here && !['hidden', 'password'].includes(kind)) out += get(c, 'value');
        continue;
      }
    }
    if (name === 'select') { if (here) out += selectedText(c); continue; }
    const label = call(c, 'getAttribute', 'aria-label');
    if (here && label && label.trim()) { out += ' ' + label + ' '; continue; }
    if (name === 'img' || name === 'input') { if (here) out += call(c, 'getAttribute', 'alt') || ''; continue; }
    if (name === 'svg') { const title = call(c, 'querySelector', ':scope > title'); if (here) out += title ? ws(get(title, 'textContent')) : ''; continue; }
    if (name === 'br') { if (here) out += ' '; continue; }
    const inner = text(c, skip, depth + 1);
    out += /^inline/.test(style(c).display) ? inner : ' ' + inner + ' ';
  }
  return out;
};
const byIds = (el, ids) => ids.split(/\s+/)
  .map((id) => call(call(el, 'getRootNode'), 'getElementById', id) || call(document, 'getElementById', id))
  .filter((r) => r && !ancestorHidden(r))
  .map((r) => (!textHidden(style(r)) && call(r, 'getAttribute', 'aria-label')) || text(r))
  .join(' ');
const role = (el) => {
  const explicit = (call(el, 'getAttribute', 'role') || '').trim().split(/\s+/)[0].toLowerCase();
  if (explicit) return explicit === 'presentation' || explicit === 'none' ? null : explicit;
  const t = get(el, 'localName');
  switch (t) {
    case 'a': return call(el, 'hasAttribute', 'href') || hasMouseButtonListener(el) ? 'link' : 'generic';
    case 'area': return call(el, 'hasAttribute', 'href') ? 'link' : 'generic';
    case 'button': return 'button';
    case 'input': {
      const type = (call(el, 'getAttribute', 'type') || 'text').toLowerCase();
      if (type === 'hidden') return 'hidden';
      if (['button', 'submit', 'reset', 'image', 'file'].includes(type)) return 'button';
      if (type === 'checkbox' || type === 'radio') return type;
      if (type === 'range') return 'slider';
      if (type === 'number') return 'spinbutton';
      if (type === 'color') return 'ColorWell';
      if (get(el, 'list')) return 'combobox';
      return type === 'search' ? 'searchbox' : 'textbox';
    }
    case 'textarea': return 'textbox';
    case 'select': return get(el, 'multiple') || get(el, 'size') > 1 ? 'listbox' : 'combobox';
    case 'h1': case 'h2': case 'h3': case 'h4': case 'h5': case 'h6': return 'heading';
    case 'p': return 'paragraph';
    case 'ul': case 'ol': case 'menu': return 'list';
    case 'li': return 'listitem';
    case 'nav': return 'navigation';
    case 'main': return 'main';
    case 'aside': return 'complementary';
    case 'article': return 'article';
    case 'section': return call(el, 'hasAttribute', 'aria-label') || call(el, 'hasAttribute', 'aria-labelledby') ? 'region' : 'generic';
    case 'header': return call(el, 'closest', 'article, aside, main, nav, section') ? 'generic' : 'banner';
    case 'footer': return call(el, 'closest', 'article, aside, main, nav, section') ? 'generic' : 'contentinfo';
    case 'form': return 'form';
    case 'fieldset': case 'details': case 'optgroup': return 'group';
    case 'legend': return 'Legend';
    case 'label': return 'LabelText';
    case 'summary': {
      const parent = get(el, 'parentElement');
      return parent && get(parent, 'localName') === 'details' && call(parent, 'querySelector', ':scope > summary') === el ? 'DisclosureTriangle' : 'generic';
    }
    case 'table': return 'table';
    case 'tr': return 'row';
    case 'thead': case 'tfoot': return 'rowgroup';
    case 'tbody': return null;
    case 'td': {
      const table = call(el, 'closest', 'table');
      return table && call(table, 'getAttribute', 'role') === 'grid' ? 'gridcell' : 'cell';
    }
    case 'th': {
      const scope = (call(el, 'getAttribute', 'scope') || '').toLowerCase();
      if (scope === 'row' || scope === 'rowgroup') return 'rowheader';
      if (scope === 'col' || scope === 'colgroup') return 'columnheader';
      const parent = get(el, 'parentElement');
      return parent && call(parent, 'querySelector', ':scope > td') ? 'rowheader' : 'columnheader';
    }
    case 'img': return call(el, 'getAttribute', 'alt') === '' ? null : 'image';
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
  const labelledby = call(el, 'getAttribute', 'aria-labelledby');
  if (labelledby) { const v = ws(byIds(el, labelledby)); if (v) return v; }
  const label = call(el, 'getAttribute', 'aria-label');
  if (label && label.trim()) return ws(label);
  const t = get(el, 'localName');
  if (t === 'input' && ['button', 'submit', 'reset'].includes(get(el, 'type'))) return ws(get(el, 'value') || { submit: 'Submit', reset: 'Reset' }[get(el, 'type')] || '');
  if (t === 'img' || t === 'area' || (t === 'input' && get(el, 'type') === 'image')) return ws(call(el, 'getAttribute', 'alt') || get(el, 'title'));
  const labels = get(el, 'labels');
  if (labels && labels.length) { const v = ws([...labels].filter((l) => !ancestorHidden(l)).map((l) => text(l, el)).join(' ')); if (v) return v; }
  if (t === 'fieldset') { const legend = [...get(el, 'children')].find((c) => get(c, 'localName') === 'legend'); if (legend) return ws(text(legend)); }
  if (t === 'table' && get(el, 'caption')) return ws(text(get(el, 'caption')));
  if (t === 'figure') { const caption = [...get(el, 'children')].find((c) => get(c, 'localName') === 'figcaption'); if (caption) return ws(text(caption)); }
  if (t === 'iframe' || t === 'frame') return ws(get(el, 'title'));
  if (t === 'svg') { const title = call(el, 'querySelector', ':scope > title'); if (title) return ws(get(title, 'textContent')); }
  if (FROM_CONTENT.has(r)) { const v = ws(text(el)); if (v) return v; }
  if ((t === 'input' || t === 'textarea') && get(el, 'placeholder')) return ws(get(el, 'placeholder'));
  return ws(get(el, 'title'));
};
const properties = (el, r, depth) => {
  const p = {};
  if (r === 'heading') p.level = +call(el, 'getAttribute', 'aria-level') || +get(el, 'localName').slice(1) || 2;
  if (r === 'listitem') p.level = depth;
  if (['checkbox', 'radio', 'switch', 'menuitemcheckbox', 'menuitemradio'].includes(r)) {
    p.checked = call(el, 'getAttribute', 'aria-checked') || (get(el, 'indeterminate') ? 'mixed' : String(!!get(el, 'checked')));
  }
  const expanded = call(el, 'getAttribute', 'aria-expanded');
  if (expanded === 'true' || expanded === 'false') p.expanded = expanded === 'true';
  else if (r === 'combobox' && get(el, 'localName') === 'select') p.expanded = false;
  else if (r === 'DisclosureTriangle') p.expanded = get(get(el, 'parentElement'), 'open');
  if (r === 'option') p.selected = get(el, 'localName') === 'option' ? get(el, 'selected') : call(el, 'getAttribute', 'aria-selected') === 'true';
  else if (call(el, 'getAttribute', 'aria-selected') === 'true') p.selected = true;
  if (call(el, 'matches', ':disabled') || call(el, 'getAttribute', 'aria-disabled') === 'true') p.disabled = true;
  if (get(el, 'required') || call(el, 'getAttribute', 'aria-required') === 'true') p.required = true;
  return p;
};
const value = (el, r) => {
  const name = get(el, 'localName');
  if (name === 'select') return r === 'combobox' ? (selectedText(el) || null) : null;
  const current = get(el, 'value');
  if (['textbox', 'searchbox', 'spinbutton', 'slider', 'combobox'].includes(r) && current !== undefined && get(el, 'type') !== 'password') return current || null;
  return null;
};
const cursor = (el, s, r) => {
  const name = get(el, 'localName');
  if (NATIVE.has(name) && r !== 'generic') return null;
  if (ARIA_INTERACTIVE.has((call(el, 'getAttribute', 'role') || '').toLowerCase())) return null;
  const hasCursorPointer = s.cursor === 'pointer';
  const hasOnClick = call(el, 'hasAttribute', 'onclick') || get(el, 'onclick') !== null;
  const tabIndex = call(el, 'getAttribute', 'tabindex');
  const hasTabIndex = tabIndex !== null && tabIndex !== '-1';
  const ce = call(el, 'getAttribute', 'contenteditable');
  const isEditable = ce === '' || ce === 'true';
  if (!hasCursorPointer && !hasOnClick && !hasTabIndex && !isEditable) return null;
  const parent = get(el, 'parentElement');
  if (hasCursorPointer && !hasOnClick && !hasTabIndex && !isEditable && parent && style(parent).cursor === 'pointer') return null;
  const rect = call(el, 'getBoundingClientRect');
  if (rect.width === 0 || rect.height === 0) return null;
  let hiddenInputType = null, hiddenInputChecked = null;
  const input = call(el, 'querySelector', 'input[type="radio"], input[type="checkbox"]');
  if (input) {
    const is = style(input);
    if (is.display === 'none' || is.visibility === 'hidden' || get(input, 'hidden')) {
      hiddenInputType = get(input, 'type');
      hiddenInputChecked = get(input, 'indeterminate') ? 'mixed' : String(get(input, 'checked'));
    }
  }
  return { text: text(el).trim().slice(0, 100), tagName: name, hasOnClick, hasCursorPointer, hasTabIndex, isEditable, hiddenInputType, hiddenInputChecked };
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
const inline = (n) => {
  if (!n) return false;
  const type = get(n, 'nodeType');
  if (type === 3) return /\S/.test(get(n, 'data'));
  return type === 1 && !SKIP.has(get(n, 'localName')) && /^inline/.test(style(n).display);
};
let matched = null;
const scoped = [];
const withinMatch = (el) => {
  if (!matched) return false;
  for (let n = get(el, 'parentNode') || get(el, 'host'); n; n = get(n, 'parentNode') || get(n, 'host')) {
    if (get(n, 'nodeType') === 1 && matched.has(n)) return true;
  }
  return false;
};
const walk = (n, parent, depth, domDepth) => {
  if (nodes.length >= MAX_NODES || domDepth > MAX_DEPTH) return;
  const list = kids(n);
  const shown = get(n, 'nodeType') !== 1 || (!invisible(n) && !textHidden(style(n)));
  for (let i = 0; i < list.length; i++) {
    if (nodes.length >= MAX_NODES) return;
    const c = list[i];
    const type = get(c, 'nodeType');
    const childInShadow = call(c, 'getRootNode') instanceof ShadowRoot;
    if (type === 1 && !SKIP.has(get(c, 'localName'))) { visit(c, parent, depth, domDepth + 1, childInShadow); continue; }
    if (type !== 3 || !shown) continue;
    let t = get(c, 'data').replace(/\s+/g, ' ');
    if (!inline(list[i - 1])) t = t.replace(/^ /, '');
    if (!inline(list[i + 1])) t = t.replace(/ $/, '');
    if (t) push(parent, 'StaticText', t, null, null, null, null, null, childInShadow, null);
  }
};
const visit = (el, parent, depth, domDepth, inShadow) => {
  if (nodes.length >= MAX_NODES || domDepth > MAX_DEPTH) return;
  const s = style(el);
  if (get(el, 'hidden') || call(el, 'getAttribute', 'aria-hidden') === 'true' || s.display === 'none') return;
  const clipped = boxHidden(el, s);
  const checkboxLabel = clipped ? visibleControlLabel(el) : '';
  if (clipped && !checkboxLabel) return;
  let r = role(el);
  if (r === 'hidden') return;
  const tag = get(el, 'localName');
  const textOnlyHidden = textHidden(s);
  const independentPaint = ['img', 'svg', 'iframe', 'frame', 'canvas', 'video'].includes(tag) || (tag === 'input' && ['checkbox', 'radio', 'range', 'color', 'image'].includes(get(el, 'type')));
  const visible = !invisible(el) && (!textOnlyHidden || independentPaint || hasVisibleDescendant(el));
  const c = visible ? cursor(el, s, r) : null;
  const n = r && visible ? (checkboxLabel || name(el, r)) : '';
  if (!visible || (r === 'generic' && !n && !c && /^(inline|contents)$/.test(s.display))) r = null;
  if (!r) { if (!LEAF.has(tag)) { const before = nodes.length; walk(el, parent, depth, domDepth); if (matched && matched.has(el) && !withinMatch(el)) { for (let i = before; i < nodes.length; i++) if (nodes[i][0] === parent) scoped.push(i); } } return; }
  const wantsRef = REF.has(r) || !!c || (CONTENT.has(r) && !!n);
  const href = withUrls && r === 'link' ? get(el, 'href') || null : null;
  const win = withWindows && r === 'Iframe' ? get(el, 'contentWindow') : null;
  const idx = push(parent, r, n, keepAllElements || wantsRef ? el : null, properties(el, r, depth), textOnlyHidden ? null : value(el, r), c, href, inShadow, win);
  if (idx < 0) return;
  if (modalScope && MODAL_ROLES.has(r)) {
    const native = get(el, 'localName') === 'dialog' && get(el, 'open') && modalOpen(el);
    const declared = call(el, 'getAttribute', 'aria-modal') === 'true';
    if (native || declared) modalCandidates.push({ el: el, idx: idx, native: native });
  }
  if (matched && matched.has(el) && !withinMatch(el)) scoped.push(idx);
  if (r === 'listitem') {
    const type = s.listStyleType;
    const list = get(el, 'parentElement');
    const marker = MARKERS[type] || (type === 'decimal' ? ([...get(list, 'children')].filter((k) => get(k, 'localName') === 'li').indexOf(el) + (get(list, 'start') || 1)) + '. ' : null);
    if (marker) push(idx, 'ListMarker', marker, null, null, null, null, null, inShadow, null);
  }
  if (tag === 'select') {
    const holder = r === 'combobox' ? push(idx, 'MenuListPopup', '', null, null, null, null, null, inShadow, null) : idx;
    if (holder < 0) return;
    for (const o of get(el, 'options')) {
      if (ancestorHidden(o) || textHidden(style(o))) continue;
      if (push(holder, 'option', ws(get(o, 'label') || get(o, 'text')), o, { selected: get(o, 'selected'), ...(get(o, 'disabled') ? { disabled: true } : {}) }, null, null, null, inShadow, null) < 0) break;
    }
    return;
  }
  if (LEAF.has(tag)) return;
  if (tag === 'details' && !get(el, 'open')) {
    const summary = call(el, 'querySelector', ':scope > summary');
    if (summary) visit(summary, idx, depth, domDepth + 1, inShadow);
    return;
  }
  walk(el, idx, r === 'list' ? depth + 1 : depth, domDepth);
};
const root = push(-1, 'RootWebArea', ws(get(document, 'title')), get(document, 'documentElement'), null, null, null, null);
const rootEl = get(document, 'body') || get(document, 'documentElement');
if (selector) {
  const scope = Array.isArray(scopeNodes) ? scopeNodes.filter((el) => el && get(el, 'nodeType') === 1) : null;
  matched = new Set((scope || [...call(document, 'querySelectorAll', selector)]).slice(0, MAX_NODES));
  if (!matched.size) return null;
  if (matched.has(get(document, 'documentElement')) || (rootEl && matched.has(rootEl))) {
    scoped.push(root);
    matched = null;
  }
}
if (!hidden(get(document, 'documentElement')) && !hidden(rootEl)) walk(rootEl, root, 0, 1);
let modal = null;
if (modalScope && modalCandidates.length) {
  const shown = modalCandidates.filter((candidate) => candidate.native || modalVisible.call(candidate.el));
  if (shown.length === 1) {
    modal = shown[0].idx;
  } else if (shown.length > 1) {
    let best = shown[0];
    let ambiguous = false;
    for (let i = 1; i < shown.length; i++) {
      const cmp = modalAbove(shown[i], best);
      if (cmp === null) {
        ambiguous = true;
      } else if (cmp) {
        best = shown[i];
        ambiguous = false;
      }
    }
    if (!ambiguous) modal = best.idx;
  }
}
return { nodes, doc: withWindows ? document : get(document, 'documentElement'), scoped, modal };

"#;

static WALKER_SCRIPT: OnceLock<String> = OnceLock::new();

fn walker_script() -> &'static str {
    WALKER_SCRIPT.get_or_init(|| {
        format!(
            "{DOM_ACCESS_JS}{VISUAL_HIDDEN_JS}const modalVisible = function() {{\n{}}};\n{WALKER_BODY}",
            crate::native::snapshot::MODAL_VISIBLE_BODY
        )
    })
}

/// Returns the walker body, which WebDriver Classic runs directly through `execute/sync`.
pub fn classic_script() -> &'static str {
    walker_script()
}

/// Returns the walker body wrapped in a function for BiDi `script.callFunction`.
pub fn bidi_function() -> String {
    format!("function() {{{}}}", walker_script())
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

/// One walked frame: its nodes, the document element id, the nodes the selector matched, and the
/// topmost visible modal dialog when the walk did not use a selector.
#[derive(Debug)]
pub struct WalkedFrame<E> {
    pub nodes: Vec<WalkedNode<E>>,
    pub document_id: Option<String>,
    pub scoped: Option<Vec<usize>>,
    pub modal: Option<usize>,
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
    let modal = match raw.get("modal") {
        Some(value) if !value.is_null() => {
            let index = value
                .as_u64()
                .ok_or("The snapshot returned an invalid modal node")?
                as usize;
            if index >= nodes.len() {
                return Err("The snapshot returned an invalid modal node".to_string());
            }
            Some(index)
        }
        _ => None,
    };
    Ok(WalkedFrame {
        nodes,
        document_id,
        scoped,
        modal,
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

/// Keeps the subtree rooted at `root` as the frame's tree and rebases its parent indices.
pub fn retain_modal_subtree<E>(nodes: &mut Vec<WalkedNode<E>>, root: usize) {
    if root >= nodes.len() {
        return;
    }
    let mut end = root + 1;
    while end < nodes.len() && has_ancestor(nodes, end, root) {
        end += 1;
    }
    nodes.drain(..root);
    nodes.truncate(end - root);
    for (idx, node) in nodes.iter_mut().enumerate() {
        node.parent = if idx == 0 {
            -1
        } else {
            (node.parent as usize).saturating_sub(root) as i64
        };
    }
}

fn has_ancestor<E>(nodes: &[WalkedNode<E>], idx: usize, ancestor: usize) -> bool {
    let mut current = parent_index(&nodes[idx]);
    while let Some(parent) = current {
        if parent == ancestor {
            return true;
        }
        current = parent_index(&nodes[parent]);
    }
    false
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

    #[test]
    fn test_decode_walked_frame_reads_the_modal_root() {
        let raw = json!({
            "nodes": [[-1, "RootWebArea", "Page"], [0, "dialog", "Filters"], [1, "button", "Apply"]],
            "doc": { (ELEMENT_KEY): "doc-1" },
            "modal": 1,
        });
        let frame = decode_walked_frame(&raw, |_| None::<String>, |_| None).unwrap();
        assert_eq!(frame.modal, Some(1));
    }

    #[test]
    fn test_retain_modal_subtree_keeps_the_dialog_and_rebases_parents() {
        let raw = vec![
            json!([-1, "RootWebArea", "Page"]),
            json!([0, "generic", ""]),
            json!([1, "dialog", "Filters"]),
            json!([2, "button", "Apply"]),
            json!([0, "button", "Behind"]),
        ];
        let mut frame = decode(&raw).unwrap();
        retain_modal_subtree(&mut frame.nodes, 2);
        assert_eq!(frame.nodes.len(), 2);
        assert_eq!(frame.nodes[0].role, "dialog");
        assert_eq!(frame.nodes[0].parent, -1);
        assert_eq!(frame.nodes[1].role, "button");
        assert_eq!(frame.nodes[1].parent, 0);
    }
}
