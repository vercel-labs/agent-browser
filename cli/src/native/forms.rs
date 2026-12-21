//! Form actions shared by every engine: fill, type, check, uncheck and select.
//!
//! The decisions live here once: what may be refused before acting, which
//! element a check toggles, and what the page says afterwards. An engine only
//! supplies the primitives in [`FormControl`].

use std::ops::ControlFlow::{self, Break, Continue};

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

/// Checks whether focus sits on `el` or an editable light-DOM descendant.
macro_rules! owns_focus_js {
    () => {
        r#"
        const ownsFocus = (el) => {
            const doc = el.ownerDocument, root = el.getRootNode && el.getRootNode();
            let active = root && 'activeElement' in root ? root.activeElement : doc.activeElement;
            while (active && active.shadowRoot && active.shadowRoot.activeElement) active = active.shadowRoot.activeElement;
            if (!active || (root && active.getRootNode && active.getRootNode() !== root)) return false;
            return active === el || (el.contains(active) && active.isContentEditable && !/^(input|textarea|select|option|optgroup|button)$/.test(active.localName || ''));
        };
"#
    };
}

pub(crate) use owns_focus_js;

/// Selects all contents of an editor when focused, preferring its shadow root's selection.
macro_rules! select_editor_contents_js {
    () => {
        concat!(
            $crate::native::forms::owns_focus_js!(),
            r#"
        const selectEditorContents = (el) => {
            const doc = el.ownerDocument, root = el.getRootNode && el.getRootNode();
            const sel = (root && typeof root.getSelection === 'function' && root.getSelection())
                || (doc.defaultView && doc.defaultView.getSelection()) || doc.getSelection();
            if (!ownsFocus(el) || !sel) return false;
            const range = doc.createRange();
            range.selectNodeContents(el);
            sel.removeAllRanges();
            sel.addRange(range);
            const r = ownsFocus(el) && sel.rangeCount > 0 ? sel.getRangeAt(0) : null;
            const inEl = (n) => n === el || el.contains(n);
            return !!r && inEl(r.startContainer) && inEl(r.endContainer);
        };
"#
        )
    };
}

pub(crate) use select_editor_contents_js;

