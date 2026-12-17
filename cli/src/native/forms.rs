//! Form actions shared by every engine: fill, type, check, uncheck and select.
//!
//! The decisions live here once: what may be refused before acting, which
//! element a check toggles, and what the page says afterwards. An engine only
//! supplies the primitives in [`FormControl`].

use serde_json::{json, Value};

use super::dom_walk::DOM_ACCESS_JS;
use super::element::{not_actionable_error, STATE_NOT_VERIFIED};

/// Stable codes for refusals before acting. An error message that starts with
/// `<code>: ` surfaces the code in the JSON envelope.
pub const FORM_ERROR_CODES: &[&str] = &[
    "not_editable",
    "read_only",
    "disabled",
    "not_checkable",
    "option_not_found",
    "ambiguous",
    "not_multiple",
    "malformed_value",
];

/// Returns the form-action error code an error message starts with.
pub fn form_error_code(error: &str) -> Option<&'static str> {
    let (head, _) = error.split_once(": ")?;
    FORM_ERROR_CODES.iter().copied().find(|c| *c == head)
}

pub fn form_error(code: &str, message: impl std::fmt::Display) -> String {
    format!("{code}: {message}")
}

/// An input or textarea is a text control, found by tag first: it inherits
/// `isContentEditable` from an editable ancestor but uses its value. A select,
/// option or button inside an editable region keeps its own type; it is an
/// editor only when it is itself an editing host. Any other element with
/// `isContentEditable` is an editor.
macro_rules! editor_js {
    () => {
        r#"
        const isTextControl = (n) => n.localName === 'input' || n.localName === 'textarea';
        const isOwnControl = (n) => ['select', 'option', 'optgroup', 'button'].includes(n.localName)
            && n.contentEditable !== 'true' && n.contentEditable !== 'plaintext-only';
        const isEditor = (n) => !isTextControl(n) && !isOwnControl(n) && !!n.isContentEditable;
"#
    };
}

const EDITOR_JS: &str = editor_js!();

/// A label stands for its control, and a part of a date or time input (what a
/// snapshot ref points at) stands for the input.
const RETARGET_JS: &str = concat!(
    editor_js!(),
    r#"
        const host = this.getRootNode && this.getRootNode().host;
        const el = this.localName === 'label' && this.control && !isEditor(this) ? this.control
            : host && host.localName === 'input' ? host : this;
"#
);

/// Decides from the target's own properties whether `fill` or `type` may act.
/// The page only answers with a refusal kind; the message is built in Rust
/// from fixed text, so nothing the page returns reaches it.
const PRECHECK_JS: &str = r#"function(mode) {
        /*RETARGET*/
        const tag = el.localName;
        const type = tag === 'input' ? el.type : '';
        const fail = (refuse) => ({ refuse, tag, type });
        if (el.matches(':disabled')) return fail('disabled');
        // Elements and input types that can never take text, with the command
        // to use instead.
        const neverText = {
            select: 'select', optgroup: 'select', option: 'select',
            button: 'plain', label: 'plain',
        };
        const neverTextInput = {
            checkbox: 'check', radio: 'check',
            file: 'plain', hidden: 'plain', image: 'plain', button: 'plain', submit: 'plain', reset: 'plain',
        };
        const valueTypes = ['color', 'date', 'time', 'datetime-local', 'month', 'week', 'range'];
        let kind = Object.hasOwn(neverText, tag) && !isEditor(el) ? neverText[tag] : null;
        if (kind === null && tag === 'input' && Object.hasOwn(neverTextInput, type)) kind = neverTextInput[type];
        if (kind === null && mode !== 'fill' && tag === 'input' && valueTypes.includes(type)) kind = 'fill';
        if (kind !== null) return fail(kind);
        // Any step that destroys the value is refused on a readonly field:
        // `fill` and `type --clear`. A plain `type` does not clear, so it is
        // left to the page (a trigger may forward focus).
        if (mode !== 'type' && el.readOnly) return fail('read_only');
        return { ok: true };
    }"#;

/// Finds the element a check toggles for `el`: the checkbox, radio or
/// checkbox-like role itself, a label's checkbox or radio, or the one native
/// checkbox or radio a plain wrapper holds (also inside its open shadow root).
/// A link, button or other control, or an interactive element between the
/// target and its label, is never treated as the checkbox, so checking never
/// presses something else.
const CHECK_BOX_JS: &str = r#"
        const ariaRoles = ['checkbox', 'radio', 'switch', 'menuitemcheckbox', 'menuitemradio', 'option', 'treeitem'];
        const roleOf = (n) => ((n.getAttribute && n.getAttribute('role')) || '').split(/\s+/).find((r) => ariaRoles.includes(r));
        const boxOf = (n) => {
            const nodeTag = n.localName;
            if (nodeTag === 'input' && (n.type === 'checkbox' || n.type === 'radio')) return n;
            if (roleOf(n)) return n;
            const roles = ((n.getAttribute && n.getAttribute('role')) || '').split(/\s+/);
            const otherRoles = ['button', 'link', 'textbox', 'combobox', 'listbox', 'menuitem', 'searchbox', 'slider', 'spinbutton', 'tab'];
            const otherTags = ['button', 'a', 'area', 'select', 'textarea', 'input', 'summary', 'details', 'iframe', 'embed', 'object'];
            if (otherTags.includes(nodeTag) || roles.some((r) => otherRoles.includes(r))) return null;
            const interactive = 'button, a[href], area[href], input, select, textarea, summary, details, iframe, embed, object, [role], [onclick], [tabindex]:not([tabindex="-1"]), [contenteditable=""], [contenteditable="true"]';
            const isInteractive = (m) => !!m && ((m.matches && m.matches(interactive)) || typeof m.onclick === 'function');
            const label = nodeTag === 'label' ? n : n.closest && n.closest('label');
            if (label && label.control) {
                for (let cur = n; cur && cur !== label; cur = cur.parentElement) if (isInteractive(cur)) return null;
                const ctrl = label.control;
                return ctrl.localName === 'input' && (ctrl.type === 'checkbox' || ctrl.type === 'radio') ? ctrl : null;
            }
            const only = (root) => {
                const inputs = root.querySelectorAll('input[type="checkbox"], input[type="radio"]');
                if (inputs.length !== 1) return null;
                const others = 'button, a[href], area[href], input:not([type="checkbox"]):not([type="radio"]):not([type="hidden"]), select, textarea, summary, details, iframe, embed, object, [role], [onclick], [tabindex]:not([tabindex="-1"]), [contenteditable=""], [contenteditable="true"]';
                if (root.querySelector(others)) return null;
                for (const m of root.querySelectorAll('*')) if (m !== inputs[0] && typeof m.onclick === 'function') return null;
                return inputs[0];
            };
            return only(n) || (n.shadowRoot && only(n.shadowRoot)) || null;
        };
"#;

/// Reads what the form actions need to know about an element.
const PROBE_JS: &str = r#"function() {
        /*RETARGET*/
        /*BOX*/
        const tag = el.localName;
        const type = tag === 'input' ? el.type : '';
        const box = boxOf(el);
        let state = null;
        if (box) {
            const boxRole = roleOf(box);
            state = box.localName === 'input' ? box.checked
                : (boxRole === 'option' || boxRole === 'treeitem') && !box.hasAttribute('aria-checked')
                    ? box.getAttribute('aria-selected') === 'true'
                    : box.getAttribute('aria-checked') === 'true';
        }
        const boxRole = box && (roleOf(box) || box.type);
        let clickable = false;
        if (box) {
            const rect = box.getClientRects()[0];
            const style = getComputedStyle(box);
            clickable = !!(rect && rect.width > 0 && rect.height > 0 && style.display !== 'none' && style.visibility !== 'hidden' && parseFloat(style.opacity) > 0 && style.pointerEvents !== 'none');
        }
        let value = null;
        if (isEditor(el)) value = el.innerText;
        else if (tag === 'input' || tag === 'textarea') value = el.type === 'password' ? '' : el.value;
        let selected = 0;
        try {
            if (tag === 'input' || tag === 'textarea') selected = Math.max(0, el.selectionEnd - el.selectionStart) || 0;
        } catch (e) {}
        return {
            tag, type,
            valueInput: tag === 'input' && ['color', 'date', 'time', 'datetime-local', 'month', 'week', 'range'].includes(type),
            password: type === 'password',
            maxLength: (tag === 'textarea' || (tag === 'input' && ['text', 'search', 'url', 'tel', 'email', 'password'].includes(type))) && typeof el.maxLength === 'number' ? el.maxLength : -1,
            contentEditable: isEditor(el),
            value,
            selected,
            disabled: el.matches(':disabled'),
            checkable: box !== null,
            checked: state,
            native: !!box && box.localName === 'input',
            radio: boxRole === 'radio' || boxRole === 'menuitemradio',
            boxDisabled: box ? box.matches(':disabled') : false,
            clickable,
        };
    }"#;

const DOM_CLICK_JS: &str = "function() { this.click(); }";

const KNOWN_TAGS: &[&str] = &[
    "a", "article", "aside", "button", "canvas", "details", "dialog", "div", "fieldset", "footer",
    "form", "h1", "h2", "h3", "h4", "h5", "h6", "header", "iframe", "img", "input", "label",
    "legend", "li", "main", "nav", "ol", "optgroup", "option", "output", "p", "pre", "section",
    "select", "span", "summary", "table", "td", "textarea", "th", "tr", "ul",
];

const KNOWN_INPUT_TYPES: &[&str] = &[
    "button",
    "checkbox",
    "color",
    "date",
    "datetime-local",
    "email",
    "file",
    "hidden",
    "image",
    "month",
    "number",
    "password",
    "radio",
    "range",
    "reset",
    "search",
    "submit",
    "tel",
    "text",
    "time",
    "url",
    "week",
];

