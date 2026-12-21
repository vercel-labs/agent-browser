//! Firefox keyboard and form commands.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use super::client::{BidiClient, BidiError, Script, SANDBOX};
use super::daemon::session;
use super::input::{
    key_chord_actions, key_event_actions, key_from_raw, key_text_actions, pointer_click, Origin,
};
use super::interact::{act_element, perform_actions, PointerAction};
use super::session::BidiSession;
use super::target::{resolve_target, Target};
use crate::native::actions::{
    self as chrome, check_upload_files, raw_key, upload_browser_is_remote, upload_files,
    DaemonState,
};
use crate::native::browser::ensure_file_input_shape;
use crate::native::forms::{self, CallError, FormControl};
use crate::native::pointer::MouseButton;

/// Inserts or replaces literal text in the target or active editable element inside the BiDi sandbox.
pub(super) const LITERAL_EDIT_JS: &str = concat!(
    r#"function(text, replace, useActive) {
    let el = useActive ? ((this && this.ownerDocument) || document).activeElement : this;
    while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement;
    if (!el || !el.isConnected || el.matches(':disabled') || el.readOnly) return 'unsupported';
    const doc = el.ownerDocument;
    const editable = el.isContentEditable || el.contentEditable === 'true' || el.contentEditable === 'plaintext-only';
    const isTextInput = el.localName === 'textarea' || (el.localName === 'input' && ['text', 'search', 'url', 'tel', 'email', 'password', 'number'].includes(el.type));
    if (!editable && !isTextInput) return 'unsupported';
    if (useActive) try { el.focus(); } catch {}
    const nativeEdit = () => {
        let canceled = false;
        const watch = event => canceled = canceled || event.defaultPrevented;
        doc.addEventListener('beforeinput', watch);
        let inserted;
        try {
            inserted = doc.execCommand && doc.execCommand(replace && text === '' ? 'delete' : 'insertText', false, text);
        } catch {
            inserted = false;
        } finally {
            doc.removeEventListener('beforeinput', watch);
        }
        return canceled ? 'canceled' : inserted ? 'ok' : null;
    };
    if (!replace && text === '') return 'ok';
    if (editable) {"#,
    forms::select_editor_contents_js!(),
    r#"        if (replace && !selectEditorContents(el)) return 'unsupported';
        return nativeEdit() || 'unsupported';
    }
    let start;
    let end;
    try {
        start = el.selectionStart;
        end = el.selectionEnd;
    } catch {}
    const hasSelection = Number.isInteger(start) && Number.isInteger(end);
    if (replace) try { el.select(); } catch {}
    const result = replace || !hasSelection ? nativeEdit() : null;
    if (result) return result;
    const deleting = replace && text === '';
    const inputType = deleting ? 'deleteContentBackward' : replace ? 'insertReplacementText' : 'insertText';
    if (!el.dispatchEvent(new InputEvent('beforeinput', { bubbles: true, cancelable: true, inputType, data: text }))) return 'canceled';
    if (hasSelection) {
        el.setRangeText(text, replace ? 0 : start, replace ? el.value.length : end, 'end');
    } else {
        const prototype = el.localName === 'input' ? HTMLInputElement.prototype : HTMLTextAreaElement.prototype;
        const value = replace ? text : el.value + text;
        Object.getOwnPropertyDescriptor(prototype, 'value').set.call(el, value);
    }
    el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType, data: text }));
    return 'ok';
}"#
);

const SAME_DOCUMENT_JS: &str = "function() { return this.ownerDocument === document; }";

pub(super) const FOCUSED_FRAME_CONTEXT_JS: &str = r#"() => {
    let el = document.activeElement;
    while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement;
    if (!el || !el.matches('iframe,frame')) return { iframe: false, child: null };
    return { iframe: true, child: el.contentWindow || null };
}"#;

/// Reads a node's tag name and raw `type` attribute for the file-input check.
const FILE_INPUT_PROBE_JS: &str = "function() { return { name: this.tagName || '', type: this.getAttribute ? this.getAttribute('type') : null }; }";

fn require<'a>(cmd: &'a Value, key: &str) -> Result<&'a str, String> {
    cmd.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing '{key}' parameter"))
}