/// A label stands for its control, and a part of a date or time input (what a
/// snapshot ref points at) stands for the input.
const RETARGET_JS: &str = concat!(
    editor_js!(),
    owns_focus_js!(),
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
            focused: ownsFocus(el),
            editorEmpty: isEditor(el)
                ? (el.textContent || '').replace(/\uFEFF/g, '') === ''
                    && !el.querySelector('img, video, audio, canvas, svg, iframe, hr, table, input, textarea, select, button, [contenteditable="false"]')
                : null,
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
    focused: bool,
    editor_empty: Option<bool>,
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
    /// Whether `insert_text` selects and replaces editor contents atomically on its own.
    fn owns_editor_replace(&self) -> bool {
        false
    }
    /// Deletes the active selection with a Backspace key press so editors
    /// receive a trusted `deleteContentBackward` input event.
    async fn delete_selection(&mut self) -> Result<(), CallError>;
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

fn classify_read_error<T>(error: CallError) -> Result<AfterRead<T>, CallError> {
    match error {
        CallError::Gone => Ok(AfterRead::Gone),
        CallError::Dialog => Err(CallError::Dialog),
        CallError::Threw | CallError::Failed(_) => Ok(AfterRead::Unreadable),
    }
}

async fn read_after<T>(
    fut: impl std::future::Future<Output = Result<T, CallError>>,
) -> Result<AfterRead<T>, CallError> {
    match fut.await {
        Ok(value) => Ok(AfterRead::Value(value)),
        Err(error) => classify_read_error(error),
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

/// Returns the verification warning for a call that failed after acting.
fn failure_warning(error: CallError) -> Result<Option<String>, CallError> {
    Ok(unverified_warning(&classify_read_error::<()>(error)?))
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

/// Result of preparing a focused target before text is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreparedTarget {
    EditorSelected,
    EditorUnselected,
    ControlCleared,
    Unprepared,
}

/// Prepares the control for replacement: an input is cleared, an editable
/// region has its content selected, and a field that turned readonly on focus
/// is refused with its value kept.
async fn prepare_control(
    control: &mut impl FormControl,
    verb: &str,
    select_editor: bool,
) -> Result<PreparedTarget, CallError> {
    let js = concat!(
        "function(selectEditor) {",
        editor_js!(),
        select_editor_contents_js!(),
        r#"
        if (!isEditor(this) && this.readOnly) {
            return { refuse: 'read_only', tag: this.localName, type: this.localName === 'input' ? this.type : '' };
        }
        if (isEditor(this)) {
            return { kind: 'editor', selected: selectEditor ? selectEditorContents(this) : ownsFocus(this) };
        }
        this.select && this.select();
        this.value = '';
        this.dispatchEvent(new Event('input', { bubbles: true }));
        return { kind: 'control' };
    }"#
    );
    let Some(value) = inspect(control, js, vec![json!(select_editor)]).await? else {
        return Ok(PreparedTarget::Unprepared);
    };
    if value.get("refuse").and_then(Value::as_str) != Some("read_only") {
        return Ok(
            match (
                value.get("kind").and_then(Value::as_str),
                value.get("selected").and_then(Value::as_bool),
            ) {
                (Some("editor"), Some(true)) => PreparedTarget::EditorSelected,
                (Some("editor"), _) => PreparedTarget::EditorUnselected,
                (Some("control"), _) => PreparedTarget::ControlCleared,
                _ => PreparedTarget::Unprepared,
            },
        );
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
async fn precheck(control: &mut impl FormControl, mode: &str, verb: &str) -> Result<(), CallError> {
    let js = PRECHECK_JS.replace("/*RETARGET*/", RETARGET_JS);
    let Some(value) = inspect(control, &js, vec![json!(mode)]).await? else {
        return Ok(());
    };
    let Some(kind) = value.get("refuse").and_then(Value::as_str) else {
        return Ok(());
    };
    let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or("");
    let described = describe_target(field("tag"), field("type"));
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
        const minimum = el.min !== '' ? Number(el.min) : 0;
        const maximum = el.max !== '' ? Number(el.max) : 100;
        const text = value.trim();
        const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
        const old = el.value;
        set.call(el, text);
        const got = el.value;
        set.call(el, old);
        // A range value inside its bounds is set as the browser does, snapped
        // to the step; unparsable or out-of-range values are refused.
        const number = Number(text);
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
            : type === 'range' ? /^[-+]?(\d+\.?\d*|\.\d+)(e[-+]?\d+)?$/i.test(text) && number >= minimum && number <= maximum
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
    .replace("/*RETARGET*/", RETARGET_JS);
    let value = control.call(&js, vec![json!(value)]).await?;
    if value.get("malformed").and_then(Value::as_bool) == Some(true) {
        return Err(CallError::Failed(form_error(
            "malformed_value",
            malformed_message(&value),
        )));
    }
    Ok(ValueSet {
        snapped: (value.get("snapped").and_then(Value::as_bool) == Some(true)).then(|| {
            "value snapped to the step: the field holds a different value than requested"
                .to_string()
        }),
        stored: value
            .get("stored")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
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

/// Replaces the control's value with `value`: a date, time, color or range
/// input is set directly, an editable region is selected and replaced in one
/// insert (or Backspace when empty), anything else is focused, emptied and
/// given the text as one insert.
pub(crate) async fn fill(
    control: &mut impl FormControl,
    value: &str,
) -> Result<FormOutcome, String> {
    finish(run_text_entry(control, TextEntryMode::Fill, value).await)
}

/// Focuses the control and types `text` key by key, emptying it first with
/// `clear`.
pub(crate) async fn type_text(
    control: &mut impl FormControl,
    text: &str,
    clear: bool,
    delay_ms: Option<u64>,
) -> Result<FormOutcome, String> {
    finish(run_text_entry(control, TextEntryMode::Type { clear, delay_ms }, text).await)
}

/// How a text action sends its text: as one insert or key by key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextEntryMode {
    Fill,
    Type { clear: bool, delay_ms: Option<u64> },
}

impl TextEntryMode {
    fn precheck_mode(self, text: &str) -> Option<&'static str> {
        let keys_only = !text.is_empty() && text.chars().all(|c| matches!(c, '\n' | '\r' | '\t'));
        match self {
            Self::Fill => Some("fill"),
            Self::Type { clear: true, .. } => Some("type-clear"),
            Self::Type { .. } => (!keys_only).then_some("type"),
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Fill => "filled",
            Self::Type { clear: true, .. } => "cleared and typed into",
            Self::Type { .. } => "typed into",
        }
    }

    fn clears_existing(self) -> bool {
        matches!(self, Self::Fill | Self::Type { clear: true, .. })
    }
}

/// The step a text action is in, carrying the probe it must keep.
#[derive(Debug)]
enum TextEntryPhase {
    Bind,
    Precheck(&'static str),
    ProbeBefore,
    SetValueInput,
    Focus(FormProbe),
    Prepare(FormProbe),
    DeleteSelection { before: FormProbe, then_type: bool },
    ReadSelection(FormProbe),
    Apply(FormProbe),
    VerifyValueInput(String),
    Verify(FormProbe),
}

impl TextEntryPhase {
    fn after_bind(precheck_mode: Option<&'static str>) -> Self {
        match precheck_mode {
            Some(check) => Self::Precheck(check),
            None => Self::ProbeBefore,
        }
    }

    fn after_probe(mode: TextEntryMode, before: FormProbe) -> Self {
        match mode {
            TextEntryMode::Fill if before.value_input => Self::SetValueInput,
            _ => Self::Focus(before),
        }
    }

    fn after_value_set(
        text: &str,
        result: Result<ValueSet, CallError>,
    ) -> ControlFlow<Result<FormOutcome, CallError>, Self> {
        match result {
            Ok(set) if set.snapped.is_some() => {
                ControlFlow::Break(Ok(FormOutcome::warn(set.snapped)))
            }
            Ok(set) => {
                let expected = set.stored.unwrap_or_else(|| text.trim().to_string());
                ControlFlow::Continue(Self::VerifyValueInput(expected))
            }
            Err(CallError::Failed(error)) if form_error_code(&error).is_some() => {
                ControlFlow::Break(Err(CallError::Failed(error)))
            }
            Err(error) => ControlFlow::Break(failure_warning(error).map(FormOutcome::warn)),
        }
    }

    fn after_focus(mode: TextEntryMode, before: FormProbe) -> Self {
        if mode.clears_existing() {
            Self::Prepare(before)
        } else {
            Self::ReadSelection(before)
        }
    }

    fn after_prepare(
        mode: TextEntryMode,
        text: &str,
        target: &str,
        before: FormProbe,
        prepared: PreparedTarget,
    ) -> Result<Self, CallError> {
        let failed = prepared == PreparedTarget::EditorUnselected
            || (prepared == PreparedTarget::Unprepared && before.content_editable);
        if failed {
            let msg = format!("Element {target} could not be prepared for replacement");
            return Err(CallError::Failed(form_error("not_editable", msg)));
        }
        let leading_key =
            matches!(mode, TextEntryMode::Type { .. }) && text.starts_with(['\t', '\n', '\r']);
        if prepared == PreparedTarget::EditorSelected && (text.is_empty() || leading_key) {
            return Ok(Self::DeleteSelection {
                before,
                then_type: !text.is_empty(),
            });
        }
        Ok(match mode {
            TextEntryMode::Fill => Self::Apply(before),
            TextEntryMode::Type { .. } => Self::ReadSelection(before),
        })
    }

    fn after_delete_check(
        before: FormProbe,
        read: AfterRead<FormProbe>,
    ) -> ControlFlow<FormOutcome, Self> {
        let AfterRead::Value(after) = read else {
            return ControlFlow::Break(FormOutcome::warn(unverified_warning(&read)));
        };
        if !after.content_editable || !after.focused || after.editor_empty != Some(true) {
            let warning = fill_warning(&after, "").unwrap_or_else(|| {
                "could not verify the editor was cleared and focused; typing stopped".into()
            });
            return ControlFlow::Break(FormOutcome::warn(Some(warning)));
        }
        ControlFlow::Continue(Self::Apply(FormProbe {
            selected: after.selected,
            ..before
        }))
    }
}

fn verify_outcome(
    read: AfterRead<FormProbe>,
    check: impl FnOnce(&FormProbe) -> Option<String>,
) -> FormOutcome {
    let warning = match &read {
        AfterRead::Value(after) => check(after),
        other => unverified_warning(other),
    };
    FormOutcome::warn(warning)
}

/// Drives a text action until its phase produces an outcome.
async fn run_text_entry(
    control: &mut impl FormControl,
    mode: TextEntryMode,
    text: &str,
) -> Result<FormOutcome, CallError> {
    let check = mode.precheck_mode(text);
    let verb = mode.verb();
    let mut phase = TextEntryPhase::Bind;
    loop {
        phase = match phase {
            TextEntryPhase::Bind => {
                bind_control(control).await?;
                TextEntryPhase::after_bind(check)
            }
            TextEntryPhase::Precheck(precheck_mode) => {
                precheck(control, precheck_mode, verb).await?;
                TextEntryPhase::ProbeBefore
            }
            TextEntryPhase::ProbeBefore => {
                TextEntryPhase::after_probe(mode, probe_before(control).await?)
            }
            TextEntryPhase::SetValueInput => {
                let result = set_value_input(control, text).await;
                match TextEntryPhase::after_value_set(text, result) {
                    ControlFlow::Continue(next) => next,
                    ControlFlow::Break(result) => return result,
                }
            }
            TextEntryPhase::Focus(before) => {
                focus_target(control, verb, check.is_some()).await?;
                TextEntryPhase::after_focus(mode, before)
            }
            TextEntryPhase::Prepare(before) => {
                let select_editor = !(matches!(mode, TextEntryMode::Fill)
                    && !text.is_empty()
                    && control.owns_editor_replace());
                let prepared = prepare_control(control, verb, select_editor).await?;
                TextEntryPhase::after_prepare(mode, text, control.target(), before, prepared)?
            }
            TextEntryPhase::DeleteSelection { before, then_type } => {
                control.delete_selection().await?;
                if !then_type {
                    TextEntryPhase::Verify(before)
                } else {
                    match TextEntryPhase::after_delete_check(
                        before,
                        read_after(probe(control)).await?,
                    ) {
                        ControlFlow::Continue(next) => next,
                        ControlFlow::Break(outcome) => return Ok(outcome),
                    }
                }
            }
            TextEntryPhase::ReadSelection(before) => {
                let selected = probe_before(control).await?.selected;
                TextEntryPhase::Apply(FormProbe { selected, ..before })
            }
            TextEntryPhase::Apply(before) => {
                match mode {
                    TextEntryMode::Fill => control.insert_text(text).await?,
                    TextEntryMode::Type { delay_ms, .. } => {
                        control.type_text(text, delay_ms).await?
                    }
                }
                TextEntryPhase::Verify(before)
            }
            TextEntryPhase::VerifyValueInput(expected) => {
                return Ok(verify_outcome(read_after(probe(control)).await?, |after| {
                    fill_warning(after, &expected)
                }));
            }
            TextEntryPhase::Verify(before) => {
                return Ok(verify_outcome(read_after(probe(control)).await?, |after| {
                    if before.content_editable
                        && text.is_empty()
                        && (!after.content_editable || after.editor_empty == Some(false))
                    {
                        return fill_warning(after, "").or_else(|| {
                            Some(format!(
                                "{} still holds content after clearing",
                                after.describe()
                            ))
                        });
                    }
                    match mode {
                        TextEntryMode::Fill => {
                            truncation_warning(&before, text).or_else(|| fill_warning(after, text))
                        }
                        TextEntryMode::Type { clear, .. } => {
                            type_read_warning(&before, after, text, clear)
                        }
                    }
                }));
            }
        };
    }
}

/// What the read after `type` says about the page. Control characters are key
/// events and a password reads back empty, so neither is judged.
fn type_read_warning(
    before: &FormProbe,
    after: &FormProbe,
    text: &str,
    clear: bool,
) -> Option<String> {
    if clear && text.is_empty() {
        return fill_warning(after, "");
    }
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
}

impl Default for ToggleOutcome {
    fn default() -> Self {
        Self {
            position: None,
            verified: true,
            warning: None,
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
    match run_toggle(control, want).await {
        Err(CallError::Dialog) => Ok(ToggleOutcome::default()),
        result => result.map_err(String::from),
    }
}

/// Checks probed preconditions before clicking a checkable control.
fn probe_check(probe_now: &FormProbe, want: bool) -> Result<Option<(bool, bool)>, CallError> {
    let verb = if want { "checked" } else { "unchecked" };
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
        return Ok(None);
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
    Ok(Some((probe_now.clickable, probe_now.native)))
}

async fn bind_box(control: &mut impl FormControl) -> Result<(), CallError> {
    control
        .bind(&format!(
            "function() {{ {RETARGET_JS} {CHECK_BOX_JS} return boxOf(el); }}"
        ))
        .await
}

fn probed_mismatch_warning(after: &FormProbe, want: bool) -> Option<String> {
    (after.checked.unwrap_or(false) != want).then(|| {
        format!(
            "effect_not_observed: {} is still {} after clicking; the page may apply the change later",
            after.describe(),
            if want { "unchecked" } else { "checked" }
        )
    })
}

const UNPROBED_MISMATCH_WARNING: &str =
    "effect_not_observed: the state did not change after clicking; the page may apply the change later";

fn finish_toggle_read<T>(
    outcome: &mut ToggleOutcome,
    read: AfterRead<T>,
    check: impl FnOnce(&T) -> Option<String>,
) -> ToggleOutcome {
    match &read {
        AfterRead::Value(value) => outcome.warning = check(value),
        AfterRead::Gone => outcome.verified = false,
        AfterRead::Unreadable => outcome.warning = unverified_warning(&read),
    }
    std::mem::take(outcome)
}

type ToggleStep = ControlFlow<Result<ToggleOutcome, CallError>, TogglePhase>;

/// Explicit phase of a checkbox or radio toggle operation.
enum TogglePhase {
    Probe,
    BindBox { clickable: bool, native: bool },
    Click,
    ClickHiddenLabel,
    DomClick,
    Verify { retried: bool },
    RetryDomClick,
    ReadUnprobed,
    ClickUnprobed,
    VerifyUnprobed { retried: bool },
    RetryLabelClick,
}

impl TogglePhase {
    fn after_probe(want: bool, probed: Option<FormProbe>) -> ToggleStep {
        let Some(probe_now) = probed else {
            return Continue(Self::ReadUnprobed);
        };
        match probe_check(&probe_now, want) {
            Err(error) => Break(Err(error)),
            Ok(None) => Break(Ok(ToggleOutcome::default())),
            Ok(Some((clickable, native))) => Continue(Self::BindBox { clickable, native }),
        }
    }

    fn after_bind_box(target: &str, clickable: bool, native: bool) -> ToggleStep {
        match (clickable, native) {
            (true, _) => Continue(Self::Click),
            (false, true) => Continue(Self::ClickHiddenLabel),
            (false, false) => Break(Err(CallError::Failed(not_actionable_error(
                target,
                "not visible",
            )))),
        }
    }

    fn after_verify(
        want: bool,
        retried: bool,
        pressed_label: impl FnOnce() -> bool,
        read: AfterRead<FormProbe>,
        outcome: &mut ToggleOutcome,
    ) -> ToggleStep {
        if let AfterRead::Value(after) = &read {
            if after.checked.unwrap_or(false) == want {
                return Break(Ok(std::mem::take(outcome)));
            }
            if !retried && after.native && !pressed_label() {
                return Continue(Self::RetryDomClick);
            }
        }
        let check = |after: &FormProbe| probed_mismatch_warning(after, want);
        Break(Ok(finish_toggle_read(outcome, read, check)))
    }

    fn after_read_unprobed(want: bool, checked: bool) -> ToggleStep {
        if checked == want {
            Break(Ok(ToggleOutcome::default()))
        } else {
            Continue(Self::ClickUnprobed)
        }
    }

    fn after_verify_unprobed(
        want: bool,
        retried: bool,
        read: AfterRead<bool>,
        outcome: &mut ToggleOutcome,
    ) -> ToggleStep {
        match &read {
            AfterRead::Value(now) if *now == want => return Break(Ok(std::mem::take(outcome))),
            AfterRead::Value(_) if !retried => return Continue(Self::RetryLabelClick),
            _ => {}
        }
        Break(Ok(finish_toggle_read(outcome, read, |_| {
            Some(UNPROBED_MISMATCH_WARNING.to_string())
        })))
    }

    fn after_retry_read(
        next: Self,
        read: AfterRead<()>,
        outcome: &mut ToggleOutcome,
    ) -> ToggleStep {
        match read {
            AfterRead::Value(()) => Continue(next),
            other => Break(Ok(finish_toggle_read(outcome, other, |_| None))),
        }
    }
}

/// Drives a checkbox or radio toggle until its phase produces an outcome.
async fn run_toggle(
    control: &mut impl FormControl,
    want: bool,
) -> Result<ToggleOutcome, CallError> {
    let mut outcome = ToggleOutcome::default();
    let mut phase = TogglePhase::Probe;
    loop {
        let step = match phase {
            TogglePhase::Probe => {
                let probed = match probe(control).await {
                    Err(CallError::Dialog) => return Err(CallError::Dialog),
                    result => result.ok(),
                };
                TogglePhase::after_probe(want, probed)
            }
            TogglePhase::BindBox { clickable, native } => {
                bind_box(control).await?;
                TogglePhase::after_bind_box(control.target(), clickable, native)
            }
            TogglePhase::Click => {
                outcome.position = Some(control.click().await?);
                Continue(TogglePhase::Verify { retried: false })
            }
            TogglePhase::ClickHiddenLabel => match control.click_hidden_label().await? {
                Some(position) => {
                    outcome.position = Some(position);
                    Continue(TogglePhase::Verify { retried: false })
                }
                None => Continue(TogglePhase::DomClick),
            },
            TogglePhase::DomClick => {
                control.call(DOM_CLICK_JS, Vec::new()).await?;
                Continue(TogglePhase::Verify { retried: false })
            }
            TogglePhase::Verify { retried } => {
                let read = read_after(probe_target(control)).await?;
                TogglePhase::after_verify(
                    want,
                    retried,
                    || control.pressed_through_label(),
                    read,
                    &mut outcome,
                )
            }
            TogglePhase::RetryDomClick => {
                let retry = async {
                    bind_box(control).await?;
                    control.call(DOM_CLICK_JS, Vec::new()).await.map(|_| ())
                };
                TogglePhase::after_retry_read(
                    TogglePhase::Verify { retried: true },
                    read_after(retry).await?,
                    &mut outcome,
                )
            }
            TogglePhase::ReadUnprobed => {
                TogglePhase::after_read_unprobed(want, checked_state(control).await?)
            }
            TogglePhase::ClickUnprobed => {
                outcome.position = Some(control.click().await?);
                Continue(TogglePhase::VerifyUnprobed { retried: false })
            }
            TogglePhase::VerifyUnprobed { retried } => {
                let read = read_after(checked_state(control)).await?;
                TogglePhase::after_verify_unprobed(want, retried, read, &mut outcome)
            }
            TogglePhase::RetryLabelClick => {
                let retry = async { control.call(LABEL_CLICK_JS, Vec::new()).await.map(|_| ()) };
                TogglePhase::after_retry_read(
                    TogglePhase::VerifyUnprobed { retried: true },
                    read_after(retry).await?,
                    &mut outcome,
                )
            }
        };
        match step {
            Continue(next) => phase = next,
            Break(result) => return result,
        }
    }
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
        trace: Vec<&'static str>,
        inserted: Vec<String>,
        deletions: usize,
        prepare_reply: Option<Value>,
        probe_override: Option<Value>,
        fail_probe_after_clear: Option<CallError>,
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
                trace: Vec::new(),
                inserted: Vec::new(),
                deletions: 0,
                prepare_reply: None,
                probe_override: None,
                fail_probe_after_clear: None,
            }
        }
    }

    impl FormControl for FakeControl {
        fn target(&self) -> &str {
            &self.target
        }

        async fn call(&mut self, js: &str, _args: Vec<Value>) -> Result<Value, CallError> {
            if js.contains("boxOf(el)") {
                self.trace.push("probe");
                let error = self
                    .trace
                    .contains(&"delete")
                    .then(|| self.fail_probe_after_clear.take())
                    .flatten();
                if let Some(error) = error {
                    return Err(error);
                }
                return Ok(self
                    .probes
                    .pop_front()
                    .or_else(|| self.probe_override.clone())
                    .unwrap_or_else(|| probe_json(false, self.clickable)));
            }
            if js.contains("selectEditorContents") {
                self.trace.push("prepare");
                return Ok(self
                    .prepare_reply
                    .clone()
                    .unwrap_or_else(|| json!({"kind": "editor", "selected": true})));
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

        async fn insert_text(&mut self, text: &str) -> Result<(), CallError> {
            self.trace.push("insert");
            self.inserted.push(text.to_string());
            Ok(())
        }

        async fn delete_selection(&mut self) -> Result<(), CallError> {
            self.trace.push("delete");
            self.deletions += 1;
            Ok(())
        }

        async fn type_text(
            &mut self,
            _text: &str,
            _delay_ms: Option<u64>,
        ) -> Result<(), CallError> {
            self.trace.push("type");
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

    use AfterRead::{Gone, Unreadable, Value as Read};
    use TextEntryPhase::{Apply, DeleteSelection};
    fn probe_of(value: Value) -> FormProbe {
        serde_json::from_value(value).unwrap()
    }
    fn editor_json(content: bool, focused: bool, empty: Option<bool>) -> Value {
        json!({"tag": "div", "contentEditable": content, "focused": focused, "editorEmpty": empty, "maxLength": -1})
    }
    fn box_probe(checked: bool, native: bool) -> FormProbe {
        probe_of(json!({"checkable": true, "checked": checked, "native": native}))
    }
    fn effect_warning(outcome: &ToggleOutcome) -> bool {
        matches!(&outcome.warning, Some(w) if w.starts_with("effect_not_observed"))
    }
    fn finished(step: ToggleStep) -> ToggleOutcome {
        step.break_value().unwrap().unwrap()
    }
    fn deletes(phase: Result<TextEntryPhase, CallError>, then_type: bool) -> bool {
        matches!(phase, Ok(DeleteSelection { then_type: t, .. }) if t == then_type)
    }
    fn applies(phase: Result<TextEntryPhase, CallError>) -> bool {
        matches!(phase, Ok(Apply(_)))
    }
    fn refuses(phase: Result<TextEntryPhase, CallError>) -> bool {
        matches!(phase, Err(CallError::Failed(e)) if e.starts_with("not_editable"))
    }
    fn delete_check(read: AfterRead<FormProbe>) -> ControlFlow<FormOutcome, TextEntryPhase> {
        TextEntryPhase::after_delete_check(probe_of(editor_json(true, false, None)), read)
    }
    fn delete_warns(read: AfterRead<FormProbe>) -> bool {
        matches!(delete_check(read), Break(outcome) if outcome.warning.is_some())
    }
    #[test]
    fn test_text_entry_phase_transitions() {
        use PreparedTarget::{ControlCleared, EditorSelected, EditorUnselected, Unprepared};
        use TextEntryMode::{Fill, Type};
        let editor = || probe_of(editor_json(true, false, None));
        let stale = || probe_of(editor_json(false, false, None));
        let clr = Type {
            clear: true,
            delay_ms: None,
        };
        let prep = |mode, text, before, prepared| {
            TextEntryPhase::after_prepare(mode, text, "#e", before, prepared)
        };
        let editor_read = |focused, empty| Read(probe_of(editor_json(true, focused, empty)));
        assert!(deletes(prep(Fill, "", editor(), EditorSelected), false));
        assert!(deletes(prep(clr, "\t", editor(), EditorSelected), true));
        assert!(deletes(prep(Fill, "", stale(), EditorSelected), false));
        assert!(applies(prep(Fill, "", editor(), ControlCleared)));
        assert!(refuses(prep(Fill, "x", editor(), EditorUnselected)));
        assert!(refuses(prep(Fill, "x", editor(), Unprepared)));
        assert!(applies(prep(Fill, "x", stale(), Unprepared)));
        assert!(matches!(
            delete_check(editor_read(true, Some(true))),
            Continue(Apply(_))
        ));
        for read in [
            editor_read(true, Some(false)),
            editor_read(false, Some(true)),
            Read(probe_of(editor_json(false, true, Some(true)))),
            Gone,
            Unreadable,
        ] {
            assert!(delete_warns(read));
        }
    }
    #[tokio::test]
    async fn test_text_entry_contenteditable_and_dialog_through_fake_control() {
        let mut control = FakeControl::new(None);
        control.probe_override = Some(editor_json(true, false, None));
        let outcome = fill(&mut control, "Hello").await.unwrap();
        assert_eq!(control.trace, ["probe", "prepare", "insert", "probe"]);
        assert_eq!(control.inserted, ["Hello".to_string()]);
        assert_eq!(control.deletions, 0);
        assert!(outcome.warning.is_none());
        let mut control = FakeControl::new(None);
        control.probe_override = Some(editor_json(true, false, Some(true)));
        let outcome = fill(&mut control, "").await.unwrap();
        assert_eq!(control.trace, ["probe", "prepare", "delete", "probe"]);
        assert!(control.inserted.is_empty());
        assert_eq!(control.deletions, 1);
        assert!(outcome.warning.is_none());
        for after in [
            editor_json(true, true, Some(false)),
            editor_json(false, false, None),
        ] {
            let mut control = FakeControl::new(None);
            control.probes.push_back(editor_json(true, false, None));
            control.probes.push_back(after);
            let outcome = fill(&mut control, "").await.unwrap();
            assert!(outcome.warning.is_some());
        }
        let mut control = FakeControl::new(None);
        control.prepare_reply =
            Some(json!({"refuse": "read_only", "tag": "input", "type": "text"}));
        let error = fill(&mut control, "").await.unwrap_err();
        assert!(error.starts_with("read_only:"), "{error}");
        assert!(control.inserted.is_empty() && control.deletions == 0);
        let mut control = FakeControl::new(None);
        control.fail_probe_after_clear = Some(CallError::Dialog);
        let outcome = type_text(&mut control, "\thi", true, None).await.unwrap();
        assert!(outcome.dialog_opened);
        assert_eq!(control.trace, ["probe", "prepare", "delete", "probe"]);
    }
    #[test]
    fn test_toggle_phase_transitions() {
        use TogglePhase::{ReadUnprobed, RetryDomClick, RetryLabelClick};
        let ap = TogglePhase::after_probe;
        let error = |step: ToggleStep| match step {
            Break(Err(CallError::Failed(e))) => e,
            _ => panic!("expected a failed step"),
        };
        let radio = probe_of(json!({"checkable": true, "checked": true, "radio": true}));
        assert!(error(ap(false, Some(radio))).starts_with("not_checkable"));
        assert!(matches!(ap(true, None), Continue(ReadUnprobed)));
        assert!(error(TogglePhase::after_bind_box("#cb", false, false)).contains("not visible"));
        let v = |retried: bool, read, pressed: fn() -> bool| {
            TogglePhase::after_verify(true, retried, pressed, read, &mut ToggleOutcome::default())
        };
        let custom = finished(v(false, Read(box_probe(false, false)), || panic!()));
        assert!(effect_warning(&custom));
        let retry = v(false, Read(box_probe(false, true)), || false);
        assert!(matches!(retry, Continue(RetryDomClick)));
        let retried = finished(v(true, Read(box_probe(false, true)), || panic!()));
        assert!(effect_warning(&retried));
        let gone = finished(v(false, Gone, || panic!()));
        assert!(!gone.verified);
        let unreadable = finished(v(false, Unreadable, || panic!()));
        assert!(unreadable.warning.is_some());
        let u = |retried: bool, read| {
            TogglePhase::after_verify_unprobed(true, retried, read, &mut ToggleOutcome::default())
        };
        assert!(matches!(u(false, Read(false)), Continue(RetryLabelClick)));
        let retried = finished(u(true, Read(false)));
        assert!(effect_warning(&retried));
        let gone = finished(u(false, Gone));
        assert!(!gone.verified);
    }
}