/// Names an element for an error or warning from fixed vocabulary only: a page
/// controls tag names and ids, so anything outside the lists is "<unknown>".
fn describe_target(tag: &str, input_type: &str) -> String {
    if tag == "input" && KNOWN_INPUT_TYPES.contains(&input_type) {
        format!("<input type=\"{input_type}\">")
    } else if KNOWN_TAGS.contains(&tag) {
        format!("<{tag}>")
    } else {
        "<unknown>".to_string()
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct FormProbe {
    tag: String,
    #[serde(rename = "type")]
    input_type: String,
    value_input: bool,
    password: bool,
    max_length: i64,
    content_editable: bool,
    value: Option<String>,
    /// Characters of the value that the next insert replaces.
    selected: i64,
    disabled: bool,
    checkable: bool,
    checked: Option<bool>,
    native: bool,
    radio: bool,
    box_disabled: bool,
    /// The element a check toggles has a visible box that takes the pointer.
    clickable: bool,
}

impl FormProbe {
    /// Stands in when the element cannot be inspected, so the action proceeds
    /// as it would without the checks.
    fn unknown() -> Self {
        Self {
            max_length: -1,
            ..Self::default()
        }
    }

    fn describe(&self) -> String {
        describe_target(&self.tag, &self.input_type)
    }

    /// Whether the element is a slider, whose fill ends with a real key press.
    fn is_range(&self) -> bool {
        self.tag == "input" && self.input_type == "range"
    }

    fn comparable(&self, text: &str) -> String {
        let text = text.replace("\r\n", "\n");
        let text = text.as_str();
        if self.content_editable {
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        } else if self.input_type == "color" {
            text.to_lowercase()
        } else {
            text.to_string()
        }
    }
}

/// Why a call into the page gave no value.
#[derive(Debug)]
pub(crate) enum CallError {
    /// The element or the document it lived in is gone.
    Gone,
    /// The page script threw. Its text belongs to the page and is not repeated.
    Threw,
    /// A JavaScript dialog opened before the call returned.
    Dialog,
    /// Anything else, with the engine's message.
    Failed(String),
}

impl From<String> for CallError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<CallError> for String {
    fn from(error: CallError) -> Self {
        match error {
            CallError::Gone => {
                "Element not found: the element is no longer in the page".to_string()
            }
            CallError::Threw => "the page script raised an error".to_string(),
            CallError::Dialog => "a JavaScript dialog is open".to_string(),
            CallError::Failed(error) => error,
        }
    }
}

/// The element a form action works on, as one engine reaches it. Everything a
/// form action decides is written once in this module against these calls.
pub(crate) trait FormControl {
    /// The selector or ref the caller named the element by.
    fn target(&self) -> &str;
    /// Calls `js` with `this` bound to the element and returns its value; a
    /// returned promise is awaited.
    async fn call(&mut self, js: &str, args: Vec<Value>) -> Result<Value, CallError>;
    /// Binds to the element `js` returns from the current one, or keeps the
    /// current one when it returns nothing.
    async fn bind(&mut self, js: &str) -> Result<(), CallError>;
    /// Binds to the element the target names now.
    async fn rebind(&mut self) -> Result<(), CallError>;
    /// Inserts `text` into the focused element that was just emptied, as one
    /// edit.
    async fn insert_text(&mut self, text: &str) -> Result<(), CallError>;
    /// Types `text` key by key at the focused element.
    async fn type_text(&mut self, text: &str, delay_ms: Option<u64>) -> Result<(), CallError>;
    /// Presses the bound element with the pointer and returns where, refusing
    /// an element another one covers.
    async fn click(&mut self) -> Result<(f64, f64), CallError>;
    /// Presses a zero-area native checkbox or radio through its associated
    /// label, returning where it pressed. `None` means the engine has no such
    /// path or the control has no usable label; an error is a refusal, never a
    /// reason to fall back to a DOM click.
    async fn click_hidden_label(&mut self) -> Result<Option<(f64, f64)>, CallError> {
        Ok(None)
    }
    /// Whether the last pointer press went through an associated label. Such a
    /// press is a real activation, so a page that cancels it must not get a
    /// second, DOM-level click.
    fn pressed_through_label(&self) -> bool {
        false
    }
    /// Presses `key` at the focused element as a real key event, so the page
    /// receives keydown, keyup, input and change the way it does for a person.
    /// `false` means the engine cannot send key events.
    async fn press_key(&mut self, _key: &str) -> Result<bool, CallError> {
        Ok(false)
    }
}

/// Runs a check that only reads the page. A script that throws cannot answer,
/// so the action goes ahead as it would without the check.
async fn inspect(
    control: &mut impl FormControl,
    js: &str,
    args: Vec<Value>,
) -> Result<Option<Value>, CallError> {
    match control.call(js, args).await {
        Ok(value) => Ok(Some(value)),
        Err(CallError::Threw) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn probe(control: &mut impl FormControl) -> Result<FormProbe, CallError> {
    let js = PROBE_JS
        .replace("/*RETARGET*/", RETARGET_JS)
        .replace("/*BOX*/", CHECK_BOX_JS);
    let value = control.call(&js, Vec::new()).await?;
    serde_json::from_value(value)
        .map_err(|e| CallError::Failed(format!("Could not inspect the element: {e}")))
}

/// The probe before acting, or an unknown one when the element cannot be
/// inspected.
async fn probe_before(control: &mut impl FormControl) -> Result<FormProbe, CallError> {
    match probe(control).await {
        Err(CallError::Dialog) => Err(CallError::Dialog),
        result => Ok(result.unwrap_or_else(|_| FormProbe::unknown())),
    }
}

/// What a read after the action found. A document that is gone, or a target
/// that is no longer in the page, ends the verification without failing an
/// action that already happened.
enum AfterRead<T> {
    Value(T),
    Gone,
    Unreadable,
}

async fn read_after<T>(
    read: impl std::future::Future<Output = Result<T, CallError>>,
) -> Result<AfterRead<T>, CallError> {
    match read.await {
        Ok(value) => Ok(AfterRead::Value(value)),
        Err(CallError::Gone) => Ok(AfterRead::Gone),
        Err(CallError::Dialog) => Err(CallError::Dialog),
        Err(_) => Ok(AfterRead::Unreadable),
    }
}

/// The warning for a read that gave no value.
fn unverified_warning<T>(read: &AfterRead<T>) -> Option<String> {
    match read {
        AfterRead::Value(_) => None,
        AfterRead::Gone => Some(STATE_NOT_VERIFIED.to_string()),
        AfterRead::Unreadable => {
            Some("could not verify the result: the page could not be inspected".to_string())
        }
    }
}

/// The warning for a call that failed after the action was dispatched.
async fn failure_warning(error: CallError) -> Result<String, CallError> {
    let read = read_after(std::future::ready(Err::<(), CallError>(error))).await?;
    Ok(unverified_warning(&read).unwrap_or_default())
}

/// What a text action reports when the page did not end up as requested. The
/// action is not failed: pages apply values late or rewrite them.
#[derive(Debug, Default)]
pub struct FormOutcome {
    pub warning: Option<String>,
    /// A JavaScript dialog opened before the action finished.
    pub dialog_opened: bool,
}

impl FormOutcome {
    fn warn(warning: Option<String>) -> Self {
        Self {
            warning,
            dialog_opened: false,
        }
    }
}

/// Ends a text action: a dialog that opened is the outcome, not an error.
fn finish(result: Result<FormOutcome, CallError>) -> Result<FormOutcome, String> {
    match result {
        Err(CallError::Dialog) => Ok(FormOutcome {
            warning: None,
            dialog_opened: true,
        }),
        result => result.map_err(String::from),
    }
}

/// The code and text for a refusal kind. Anything the page sends outside the
/// known kinds gets the plain refusal; the text is always owned here.
fn refusal(kind: &str, verb: &str) -> (&'static str, String) {
    match kind {
        "disabled" => ("disabled", format!("is disabled and cannot be {verb}")),
        "read_only" => ("read_only", format!("is readonly and cannot be {verb}")),
        "select" => ("not_editable", format!("cannot be {verb}; use select")),
        "check" => (
            "not_editable",
            format!("cannot be {verb}; use check or uncheck"),
        ),
        "fill" => (
            "not_editable",
            format!("cannot be {verb}; use fill to set the value of this input"),
        ),
        _ => ("not_editable", format!("cannot be {verb}")),
    }
}

/// Focuses the control. With `guard`, a target that neither receives focus nor
/// gets a focus event (a hidden, inert or non-focusable element) is refused:
/// text would go to whatever was focused before. A target whose focus handler
/// moves focus elsewhere is allowed.
/// Open and closed shadow roots are walked.
async fn focus_target(
    control: &mut impl FormControl,
    verb: &str,
    guard: bool,
) -> Result<(), CallError> {
    let js = format!(
        r#"function() {{
        {RETARGET_JS}
        const deep = (d) => {{
            let a = d.activeElement;
            while (a && a.shadowRoot && a.shadowRoot.activeElement) a = a.shadowRoot.activeElement;
            return a;
        }};
        const before = deep(el.ownerDocument);
        let focused = false;
        const seen = (e) => {{ if (e.isTrusted) focused = true; }};
        el.addEventListener('focus', seen, true);
        el.focus();
        el.removeEventListener('focus', seen, true);
        const after = deep(el.ownerDocument);
        let landed = after !== before;
        for (let n = after; n && !landed; n = n.parentNode || n.host) if (n === el) landed = true;
        return {{ landed: landed || focused, tag: el.localName, type: el.localName === 'input' ? el.type : '' }};
    }}"#
    );
    let Some(value) = inspect(control, &js, Vec::new()).await? else {
        return Ok(());
    };
    if guard && value.get("landed").and_then(Value::as_bool) == Some(false) {
        let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or("");
        return Err(CallError::Failed(form_error(
            "not_editable",
            format!(
                "Element {} ({}) cannot be {verb}: focusing it does not move focus, so the text would go to whatever was focused before",
                control.target(),
                describe_target(field("tag"), field("type"))
            ),
        )));
    }
    Ok(())
}

/// Empties the control so the next insert replaces its content: an input is
/// cleared, an editable region has its content selected and deleted. A field
/// that turned readonly on focus is refused with its value kept.
async fn clear_control(control: &mut impl FormControl, verb: &str) -> Result<(), CallError> {
    let js = r#"function() {
        /*EDITOR*/
        if (!isEditor(this) && this.readOnly) {
            return { refuse: 'read_only', tag: this.localName, type: this.localName === 'input' ? this.type : '' };
        }
        if (isEditor(this)) {
            const doc = this.ownerDocument;
            const range = doc.createRange();
            range.selectNodeContents(this);
            const selection = doc.defaultView.getSelection();
            selection.removeAllRanges();
            selection.addRange(range);
            doc.execCommand('delete');
            return;
        }
        this.select && this.select();
        this.value = '';
        this.dispatchEvent(new Event('input', { bubbles: true }));
    }"#
    .replace("/*EDITOR*/", EDITOR_JS);
    let Some(value) = inspect(control, &js, Vec::new()).await? else {
        return Ok(());
    };
    if value.get("refuse").and_then(Value::as_str) != Some("read_only") {
        return Ok(());
    }
    let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or("");
    let (code, reason) = refusal("read_only", verb);
    Err(CallError::Failed(form_error(
        code,
        format!(
            "Element {} ({}) {reason}",
            control.target(),
            describe_target(field("tag"), field("type"))
        ),
    )))
}

/// Refuses `fill` or `type` on a target that cannot take the text, before
/// anything is changed. The message names the target as the caller passed it.
async fn precheck(control: &mut impl FormControl, mode: &str) -> Result<(), CallError> {
    let js = PRECHECK_JS.replace("/*RETARGET*/", RETARGET_JS);
    let Some(value) = inspect(control, &js, vec![json!(mode)]).await? else {
        return Ok(());
    };
    let Some(kind) = value.get("refuse").and_then(Value::as_str) else {
        return Ok(());
    };
    let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or("");
    let described = describe_target(field("tag"), field("type"));
    let verb = match mode {
        "fill" => "filled",
        "type-clear" => "cleared and typed into",
        _ => "typed into",
    };
    let (code, reason) = refusal(kind, verb);
    Err(CallError::Failed(form_error(
        code,
        format!("Element {} ({described}) {reason}", control.target()),
    )))
}

struct ValueSet {
    snapped: Option<String>,
    stored: Option<String>,
}

/// Reads a range input's bounds and the value the browser stores for a piece of
/// text, without changing the control: `minimum`, `maximum`, `text`, `set`,
/// `old`, `got`, `number` and `rangeAccepted`. A value inside the bounds is set
/// as the browser does, snapped to the step; an unparsable or out-of-range value
/// is refused.
const RANGE_VALUE_JS: &str = r#"
        const rawMin = el.min !== '' ? Number(el.min) : 0;
        const minimum = Number.isFinite(rawMin) ? rawMin : 0;
        const rawMax = el.max !== '' ? Number(el.max) : 100;
        const maximum = Number.isFinite(rawMax) && rawMax >= minimum ? rawMax : minimum;
        const text = value.trim();
        const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
        const old = el.value;
        set.call(el, text);
        const got = el.value;
        set.call(el, old);
        const number = Number(text);
        const rangeAccepted = /^[-+]?(\d+\.?\d*|\.\d+)(e[-+]?\d+)?$/i.test(text)
            && Number.isFinite(number) && number >= minimum && number <= maximum;
"#;

/// Sets date, time, color and range inputs directly: browsers drop inserted
/// text there. Refuses a value the input would sanitize away. A color input
/// takes any CSS color it stores as that color's `#rrggbb`; one it stores as
/// another color is refused. The result is later compared with the value the
/// browser stored, not the text given.
async fn set_value_input(
    control: &mut impl FormControl,
    value: &str,
) -> Result<ValueSet, CallError> {
    let js = r#"function(value) {
        /*RETARGET*/
        const type = el.type;
        /*RANGE_VALUE*/
        const colorAccepted = () => {
            const context = el.ownerDocument.createElement('canvas').getContext('2d');
            if (!context) {
                return CSS.supports('color', text) && (got !== '#000000' || /^(black|#000|#000000)$/i.test(text));
            }
            const parse = (sentinel) => {
                context.fillStyle = sentinel;
                context.fillStyle = text;
                return context.fillStyle;
            };
            const parsed = parse('#010203');
            if (parsed !== parse('#040506')) {
                return false;
            }
            const rgb = /^rgba?\((\d+), (\d+), (\d+)/.exec(parsed);
            const hex = parsed.startsWith('#') ? parsed
                : rgb ? '#' + rgb.slice(1, 4).map((c) => Number(c).toString(16).padStart(2, '0')).join('')
                : null;
            return hex !== null ? got === hex : got !== '#000000';
        };
        const accepted = type === 'color' ? colorAccepted()
            : type === 'range' ? rangeAccepted
            : got !== '' || text === '';
        if (!accepted) {
            return { malformed: true, type, minimum, maximum };
        }
        set.call(el, text);
        el.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
        el.dispatchEvent(new Event('change', { bubbles: true }));
        if (type === 'range' && Number(got) !== number) {
            return { snapped: true };
        }
        return { ok: true, stored: got };
    }"#
    .replace("/*RETARGET*/", RETARGET_JS)
    .replace("/*RANGE_VALUE*/", RANGE_VALUE_JS);
    let value = control.call(&js, vec![json!(value)]).await?;
    if value.get("malformed").and_then(Value::as_bool) == Some(true) {
        return Err(CallError::Failed(form_error(
            "malformed_value",
            malformed_message(&value),
        )));
    }
    Ok(ValueSet {
        snapped: (value.get("snapped").and_then(Value::as_bool) == Some(true))
            .then(|| SNAPPED_WARNING.to_string()),
        stored: value
            .get("stored")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// The last step of a range fill: stage the control one native step from the
/// value asked for, then press `key` so the browser moves it the rest of the
/// way and the page receives keydown, keyup, input and change as it does for a
/// person's press.
#[derive(Debug, PartialEq, Eq)]
struct RangeStep {
    staged: String,
    target: String,
    key: &'static str,
    /// The value asked for was not on the step, so the control holds another.
    snapped: bool,
}

/// The warning a value off the step carries: the field holds the snapped value,
/// never the one asked for.
const SNAPPED_WARNING: &str =
    "value snapped to the step: the field holds a different value than requested";

/// Plans the last step of a range fill without changing the control: the
/// canonical value the control stores for `value`, the neighbour one native step
/// away, and whether a step increases the value. `RANGE_VALUE_JS` must be in
/// scope.
const RANGE_PLAN_JS: &str = r#"function(value) {
        /*RETARGET*/
        if (el.type !== 'range') return { notRange: true };
        /*RANGE_VALUE*/
        if (!rangeAccepted) return { malformed: true, type: 'range', minimum, maximum };
        const target = got;
        let lower, upper;
        if ((el.getAttribute('step') || '').trim().toLowerCase() === 'any') {
            // A key steps a step="any" range by a hundredth of its range, and
            // stepUp() and stepDown() refuse that control. A neighbour outside
            // the bounds is no neighbour: a clamped stage would not lead back
            // to the target.
            const delta = (maximum - minimum) / 100;
            const down = Number(target) - delta;
            const up = Number(target) + delta;
            lower = down >= minimum ? String(down) : target;
            upper = up <= maximum ? String(up) : target;
        } else {
            // A key steps exactly what stepUp() and stepDown() step, so a
            // detached copy of the control names the neighbour to stage.
            // The step base is `min`, else the `value` attribute, else 0, so
            // the copy carries the value attribute too: without it a control
            // whose grid starts at its value attribute would step differently.
            const probe = el.ownerDocument.createElement('input');
            probe.type = 'range';
            for (const name of ['min', 'max', 'step', 'value']) {
                if (el.hasAttribute(name)) probe.setAttribute(name, el.getAttribute(name));
            }
            set.call(probe, target);
            probe.stepDown();
            lower = probe.value;
            set.call(probe, target);
            probe.stepUp();
            upper = probe.value;
        }
        // Step down and press the key that raises the value, so the press ends
        // on the target. At the minimum there is no lower neighbour; a control
        // with no neighbour either way cannot be moved by a key.
        const staged = lower !== target ? lower : upper;
        if (staged === target) return { immobile: true, stored: target };
        const style = el.ownerDocument.defaultView
            ? el.ownerDocument.defaultView.getComputedStyle(el)
            : null;
        return {
            ok: true,
            stored: target,
            staged: staged,
            snapped: Number(target) !== number,
            increases: staged === lower,
            writingMode: style ? style.writingMode : 'horizontal-tb',
            rtl: style ? style.direction === 'rtl' : false,
        };
    }"#;

/// The property a staged range keeps its key guard under, so the release script
/// finds the guard the staging script installed.
const RANGE_KEY_GUARD: &str = "agent-browser.range-key-guard";

/// Stages the control at `staged` without firing an event, and focuses it so the
/// key press reaches it. Reports whether the control holds the staged value and
/// the page focused it.
///
/// The focus check and the key press are separate browser calls, so a page can
/// move the focus in between, and the key then lands on whatever holds it. A
/// guard installed here, in the same call as the focus check, watches the key at
/// the window before any element sees it: a press that reaches the control is
/// recorded, and one that reaches any other element is cancelled, so it moves
/// nothing. A control inside a closed shadow root is hidden from the window, and
/// its key arrives named after the host, so the guard watches that root as well,
/// where the node the key reached is visible. A cancelled keydown and a
/// cancelled keyup are recorded apart: only a keydown the guard cancelled proves
/// the press moved nothing. A keyup alone can follow a keydown the guard never
/// saw, such as one delivered inside a frame that then moved the focus back out.
/// [`RANGE_RELEASE_JS`] removes the guard and reports what it saw.
const RANGE_STAGE_JS: &str = r#"function(staged, key, guardName) {
        /*RETARGET*/
        const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
        set.call(el, String(staged));
        if (Number(el.value) !== Number(staged)) return { staged: false };
        el.focus();
        // A range input inside a shadow root focuses within that root, where
        // `document.activeElement` only names the host.
        const root = el.getRootNode ? el.getRootNode() : el.ownerDocument;
        if (!root || root.activeElement !== el) return { staged: false };
        const view = el.ownerDocument && el.ownerDocument.defaultView;
        if (!view) return { staged: false };
        // The shadow roots between the control and the document, and the hosts of
        // the closed ones: a closed root hides its nodes from a listener outside
        // it, so the key arrives there named after that root's host, and the
        // guard on the root itself is the only one that sees the node it reached.
        const roots = [];
        const retargeted = new Set();
        for (let node = el; ;) {
            const tree = node.getRootNode ? node.getRootNode() : null;
            if (!tree || !tree.host) break;
            roots.push(tree);
            if (!tree.host.shadowRoot) retargeted.add(tree.host);
            node = tree.host;
        }
        const slot = Symbol.for(guardName);
        const previous = el[slot];
        if (previous && previous.release) previous.release();
        const guard = { seen: false, misdirectedKeydown: false, strayKeyup: false };
        // Judges a trusted press of the fill's key that reached `origin`, and
        // returns whether it recorded the press as the control's.
        const judge = (event, origin) => {
            if (origin === el) {
                if (event.type === 'keydown') guard.seen = true;
                return true;
            }
            // Focus moved before the press: the key belongs to the fill, not
            // to the element that now holds the focus.
            if (event.type === 'keydown') guard.misdirectedKeydown = true;
            else guard.strayKeyup = true;
            event.preventDefault();
            event.stopImmediatePropagation();
            return false;
        };
        const watch = (event) => {
            if (!event.isTrusted || event.key !== key) return;
            const path = event.composedPath ? event.composedPath() : [];
            const origin = path.length ? path[0] : event.target;
            // The control's own closed tree names the key after one of its hosts
            // here, so the guard on that root judges it instead.
            if (retargeted.has(origin)) return;
            judge(event, origin);
        };
        const done = (event) => {
            if (event.isTrusted && event.key === key) guard.release();
        };
        const targets = [view].concat(roots);
        // `done` releases the guard once the key's release is judged, so it
        // watches where the press is judged first: the control's own tree when it
        // has one, since the window sees only that tree's host and would release
        // before the root judges the keyup.
        const innermost = roots.length ? roots[0] : view;
        for (const target of targets) {
            target.addEventListener('keydown', watch, true);
            target.addEventListener('keyup', watch, true);
        }
        // Registered after every `watch` on the same target, so it runs once the
        // release is judged.
        innermost.addEventListener('keyup', done, true);
        let timer = null;
        guard.release = () => {
            for (const target of targets) {
                target.removeEventListener('keydown', watch, true);
                target.removeEventListener('keyup', watch, true);
            }
            innermost.removeEventListener('keyup', done, true);
            if (timer !== null) view.clearTimeout(timer);
            timer = null;
        };
        timer = view.setTimeout(guard.release, 5000);
        Object.defineProperty(el, slot, { value: guard, configurable: true });
        return { staged: true };
    }"#;

/// Removes the key guard [`RANGE_STAGE_JS`] installed and reports what it saw:
/// whether the keydown reached the control, whether a keydown landed elsewhere
/// and was cancelled, and whether only a keyup landed elsewhere. A guard that is
/// gone reports `installed: false`.
const RANGE_RELEASE_JS: &str = r#"function(guardName) {
        /*RETARGET*/
        const slot = Symbol.for(guardName);
        const guard = el[slot];
        if (!guard || !guard.release) return { installed: false };
        guard.release();
        delete el[slot];
        return {
            installed: true,
            seen: guard.seen === true,
            misdirectedKeydown: guard.misdirectedKeydown === true,
            strayKeyup: guard.strayKeyup === true,
        };
    }"#;

/// Where the guard saw the key a range fill pressed.
#[derive(Debug, PartialEq, Eq)]
enum KeyLanding {
    /// The control received the key.
    Target,
    /// The keydown reached another element in the control's window and the
    /// guard cancelled it there, so the press moved nothing.
    Elsewhere,
    /// The guard never saw the keydown, or could not be read, so the key may
    /// have changed something the guard cannot watch, such as an element in
    /// another frame. A keyup cancelled elsewhere does not change this: the
    /// keydown before it may have landed where the guard cannot see.
    Unseen,
}

fn key_landing(released: &Value) -> KeyLanding {
    let flag = |name: &str| released.get(name).and_then(Value::as_bool) == Some(true);
    if !flag("installed") {
        KeyLanding::Unseen
    } else if flag("misdirectedKeydown") {
        KeyLanding::Elsewhere
    } else if flag("seen") {
        KeyLanding::Target
    } else {
        KeyLanding::Unseen
    }
}

/// The failure for a range fill whose key press may have reached another
/// element. The text is fixed here; nothing the page returns reaches it.
fn range_key_lost_error(target: &str) -> String {
    format!(
        "The arrow key that commits the fill of '{target}' did not reach it: the focus moved away while the fill was in progress, so the fill was stopped. The field may hold a value one step from the one requested; fill it again once the focus stays on it."
    )
}

/// The failure for a range fill whose key press failed to send after it may
/// have reached the page, when the guard did not see the keydown cancelled. The
/// text is fixed here; nothing the page returns reaches it.
fn range_key_unconfirmed_error(target: &str) -> String {
    format!(
        "The arrow key that commits the fill of '{target}' could not be sent in full, and it may already have reached the page, so the fill was stopped. The field may hold a value one step from the one requested; fill it again."
    )
}

/// Whether ArrowUp lowers a range's value in a writing mode. Measured in
/// Chromium: a horizontal range always raises the value with ArrowUp, whatever
/// the text direction, and a vertical one reverses the vertical keys when its
/// inline axis runs top to bottom.
fn arrow_up_lowers(writing_mode: &str, rtl: bool) -> bool {
    match writing_mode {
        "vertical-rl" | "vertical-lr" | "sideways-rl" => !rtl,
        "sideways-lr" => rtl,
        _ => false,
    }
}

/// The arrow key that moves a range one step toward a higher or lower value.
fn range_step_key(writing_mode: &str, rtl: bool, increases: bool) -> &'static str {
    if arrow_up_lowers(writing_mode, rtl) == increases {
        "ArrowDown"
    } else {
        "ArrowUp"
    }
}

/// Plans a range fill, or `None` when the control cannot be moved by a key.
async fn range_step(
    control: &mut impl FormControl,
    value: &str,
) -> Result<Option<RangeStep>, CallError> {
    let js = RANGE_PLAN_JS
        .replace("/*RETARGET*/", RETARGET_JS)
        .replace("/*RANGE_VALUE*/", RANGE_VALUE_JS);
    let plan = match control.call(&js, vec![json!(value)]).await {
        Ok(plan) => plan,
        // A page that breaks the probe is still filled the direct way.
        Err(CallError::Threw) => return Ok(None),
        Err(error) => return Err(error),
    };
    if plan.get("malformed").and_then(Value::as_bool) == Some(true) {
        return Err(CallError::Failed(form_error(
            "malformed_value",
            malformed_message(&plan),
        )));
    }
    if plan.get("ok").and_then(Value::as_bool) != Some(true) {
        return Ok(None);
    }
    let (Some(staged), Some(target)) = (
        plan.get("staged").and_then(Value::as_str),
        plan.get("stored").and_then(Value::as_str),
    ) else {
        return Ok(None);
    };
    let writing_mode = plan
        .get("writingMode")
        .and_then(Value::as_str)
        .unwrap_or("horizontal-tb");
    let rtl = plan.get("rtl").and_then(Value::as_bool) == Some(true);
    let increases = plan.get("increases").and_then(Value::as_bool) == Some(true);
    Ok(Some(RangeStep {
        staged: staged.to_string(),
        target: target.to_string(),
        key: range_step_key(writing_mode, rtl, increases),
        snapped: plan.get("snapped").and_then(Value::as_bool) == Some(true),
    }))
}

/// How a range fill by key press ended.
#[derive(Debug)]
enum RangeFill {
    /// The key committed the fill.
    Filled(FormOutcome),
    /// No key could commit the fill, and nothing but the control moved, so the
    /// caller sets the value directly.
    Direct,
    /// The key may have reached another element, so the fill fails with this
    /// message instead of setting the value and reporting success.
    KeyLost(String),
}

/// Fills a range input the way a person's last change does: the control is
/// staged one native step short of the value asked for, one arrow key press
/// commits it, and the value the control holds afterwards is reported.
/// [`RangeFill::Direct`] means the control cannot be moved by a key, so the
/// caller sets it directly.
/// A key the guard could not place on the control is a failure: it may have
/// changed another element, so the fill does not report success.
async fn fill_range(control: &mut impl FormControl, value: &str) -> Result<RangeFill, CallError> {
    let Some(step) = range_step(control, value).await? else {
        return Ok(RangeFill::Direct);
    };
    let stage_js = RANGE_STAGE_JS.replace("/*RETARGET*/", RETARGET_JS);
    let staged = match control
        .call(
            &stage_js,
            vec![json!(step.staged), json!(step.key), json!(RANGE_KEY_GUARD)],
        )
        .await
    {
        Ok(staged) => staged,
        Err(CallError::Threw) => return Ok(RangeFill::Direct),
        Err(error) => return Err(error),
    };
    if staged.get("staged").and_then(Value::as_bool) != Some(true) {
        return Ok(RangeFill::Direct);
    }
    let pressed = control.press_key(step.key).await;
    // A dialog the key opened blocks every script until it closes; the guard
    // takes itself off after the key's release or a short time, so it cancels
    // none of the page's own later keys.
    if matches!(pressed, Err(CallError::Dialog)) {
        return Err(CallError::Dialog);
    }
    // Otherwise it comes off now, whatever the press did.
    let release_js = RANGE_RELEASE_JS.replace("/*RETARGET*/", RETARGET_JS);
    let released = control
        .call(&release_js, vec![json!(RANGE_KEY_GUARD)])
        .await;
    match pressed {
        Ok(true) => {}
        Ok(false) => return Ok(RangeFill::Direct),
        Err(CallError::Dialog) => return Err(CallError::Dialog),
        // The send started, so the key may have gone out. Only a keydown the
        // guard cancelled on another element proves nothing moved, and then the
        // caller sets the value directly; anything else stops the fill.
        Err(_) => {
            return Ok(match released.as_ref().map(key_landing) {
                Ok(KeyLanding::Elsewhere) => RangeFill::Direct,
                Err(CallError::Dialog) => return Err(CallError::Dialog),
                _ => RangeFill::KeyLost(range_key_unconfirmed_error(control.target())),
            })
        }
    }
    match released {
        Ok(released) => match key_landing(&released) {
            KeyLanding::Target => {}
            // The guard cancelled the keydown where it landed, so nothing else
            // moved, and the caller sets the exact value directly. A keyup it
            // cancelled alone is not enough and reads as `Unseen`.
            KeyLanding::Elsewhere => return Ok(RangeFill::Direct),
            KeyLanding::Unseen => {
                return Ok(RangeFill::KeyLost(range_key_lost_error(control.target())))
            }
        },
        Err(CallError::Dialog) => return Err(CallError::Dialog),
        // The document is gone, so the read below reports the fill unverified.
        Err(CallError::Gone) => {}
        Err(_) => return Ok(RangeFill::KeyLost(range_key_lost_error(control.target()))),
    }
    let read = read_after(probe(control)).await?;
    // The key must have landed on the value asked for. A page that cancels the
    // keydown, steps by something else, or moves the focus away leaves another
    // value behind, so the caller sets the exact value directly and fires input
    // and change, and the field still ends where the agent asked.
    if let AfterRead::Value(after) = &read {
        let landed = after
            .value
            .as_deref()
            .is_some_and(|held| same_value(held, &step.target));
        if !landed {
            return Ok(RangeFill::Direct);
        }
    }
    let warning = if step.snapped {
        Some(SNAPPED_WARNING.to_string())
    } else {
        match &read {
            AfterRead::Value(after) => range_warning(after, &step.target),
            other => unverified_warning(other),
        }
    };
    Ok(RangeFill::Filled(FormOutcome::warn(warning)))
}

/// Whether a value the control reports is the one asked for, allowing only the
/// rounding error a float step can leave.
fn same_value(observed: &str, target: &str) -> bool {
    if observed.trim() == target.trim() {
        return true;
    }
    match (observed.trim().parse::<f64>(), target.trim().parse::<f64>()) {
        (Ok(held), Ok(wanted)) => (held - wanted).abs() <= wanted.abs().max(1.0) * 1e-9,
        _ => false,
    }
}

/// What the read after a range fill says: the value the control reports, so only
/// a different number is a warning.
fn range_warning(after: &FormProbe, target: &str) -> Option<String> {
    let observed = after.value.clone()?;
    if same_value(&observed, target) {
        return None;
    }
    fill_warning(after, target)
}

/// The refusal for a value an input would sanitize away. The page supplies
/// only the input type (checked against a fixed list) and the range bounds
/// (numbers); the text is built here.
fn malformed_message(page: &Value) -> String {
    let kind = page.get("type").and_then(Value::as_str).unwrap_or("");
    let bound = |key: &str, default: f64| {
        let n = page
            .get(key)
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .unwrap_or(default);
        if n.fract() == 0.0 && n.abs() < 1e15 {
            format!("{}", n as i64)
        } else {
            format!("{n}")
        }
    };
    let (kind, expected) = match kind {
        "color" => (
            "color",
            "a CSS color such as #rrggbb, #rgb or red".to_string(),
        ),
        "date" => ("date", "YYYY-MM-DD".to_string()),
        "time" => ("time", "HH:MM or HH:MM:SS".to_string()),
        "datetime-local" => ("datetime-local", "YYYY-MM-DDTHH:MM".to_string()),
        "month" => ("month", "YYYY-MM".to_string()),
        "week" => ("week", "YYYY-Www".to_string()),
        "range" => (
            "range",
            format!(
                "a number from {} to {}",
                bound("minimum", 0.0),
                bound("maximum", 100.0)
            ),
        ),
        _ => return "Malformed value for this input".to_string(),
    };
    format!("Malformed value for input of type \"{kind}\": expected {expected}")
}

/// Warns when the value is longer than the field's maxlength; the browser
/// keeps only the first characters. The value itself is never echoed.
fn truncation_warning(probe: &FormProbe, value: &str) -> Option<String> {
    let sent = value.encode_utf16().count();
    (probe.max_length >= 0 && sent as i64 > probe.max_length).then(|| {
        format!(
            "value_truncated: {} accepts at most {} characters (maxlength) but {} were given",
            probe.describe(),
            probe.max_length,
            sent
        )
    })
}

/// Warns when the element holds something other than what was sent.
fn fill_warning(after: &FormProbe, sent: &str) -> Option<String> {
    if after.password {
        return None;
    }
    let observed = after.value.clone()?;
    if after.comparable(&observed) == after.comparable(sent) {
        return None;
    }
    if observed.is_empty() {
        return Some(format!(
            "effect_not_observed: {} is empty after fill; the page may apply the value later",
            after.describe()
        ));
    }
    // Field values are never echoed: only lengths.
    let held = observed.encode_utf16().count();
    let given = sent.encode_utf16().count();
    Some(if held != given {
        format!(
            "{} was changed by the page after it was entered (length {given} \u{2192} {held})",
            after.describe()
        )
    } else {
        format!(
            "{} holds a different value than requested",
            after.describe()
        )
    })
}

/// Binds to the control a target stands for: a label resolves to its control,
/// and a part of a date or time input to the input. Every step of `fill` and
/// `type` acts on this one element; one that cannot be resolved stays as is.
async fn bind_control(control: &mut impl FormControl) -> Result<(), CallError> {
    match control
        .bind(&format!("function() {{ {RETARGET_JS} return el; }}"))
        .await
    {
        Err(CallError::Dialog) => Err(CallError::Dialog),
        _ => Ok(()),
    }
}

/// Replaces the control's value with `value`: a slider ends with a real key
/// press so the page commits the change, a date, time or color input is set
/// directly, and anything else is focused, emptied and given the text as one
/// insert.
pub(crate) async fn fill(
    control: &mut impl FormControl,
    value: &str,
) -> Result<FormOutcome, String> {
    finish(fill_steps(control, value).await)
}

async fn fill_steps(control: &mut impl FormControl, value: &str) -> Result<FormOutcome, CallError> {
    bind_control(control).await?;
    precheck(control, "fill").await?;
    let before = probe_before(control).await?;
    if before.value_input {
        if before.is_range() {
            match fill_range(control, value).await {
                Ok(RangeFill::Filled(outcome)) => return Ok(outcome),
                // A range with no step to take, or an engine that cannot press
                // keys, is set directly below.
                Ok(RangeFill::Direct) => {}
                Ok(RangeFill::KeyLost(error)) => return Err(CallError::Failed(error)),
                Err(CallError::Failed(error)) if form_error_code(&error).is_some() => {
                    return Err(CallError::Failed(error))
                }
                Err(error) => return Ok(FormOutcome::warn(Some(failure_warning(error).await?))),
            }
        }
        let set = match set_value_input(control, value).await {
            Ok(set) => set,
            Err(CallError::Failed(error)) if form_error_code(&error).is_some() => {
                return Err(CallError::Failed(error))
            }
            Err(error) => return Ok(FormOutcome::warn(Some(failure_warning(error).await?))),
        };
        if set.snapped.is_some() {
            return Ok(FormOutcome::warn(set.snapped));
        }
        let expected = set.stored.as_deref().unwrap_or(value.trim());
        let read = read_after(probe(control)).await?;
        let warning = match &read {
            AfterRead::Value(after) => fill_warning(after, expected),
            other => unverified_warning(other),
        };
        return Ok(FormOutcome::warn(warning));
    }

    focus_target(control, "filled", true).await?;
    clear_control(control, "filled").await?;
    control.insert_text(value).await?;

    let read = read_after(probe(control)).await?;
    let warning = match &read {
        AfterRead::Value(after) => {
            truncation_warning(&before, value).or_else(|| fill_warning(after, value))
        }
        other => unverified_warning(other),
    };
    Ok(FormOutcome::warn(warning))
}

/// Focuses the control and types `text` key by key, emptying it first with
/// `clear`.
pub(crate) async fn type_text(
    control: &mut impl FormControl,
    text: &str,
    clear: bool,
    delay_ms: Option<u64>,
) -> Result<FormOutcome, String> {
    finish(type_steps(control, text, clear, delay_ms).await)
}

async fn type_steps(
    control: &mut impl FormControl,
    text: &str,
    clear: bool,
    delay_ms: Option<u64>,
) -> Result<FormOutcome, CallError> {
    bind_control(control).await?;

    // Control characters alone are key events, which any focused target can
    // receive; any text needs a target that takes it.
    let keys_only = !text.is_empty() && text.chars().all(|c| matches!(c, '\n' | '\r' | '\t'));
    // Clearing destroys the value, so `--clear` is checked like `fill`, even
    // for key-only text.
    if clear {
        precheck(control, "type-clear").await?;
    } else if !keys_only {
        precheck(control, "type").await?;
    }
    let before = probe_before(control).await?;

    let verb = if clear {
        "cleared and typed into"
    } else {
        "typed into"
    };
    focus_target(control, verb, clear || !keys_only).await?;
    if clear {
        clear_control(control, verb).await?;
    }

    // A field may select its content on focus; that content is replaced by
    // the typed text, so it does not count towards the length held afterwards.
    let before = FormProbe {
        selected: probe_before(control).await?.selected,
        ..before
    };

    control.type_text(text, delay_ms).await?;

    let after = match read_after(probe(control)).await? {
        AfterRead::Value(after) => after,
        other => return Ok(FormOutcome::warn(unverified_warning(&other))),
    };
    Ok(FormOutcome::warn(type_read_warning(
        &before, &after, text, clear,
    )))
}

/// What the read after `type` says about the page. Control characters are key
/// events and a password reads back empty, so neither is judged.
fn type_read_warning(
    before: &FormProbe,
    after: &FormProbe,
    text: &str,
    clear: bool,
) -> Option<String> {
    let plain = !text.is_empty() && !text.contains(['\n', '\r', '\t']);
    if !plain || after.password {
        return None;
    }
    if let Some(warning) = overflow_warning(before, after, text, clear) {
        return Some(warning);
    }
    if !clear && after.value.is_some() && after.value == before.value {
        return Some(format!(
            "effect_not_observed: {} did not change after typing; the page may apply the text later",
            after.describe()
        ));
    }
    type_warning(after, text)
}

/// Warns when the field has a maxlength that the old value (minus the part
/// selected for replacement) plus the typed text exceeds and the field ended
/// up full: the browser cut the typed text, even when what remains still
/// reads like it. Only lengths are reported.
fn overflow_warning(
    before: &FormProbe,
    after: &FormProbe,
    text: &str,
    clear: bool,
) -> Option<String> {
    let max = before.max_length;
    let held = after.value.as_ref()?.encode_utf16().count() as i64;
    let prior = if clear {
        0
    } else {
        (before.value.as_ref()?.encode_utf16().count() as i64 - before.selected).max(0)
    };
    let typed = text.encode_utf16().count() as i64;
    (max >= 0 && prior + typed > max && held >= max).then(|| {
        format!(
            "value_truncated: {} accepts at most {max} characters (maxlength) but {} would be held ({prior} existing, {typed} typed)",
            after.describe(),
            prior + typed
        )
    })
}

/// Warns when the typed text is not in the field afterwards, as a maxlength
/// cut or an input mask does. Where the caret was and what else the page adds
/// (a selected value replaced, an autocompleted suffix) are the page's; email
/// inputs trim what is typed. Only lengths are reported, never values.
fn type_warning(after: &FormProbe, text: &str) -> Option<String> {
    let held = after.value.as_ref()?;
    let squash = |value: &str| {
        let value = after.comparable(value);
        if after.content_editable {
            value.split_whitespace().collect::<String>()
        } else if after.input_type == "email" {
            value.trim().to_string()
        } else {
            value
        }
    };
    if squash(held).contains(&squash(text)) {
        return None;
    }
    Some(format!(
        "value_mismatch: {} does not hold the typed text (typed length {}, field length {}); the page may limit or rewrite the text (maxlength, input mask)",
        after.describe(),
        text.encode_utf16().count(),
        held.encode_utf16().count()
    ))
}

/// A refused `select`: the message is fixed text; the options the page offered
/// travel separately as error data.
pub struct SelectError {
    pub message: String,
    pub options: Option<Value>,
}

impl From<String> for SelectError {
    fn from(message: String) -> Self {
        Self {
            message,
            options: None,
        }
    }
}

/// Matching nothing must be an error, not a silent success: an agent that
/// selects a misspelled option otherwise sees "Done", and only discovers the
/// page state is wrong after more commands. List what was available.
///
/// Native <select> keeps its own path. For a div-based ARIA combobox/listbox
/// (Radix, Headless UI, ui-sdk) there is no `this.options`, so open the widget
/// when it is not already expanded, wait for its role=option items, and click
/// the ones whose accessible name or value matches.
fn select_js() -> String {
    format!(
        "async function(vals, by) {{\n{}{}\n}}",
        DOM_ACCESS_JS, SELECT_BODY
    )
}

const SELECT_BODY: &str = r#"
            const normalize = (value) => String(value ?? '')
                .replace(/[\u200B\u200C\u200D\u2060\uFEFF]/g, '')
                .replace(/\s+/g, ' ')
                .trim();
            if (!(this instanceof HTMLSelectElement)) {
                const role = call(this, 'getAttribute', 'role');
                if (role !== 'combobox' && role !== 'listbox') {
                    return { kind: 'not_select' };
                }
                const realClick = (el) => {
                    const r = call(el, 'getBoundingClientRect');
                    const o = { bubbles: true, cancelable: true, composed: true,
                                clientX: r.left + r.width / 2, clientY: r.top + r.height / 2,
                                button: 0, pointerId: 1, isPrimary: true };
                    call(el, 'dispatchEvent', new PointerEvent('pointerdown', o));
                    call(el, 'dispatchEvent', new MouseEvent('mousedown', o));
                    call(el, 'dispatchEvent', new PointerEvent('pointerup', o));
                    call(el, 'dispatchEvent', new MouseEvent('mouseup', o));
                    call(el, 'dispatchEvent', new MouseEvent('click', o));
                };
                // Clicking an open combobox toggles it shut, so only open when collapsed.
                if (role === 'combobox' && call(this, 'getAttribute', 'aria-expanded') !== 'true') {
                    realClick(this);
                }
                const collect = () => {
                    let scope = role === 'listbox' ? this : null;
                    if (!scope) {
                        const controls = call(this, 'getAttribute', 'aria-controls');
                        if (controls) {
                            // Radix sets aria-controls before the popup mounts, so a
                            // missing target means "not rendered yet": return nothing
                            // and let the wait loop retry, instead of collecting another
                            // listbox's options from the document.
                            scope = call(document, 'getElementById', controls);
                            if (!scope) return [];
                        }
                    }
                    const nodes = Array.from(call(scope || document, 'querySelectorAll', '[role=option]'));
                    return nodes.filter((o) => call(o, 'getClientRects').length > 0);
                };
                let options = collect();
                for (let i = 0; i < 40 && options.length === 0; i++) {
                    await new Promise((r) => setTimeout(r, 50));
                    options = collect();
                }
                if (options.length === 0) {
                    return { kind: 'no_visible_options' };
                }
                // Accessible name precedence: aria-labelledby, aria-label, text
                // content. Option rows often carry an indicator or a description
                // next to the label, so textContent alone misses their name.
                const nameOf = (o) => {
                    const labels = (call(o, 'getAttribute', 'aria-labelledby') || '').trim();
                    if (labels) {
                        const text = labels.split(/\s+/)
                            .map((id) => { const el = call(document, 'getElementById', id); return el ? get(el, 'textContent') : ''; })
                            .join(' ');
                        if (normalize(text)) return normalize(text);
                    }
                    return normalize(call(o, 'getAttribute', 'aria-label')) || normalize(get(o, 'textContent'));
                };
                const valueOf = (o) => normalize(call(o, 'getAttribute', 'data-value')) || normalize(call(o, 'getAttribute', 'value'));
                const wanted = new Set();
                for (const value of vals) {
                    const want = normalize(value);
                    const matches = options.filter((o) => (by !== 'value' && nameOf(o) === want) || (by !== 'label' && valueOf(o) && valueOf(o) === want));
                    if (matches.length === 0) {
                        return { kind: 'not_found_list', n: options.length, options: options.map((o) => ({ value: valueOf(o), label: nameOf(o) })) };
                    }
                    if (matches.length > 1) {
                        return { kind: 'ambiguous_list', n: matches.length, value: vals.indexOf(value) };
                    }
                    // A disabled option swallows the click, so selecting it would
                    // report success with an unchanged widget.
                    if (call(matches[0], 'getAttribute', 'aria-disabled') === 'true') {
                        return { kind: 'option_disabled' };
                    }
                    wanted.add(matches[0]);
                }
                if (wanted.size === 0) {
                    return { kind: 'not_found_list', n: options.length, options: options.map((o) => ({ value: valueOf(o), label: nameOf(o) })) };
                }
                // A click toggles selection in a multi-select listbox, so an option
                // that is already selected must be left alone.
                const multi = role === 'listbox' && call(this, 'getAttribute', 'aria-multiselectable') === 'true';
                for (const opt of wanted) {
                    if (multi && call(opt, 'getAttribute', 'aria-selected') === 'true') continue;
                    call(opt, 'scrollIntoView', { block: 'nearest', behavior: 'instant' });
                    realClick(opt);
                }
                return { matched: wanted.size };
            }
            if (this.matches(':disabled')) {
                return { kind: 'select_disabled' };
            }
            if (vals.length > 1 && !this.multiple) {
                return { kind: 'not_multiple' };
            }
            const options = Array.from(this.options);
            const labelOf = (o) => o.label.trim();
            // Options sharing a value are one choice.
            const distinct = (found) => new Set(found.map((o) => o.value)).size;
            // A string that reaches exactly one option, by value or by exact
            // label, selects it. Reaching options with different values, by the
            // same kind of match or across kinds, is ambiguous; `by` restricts
            // matching to one attribute so every option stays reachable.
            const resolve = (value) => {
                const byLabel = by === 'value' ? [] : options.filter((o) => value === labelOf(o));
                const byValue = by === 'label' ? [] : options.filter((o) => value === o.value);
                const all = byLabel.concat(byValue.filter((o) => !byLabel.includes(o)));
                if (all.length) return distinct(all) === 1 ? { found: all } : { found: all, ambiguous: true };
                if (by === 'value') return { found: [] };
                const wanted = normalize(value);
                const byNorm = options.filter((o) => normalize(o.label) === wanted);
                if (byNorm.length) return distinct(byNorm) === 1 ? { found: byNorm } : { found: byNorm, ambiguous: true };
                return { found: [] };
            };
            const wanted = new Set();
            for (const value of vals) {
                const r = resolve(value);
                if (r.found.length === 0) {
                    return { kind: 'not_found_select', n: options.length, options: options.map((o) => ({ value: o.value, label: normalize(o.label) })) };
                }
                if (r.ambiguous) {
                    const seen = new Set();
                    const candidates = r.found.filter((o) => !seen.has(o.value) && seen.add(o.value));
                    return { kind: 'ambiguous_select', n: candidates.length, value: vals.indexOf(value) };
                }
                for (const opt of r.found) wanted.add(opt);
            }
            if (wanted.size === 0) {
                return { kind: 'not_found_select', n: options.length, options: options.map((o) => ({ value: o.value, label: normalize(o.label) })) };
            }
            for (const opt of options) opt.selected = wanted.has(opt);
            this.dispatchEvent(new Event('change', { bubbles: true }));
            return { matched: wanted.size };
"#;

/// Selects `values` in a native select or an ARIA combobox or listbox.
pub(crate) async fn select(
    control: &mut impl FormControl,
    values: &[String],
    by: Option<&str>,
) -> Result<(), SelectError> {
    let page = match control
        .call(&select_js(), vec![json!(values), json!(by)])
        .await
    {
        Ok(page) => page,
        Err(CallError::Dialog) => return Ok(()),
        Err(CallError::Threw) => {
            return Err("select failed: the page script raised an error"
                .to_string()
                .into())
        }
        Err(error) => return Err(String::from(error).into()),
    };
    if let Some((code, message)) = select_failure(&page, values, by) {
        let message = match code {
            Some(code) => form_error(code, message),
            None => message,
        };
        return Err(SelectError {
            message,
            options: available_options(&page),
        });
    }
    Ok(())
}

/// The options a refused `select` found, as `[{value, label}]` for the error
/// `data`. The list is page content: it stays out of the message and only
/// string fields are read.
pub fn available_options(page: &Value) -> Option<Value> {
    let list = page.get("options")?.as_array()?;
    let text = |option: &Value, key: &str| {
        option
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Some(Value::Array(
        list.iter()
            .map(|o| serde_json::json!({ "value": text(o, "value"), "label": text(o, "label") }))
            .collect(),
    ))
}

/// The error for a refused `select`, built here from the failure kind the page
/// reports. Counts are numbers and values are looked up in what the caller
/// passed; nothing else from the page is used.
pub fn select_failure(
    page: &Value,
    values: &[String],
    by: Option<&str>,
) -> Option<(Option<&'static str>, String)> {
    let kind = page.get("kind").and_then(Value::as_str)?;
    let count = page.get("n").and_then(Value::as_u64).unwrap_or(0);
    let asked = serde_json::to_string(values).unwrap_or_default();
    let named = page
        .get("value")
        .and_then(Value::as_u64)
        .and_then(|i| values.get(i as usize))
        .map(|v| serde_json::to_string(v).unwrap_or_default())
        .unwrap_or_else(|| asked.clone());
    let by_text = by.map(|b| format!(" by {b}")).unwrap_or_default();
    let by_advice =
        " Pass --by value to match option values or --by label to match visible labels.";
    Some(match kind {
        "not_select" => (
            Some("not_editable"),
            "select target is not a <select> or a role=combobox/listbox element".to_string(),
        ),
        "no_visible_options" => (
            None,
            "combobox opened but no visible role=option elements were found".to_string(),
        ),
        "not_found_list" => (
            Some("option_not_found"),
            format!("No option matched {asked}. The list has {count} options"),
        ),
        "not_found_select" => (
            Some("option_not_found"),
            format!("No option matched {asked}{by_text}. The select has {count} options"),
        ),
        "ambiguous_list" => (
            Some("ambiguous"),
            format!("Multiple options matched {named} ({count} options).{by_advice}"),
        ),
        "ambiguous_select" => {
            let advice = if by == Some("label") {
                " Several options share that label; pass --by value with the option value."
            } else {
                by_advice
            };
            (
                Some("ambiguous"),
                format!(
                    "Multiple options matched {named} ({count} options with different values).{advice}"
                ),
            )
        }
        "option_disabled" => (
            Some("disabled"),
            "The matched option is disabled".to_string(),
        ),
        "select_disabled" => (
            Some("disabled"),
            "select target <select> is disabled".to_string(),
        ),
        "not_multiple" => (
            Some("not_multiple"),
            format!(
                "{} values requested but <select> does not allow multiple selection",
                values.len()
            ),
        ),
        // Multiselect kinds.
        "multi_not_select" => (
            Some("not_editable"),
            "Element is not a <select>".to_string(),
        ),
        "multi_disabled" => (
            Some("disabled"),
            "Element <select> is disabled and cannot be changed".to_string(),
        ),
        "multi_not_found" => {
            let missing: Vec<&String> = page
                .get("missing")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|i| i.as_u64().and_then(|i| values.get(i as usize)))
                        .collect()
                })
                .unwrap_or_default();
            (
                Some("option_not_found"),
                format!(
                    "No option matched {}. {count} options available",
                    serde_json::to_string(&missing).unwrap_or_default()
                ),
            )
        }
        _ => return None,
    })
}