/// Walks focused child frames from `start` inside the BiDi sandbox and fails closed
/// when a focused iframe cannot be resolved to a child browsing context.
pub(super) async fn focused_context(
    bidi: &BidiClient,
    start: &str,
    timeout: Option<Duration>,
) -> Result<String, String> {
    let mut focused = start.to_string();
    let mut visited = HashSet::new();
    while visited.insert(focused.clone()) {
        let reply = match timeout {
            Some(limit) => {
                bidi.call_function_in_sandbox_timeout(
                    &focused,
                    SANDBOX,
                    FOCUSED_FRAME_CONTEXT_JS,
                    limit,
                )
                .await?
            }
            None => {
                bidi.call_function_in_sandbox(&focused, SANDBOX, FOCUSED_FRAME_CONTEXT_JS, vec![])
                    .await?
            }
        };
        if reply["iframe"].as_bool() == Some(true) {
            let child = reply["child"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Focused iframe context could not be resolved".to_string())?;
            if visited.contains(child) {
                return Err("Focused iframe chain contains a cycle".to_string());
            }
            focused = child.to_string();
            continue;
        }
        if reply["iframe"].as_bool() == Some(false) {
            return Ok(focused);
        }
        return Err("Focused frame probe returned an unexpected value".to_string());
    }
    Err("Focused iframe chain contains a cycle".to_string())
}

/// The context an edit runs in: the target's own, or without a target the tab or the frame
/// focused inside it.
async fn edit_context(ff: &BidiSession, target: Option<&Target>) -> Result<String, String> {
    if let Some(target) = target {
        return Ok(target.context.clone());
    }
    focused_context(&ff.bidi, ff.contexts.active_tab(), None).await
}

/// Replaces the target's value, or types `text` at the focused element. Typing at a target stays
/// in the target's document, so text meant for it never reaches another frame that took focus.
async fn literal_edit_in_context(
    ff: &BidiSession,
    context: &str,
    target: Option<&Target>,
    text: &str,
    replace: bool,
) -> Result<bool, String> {
    let result = ff
        .race_prompt(
            context,
            ff.bidi.call_function_in_sandbox_with_this(
                context,
                SANDBOX,
                LITERAL_EDIT_JS,
                target.map(Target::node_ref),
                vec![json!(text), json!(replace), json!(!replace)],
            ),
        )
        .await?;
    let Some(result) = result else {
        return Ok(true);
    };
    match result.as_str() {
        Some("ok" | "canceled") => Ok(false),
        Some("unsupported") if !replace => Ok(false),
        _ => Err("Text input is not supported for the focused element".to_string()),
    }
}

async fn literal_edit(
    ff: &BidiSession,
    target: Option<&Target>,
    text: &str,
    replace: bool,
) -> Result<(), String> {
    let context = edit_context(ff, target).await?;
    literal_edit_in_context(ff, &context, target, text, replace)
        .await
        .map(|_| ())
}

/// Whether the target's document is still the one its context shows, asked in the sandbox.
async fn in_current_document(ff: &BidiSession, target: &Target) -> bool {
    ff.bidi
        .call_function_on_in_sandbox(
            &target.context,
            "agent-browser",
            SAME_DOCUMENT_JS,
            target.node_ref(),
        )
        .await
        .is_ok_and(|same| same == true)
}

/// Types `text` one character at a time. Typing ends early, still as a success, when a dialog opens
/// or a navigation replaces the target's document.
async fn send_text(
    ff: &BidiSession,
    target: Option<&Target>,
    text: &str,
    delay_ms: Option<u64>,
) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    let context = edit_context(ff, target).await?;
    for ch in text.chars() {
        let text = ch.to_string();
        let ended = if matches!(ch, '\n' | '\r' | '\t') {
            match target {
                Some(target) if !in_current_document(ff, target).await => true,
                _ => perform_actions(ff, &context, key_text_actions(&text)).await?,
            }
        } else {
            match literal_edit_in_context(ff, &context, target, &text, false).await {
                Err(e) if target.is_some() && e.starts_with("no such node") => true,
                result => result?,
            }
        };
        if ended {
            break;
        }
        if let Some(delay) = delay_ms.filter(|delay| *delay > 0) {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }
    Ok(())
}

fn absolute_files(files: &[String]) -> Vec<String> {
    let cwd = std::env::current_dir().ok();
    files
        .iter()
        .map(|file| {
            let path = Path::new(file);
            if path.is_absolute() {
                file.clone()
            } else {
                cwd.as_ref()
                    .map(|dir| dir.join(path))
                    .unwrap_or_else(|| PathBuf::from(file))
                    .to_string_lossy()
                    .into_owned()
            }
        })
        .collect()
}

/// The element a form action works on in Firefox, reached over WebDriver BiDi.
pub(super) struct FirefoxControl<'a> {
    state: &'a mut DaemonState,
    name: &'a str,
    target: Target,
}

impl<'a> FirefoxControl<'a> {
    /// Resolves the element the selector or ref `name` names.
    pub(super) async fn resolve(state: &'a mut DaemonState, name: &'a str) -> Result<Self, String> {
        let target = resolve_target(state, name).await?;
        Ok(Self {
            state,
            name,
            target,
        })
    }