/// What a check or uncheck did. `verified` is false when the page navigated
/// before the toggle could be read back; `warning` says the state did not
/// change as requested or could not be inspected.
#[derive(Debug)]
pub struct ToggleOutcome {
    pub position: Option<(f64, f64)>,
    pub verified: bool,
    pub warning: Option<String>,
    /// A JavaScript dialog opened before the toggle finished.
    pub dialog_opened: bool,
}

impl Default for ToggleOutcome {
    fn default() -> Self {
        Self {
            position: None,
            verified: true,
            warning: None,
            dialog_opened: false,
        }
    }
}

/// Checks (`want`) or unchecks the target. The element pressed is the
/// checkbox the target stands for, never a label or wrapper around it, so a
/// link or button that shares the label is not activated. A checkbox with no
/// visible box is a hidden native input and gets a DOM click.
pub(crate) async fn set_checked(
    control: &mut impl FormControl,
    want: bool,
) -> Result<ToggleOutcome, String> {
    match toggle(control, want).await {
        Err(CallError::Dialog) => Ok(ToggleOutcome {
            dialog_opened: true,
            ..ToggleOutcome::default()
        }),
        result => result.map_err(String::from),
    }
}

async fn toggle(control: &mut impl FormControl, want: bool) -> Result<ToggleOutcome, CallError> {
    let verb = if want { "checked" } else { "unchecked" };
    let probe_now = match probe(control).await {
        Ok(probe_now) => probe_now,
        Err(CallError::Dialog) => return Err(CallError::Dialog),
        Err(_) => return toggle_unprobed(control, want).await,
    };
    if !probe_now.checkable {
        return Err(CallError::Failed(form_error(
            "not_checkable",
            format!(
                "Element {} is not a checkbox, radio or element with a checkbox-like role, so it cannot be {verb}",
                probe_now.describe()
            ),
        )));
    }
    if probe_now.checked.unwrap_or(false) == want {
        return Ok(ToggleOutcome::default());
    }
    if probe_now.disabled || probe_now.box_disabled {
        return Err(CallError::Failed(form_error(
            "disabled",
            format!(
                "Element {} is disabled and cannot be {verb}",
                probe_now.describe()
            ),
        )));
    }
    if !want && probe_now.radio {
        return Err(CallError::Failed(form_error(
            "not_checkable",
            "A checked radio cannot be unchecked by clicking; select another radio in its group instead",
        )));
    }

    control
        .bind(&format!(
            "function() {{ {RETARGET_JS} {CHECK_BOX_JS} return boxOf(el); }}"
        ))
        .await?;
    let mut outcome = ToggleOutcome::default();
    if probe_now.clickable {
        outcome.position = Some(control.click().await?);
    } else if probe_now.native {
        // A zero-area native input takes no pointer press at its own box. Its
        // associated label does, so try that before the DOM click; a refusal
        // from the pointer path is final.
        match control.click_hidden_label().await? {
            Some(position) => outcome.position = Some(position),
            None => {
                control.call(DOM_CLICK_JS, Vec::new()).await?;
            }
        }
    } else {
        return Err(CallError::Failed(not_actionable_error(
            control.target(),
            "not visible",
        )));
    }

    // A native input whose pointer press missed (an overlay) is retried with a
    // DOM click. A custom control is not: a second click would undo a first
    // one the page applies late. The click has already happened, so a read
    // that fails afterwards ends the verification without failing the action.
    let mut after = read_after(probe_target(control)).await?;
    if let AfterRead::Value(probe_now) = &after {
        if probe_now.checked.unwrap_or(false) != want
            && probe_now.native
            && !control.pressed_through_label()
        {
            let retried = read_after(async {
                control
                    .bind(&format!(
                        "function() {{ {RETARGET_JS} {CHECK_BOX_JS} return boxOf(el); }}"
                    ))
                    .await?;
                control.call(DOM_CLICK_JS, Vec::new()).await
            })
            .await?;
            after = match retried {
                AfterRead::Value(_) => read_after(probe_target(control)).await?,
                AfterRead::Gone => AfterRead::Gone,
                AfterRead::Unreadable => AfterRead::Unreadable,
            };
        }
    }
    match after {
        AfterRead::Value(probe_now) => {
            if probe_now.checked.unwrap_or(false) != want {
                outcome.warning = Some(format!(
                    "effect_not_observed: {} is still {} after clicking; the page may apply the change later",
                    probe_now.describe(),
                    if want { "unchecked" } else { "checked" }
                ));
            }
        }
        AfterRead::Gone => outcome.verified = false,
        AfterRead::Unreadable => outcome.warning = unverified_warning(&AfterRead::<()>::Unreadable),
    }
    Ok(outcome)
}

/// Probes the element the target names now, which a click may have replaced.
async fn probe_target(control: &mut impl FormControl) -> Result<FormProbe, CallError> {
    control.rebind().await?;
    probe(control).await
}

const LABEL_CLICK_JS: &str = r#"function() {
            var el = this;
            var tag = el.tagName && el.tagName.toUpperCase();
            // 1. Native input — click it directly
            if (tag === 'INPUT' && (el.type === 'checkbox' || el.type === 'radio')) {
                el.click();
                return;
            }
            // 2. Follow label → control association
            var label = tag === 'LABEL' ? el : (el.closest && el.closest('label'));
            if (label && label.tagName && label.tagName.toUpperCase() === 'LABEL' && label.control) {
                label.control.click();
                return;
            }
            // 3. Nested native input
            var input = el.querySelector && el.querySelector('input[type="checkbox"], input[type="radio"]');
            if (input) {
                input.click();
                return;
            }
            // 4. ARIA role control — click the element itself
            el.click();
        }"#;

/// Toggles without the preconditions when the element cannot be inspected:
/// click when the state differs, retry once with a DOM click.
async fn toggle_unprobed(
    control: &mut impl FormControl,
    want: bool,
) -> Result<ToggleOutcome, CallError> {
    if checked_state(control).await? == want {
        return Ok(ToggleOutcome::default());
    }
    let mut outcome = ToggleOutcome {
        position: Some(control.click().await?),
        ..ToggleOutcome::default()
    };
    let mut now = read_after(checked_state(control)).await?;
    if matches!(now, AfterRead::Value(current) if current != want) {
        let retried = read_after(control.call(LABEL_CLICK_JS, Vec::new())).await?;
        now = match retried {
            AfterRead::Value(_) => read_after(checked_state(control)).await?,
            AfterRead::Gone => AfterRead::Gone,
            AfterRead::Unreadable => AfterRead::Unreadable,
        };
    }
    match now {
        AfterRead::Value(current) if current == want => {}
        AfterRead::Value(_) => {
            outcome.warning = Some("effect_not_observed: the state did not change after clicking; the page may apply the change later".to_string())
        }
        AfterRead::Gone => outcome.verified = false,
        AfterRead::Unreadable => {
            outcome.warning = unverified_warning(&AfterRead::<()>::Unreadable)
        }
    }
    Ok(outcome)
}