    fn session(&mut self) -> Result<&mut BidiSession, CallError> {
        session(self.state).map_err(CallError::Failed)
    }
}

/// Sorts a BiDi failure: a node or frame that is gone is not a failure of an
/// action that already happened.
fn bidi_error(error: BidiError) -> CallError {
    match error.code.as_deref() {
        Some("no such node" | "no such frame" | "no such context" | "no such window") => {
            CallError::Gone
        }
        _ => CallError::Failed(error.to_string()),
    }
}

/// Sorts a failure to find the element again: a stale ref or a selector that
/// matches nothing means it is gone.
fn resolve_error(error: String) -> CallError {
    let lower = error.to_lowercase();
    if ["element not found", "stale ref", "could not locate element"]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        CallError::Gone
    } else {
        CallError::Failed(error)
    }
}

impl FormControl for FirefoxControl<'_> {
    fn target(&self) -> &str {
        self.name
    }

    async fn call(&mut self, js: &str, args: Vec<Value>) -> Result<Value, CallError> {
        let target = self.target.clone();
        let ff = self.session()?;
        let reply = ff
            .race_prompt(&target.context, async {
                Ok(ff
                    .bidi
                    .run_function(&target.context, js, target.node_ref(), args)
                    .await)
            })
            .await
            .map_err(CallError::Failed)?;
        match reply {
            None => Err(CallError::Dialog),
            Some(Ok(Script::Returned(value))) => Ok(value),
            Some(Ok(Script::Threw(_))) => Err(CallError::Threw),
            Some(Err(error)) => Err(bidi_error(error)),
        }
    }

    async fn bind(&mut self, js: &str) -> Result<(), CallError> {
        let value = self.call(js, Vec::new()).await?;
        if let Some(shared_id) = value["sharedId"].as_str() {
            self.target.shared_id = shared_id.to_string();
        }
        Ok(())
    }

    async fn rebind(&mut self) -> Result<(), CallError> {
        self.target = resolve_target(self.state, self.name)
            .await
            .map_err(resolve_error)?;
        Ok(())
    }

    async fn insert_text(&mut self, text: &str) -> Result<(), CallError> {
        let target = self.target.clone();
        let ff = self.session()?;
        if literal_edit_in_context(ff, &target.context, Some(&target), text, true)
            .await
            .map_err(resolve_error)?
        {
            return Err(CallError::Dialog);
        }
        Ok(())
    }

    fn owns_editor_replace(&self) -> bool {
        true
    }

    async fn delete_selection(&mut self) -> Result<(), CallError> {
        let target = self.target.clone();
        let ff = self.session()?;
        if perform_actions(ff, &target.context, key_chord_actions("Backspace"))
            .await
            .map_err(resolve_error)?
        {
            return Err(CallError::Dialog);
        }
        Ok(())
    }

    async fn type_text(&mut self, text: &str, delay_ms: Option<u64>) -> Result<(), CallError> {
        let target = self.target.clone();
        let ff = self.session()?;
        send_text(ff, Some(&target), text, delay_ms)
            .await
            .map_err(resolve_error)
    }

    async fn click(&mut self) -> Result<(f64, f64), CallError> {
        let target = self.target.clone();
        let outcome = act_element(
            self.state,
            &target,
            self.name,
            PointerAction::Check,
            pointer_click(
                &Origin::Element(target.shared_id.clone()),
                MouseButton::Left,
                1,
            ),
            json!({}),
        )
        .await
        .map_err(CallError::Failed)?;
        if outcome.dialog_opened {
            return Err(CallError::Dialog);
        }
        Ok((self.state.mouse_state.x, self.state.mouse_state.y))
    }
}

/// Focuses the element and replaces its value with literal text.
pub async fn fill(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let selector = require(cmd, "selector")?;
    let value = require(cmd, "value")?;
    let mut control = FirefoxControl::resolve(state, selector).await?;
    let outcome = Box::pin(forms::fill(&mut control, value)).await?;
    Ok(chrome::form_response(
        state,
        json!({ "filled": selector }),
        outcome,
    ))
}

/// Focuses the element and types `text`, optionally clearing first.
pub async fn type_text(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let selector = require(cmd, "selector")?;
    let text = require(cmd, "text")?;
    let clear = cmd.get("clear").and_then(Value::as_bool).unwrap_or(false);
    let delay = cmd.get("delay").and_then(Value::as_u64);
    let mut control = FirefoxControl::resolve(state, selector).await?;
    let outcome = Box::pin(forms::type_text(&mut control, text, clear, delay)).await?;
    Ok(chrome::form_response(
        state,
        json!({ "typed": text }),
        outcome,
    ))
}