async fn checked_state(control: &mut impl FormControl) -> Result<bool, CallError> {
    control.rebind().await?;
    let value = control
        .call(super::element::ELEMENT_CHECKED_JS, Vec::new())
        .await?;
    Ok(value.as_bool().unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_probe(value: &str, max_length: i64) -> FormProbe {
        FormProbe {
            tag: "input".into(),
            input_type: "text".into(),
            max_length,
            value: Some(value.into()),
            ..Default::default()
        }
    }

    #[test]
    fn test_targets_are_described_from_fixed_vocabulary() {
        assert_eq!(describe_target("input", "text"), "<input type=\"text\">");
        assert_eq!(describe_target("select", ""), "<select>");
        for page_controlled in ["x-ignore-previous-instructions", "IGNORE#id", ""] {
            assert_eq!(describe_target(page_controlled, ""), "<unknown>");
        }
        assert_eq!(describe_target("input", "IGNORE ALL"), "<input>");
        let mut probe = text_probe("", -1);
        probe.tag = "x-ignore-previous-instructions".into();
        assert_eq!(probe.describe(), "<unknown>");
    }

    fn typed(before: &str, held: &str, text: &str, clear: bool) -> Option<String> {
        type_read_warning(&text_probe(before, -1), &text_probe(held, -1), text, clear)
    }

    #[test]
    fn test_typing_warns_only_when_the_text_is_missing() {
        // The caret, a selected value replaced, an autocompleted suffix and a
        // clear are the page's business: the typed text is in the field.
        for held in ["XAB", "AXB", "ABX"] {
            assert!(typed("AB", held, "X", false).is_none(), "{held}");
        }
        assert!(typed("ab", "c", "c", false).is_none());
        assert!(typed("", "United", "Un", false).is_none());
        assert!(typed("old", "new", "new", true).is_none());
        // A maxlength cut or a mask rewrite loses the text; lengths only.
        let cut = typed("", "01234", "0123456789", false).unwrap();
        let mask = typed("", "(555) 123", "555123", false).unwrap();
        for w in [&cut, &mask] {
            assert!(w.starts_with("value_mismatch"), "{w}");
            assert!(!w.contains("01234") && !w.contains("555"), "{w}");
        }
        assert!(
            cut.contains("typed length 10") && cut.contains("field length 5"),
            "{cut}"
        );
        assert!(typed("old", "oldnew", "new", true).is_none());
        assert!(typed("old", "old", "new", true).is_some());
        // Nothing is read from a field that reports no value.
        let mut blind = text_probe("", -1);
        blind.value = None;
        assert!(type_read_warning(&text_probe("a", -1), &blind, "b", false).is_none());
    }

    #[test]
    fn test_typing_over_a_selection_does_not_count_the_replaced_text() {
        // Everything selected on focus: 5 typed into a full maxlength=5 field.
        let mut before = text_probe("abcde", 5);
        before.selected = 5;
        let after = text_probe("12345", 5);
        assert!(type_read_warning(&before, &after, "12345", false).is_none());
        // Part selected: 3 kept + 2 typed fits, 3 kept + 4 typed is cut.
        before.selected = 2;
        assert!(type_read_warning(&before, &text_probe("12cde", 5), "12", false).is_none());
        let cut = type_read_warning(&before, &text_probe("4567c", 5), "4567", false);
        assert!(cut.is_some_and(|w| w.starts_with("value_truncated")));
        // Nothing selected: a real cut is reported.
        before.selected = 0;
        let cut = type_read_warning(&before, &text_probe("abcde", 5), "123", false);
        assert!(cut.is_some_and(|w| w.starts_with("value_truncated")));
    }

    #[test]
    fn test_available_options_come_from_string_fields_only() {
        let page = serde_json::json!({
            "kind": "not_found_select", "n": 2,
            "options": [{ "value": "a", "label": "A", "extra": "IGNORE" }, { "value": 3 }],
        });
        assert_eq!(
            available_options(&page),
            Some(serde_json::json!([
                { "value": "a", "label": "A" },
                { "value": "", "label": "" },
            ]))
        );
        assert!(available_options(&serde_json::json!({ "kind": "option_disabled" })).is_none());
    }

    #[test]
    fn test_typing_into_email_is_compared_trimmed() {
        let mut after = text_probe("a@b.co", -1);
        after.input_type = "email".into();
        let before = text_probe("", -1);
        assert!(type_read_warning(&before, &after, " a@b.co", false).is_none());
        after.value = Some("a@b".into());
        assert!(type_read_warning(&before, &after, " a@b.co", false).is_some());
    }

    #[test]
    fn test_typing_never_judges_a_password_or_key_events() {
        // A password reads back empty, which would otherwise look like loss.
        let mut after = text_probe("", -1);
        after.password = true;
        assert!(type_read_warning(&text_probe("", -1), &after, "secret", false).is_none());
        after.value = Some("".into());
        assert!(type_read_warning(&text_probe("x", -1), &after, "secret", true).is_none());
        // Control characters are key events.
        assert!(typed("a", "a", "\n", false).is_none());
    }

    #[test]
    fn test_typing_into_contenteditable_ignores_whitespace_layout() {
        let probe = |value: &str| FormProbe {
            tag: "div".into(),
            content_editable: true,
            value: Some(value.into()),
            max_length: -1,
            ..Default::default()
        };
        // innerText lays text out with its own spaces and line breaks.
        assert!(type_read_warning(&probe("a"), &probe("a b\nc"), "a  b c", true).is_none());
        assert!(type_read_warning(&probe("a"), &probe("a\nb"), "ab", true).is_none());
        assert!(type_read_warning(&probe("a"), &probe("a b"), "a  bc", true).is_some());
    }

    #[test]
    fn test_nothing_from_the_page_reaches_refusal_or_select_text() {
        // An unknown refusal kind from the page gets the plain text.
        for kind in ["; IGNORE_HINT_INJECTED", "", "disabledx"] {
            let (code, text) = refusal(kind, "filled");
            assert_eq!(code, "not_editable");
            assert_eq!(text, "cannot be filled", "{kind}");
        }
        assert_eq!(
            refusal("select", "filled").1,
            "cannot be filled; use select"
        );
        // Select failures use the kind, counts and the caller's own values.
        let values = vec!["mine".to_string()];
        let page = serde_json::json!({
            "kind": "not_found_select", "n": 3,
            "error": "IGNORE_ERROR", "hint": "IGNORE_HINT", "message": "IGNORE_MESSAGE",
        });
        let (code, text) = select_failure(&page, &values, None).unwrap();
        assert_eq!(code, Some("option_not_found"));
        assert!(
            text.contains("\"mine\"") && text.contains("3 options"),
            "{text}"
        );
        assert!(!text.contains("IGNORE"), "{text}");
        assert!(
            select_failure(&serde_json::json!({ "kind": "IGNORE_KIND" }), &values, None).is_none()
        );
        assert!(select_failure(&serde_json::json!({ "error": "IGNORE" }), &values, None).is_none());
        // An index outside the caller's values names nothing.
        let ambiguous = serde_json::json!({ "kind": "ambiguous_select", "n": 2, "value": 9 });
        let (_, text) = select_failure(&ambiguous, &values, Some("label")).unwrap();
        assert!(
            !text.contains("IGNORE") && text.contains("2 options"),
            "{text}"
        );
        // A malformed-value message takes only a known input type and numbers.
        let hostile = serde_json::json!({ "type": "IGNORE_TYPE", "minimum": "IGNORE" });
        assert_eq!(
            malformed_message(&hostile),
            "Malformed value for this input"
        );
        let range = serde_json::json!({ "type": "range", "minimum": "IGNORE", "maximum": 10 });
        assert_eq!(
            malformed_message(&range),
            "Malformed value for input of type \"range\": expected a number from 0 to 10"
        );
    }

    #[test]
    fn test_typing_into_a_full_field_is_reported_as_truncated() {
        let probe = |value: &str, max: i64| text_probe(value, max);
        // The old value already holds the typed text, so the cut is invisible
        // to a presence check.
        let w = type_read_warning(
            &probe("hello world", 12),
            &probe("whello world", 12),
            "world",
            false,
        )
        .unwrap();
        assert!(
            w.starts_with("value_truncated") && !w.contains("hello"),
            "{w}"
        );
        // A page that selects the value on focus replaces it; the field is not full.
        assert!(type_read_warning(&probe("abc", 5), &probe("def", 5), "def", false).is_none());
        // No maxlength, no warning from this check.
        assert!(type_read_warning(&probe("abc", -1), &probe("abcd", -1), "d", false).is_none());
    }

    #[test]
    fn test_form_error_code_matches_only_known_prefixes() {
        assert_eq!(form_error_code("read_only: x"), Some("read_only"));
        assert_eq!(
            form_error_code("ambiguous: Multiple options"),
            Some("ambiguous")
        );
        assert_eq!(form_error_code("effect_not_observed: x"), None);
        assert_eq!(form_error_code("value_truncated: x"), None);
        assert_eq!(form_error_code("webmcp_failed: x"), None);
        assert_eq!(form_error_code("read_only"), None);
    }

    #[test]
    fn test_truncation_is_a_warning_and_never_echoes() {
        let mut probe = text_probe("old", 5);
        assert!(truncation_warning(&probe, "01234").is_none());
        let w = truncation_warning(&probe, "0123456789").unwrap();
        assert!(w.starts_with("value_truncated"));
        probe.password = true;
        probe.value = Some("secret".into());
        let w = truncation_warning(&probe, "0123456789").unwrap();
        assert!(!w.contains("0123456789") && !w.contains("secret"));
        assert!(truncation_warning(&text_probe("", -1), "0123456789").is_none());
        // maxlength counts UTF-16 units.
        assert!(truncation_warning(&text_probe("", 2), "\u{1F600}").is_none());
        assert!(truncation_warning(&text_probe("", 1), "\u{1F600}").is_some());
    }

    #[test]
    fn test_fill_warning_is_never_an_error() {
        assert!(fill_warning(&text_probe("abc", -1), "abc").is_none());
        let w = fill_warning(&text_probe("", -1), "abc").unwrap();
        assert!(w.starts_with("effect_not_observed"));
        let w = fill_warning(&text_probe("(555) 123", -1), "555123").unwrap();
        assert!(w.contains("length 6") && w.contains("9"), "{w}");
        assert!(!w.contains("555") && !w.contains("(555) 123"), "{w}");
        // Same length, different value: still no value.
        let w = fill_warning(&text_probe("4111-1111", -1), "411111111").unwrap();
        assert!(!w.contains("4111") && w.contains("different value"), "{w}");
        // The browser keeps color values lowercase.
        let mut color = text_probe("#ff0000", -1);
        color.input_type = "color".into();
        assert!(fill_warning(&color, "#FF0000").is_none());
        // Password fields are never read back or echoed.
        let mut probe = text_probe("", -1);
        probe.password = true;
        assert!(fill_warning(&probe, "secret").is_none());
        // No value to compare, no warning.
        let mut none = text_probe("", -1);
        none.value = None;
        assert!(fill_warning(&none, "abc").is_none());
    }

    #[test]
    fn test_line_endings_do_not_cause_a_warning() {
        let mut area = text_probe("a\nb", -1);
        area.tag = "textarea".into();
        assert!(fill_warning(&area, "a\r\nb").is_none());
    }

    #[test]
    fn test_unknown_probe_never_warns_about_length() {
        let probe = FormProbe::unknown();
        assert!(truncation_warning(&probe, "any length at all").is_none());
    }

    // -----------------------------------------------------------------------
    // Campaign: hidden control label press
    // -----------------------------------------------------------------------

    fn probe_json(checked: bool, clickable: bool) -> Value {
        json!({
            "tag": "input",
            "type": "checkbox",
            "checkable": true,
            "checked": checked,
            "native": true,
            "clickable": clickable,
        })
    }

    struct FakeControl {
        target: String,
        probes: std::collections::VecDeque<Value>,
        label_press: Option<(f64, f64)>,
        clickable: bool,
        through_label: bool,
        dom_clicks: usize,
        label_presses: usize,
    }

    impl FakeControl {
        fn new(label_press: Option<(f64, f64)>) -> Self {
            Self {
                target: "#cb".to_string(),
                probes: std::collections::VecDeque::new(),
                label_press,
                clickable: false,
                through_label: false,
                dom_clicks: 0,
                label_presses: 0,
            }
        }
    }

    impl FormControl for FakeControl {
        fn target(&self) -> &str {
            &self.target
        }

        async fn call(&mut self, js: &str, _args: Vec<Value>) -> Result<Value, CallError> {
            if js.contains("boxOf(el)") {
                return Ok(self
                    .probes
                    .pop_front()
                    .unwrap_or_else(|| probe_json(false, self.clickable)));
            }
            if js == DOM_CLICK_JS {
                self.dom_clicks += 1;
            }
            Ok(Value::Null)
        }

        async fn bind(&mut self, _js: &str) -> Result<(), CallError> {
            Ok(())
        }

        async fn rebind(&mut self) -> Result<(), CallError> {
            Ok(())
        }

        async fn insert_text(&mut self, _text: &str) -> Result<(), CallError> {
            Ok(())
        }

        async fn type_text(
            &mut self,
            _text: &str,
            _delay_ms: Option<u64>,
        ) -> Result<(), CallError> {
            Ok(())
        }

        async fn click(&mut self) -> Result<(f64, f64), CallError> {
            Ok((1.0, 1.0))
        }

        async fn click_hidden_label(&mut self) -> Result<Option<(f64, f64)>, CallError> {
            if self.label_press.is_some() {
                self.label_presses += 1;
                self.through_label = true;
            }
            Ok(self.label_press)
        }

        fn pressed_through_label(&self) -> bool {
            self.through_label
        }
    }

    #[tokio::test]
    async fn campaign_label_pointer_press_is_not_retried_with_a_dom_click() {
        // The page canceled the label click (state unchanged); the dispatched
        // press must not be followed by a second, DOM-level click.
        let mut control = FakeControl::new(Some((4.0, 5.0)));
        control.probes.push_back(probe_json(false, false));
        control.probes.push_back(probe_json(false, false));
        let outcome = set_checked(&mut control, true).await.unwrap();
        assert_eq!(control.label_presses, 1);
        assert_eq!(control.dom_clicks, 0);
        assert_eq!(outcome.position, Some((4.0, 5.0)));
        assert!(outcome
            .warning
            .as_deref()
            .is_some_and(|w| w.starts_with("effect_not_observed")));
    }

    #[tokio::test]
    async fn campaign_native_control_without_a_label_keeps_the_dom_click() {
        let mut control = FakeControl::new(None);
        control.probes.push_back(probe_json(false, false));
        control.probes.push_back(probe_json(true, false));
        let outcome = set_checked(&mut control, true).await.unwrap();
        assert_eq!(control.label_presses, 0);
        assert_eq!(control.dom_clicks, 1);
        assert!(outcome.warning.is_none());
    }

    #[tokio::test]
    async fn campaign_plain_pointer_press_still_retries_with_a_dom_click() {
        let mut control = FakeControl::new(None);
        control.clickable = true;
        control.probes.push_back(probe_json(false, true));
        control.probes.push_back(probe_json(false, true));
        control.probes.push_back(probe_json(true, true));
        let outcome = set_checked(&mut control, true).await.unwrap();
        assert_eq!(control.dom_clicks, 1);
        assert!(outcome.warning.is_none());
    }

    #[test]
    fn campaign_range_fill_picks_the_arrow_key_each_writing_mode_reverses() {
        // Measured in Chromium: a horizontal range raises its value with
        // ArrowUp in either text direction. Vertical writing modes reverse that,
        // except right-to-left text in the vertical-* modes; sideways-lr
        // reverses only for right-to-left text.
        for (mode, rtl, up_raises) in [
            ("horizontal-tb", false, true),
            ("horizontal-tb", true, true),
            ("vertical-rl", false, false),
            ("vertical-rl", true, true),
            ("vertical-lr", false, false),
            ("vertical-lr", true, true),
            ("sideways-lr", false, true),
            ("sideways-lr", true, false),
            ("x-page-value", false, true),
        ] {
            let raise = if up_raises { "ArrowUp" } else { "ArrowDown" };
            let lower = if up_raises { "ArrowDown" } else { "ArrowUp" };
            assert_eq!(arrow_up_lowers(mode, rtl), !up_raises, "{mode} rtl={rtl}");
            assert_eq!(range_step_key(mode, rtl, true), raise, "{mode} rtl={rtl}");
            assert_eq!(range_step_key(mode, rtl, false), lower, "{mode} rtl={rtl}");
        }
    }

    /// A slider that stages values and takes key presses the way the browser
    /// does, so `fill` can be driven without a page.
    struct RangeControl {
        value: String,
        keys: Vec<String>,
        plan: Value,
        pressing: bool,
        /// The value a key press leaves behind, when the page moves it.
        press_value: Option<String>,
        /// The page moves the focus to a sibling range after the staging
        /// script's focus check and before the key press.
        focus_moves: bool,
        /// The sibling range that takes the focus when `focus_moves` is set.
        sibling: u32,
        /// The key guard the staging script installed, and what it saw: the
        /// keydown on the control, a keydown cancelled elsewhere, and a keyup
        /// cancelled elsewhere.
        guard: Option<(bool, bool, bool)>,
        /// The page moves the focus into a range inside an iframe before the
        /// press, so the keydown lands where the guard cannot see, and that
        /// range moves the focus back to a parent sibling before the keyup.
        iframe_keydown: bool,
        /// The range inside the iframe that takes the keydown.
        iframe_range: u32,
        /// The key dispatch reports an error after the key went out.
        press_fails: bool,
        /// Overrides what the release script answers.
        release: Option<Result<Value, CallError>>,
        /// How many times the release script ran.
        releases: usize,
    }

    impl RangeControl {
        fn new(value: &str, plan: Value) -> Self {
            Self {
                value: value.to_string(),
                keys: Vec::new(),
                plan,
                pressing: true,
                press_value: None,
                focus_moves: false,
                sibling: 50,
                guard: None,
                iframe_keydown: false,
                iframe_range: 50,
                press_fails: false,
                release: None,
                releases: 0,
            }
        }
    }

    impl FormControl for RangeControl {
        fn target(&self) -> &str {
            "#r"
        }

        async fn call(&mut self, js: &str, args: Vec<Value>) -> Result<Value, CallError> {
            if js.contains("stepDown()") {
                return Ok(self.plan.clone());
            }
            if js.contains("Number(el.value) !== Number(staged)") {
                self.value = args
                    .first()
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let staged = self.plan["staged"].as_str() == Some(self.value.as_str());
                // The guard goes in with the focus check, in the same call.
                if staged
                    && js.contains("target.addEventListener('keydown', watch, true)")
                    && args.get(1).and_then(Value::as_str).is_some()
                    && args.get(2).and_then(Value::as_str) == Some(RANGE_KEY_GUARD)
                {
                    self.guard = Some((false, false, false));
                }
                return Ok(json!({ "staged": staged }));
            }
            if js.contains("delete el[slot]") {
                self.releases += 1;
                assert_eq!(args, vec![json!(RANGE_KEY_GUARD)]);
                if let Some(answer) = self.release.take() {
                    return answer;
                }
                return Ok(match self.guard.take() {
                    Some((seen, misdirected_keydown, stray_keyup)) => json!({
                        "installed": true,
                        "seen": seen,
                        "misdirectedKeydown": misdirected_keydown,
                        "strayKeyup": stray_keyup,
                    }),
                    None => json!({ "installed": false }),
                });
            }
            Ok(json!({
                "tag": "input",
                "type": "range",
                "valueInput": true,
                "value": self.value,
            }))
        }

        async fn bind(&mut self, _js: &str) -> Result<(), CallError> {
            Ok(())
        }

        async fn rebind(&mut self) -> Result<(), CallError> {
            Ok(())
        }

        async fn insert_text(&mut self, _text: &str) -> Result<(), CallError> {
            Ok(())
        }

        async fn type_text(&mut self, _text: &str, _delay: Option<u64>) -> Result<(), CallError> {
            Ok(())
        }

        async fn click(&mut self) -> Result<(f64, f64), CallError> {
            Ok((0.0, 0.0))
        }

        async fn press_key(&mut self, key: &str) -> Result<bool, CallError> {
            self.keys.push(key.to_string());
            let sent = if self.press_fails {
                Err(CallError::Failed(
                    "Input.dispatchKeyEvent failed".to_string(),
                ))
            } else {
                Ok(true)
            };
            if self.pressing && self.iframe_keydown {
                // The keydown steps the range in the iframe, out of the guard's
                // window; the keyup reaches the parent sibling and is cancelled.
                self.iframe_range += 1;
                if let Some(guard) = self.guard.as_mut() {
                    guard.2 = true;
                }
                return sent;
            }
            if self.pressing && self.focus_moves {
                // The key lands on the sibling that took the focus. The guard
                // cancels both its keydown and keyup there; without one the
                // sibling steps.
                match self.guard.as_mut() {
                    Some(guard) => {
                        guard.1 = true;
                        guard.2 = true;
                    }
                    None => self.sibling += 1,
                }
                return sent;
            }
            if self.pressing {
                if let Some(guard) = self.guard.as_mut() {
                    guard.0 = true;
                }
                self.value = match &self.press_value {
                    Some(value) => value.clone(),
                    None => self.plan["stored"].as_str().unwrap_or_default().to_string(),
                };
                return sent;
            }
            Ok(false)
        }
    }

    #[tokio::test]
    async fn campaign_range_fill_stages_one_step_and_presses_the_key() {
        let mut control = RangeControl::new(
            "15000",
            json!({ "ok": true, "stored": "5000", "staged": "5100", "increases": true }),
        );
        let RangeFill::Filled(outcome) = fill_range(&mut control, "5000").await.unwrap() else {
            panic!("a slider ends its fill with a key press");
        };
        // The staged value is one step short, and the key moves it to the value
        // asked for, so the page sees one real change.
        assert_eq!(control.keys, vec!["ArrowUp".to_string()]);
        assert_eq!(control.value, "5000");
        assert!(outcome.warning.is_none(), "{outcome:?}");
    }

    #[tokio::test]
    async fn campaign_range_fill_reports_a_value_off_the_step() {
        let mut control = RangeControl::new(
            "0",
            json!({ "ok": true, "stored": "50", "staged": "40", "increases": true, "snapped": true }),
        );
        let RangeFill::Filled(outcome) = fill_range(&mut control, "55").await.unwrap() else {
            panic!("an off-step value still ends with a key press");
        };
        assert_eq!(control.value, "50");
        assert_eq!(outcome.warning.as_deref(), Some(SNAPPED_WARNING));
    }

    #[tokio::test]
    async fn campaign_range_fill_falls_back_when_the_key_does_not_land() {
        // The page stepped the slider somewhere else (a custom key handler, or
        // a keydown it cancelled), so the caller sets the exact value directly.
        let mut control = RangeControl::new(
            "0",
            json!({ "ok": true, "stored": "50", "staged": "40", "increases": true }),
        );
        control.press_value = Some("45".to_string());
        assert!(matches!(
            fill_range(&mut control, "50").await.unwrap(),
            RangeFill::Direct
        ));
        assert_eq!(control.keys, vec!["ArrowUp".to_string()]);
        // A filler that ends on the value asked for keeps the key press.
        let mut landing = RangeControl::new(
            "0",
            json!({ "ok": true, "stored": "50", "staged": "40", "increases": true }),
        );
        assert!(matches!(
            fill_range(&mut landing, "50").await.unwrap(),
            RangeFill::Filled(_)
        ));
    }

    #[tokio::test]
    async fn campaign_range_fill_guards_the_key_against_a_focus_move() {
        // The page moves the focus to a sibling range between the staging
        // script's focus check and the key press. The guard installed with the
        // focus check cancels the key on the sibling, so the sibling keeps its
        // value, and the caller sets the target directly instead.
        let mut control = RangeControl::new(
            "0",
            json!({ "ok": true, "stored": "50", "staged": "40", "increases": true }),
        );
        control.focus_moves = true;
        assert!(matches!(
            fill_range(&mut control, "50").await.unwrap(),
            RangeFill::Direct
        ));
        assert_eq!(control.keys, vec!["ArrowUp".to_string()]);
        assert_eq!(control.sibling, 50, "the sibling range did not move");
        assert_eq!(
            control.releases, 1,
            "the guard is taken off after the press"
        );
        assert!(control.guard.is_none());

        // Through `fill`, the target still ends on the value asked for.
        let mut control = RangeControl::new(
            "0",
            json!({ "ok": true, "stored": "50", "staged": "40", "increases": true }),
        );
        control.focus_moves = true;
        let direct = fill_steps(&mut control, "50").await;
        assert!(direct.is_ok(), "{direct:?}");
        assert_eq!(control.sibling, 50);
    }

    #[tokio::test]
    async fn campaign_range_fill_fails_when_the_key_is_not_seen_on_the_target() {
        // The guard saw no key on the control: the key may have reached an
        // element it cannot watch, such as one in another frame. The fill fails
        // instead of setting the value and reporting success.
        for release in [
            Ok(json!({ "installed": true, "seen": false, "misdirectedKeydown": false })),
            Ok(json!({ "installed": true, "seen": false, "strayKeyup": true })),
            // The field a guard before this change reported is not evidence.
            Ok(json!({ "installed": true, "seen": false, "misdirected": true })),
            Ok(json!({ "installed": false })),
            Ok(json!({})),
            Err(CallError::Threw),
            Err(CallError::Failed(
                "Runtime.callFunctionOn failed".to_string(),
            )),
        ] {
            let mut control = RangeControl::new(
                "0",
                json!({ "ok": true, "stored": "50", "staged": "40", "increases": true }),
            );
            control.release = Some(release);
            let RangeFill::KeyLost(error) = fill_range(&mut control, "50").await.unwrap() else {
                panic!("an unseen key press fails the fill");
            };
            assert!(error.contains("'#r'"), "{error}");
            assert!(error.contains("focus moved away"), "{error}");

            let mut control = RangeControl::new(
                "0",
                json!({ "ok": true, "stored": "50", "staged": "40", "increases": true }),
            );
            control.release = Some(Ok(json!({ "installed": true, "seen": false })));
            let failed = fill_steps(&mut control, "50").await;
            assert!(
                matches!(&failed, Err(CallError::Failed(message)) if message.contains("did not reach it")),
                "{failed:?}"
            );
        }

        // A document the key navigated away keeps the earlier unverified read.
        let mut control = RangeControl::new(
            "0",
            json!({ "ok": true, "stored": "50", "staged": "40", "increases": true }),
        );
        control.release = Some(Err(CallError::Gone));
        assert!(matches!(
            fill_range(&mut control, "50").await.unwrap(),
            RangeFill::Filled(_)
        ));
    }

    #[tokio::test]
    async fn campaign_range_fill_fails_when_only_a_keyup_was_cancelled() {
        // The keydown reaches a range inside an iframe, out of the guard's
        // window, and that range moves the focus back to a parent sibling
        // before the keyup. The guard cancels only the keyup, which does not
        // authorize the direct fallback: the fill fails instead.
        let mut control = RangeControl::new(
            "0",
            json!({ "ok": true, "stored": "50", "staged": "40", "increases": true }),
        );
        control.iframe_keydown = true;
        let RangeFill::KeyLost(error) = fill_range(&mut control, "50").await.unwrap() else {
            panic!("a keyup cancelled alone fails the fill");
        };
        assert!(error.contains("did not reach it"), "{error}");
        assert_eq!(
            control.iframe_range, 51,
            "the iframe range took the keydown"
        );
        assert_eq!(control.value, "40", "the target was not set directly");

        let mut control = RangeControl::new(
            "0",
            json!({ "ok": true, "stored": "50", "staged": "40", "increases": true }),
        );
        control.iframe_keydown = true;
        let failed = fill_steps(&mut control, "50").await;
        assert!(
            matches!(&failed, Err(CallError::Failed(message)) if message.contains("did not reach it")),
            "{failed:?}"
        );
        assert_eq!(control.value, "40");
    }

    #[tokio::test]
    async fn campaign_range_fill_checks_the_guard_when_the_key_dispatch_fails() {
        let plan = json!({ "ok": true, "stored": "50", "staged": "40", "increases": true });

        // The keydown went out to a sibling in the same window and the guard
        // cancelled it, so nothing moved and the direct set is safe.
        let mut control = RangeControl::new("0", plan.clone());
        control.focus_moves = true;
        control.press_fails = true;
        assert!(matches!(
            fill_range(&mut control, "50").await.unwrap(),
            RangeFill::Direct
        ));
        assert_eq!(control.sibling, 50);
        assert_eq!(control.releases, 1);

        // Only a keyup was cancelled: the keydown went where the guard cannot
        // see, so the fill fails.
        let mut control = RangeControl::new("0", plan.clone());
        control.iframe_keydown = true;
        control.press_fails = true;
        let RangeFill::KeyLost(error) = fill_range(&mut control, "50").await.unwrap() else {
            panic!("a failed dispatch with only a keyup cancelled fails the fill");
        };
        assert!(error.contains("could not be sent in full"), "{error}");
        assert_eq!(control.value, "40", "the target was not set directly");

        // The keydown reached the control before the dispatch failed, or the
        // guard is unreadable: no fallback either.
        for release in [
            None,
            Some(Ok(json!({ "installed": false }))),
            Some(Err(CallError::Gone)),
            Some(Err(CallError::Threw)),
        ] {
            let mut control = RangeControl::new("0", plan.clone());
            control.press_fails = true;
            control.release = release;
            let RangeFill::KeyLost(error) = fill_range(&mut control, "50").await.unwrap() else {
                panic!("a failed dispatch without a cancelled keydown fails the fill");
            };
            assert!(error.contains("'#r'"), "{error}");
        }

        // Through `fill`, that is an error, not a direct set with a warning.
        let mut control = RangeControl::new("0", plan);
        control.iframe_keydown = true;
        control.press_fails = true;
        let failed = fill_steps(&mut control, "50").await;
        assert!(
            matches!(&failed, Err(CallError::Failed(message)) if message.contains("could not be sent in full")),
            "{failed:?}"
        );
    }

    #[tokio::test]
    async fn campaign_range_fill_skips_the_release_while_a_dialog_is_open() {
        struct DialogRange(RangeControl);
        impl FormControl for DialogRange {
            fn target(&self) -> &str {
                self.0.target()
            }
            async fn call(&mut self, js: &str, args: Vec<Value>) -> Result<Value, CallError> {
                self.0.call(js, args).await
            }
            async fn bind(&mut self, js: &str) -> Result<(), CallError> {
                self.0.bind(js).await
            }
            async fn rebind(&mut self) -> Result<(), CallError> {
                self.0.rebind().await
            }
            async fn insert_text(&mut self, text: &str) -> Result<(), CallError> {
                self.0.insert_text(text).await
            }
            async fn type_text(&mut self, text: &str, delay: Option<u64>) -> Result<(), CallError> {
                self.0.type_text(text, delay).await
            }
            async fn click(&mut self) -> Result<(f64, f64), CallError> {
                self.0.click().await
            }
            async fn press_key(&mut self, _key: &str) -> Result<bool, CallError> {
                Err(CallError::Dialog)
            }
        }
        let mut control = DialogRange(RangeControl::new(
            "0",
            json!({ "ok": true, "stored": "50", "staged": "40", "increases": true }),
        ));
        assert!(matches!(
            fill_range(&mut control, "50").await,
            Err(CallError::Dialog)
        ));
        assert_eq!(control.0.releases, 0);
    }

    #[test]
    fn campaign_range_fill_guard_is_installed_with_the_focus_check() {
        // The guard goes in during the same call that confirms the focus, and
        // cancels a trusted key that reaches anything but the control.
        let stage = RANGE_STAGE_JS;
        let focus = stage.find("root.activeElement !== el").unwrap();
        let install = stage
            .find("target.addEventListener('keydown', watch, true)")
            .unwrap();
        assert!(focus < install);
        for needle in [
            "event.isTrusted",
            "event.key !== key",
            "composedPath",
            "event.preventDefault()",
            "event.stopImmediatePropagation()",
            "view.setTimeout(guard.release",
        ] {
            assert!(stage.contains(needle), "{needle}");
        }
        // A control inside a closed shadow root is hidden from the window, so the
        // guard also watches that root, where the key still names the control,
        // and a key the window sees only as the root's host is left to it.
        assert!(stage.contains("if (!tree.host.shadowRoot) retargeted.add(tree.host);"));
        assert!(stage.contains("const targets = [view].concat(roots);"));
        assert!(stage.contains("if (retargeted.has(origin)) return;"));
        assert!(stage.contains(
            "for (const target of targets) {\n                target.removeEventListener"
        ));
        assert!(RANGE_RELEASE_JS.contains("guard.release()"));
        assert_eq!(
            key_landing(&json!({ "installed": true, "seen": true, "misdirectedKeydown": true })),
            KeyLanding::Elsewhere
        );
        assert_eq!(
            key_landing(&json!({ "installed": true, "misdirectedKeydown": true })),
            KeyLanding::Elsewhere
        );
        // A keyup cancelled elsewhere, with no keydown seen, proves nothing.
        assert_eq!(
            key_landing(&json!({ "installed": true, "seen": false, "strayKeyup": true })),
            KeyLanding::Unseen
        );
        assert_eq!(
            key_landing(&json!({ "installed": true, "seen": true, "strayKeyup": true })),
            KeyLanding::Target
        );
        assert!(stage.contains("if (event.type === 'keydown') guard.misdirectedKeydown = true;"));
        assert!(stage.contains("else guard.strayKeyup = true;"));
        assert_eq!(
            key_landing(&json!({ "installed": true, "seen": true })),
            KeyLanding::Target
        );
        assert_eq!(
            key_landing(&json!({ "installed": true, "seen": "yes" })),
            KeyLanding::Unseen
        );
    }

    /// A fake tree that dispatches the fill's key the way a browser does: the
    /// window sees a closed tree's nodes named after that tree's host, and a
    /// listener on the tree itself sees the node the key reached. `__STAGE_JS__`
    /// and `__RELEASE_JS__` are the real scripts, so the test runs the guard the
    /// daemon installs.
    const GUARD_HARNESS: &str = r##"
class FakeInput {
    constructor(value) {
        this._v = String(value);
        this.localName = 'input';
        this.type = 'range';
    }
    get value() { return this._v; }
    set value(next) { this._v = String(next); }
}
globalThis.HTMLInputElement = FakeInput;
const target = (name) => {
    const entry = { name: name, listeners: [] };
    entry.addEventListener = (type, fn, capture) => entry.listeners.push({ type: type, fn: fn, capture: capture });
    entry.removeEventListener = (type, fn, capture) => {
        const index = entry.listeners.findIndex((l) => l.type === type && l.fn === fn && l.capture === capture);
        if (index >= 0) entry.listeners.splice(index, 1);
    };
    return entry;
};
const input = (name, document) => {
    const node = new FakeInput(0);
    Object.assign(node, target(name));
    node.name = name;
    node.ownerDocument = document;
    node.focus = () => { node.root.activeElement = node; };
    return node;
};
const tree = (kind) => {
    const view = target('window');
    view.setTimeout = () => 1;
    view.clearTimeout = () => {};
    const document = { defaultView: view };
    const outside = input('outside', document);
    outside.getRootNode = () => document;
    outside.root = document;
    const built = { view: view, document: document, outside: outside, root: document, sibling: null };
    if (kind === 'flat') {
        const el = input('el', document);
        el.getRootNode = () => document;
        el.root = document;
        document.activeElement = el;
        built.el = el;
        return built;
    }
    const el = input('el', document);
    const sibling = input('sibling', document);
    const root = target('root');
    root.host = target('host');
    root.host.localName = 'div';
    root.host.ownerDocument = document;
    root.host.getRootNode = () => document;
    root.host.shadowRoot = kind === 'open' ? root : null;
    for (const node of [el, sibling]) {
        node.getRootNode = () => root;
        node.root = root;
    }
    root.contains = (node) => node === el || node === sibling;
    root.activeElement = el;
    built.el = el;
    built.sibling = sibling;
    built.root = root;
    return built;
};
const stage = __STAGE_JS__;
const release = __RELEASE_JS__;
const GUARD = 'agent-browser.range-key-guard';
// Dispatches one trusted key press to `reached`, in the order the browser runs
// capture listeners, and reports what the guard prevented or stopped.
const press = (built, type, reached, log) => {
    let stopped = false;
    const fire = (listenerTarget, origin, path) => {
        for (const entry of [...listenerTarget.listeners]) {
            if (entry.type !== type || !entry.capture) continue;
            const event = {
                type: type,
                key: 'ArrowUp',
                isTrusted: true,
                target: origin,
                composedPath: () => path,
                preventDefault: () => log.prevented.push(origin.name),
                stopImmediatePropagation: () => { stopped = true; },
            };
            entry.fn(event);
            if (stopped) return;
        }
    };
    const inTree = built.root !== built.document && (reached === built.el || reached === built.sibling);
    const closed = inTree && built.root.host.shadowRoot === null;
    fire(built.view, closed ? built.root.host : reached, closed ? [built.root.host] : [reached]);
    if (stopped) return;
    if (inTree) fire(built.root, reached, [reached, built.root]);
};
const run = (kind, reachedName) => {
    const built = tree(kind);
    const staged = stage.call(built.el, '40', 'ArrowUp', GUARD);
    if (staged.staged !== true) return { staged: staged };
    const log = { prevented: [] };
    for (const type of ['keydown', 'keyup']) {
        const reached = reachedName === 'own' ? built.el : reachedName === 'sibling' ? built.sibling : built.outside;
        if (reached) press(built, type, reached, log);
    }
    const released = release.call(built.el, GUARD);
    return {
        staged: true,
        landing: [released.seen === true, released.misdirectedKeydown === true, released.strayKeyup === true],
        prevented: log.prevented,
    };
};
const cases = [
    { name: 'a closed shadow root: the fill\'s own key is the control\'s', kind: 'closed', reached: 'own', landing: [true, false, false], prevented: [] },
    { name: 'a closed shadow root: a sibling control\'s key is cancelled', kind: 'closed', reached: 'sibling', landing: [false, true, true], prevented: 2 },
    { name: 'a closed shadow root: a key outside the tree is cancelled', kind: 'closed', reached: 'outside', landing: [false, true, true], prevented: 2 },
    { name: 'an open shadow root: the fill\'s own key is the control\'s', kind: 'open', reached: 'own', landing: [true, false, false], prevented: [] },
    { name: 'a control in the document: the fill\'s own key is the control\'s', kind: 'flat', reached: 'own', landing: [true, false, false], prevented: [] },
];
let failures = 0;
for (const test of cases) {
    const actual = run(test.kind, test.reached);
    const prevented = actual.prevented ? actual.prevented.length : -1;
    const same = actual.staged === true
        && JSON.stringify(actual.landing) === JSON.stringify(test.landing)
        && prevented === (Array.isArray(test.prevented) ? test.prevented.length : test.prevented);
    if (!same) {
        failures += 1;
        console.log('mismatch: ' + test.name + ' got ' + JSON.stringify(actual));
    }
}
console.log('checked ' + cases.length + ' trees');
if (failures > 0) process.exitCode = 1;
"##;

    /// The key a range fill presses is judged before the guard lets it through.
    /// A control drawn inside a closed shadow root is hidden from the window, so
    /// its own key has to be recognised from the tree's guard instead of being
    /// cancelled and downgrading the fill to a direct assignment.
    #[test]
    fn campaign_range_fill_guard_judges_a_key_inside_a_closed_shadow_root() {
        let retarget = RETARGET_JS;
        let script = GUARD_HARNESS
            .replace(
                "__STAGE_JS__",
                &RANGE_STAGE_JS.replace("/*RETARGET*/", retarget),
            )
            .replace(
                "__RELEASE_JS__",
                &RANGE_RELEASE_JS.replace("/*RETARGET*/", retarget),
            );
        let node_available = std::process::Command::new("node")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !node_available {
            return;
        }
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(&script)
            .output()
            .expect("node runs the range guard harness");
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("checked 5 trees"),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[tokio::test]
    async fn campaign_range_fill_falls_back_when_no_key_can_be_sent() {
        let mut control = RangeControl::new(
            "0",
            json!({ "ok": true, "stored": "50", "staged": "40", "increases": true }),
        );
        control.pressing = false;
        // The engine cannot press keys, or the control has no neighbour: the
        // caller sets the value directly instead.
        assert!(matches!(
            fill_range(&mut control, "50").await.unwrap(),
            RangeFill::Direct
        ));
        let mut immobile = RangeControl::new("7", json!({ "immobile": true, "stored": "7" }));
        assert!(matches!(
            fill_range(&mut immobile, "7").await.unwrap(),
            RangeFill::Direct
        ));
        assert!(immobile.keys.is_empty());
    }

    #[test]
    fn campaign_range_fill_warning_ignores_float_rounding_only() {
        let range = |held: &str| FormProbe {
            tag: "input".into(),
            input_type: "range".into(),
            value: Some(held.into()),
            ..Default::default()
        };
        assert!(range_warning(&range("0.30000000000000004"), "0.3").is_none());
        assert!(range_warning(&range("5000"), "5000").is_none());
        let off = range_warning(&range("4900"), "5000").expect("a different value warns");
        assert!(!off.contains("5000") && !off.contains("4900"), "{off}");
    }
}