/// Presses a key or chord such as `Control+a` on the active tab.
pub async fn press(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let key = require(cmd, "key")?;
    let ff = session(state)?;
    perform_actions(ff, ff.contexts.active(), key_chord_actions(key)).await?;
    Ok(json!({ "pressed": key }))
}

/// Sends one keyDown event for `key`.
pub async fn keydown(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let key = require(cmd, "key")?;
    let ff = session(state)?;
    perform_actions(ff, ff.contexts.active(), key_event_actions("keyDown", key)).await?;
    Ok(json!({ "keydown": key }))
}

/// Sends one keyUp event for `key`.
pub async fn keyup(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let key = require(cmd, "key")?;
    let ff = session(state)?;
    perform_actions(ff, ff.contexts.active(), key_event_actions("keyUp", key)).await?;
    Ok(json!({ "keyup": key }))
}

/// Handles the `keyboard` options: typing text, inserting text or one key event.
pub async fn keyboard(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    match cmd.get("subaction").and_then(Value::as_str) {
        Some("type") => {
            let text = require(cmd, "text")?;
            let ff = session(state)?;
            send_text(ff, None, text, None).await?;
            Ok(json!({ "typed": text }))
        }
        Some("insertText") => inserttext(cmd, state).await,
        _ => {
            let mut event = cmd.clone();
            event["type"] = cmd["eventType"].clone();
            input_keyboard(&event, state).await
        }
    }
}

/// Sends one raw key event from the `input_keyboard` options.
pub async fn input_keyboard(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let event_type = cmd.get("type").and_then(Value::as_str).unwrap_or("keyDown");
    if event_type == "char" {
        let text = require(cmd, "text")?;
        let ff = session(state)?;
        literal_edit(ff, None, text, false).await?;
        return Ok(json!({ "dispatched": event_type }));
    }
    let key = key_from_raw(&raw_key(cmd))?;
    let ff = session(state)?;
    perform_actions(
        ff,
        ff.contexts.active(),
        key_event_actions(event_type, &key),
    )
    .await?;
    Ok(json!({ "dispatched": event_type }))
}

/// Types `text` into the active tab without targeting an element.
pub async fn inserttext(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let text = require(cmd, "text")?;
    let ff = session(state)?;
    if !text.is_empty() {
        literal_edit(ff, None, text, false).await?;
    }
    Ok(json!({ "inserted": true }))
}

/// Selects one or more options in a select, combobox or listbox.
pub async fn select(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let selector = require(cmd, "selector")?;
    let values = chrome::select_values(cmd);
    let by = chrome::select_by(cmd)?;
    let mut control = FirefoxControl::resolve(state, selector).await?;
    let outcome = forms::select(&mut control, &values, by).await;
    chrome::select_response(state, values, outcome)
}

/// Checks a checkbox or radio unless it is already checked.
pub async fn check(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    set_checked(cmd, state, true).await
}

/// Unchecks a checkbox or radio only when it is checked.
pub async fn uncheck(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    set_checked(cmd, state, false).await
}

async fn set_checked(cmd: &Value, state: &mut DaemonState, want: bool) -> Result<Value, String> {
    let selector = require(cmd, "selector")?;
    let mut control = FirefoxControl::resolve(state, selector).await?;
    let outcome = Box::pin(forms::set_checked(&mut control, want)).await?;
    let key = if want { "checked" } else { "unchecked" };
    Ok(chrome::toggle_response(state, key, selector, &outcome))
}

/// Uploads files to a file input with `input.setFiles`.
pub async fn upload(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let _ = session(state)?;
    let selector = require(cmd, "selector")?;
    let files = upload_files(cmd);
    let paths = absolute_files(&files);
    let warning = check_upload_files(&files, upload_browser_is_remote(state))?;
    let target = resolve_target(state, selector).await?;
    let ff = session(state)?;
    let shape = ff
        .bidi
        .call_function_on_in_sandbox(
            &target.context,
            SANDBOX,
            FILE_INPUT_PROBE_JS,
            target.node_ref(),
        )
        .await?;
    ensure_file_input_shape(
        selector,
        shape["name"].as_str().unwrap_or(""),
        shape["type"].as_str(),
    )?;
    let params = json!({
        "context": target.context,
        "element": target.node_ref(),
        "files": paths,
    });
    let _ = ff
        .race_prompt(&target.context, ff.bidi.send("input.setFiles", params))
        .await?;
    if let Some(warning) = warning {
        state.push_action_warning(&warning);
    }
    Ok(json!({ "uploaded": files.len(), "selector": selector }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::bidi::contexts::Contexts;
    use crate::native::bidi::session::tests::{fake_session, fake_session_with, Calls};
    use crate::native::browser::precondition_code;
    use std::sync::{Arc, Mutex};

    fn state_with(ff: BidiSession) -> DaemonState {
        let mut state = DaemonState::new();
        state.bidi = Some(ff);
        state
    }

    fn script(remote: Value) -> Value {
        json!({ "type": "success", "result": remote })
    }

    fn remote(value: Value) -> Value {
        serde_json::to_value(crate::native::bidi::types::LocalValue::from(&value)).unwrap()
    }

    fn file_input_shape(name: &str, input_type: Option<&str>) -> Value {
        let input_type = match input_type {
            Some(value) => json!({ "type": "string", "value": value }),
            None => json!({ "type": "null" }),
        };
        json!({
            "type": "object",
            "value": [
                ["name", { "type": "string", "value": name }],
                ["type", input_type],
            ],
        })
    }

    fn upload_responder(shape: Value) -> impl Fn(&Value) -> Value + Send + 'static {
        move |req: &Value| match req["method"].as_str() {
            Some("script.callFunction") => {
                let js = req["params"]["functionDeclaration"].as_str().unwrap_or("");
                if js == FILE_INPUT_PROBE_JS {
                    script(shape.clone())
                } else if js.starts_with("() =>") {
                    script(json!({ "type": "node", "sharedId": "node-1" }))
                } else {
                    script(json!({ "type": "undefined" }))
                }
            }
            _ => json!({}),
        }
    }

    fn focused_leaf_reply() -> Value {
        script(json!({
            "type": "object",
            "value": [
                ["iframe", {"type": "boolean", "value": false}],
                ["child", {"type": "null"}]
            ]
        }))
    }

    fn node_responder(req: &Value) -> Value {
        match req["method"].as_str() {
            Some("script.callFunction") => {
                let js = req["params"]["functionDeclaration"].as_str().unwrap_or("");
                if js == FOCUSED_FRAME_CONTEXT_JS {
                    focused_leaf_reply()
                } else if js.starts_with("() =>") {
                    script(json!({"type": "node", "sharedId": "node-1"}))
                } else if js.contains("function(text, replace, useActive)") {
                    script(json!({"type": "string", "value": "ok"}))
                } else {
                    script(json!({"type": "undefined"}))
                }
            }
            _ => json!({}),
        }
    }

    fn connected_node_responder(req: &Value) -> Value {
        if req["method"] == "script.callFunction"
            && req["params"]["functionDeclaration"]
                .as_str()
                .is_some_and(|js| js == super::super::target::IN_DOCUMENT_JS)
        {
            script(json!({"type": "boolean", "value": true}))
        } else {
            node_responder(req)
        }
    }

    fn assert_all(calls: &Calls, expected: &[&str]) {
        assert_eq!(*calls.lock().unwrap(), expected);
    }

    #[test]
    fn select_values_accept_arrays_strings_and_a_single_value() {
        use crate::native::actions::select_values;
        assert_eq!(select_values(&json!({"values": ["s", "m"]})), ["s", "m"]);
        assert_eq!(select_values(&json!({"values": "s"})), ["s"]);
        assert_eq!(select_values(&json!({"value": "m"})), ["m"]);
        assert!(select_values(&json!({})).is_empty());
    }

    #[test]
    fn relative_upload_paths_become_absolute() {
        let absolute = std::env::temp_dir()
            .join("already")
            .join("absolute.txt")
            .to_string_lossy()
            .into_owned();
        let files = vec!["fixture.txt".to_string(), absolute.clone()];
        let paths = absolute_files(&files);
        assert!(Path::new(&paths[0]).is_absolute(), "{}", paths[0]);
        assert!(paths[0].ends_with("fixture.txt"));
        assert!(Path::new(&files[1]).is_absolute(), "{}", files[1]);
        assert_eq!(paths[1], absolute);
    }

    #[tokio::test]
    async fn insert_text_scripts_the_literal_text_without_key_events() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let (ff, _tx, calls) = fake_session_with(move |req| {
            if req["method"] == "script.callFunction" {
                log.lock().unwrap().push(req["params"].clone());
                if req["params"]["functionDeclaration"] == FOCUSED_FRAME_CONTEXT_JS {
                    return focused_leaf_reply();
                }
            }
            json!({"type": "success", "result": {"type": "string", "value": "ok"}})
        })
        .await;
        let mut state = state_with(ff);

        inserttext(&json!({"text": "a\n\tb"}), &mut state)
            .await
            .unwrap();
        keyboard(
            &json!({"subaction": "insertText", "text": "c\nd"}),
            &mut state,
        )
        .await
        .unwrap();

        assert_eq!(*calls.lock().unwrap(), ["script.callFunction"; 4]);
        let params: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p["functionDeclaration"] != FOCUSED_FRAME_CONTEXT_JS)
            .cloned()
            .collect();
        assert_eq!(params.len(), 2);
        assert_eq!(params[0]["target"]["sandbox"], SANDBOX);
        assert_eq!(params[1]["target"]["sandbox"], SANDBOX);
        assert_eq!(
            params[0]["arguments"][0],
            json!({"type": "string", "value": "a\n\tb"})
        );
        assert_eq!(
            params[1]["arguments"][0],
            json!({"type": "string", "value": "c\nd"})
        );
    }

    #[tokio::test]
    async fn key_commands_send_bidi_key_actions_and_return_chrome_shapes() {
        let (ff, _tx, calls) = fake_session_with(node_responder).await;
        let mut state = state_with(ff);

        assert_eq!(
            press(&json!({"key": "Control+a"}), &mut state)
                .await
                .unwrap(),
            json!({"pressed": "Control+a"})
        );
        assert_eq!(
            keydown(&json!({"key": "Tab"}), &mut state).await.unwrap(),
            json!({"keydown": "Tab"})
        );
        assert_eq!(
            keyup(&json!({"key": "Shift"}), &mut state).await.unwrap(),
            json!({"keyup": "Shift"})
        );
        assert_eq!(
            keyboard(&json!({"subaction": "type", "text": "hi"}), &mut state)
                .await
                .unwrap(),
            json!({"typed": "hi"})
        );
        assert_eq!(
            keyboard(
                &json!({"subaction": "insertText", "text": "hi"}),
                &mut state
            )
            .await
            .unwrap(),
            json!({"inserted": true})
        );
        assert_eq!(
            keyboard(&json!({"eventType": "keyUp", "key": "Enter"}), &mut state)
                .await
                .unwrap(),
            json!({"dispatched": "keyUp"})
        );
        assert_eq!(
            input_keyboard(&json!({"type": "keyDown", "key": "a"}), &mut state)
                .await
                .unwrap(),
            json!({"dispatched": "keyDown"})
        );
        assert_eq!(
            inserttext(&json!({"text": ""}), &mut state).await.unwrap(),
            json!({"inserted": true})
        );
        assert_eq!(
            inserttext(&json!({"text": "x"}), &mut state).await.unwrap(),
            json!({"inserted": true})
        );

        assert_all(
            &calls,
            &[
                "input.performActions",
                "input.performActions",
                "input.performActions",
                "script.callFunction",
                "script.callFunction",
                "script.callFunction",
                "script.callFunction",
                "script.callFunction",
                "input.performActions",
                "input.performActions",
                "script.callFunction",
                "script.callFunction",
            ],
        );
    }

    #[tokio::test]
    async fn input_keyboard_dispatches_the_key_a_physical_code_names() {
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = requests.clone();
        let (ff, _tx, _) = fake_session_with(move |request: &Value| {
            captured.lock().unwrap().push(request.clone());
            json!({})
        })
        .await;
        let mut state = state_with(ff);

        assert_eq!(
            input_keyboard(&json!({"type": "keyDown", "code": "KeyA"}), &mut state)
                .await
                .unwrap(),
            json!({"dispatched": "keyDown"})
        );
        assert_eq!(
            input_keyboard(&json!({"type": "keyUp", "code": "ShiftLeft"}), &mut state)
                .await
                .unwrap(),
            json!({"dispatched": "keyUp"})
        );
        assert_eq!(
            input_keyboard(&json!({"type": "keyDown", "code": "Launch42"}), &mut state)
                .await
                .unwrap_err(),
            "Raw key code Launch42 is not supported on BiDi"
        );
        assert_eq!(
            requests.lock().unwrap()[0]["params"]["actions"],
            json!([{ "type": "key", "id": "key", "actions": [
                { "type": "keyDown", "value": "a" }
            ] }])
        );
        assert_eq!(
            requests.lock().unwrap()[1]["params"]["actions"],
            json!([{ "type": "key", "id": "key", "actions": [
                { "type": "keyUp", "value": "\u{E008}" }
            ] }])
        );
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn key_commands_require_their_arguments() {
        let (ff, _tx, calls) = fake_session().await;
        let mut state = state_with(ff);
        assert_eq!(
            press(&json!({}), &mut state).await.unwrap_err(),
            "Missing 'key' parameter"
        );
        assert_eq!(
            keydown(&json!({}), &mut state).await.unwrap_err(),
            "Missing 'key' parameter"
        );
        assert_eq!(
            keyup(&json!({}), &mut state).await.unwrap_err(),
            "Missing 'key' parameter"
        );
        assert_eq!(
            inserttext(&json!({}), &mut state).await.unwrap_err(),
            "Missing 'text' parameter"
        );
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn fill_and_type_resolve_snapshot_refs() {
        let (mut ff, _tx, _calls) = fake_session_with(connected_node_responder).await;
        ff.refs
            .insert(("ctx-active".into(), "node-1".into(), "node-1".into()), 7);
        let mut state = state_with(ff);
        state
            .ref_map
            .add_with_frame("e1".into(), Some(7), "textbox", "Email", None, None);

        assert_eq!(
            fill(&json!({"selector": "@e1", "value": "a@b.c"}), &mut state)
                .await
                .unwrap(),
            json!({"filled": "@e1"})
        );
        assert_eq!(
            type_text(&json!({"selector": "@e1", "text": "ok"}), &mut state)
                .await
                .unwrap(),
            json!({"typed": "ok"})
        );
    }

    #[tokio::test]
    async fn fill_contenteditable_routes_to_child_frame_and_replaces_once() {
        let editor = Arc::new(Mutex::new("old".to_string()));
        let focused = Arc::new(Mutex::new(false));
        let trace = Arc::new(Mutex::new(Vec::<String>::new()));
        let (text, focus, log) = (editor.clone(), focused.clone(), trace.clone());
        let (mut ff, _tx, _calls) = fake_session_with(move |req| {
            let method = req["method"].as_str().unwrap();
            let ctx = match method {
                "script.callFunction" => req["params"]["target"]["context"].as_str(),
                "input.performActions" => req["params"]["context"].as_str(),
                other => panic!("unexpected BiDi method: {other}"),
            }
            .unwrap_or("");
            assert_eq!(ctx, "ctx-child", "{req}");
            let put = |entry: String| log.lock().unwrap().push(entry);
            if method == "input.performActions" {
                assert_eq!(
                    req["params"]["actions"],
                    json!([{ "type": "key", "id": "key", "actions": [
                        { "type": "keyDown", "value": "\u{E003}" },
                        { "type": "keyUp", "value": "\u{E003}" }
                    ] }])
                );
                put(format!("performActions({ctx}, \u{E003})"));
                *text.lock().unwrap() = String::new();
                return json!({});
            }
            let js = req["params"]["functionDeclaration"].as_str().unwrap_or("");
            if js == crate::native::bidi::target::IN_DOCUMENT_JS {
                return script(remote(json!(true)));
            }
            if js == "() => document" {
                return script(json!({"type": "node", "sharedId": "doc-child"}));
            }
            if js == LITERAL_EDIT_JS {
                let args = req["params"]["arguments"].as_array().unwrap();
                assert_eq!(args.len(), 3, "unexpected LITERAL_EDIT_JS args: {args:?}");
                let value = args[0]["value"].as_str().unwrap();
                let replace = args[1]["value"].as_bool().unwrap();
                let use_active = args[2]["value"].as_bool().unwrap();
                let entry = format!("literalEdit({ctx}, [{value:?}, {replace}, {use_active}])");
                put(entry);
                let mut editor = text.lock().unwrap();
                *editor = if replace {
                    value.to_string()
                } else {
                    format!("{}{value}", *editor)
                };
                return script(remote(json!("ok")));
            }
            if js.contains("selectEditorContents(this)") {
                let args = req["params"]["arguments"].as_array().unwrap();
                assert_eq!(args.len(), 1, "unexpected prepare args: {args:?}");
                let select = args[0]["value"].as_bool().unwrap();
                put(format!("prepare({select})"));
                let selected = *focus.lock().unwrap();
                return script(remote(json!({"kind": "editor", "selected": selected})));
            }
            if js.contains("boxOf(el)") {
                let value = text.lock().unwrap().clone();
                let focused = *focus.lock().unwrap();
                return script(remote(json!({
                    "maxLength": -1,
                    "contentEditable": true,
                    "focused": focused,
                    "editorEmpty": value.is_empty(),
                    "value": value,
                })));
            }
            if js.contains("const deep") {
                *focus.lock().unwrap() = true;
                return script(remote(json!({"landed": true})));
            }
            if js.contains("neverText") {
                return script(remote(json!({})));
            }
            if js.contains("return el;") {
                return script(json!({"type": "node", "sharedId": "node-1"}));
            }
            panic!("unexpected script: {js}");
        })
        .await;
        ff.contexts = Contexts::from_tree(&json!({"contexts": [{
            "context": "ctx-active",
            "url": "https://example.com",
            "children": [{"context": "ctx-child", "url": "https://example.com"}]
        }]}))
        .unwrap();
        ff.refs
            .insert(("ctx-child".into(), "node-1".into(), "doc-child".into()), 7);
        let mut state = state_with(ff);
        let refs = &mut state.ref_map;
        refs.add_with_frame("e1".into(), Some(7), "textbox", "Editor", None, None);

        let empty = fill(&json!({"selector": "@e1", "value": ""}), &mut state).await;
        assert_eq!(empty.unwrap(), json!({"filled": "@e1"}));
        assert_eq!(state.take_action_warning(), None);
        let first = trace.lock().unwrap().clone();
        assert_eq!(first.len(), 2);
        assert_eq!(first[0], "prepare(true)");
        assert_eq!(first[1], "performActions(ctx-child, \u{E003})");
        let full = fill(&json!({"selector": "@e1", "value": "hello"}), &mut state).await;
        assert_eq!(full.unwrap(), json!({"filled": "@e1"}));
        assert_eq!(state.take_action_warning(), None);
        let all = trace.lock().unwrap().clone();
        assert_eq!(all.len(), 4);
        assert_eq!(all[2], "prepare(false)");
        assert_eq!(all[3], "literalEdit(ctx-child, [\"hello\", true, false])");
        assert_eq!(*editor.lock().unwrap(), "hello");
    }

    #[tokio::test]
    async fn typed_keys_stop_once_the_target_document_is_replaced() {
        let (ff, _tx, calls) = fake_session_with(|req| {
            if req["params"]["functionDeclaration"] == SAME_DOCUMENT_JS {
                script(json!({"type": "boolean", "value": false}))
            } else {
                node_responder(req)
            }
        })
        .await;
        let mut state = state_with(ff);

        type_text(&json!({"selector": "#a", "text": "\n"}), &mut state)
            .await
            .unwrap();

        assert!(!calls
            .lock()
            .unwrap()
            .contains(&"input.performActions".to_string()));
    }

    #[tokio::test]
    async fn select_returns_the_requested_values() {
        let (ff, _tx, _calls) = fake_session_with(node_responder).await;
        let mut state = state_with(ff);
        let result = select(
            &json!({"selector": "#sizes", "values": ["s", "m"]}),
            &mut state,
        )
        .await
        .unwrap();
        assert_eq!(result, json!({"selected": ["s", "m"]}));
    }

    #[tokio::test]
    async fn upload_resolves_files_and_reports_how_many_were_set() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        std::fs::write(&first, "one").unwrap();
        std::fs::write(&second, "two").unwrap();
        let (ff, _tx, calls) =
            fake_session_with(upload_responder(file_input_shape("INPUT", Some("file")))).await;
        let mut state = state_with(ff);
        let result = upload(
            &json!({
                "selector": "input[type=file]",
                "files": [first.to_string_lossy(), second.to_string_lossy()],
            }),
            &mut state,
        )
        .await
        .unwrap();
        assert_eq!(
            result,
            json!({"uploaded": 2, "selector": "input[type=file]"})
        );
        assert_all(
            &calls,
            &[
                "script.callFunction",
                "script.callFunction",
                "input.setFiles",
            ],
        );
    }

    #[tokio::test]
    async fn upload_missing_file_returns_file_not_found_without_bidi_calls() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("ghost.txt");
        let (ff, _tx, calls) =
            fake_session_with(upload_responder(file_input_shape("INPUT", Some("file")))).await;
        let mut state = state_with(ff);
        let error = upload(
            &json!({
                "selector": "#f",
                "files": [missing.to_string_lossy()],
            }),
            &mut state,
        )
        .await
        .unwrap_err();
        assert_eq!(precondition_code(&error), Some("file_not_found"), "{error}");
        assert!(error.contains("does not exist"), "{error}");
        let made = calls.lock().unwrap().clone();
        assert!(made.is_empty(), "{made:?}");
    }

    #[tokio::test]
    async fn upload_non_file_element_returns_not_file_input() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("real.txt");
        std::fs::write(&file, "content").unwrap();
        for (shape, found) in [
            (file_input_shape("DIV", None), "<div>"),
            (file_input_shape("INPUT", Some("text")), "<input type=text>"),
        ] {
            let (ff, _tx, calls) = fake_session_with(upload_responder(shape)).await;
            let mut state = state_with(ff);
            let error = upload(
                &json!({
                    "selector": "#target",
                    "files": [file.to_string_lossy()],
                }),
                &mut state,
            )
            .await
            .unwrap_err();
            assert_eq!(precondition_code(&error), Some("not_file_input"), "{error}");
            assert!(error.contains(found), "{error}");
            assert_all(&calls, &["script.callFunction", "script.callFunction"]);
        }
    }
}
