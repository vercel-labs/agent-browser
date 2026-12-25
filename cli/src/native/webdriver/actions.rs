//! Core agent actions on a W3C WebDriver Classic session.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use base64::Engine;
use reqwest::Method;
use serde_json::{json, Value};
use tokio::time::{sleep, Instant};
use url::Url;

use super::appium::AppiumManager;
use super::backend::{
    is_stale, pointer_move, whole, ClassicPinState, ElementHandle, WebDriverSession,
};
use super::client::ELEMENT_KEY;
use crate::native::actions::{self as chrome, DaemonState};
use crate::native::bidi::input;
use crate::native::browser::{format_tab_id, TabRef};
use crate::native::command_spec;
use crate::native::cookies::Cookie;
use crate::native::diff;
use crate::native::element::{self, parse_ref, RefMap};
use crate::native::forms;
use crate::native::interaction;
use crate::native::page::Page;
use crate::native::page_commands;
use crate::native::pointer::{ClickPlan, MouseButton};
use crate::native::screenshot::{self, screenshot_options};
use crate::native::state as saved_state;

const TAB_GONE: &str =
    "tab_gone: the pinned tab was closed; run tab_new or tab_switch to select another tab";

/// Repairs the pinned window and caller frame chain before a policy check or action.
pub(crate) async fn prepare_session_for_policy(
    action: &str,
    state: &mut DaemonState,
) -> Result<(), String> {
    let skips_pin = matches!(
        action,
        "tab_list" | "tab_new" | "tab_switch" | "window_new" | "close"
    );
    let skips_frames = skips_pin || matches!(action, "tab_close" | "dialog");
    let pinned = state.pin_tab || state.settings.pin_tab();
    if let Some(wb) = state.webdriver.as_mut() {
        if !pinned {
            wb.set_pin_off();
        } else if !skips_pin {
            enforce_pin(wb).await?;
        }
        if !skips_frames {
            wb.ensure_active_frames().await?;
        }
    }
    Ok(())
}

/// Runs one action against the WebDriver session in `state`.
pub async fn execute(action: &str, cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    prepare_session_for_policy(action, state).await?;
    if let Some(command) = command_spec::shared(action) {
        return page_commands::run(command, cmd, state).await;
    }
    match action {
        "navigate" => navigate(cmd, state).await,
        "content" => content(state).await,
        "evaluate" => evaluate(cmd, state).await,
        "snapshot" => snapshot(cmd, state).await,
        "screenshot" => screenshot(cmd, state).await,
        "click" => click(cmd, state, 1).await,
        "dblclick" => click(cmd, state, 2).await,
        "fill" => fill(cmd, state).await,
        "hover" => hover(cmd, state).await,
        "back" => history(state, -1).await,
        "forward" => history(state, 1).await,
        "reload" => reload(state).await,
        "cookies_get" => cookies_get(cmd, state).await,
        "cookies_set" => cookies_set(cmd, state).await,
        "cookies_clear" => cookies_clear(state).await,
        "type" => type_text(cmd, state).await,
        "press" => press(cmd, state).await,
        "keydown" => key_event(cmd, state, "keyDown").await,
        "keyup" => key_event(cmd, state, "keyUp").await,
        "keyboard" => keyboard(cmd, state).await,
        "inserttext" => insert_text(cmd, state).await,
        "select" => select(cmd, state, false).await,
        "multiselect" => select(cmd, state, true).await,
        "check" => set_checked(cmd, state, true).await,
        "uncheck" => set_checked(cmd, state, false).await,
        "scroll" => scroll(cmd, state).await,
        "mouse" => mouse(cmd, state).await,
        "mousemove" => mousemove(cmd, state).await,
        "mousedown" => mouse_button_event(cmd, state, true).await,
        "mouseup" => mouse_button_event(cmd, state, false).await,
        "wheel" => wheel(cmd, state).await,
        "drag" => drag(cmd, state).await,
        "tap" => tap(cmd, state).await,
        "swipe" => swipe(cmd, state).await,
        "upload" => upload(cmd, state).await,
        "tab_list" => tab_list(state).await,
        "tab_new" => tab_new(cmd, state).await,
        "tab_switch" => tab_switch(cmd, state).await,
        "tab_close" => tab_close(cmd, state).await,
        "window_new" => window_new(cmd, state).await,
        "bringtofront" => bring_to_front(state).await,
        "frame" => frame(cmd, state).await,
        "mainframe" => main_frame(state).await,
        "viewport" => viewport(cmd, state).await,
        "dialog" => dialog(cmd, state).await,
        "setcontent" => set_content(cmd, state).await,
        "addscript" => add_asset(cmd, state, "script").await,
        "addstyle" => add_asset(cmd, state, "style").await,
        "pdf" => pdf(cmd, state).await,
        "diff_snapshot" => diff_snapshot(cmd, state).await,
        "diff_url" => diff_url(cmd, state).await,
        "diff_screenshot" => diff_screenshot(cmd, state).await,
        "state_save" => state_save(cmd, state).await,
        "state_load" => state_load(cmd, state).await,
        _ => Err(format!(
            "`{}` is not supported on the WebDriver backend",
            action
        )),
    }
}

fn session(state: &DaemonState) -> Result<&WebDriverSession, String> {
    state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())
}

fn finish_after_restore<T>(
    result: Result<T, String>,
    restored: Result<(), String>,
) -> Result<T, String> {
    match (result, restored) {
        (result, Ok(())) => result,
        (Ok(_), Err(restore)) => Err(restore),
        (Err(error), Err(restore)) => Err(format!(
            "{error} (also failed to restore browser context: {restore})"
        )),
    }
}

fn selector(cmd: &Value) -> Result<&str, String> {
    cmd.get("selector")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing 'selector' parameter".to_string())
}

fn arg<'a>(cmd: &'a Value, key: &str) -> Result<&'a str, String> {
    cmd.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing '{key}' parameter"))
}

/// Wraps a `function() {}` source so it runs with the element as `this` and `arguments[0]`.
fn call_fn(source: &str, extra_args: usize) -> String {
    let mut script = format!("return ({source}).call(arguments[0]");
    for index in 1..=extra_args {
        script.push_str(&format!(", arguments[{index}]"));
    }
    script.push_str(");");
    script
}

/// Calls the `function() {}` source `function` with `target` as `this` and `args` as its arguments.
pub(crate) async fn call_on(
    wb: &mut WebDriverSession,
    refs: &RefMap,
    target: &str,
    function: &str,
    args: Vec<Value>,
) -> Result<Value, String> {
    let script = call_fn(function, args.len());
    wb.call_on_element(refs, target, &script, args).await
}

/// Evaluates `expression` in the top-level document, then returns to the caller's frame chain.
pub(crate) async fn eval_top(wb: &mut WebDriverSession, expression: &str) -> Result<Value, String> {
    if wb.active_frames.is_empty() {
        return wb.evaluate(expression).await;
    }
    WebDriverSession::enter(wb.client(), &[]).await?;
    let result = wb.evaluate(expression).await;
    finish_after_restore(result, wb.restore_active_frames().await)
}

fn pointer_source(kind: &str, actions: Vec<Value>) -> Value {
    json!([{
        "type": "pointer",
        "id": kind,
        "parameters": { "pointerType": kind },
        "actions": actions,
    }])
}

fn move_to(x: f64, y: f64) -> Result<Value, String> {
    pointer_move(x, y, json!("viewport"), 0)
}

fn mouse_button_number(button: &str) -> u8 {
    match button {
        "right" => 2,
        "middle" => 1,
        "back" => 3,
        "forward" => 4,
        _ => 0,
    }
}

async fn navigate(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url = arg(cmd, "url")?;

    state.ensure_navigation_allowed(url).await?;

    state.webmcp.clear_invocations();
    state.ref_map.invalidate_all_documents();
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    capture_current_document_bounded(wb).await;
    wb.navigate(url).await?;
    wb.clear_frames();
    let new_url = wb.get_url().await.unwrap_or_else(|_| url.to_string());
    let title = wb.get_title().await.unwrap_or_default();
    state.active_frame_id = None;
    Ok(json!({ "url": new_url, "title": title }))
}

async fn content(state: &DaemonState) -> Result<Value, String> {
    let wb = session(state)?;
    let html = wb.get_content().await?;
    let url = wb.get_url().await.unwrap_or_default();
    Ok(json!({ "html": html, "origin": url }))
}

async fn evaluate(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let script = arg(cmd, "script")?;
    let wb = session(state)?;
    let result = wb.evaluate(script).await?;
    let url = wb.get_url().await.unwrap_or_default();
    Ok(json!({ "result": result, "origin": url }))
}

async fn snapshot_tab_key(wb: &WebDriverSession) -> Result<String, String> {
    let sid = wb.session_key()?;
    let handle = active_handle(wb).await?;
    Ok(format!("{sid}:{handle}"))
}

async fn snapshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let options = chrome::snapshot_options(cmd);
    let previous_refs = state.ref_map.ref_ids();
    let mut staged = state.ref_map.for_snapshot();
    let (output, url, session_id) = {
        let policy_gate = state
            .policy
            .as_ref()
            .map(|policy| (policy, &state.confirmed_policy_actions));
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        let (output, url) = wb
            .snapshot_with_policy(&options, &mut staged, policy_gate)
            .await?;
        let session_id = snapshot_tab_key(wb).await?;
        (output, url, session_id)
    };
    state.ref_map = staged;
    chrome::snapshot_response(cmd, state, session_id, &options, previous_refs, output, url)
}

async fn screenshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let annotate = cmd
        .get("annotate")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let if_changed = cmd
        .get("ifChanged")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let threshold = cmd.get("threshold").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let signature = format!(
        "selector={:?};fullPage={};annotate={}",
        cmd.get("selector").and_then(|v| v.as_str()),
        cmd.get("fullPage")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        annotate
    );

    let mut options = screenshot_options(cmd)?;
    let format_warning = options.format_warning.take();

    if annotate {
        return Err(
            "Annotated screenshots are not yet implemented on the WebDriver backend".to_string(),
        );
    }
    if options.full_page {
        return Err("Full-page screenshots are not supported over WebDriver Classic".to_string());
    }

    // Leave `path` unset when the caller named no file: `save_screenshot` then
    // resolves `--screenshot-dir`/`AGENT_BROWSER_SCREENSHOT_DIR` or the shared
    // default directory, instead of a POSIX-only temp path.
    let mut base64 = match options.selector.as_deref() {
        Some(selector) => {
            let wb = state
                .webdriver
                .as_mut()
                .ok_or_else(|| "Browser not launched".to_string())?;
            wb.element_screenshot(&state.ref_map, selector).await?
        }
        None => session(state)?.screenshot().await?,
    };
    if options.format == "jpeg" {
        base64 = screenshot::png_screenshot_base64_to_jpeg(&base64, options.quality)?;
    }

    let result = screenshot::ScreenshotResult {
        base64,
        annotations: Vec::new(),
    };
    let mut response = if if_changed {
        // Key the baseline per tab, like the other backends, so two tabs never
        // share one delta state.
        let session_id = snapshot_tab_key(session(state)?).await?;
        chrome::observe_screenshot(
            state,
            session_id,
            signature,
            &result.base64,
            threshold,
            &options,
        )?
    } else {
        json!({ "path": screenshot::save_screenshot(&result.base64, &options)? })
    };
    if !result.annotations.is_empty() {
        response["annotations"] = serde_json::to_value(&result.annotations)
            .map_err(|e| format!("Failed to serialize annotations: {}", e))?;
    }
    if let Some(warning) = format_warning {
        state.push_action_warning(&warning);
    }
    Ok(response)
}

async fn click(cmd: &Value, state: &mut DaemonState, default_count: u8) -> Result<Value, String> {
    let plan = ClickPlan::from_command(cmd, default_count)?;
    let sel = selector(cmd)?;
    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    match plan {
        ClickPlan::Pointer(spec) if spec.button == MouseButton::Left && spec.modifiers.mask() == 0 => {
            wb.click_count(ref_map, sel, spec.count).await?;
            Ok(json!({ "clicked": sel }))
        }
        ClickPlan::Pointer(_) => Err(
            "The Safari and iOS backends only support a plain left click; --button and --modifiers need a Chrome session"
                .to_string(),
        ),
        ClickPlan::NewTab => Err(
            "The Safari and iOS backends cannot open a tab from a click; use `tab new <url>`"
                .to_string(),
        ),
    }
}

async fn fill(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let value = arg(cmd, "value")?;
    let ref_map = &state.ref_map;
    state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?
        .fill(ref_map, sel, value)
        .await?;
    Ok(json!({ "filled": sel }))
}

async fn hover(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let ref_map = &state.ref_map;
    state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?
        .hover(ref_map, sel)
        .await?;
    Ok(json!({ "hovered": sel }))
}

async fn history(state: &mut DaemonState, delta: i64) -> Result<Value, String> {
    let url = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        capture_current_document_bounded(wb).await;
        if delta < 0 {
            wb.back().await?;
        } else {
            wb.forward().await?;
        }
        sleep(Duration::from_millis(500)).await;
        let url = wb.get_url().await.unwrap_or_default();
        wb.clear_frames();
        url
    };
    state.ref_map.invalidate_all_documents();
    state.active_frame_id = None;
    Ok(json!({ "url": url, "refsValid": false }))
}

async fn reload(state: &mut DaemonState) -> Result<Value, String> {
    let url = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        capture_current_document_bounded(wb).await;
        wb.reload().await?;
        sleep(Duration::from_millis(1000)).await;
        let url = wb.get_url().await.unwrap_or_default();
        wb.clear_frames();
        url
    };
    state.ref_map.invalidate_all_documents();
    state.active_frame_id = None;
    Ok(json!({ "url": url }))
}

async fn type_text(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let text = arg(cmd, "text")?;
    let clear = cmd.get("clear").and_then(Value::as_bool).unwrap_or(false);
    let delay = cmd.get("delay").and_then(Value::as_u64);
    {
        let ref_map = &state.ref_map;
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        wb.type_to(ref_map, sel, text, delay, clear).await?;
    }
    Ok(json!({ "typed": text }))
}

async fn press(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let key = arg(cmd, "key")?;
    session(state)?
        .run_actions(input::key_chord_actions(key))
        .await?;
    Ok(json!({ "pressed": key }))
}

async fn key_event(cmd: &Value, state: &DaemonState, event_type: &str) -> Result<Value, String> {
    let key = arg(cmd, "key")?;
    session(state)?
        .run_actions(input::key_event_actions(event_type, key))
        .await?;
    let key_name = if event_type == "keyUp" {
        "keyup"
    } else {
        "keydown"
    };
    Ok(json!({ key_name: key }))
}

async fn keyboard(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    match cmd.get("subaction").and_then(Value::as_str) {
        Some("type") => {
            let text = arg(cmd, "text")?;
            session(state)?
                .run_actions(input::key_text_actions(text))
                .await?;
            Ok(json!({ "typed": text }))
        }
        Some("insertText") => insert_text(cmd, state).await,
        _ => {
            let event_type = cmd
                .get("eventType")
                .and_then(Value::as_str)
                .unwrap_or("keyDown");
            let key = input::key_from_raw(&chrome::raw_key(cmd))?;
            session(state)?
                .run_actions(input::key_event_actions(event_type, &key))
                .await?;
            Ok(json!({ "dispatched": event_type }))
        }
    }
}

async fn insert_text(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let text = arg(cmd, "text")?;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let result = wb.insert_text(text).await?;
    if let Some(error) = result["error"].as_str() {
        return Err(error.to_string());
    }
    Ok(json!({ "inserted": true }))
}

/// Selects values in a native select, reporting the same failure kinds as the shared form code.
fn select_script() -> &'static str {
    r#"return (() => {
    const el = arguments[0];
    const vals = arguments[1] || [];
    const by = arguments[2];
    if (!(el && el.options)) return { ok: false, kind: 'not_select' };
    if (el.matches(':disabled')) return { ok: false, kind: 'select_disabled' };
    if (vals.length > 1 && !el.multiple) return { ok: false, kind: 'not_multiple' };
    const options = Array.from(el.options);
    const normalize = (value) => String(value ?? '')
        .replace(/[\u200B\u200C\u200D\u2060\uFEFF]/g, '')
        .replace(/\s+/g, ' ')
        .trim();
    const labelOf = (o) => (o.label || '').trim();
    const disabledOf = (o) => o.disabled || !!o.closest('optgroup[disabled]');
    const distinct = (found) => new Set(found.map((o) => o.value)).size;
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
            return { ok: false, kind: 'not_found_select', n: options.length, options: options.map((o) => ({ value: o.value, label: normalize(o.label) })) };
        }
        if (r.ambiguous) {
            const seen = new Set();
            const candidates = r.found.filter((o) => !seen.has(o.value) && seen.add(o.value));
            return { ok: false, kind: 'ambiguous_select', n: candidates.length, value: vals.indexOf(value) };
        }
        for (const opt of r.found) wanted.add(opt);
    }
    if (wanted.size === 0) {
        return { ok: false, kind: 'not_found_select', n: options.length, options: options.map((o) => ({ value: o.value, label: normalize(o.label) })) };
    }
    for (const opt of wanted) {
        if (disabledOf(opt)) return { ok: false, kind: 'option_disabled' };
    }
    for (const opt of options) opt.selected = wanted.has(opt);
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
    return { ok: true, matched: wanted.size, selected: Array.from(el.selectedOptions).map((o) => o.value) };
})();"#
}

async fn select(cmd: &Value, state: &mut DaemonState, multiple: bool) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let values = chrome::select_values(cmd);
    let by = chrome::select_by(cmd)?;
    let ref_map = &state.ref_map;
    let value = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?
        .call_on_element(
            ref_map,
            sel,
            select_script(),
            vec![json!(&values), json!(by)],
        )
        .await?;
    if let Some((code, message)) = forms::select_failure(&value, &values, by) {
        let message = match code {
            Some(code) => forms::form_error(code, message),
            None => message,
        };
        return chrome::select_response(
            state,
            Vec::new(),
            Err(forms::SelectError {
                message,
                options: forms::available_options(&value),
            }),
        );
    }
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("The select did not apply the requested values".to_string());
    }
    if multiple {
        Ok(json!({ "selected": value.get("selected").cloned().unwrap_or_else(|| json!([])) }))
    } else {
        Ok(json!({ "selected": values }))
    }
}

/// Returns the checked state of a checkable control, or null for any other element.
fn checked_control_script() -> String {
    let read = element::ELEMENT_CHECKED_JS;
    format!(
        r#"const el = arguments[0];
        if (!el.matches('input[type=checkbox], input[type=radio], [role=checkbox], [role=radio], [role=switch]')) return null;
        return ({read}).call(el);"#
    )
}

async fn set_checked(cmd: &Value, state: &mut DaemonState, want: bool) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let handle = wb.element_handle(ref_map, sel).await?;
    let script = checked_control_script();
    let checked = wb
        .check_on_element(&handle, &script, vec![])
        .await?
        .as_bool()
        .ok_or_else(|| {
            forms::form_error(
                "not_checkable",
                format!("{sel} is not a checkbox, radio, or switch"),
            )
        })?;
    if checked != want {
        wb.click_handle(&handle, sel, 1).await?;
        if wb
            .check_on_element(&handle, &script, vec![])
            .await?
            .as_bool()
            != Some(want)
        {
            let (verb, state_name) = if want {
                ("check", "checked")
            } else {
                ("uncheck", "unchecked")
            };
            return Err(format!(
                "Could not {verb} {sel}: the element does not report a {state_name} state after clicking"
            ));
        }
    }
    let key = if want { "checked" } else { "unchecked" };
    Ok(json!({ key: sel }))
}

async fn scroll(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let (delta_x, delta_y) = interaction::scroll_delta(cmd);
    let smooth = state.settings.smooth_scrolling();
    let target = cmd
        .get("selector")
        .and_then(Value::as_str)
        .map(String::from);
    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let outcome = if let Some(sel) = target.as_deref() {
        let handle = wb.element_handle(ref_map, sel).await?;
        let script = format!(
            "try {{ return ({}).apply(arguments[0], Array.prototype.slice.call(arguments, 1)); }} \
             catch (e) {{ return {{ scrolled: false, x: 0, y: 0 }}; }}",
            interaction::SCROLL_BY_JS
        );
        let value = wb
            .check_on_element(
                &handle,
                &script,
                vec![json!(delta_x), json!(delta_y), json!(smooth)],
            )
            .await?;
        interaction::ScrollOutcome::from_page_value(&value)
    } else {
        let script = format!(
            "try {{ return {}; }} catch (e) {{ return {{ scrolled: false, x: 0, y: 0 }}; }}",
            interaction::page_scroll_js(delta_x, delta_y, smooth)
        );
        let value = wb.client().execute_script(&script, vec![]).await?;
        interaction::ScrollOutcome::from_page_value(&value)
    };
    Ok(json!({
        "scrolled": outcome.scrolled,
        "x": outcome.x,
        "y": outcome.y,
    }))
}

async fn mouse(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let event_type = cmd
        .get("eventType")
        .and_then(Value::as_str)
        .unwrap_or("mouseMoved");
    let x = cmd.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let y = cmd.get("y").and_then(Value::as_f64).unwrap_or(0.0);
    let button = cmd.get("button").and_then(Value::as_str).unwrap_or("none");
    let (x, y) = (whole(x)? as f64, whole(y)? as f64);
    let mut steps = vec![move_to(x, y)?];
    match event_type {
        "mousePressed" => {
            steps.push(json!({ "type": "pointerDown", "button": mouse_button_number(button) }))
        }
        "mouseReleased" => {
            steps.push(json!({ "type": "pointerUp", "button": mouse_button_number(button) }))
        }
        _ => {}
    }
    session(state)?
        .run_actions(pointer_source("mouse", steps))
        .await?;
    state.mouse_state.x = x;
    state.mouse_state.y = y;
    Ok(json!({ "dispatched": event_type }))
}

async fn mousemove(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let x = cmd.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let y = cmd.get("y").and_then(Value::as_f64).unwrap_or(0.0);
    let (x, y) = (whole(x)? as f64, whole(y)? as f64);
    let options = chrome::PointerMoveOptions::from_cmd(cmd, state);
    let steps =
        chrome::plan_pointer_move((state.mouse_state.x, state.mouse_state.y), (x, y), &options);
    let actions = steps
        .into_iter()
        .map(|(x, y, duration)| pointer_move(x, y, json!("viewport"), duration))
        .collect::<Result<Vec<_>, String>>()?;
    session(state)?
        .run_actions(pointer_source("mouse", actions))
        .await?;
    state.mouse_state.x = x;
    state.mouse_state.y = y;
    Ok(json!({ "moved": true, "x": x, "y": y }))
}

async fn mouse_button_event(
    cmd: &Value,
    state: &mut DaemonState,
    pressed: bool,
) -> Result<Value, String> {
    let button = cmd.get("button").and_then(Value::as_str).unwrap_or("left");
    let (x, y) = (state.mouse_state.x, state.mouse_state.y);
    let action = if pressed {
        json!({ "type": "pointerDown", "button": mouse_button_number(button) })
    } else {
        json!({ "type": "pointerUp", "button": mouse_button_number(button) })
    };
    session(state)?
        .run_actions(pointer_source("mouse", vec![move_to(x, y)?, action]))
        .await?;
    let key = if pressed { "pressed" } else { "released" };
    Ok(json!({ key: true }))
}

async fn wheel(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    if session(state)?.is_ios_appium() {
        return Err(
            "`wheel` is not supported on iOS Appium sessions; use `scroll` or `swipe`".to_string(),
        );
    }
    let delta_x = cmd.get("deltaX").and_then(Value::as_f64).unwrap_or(0.0);
    let delta_y = cmd.get("deltaY").and_then(Value::as_f64).unwrap_or(0.0);
    let x = cmd
        .get("x")
        .and_then(Value::as_f64)
        .unwrap_or(state.mouse_state.x);
    let y = cmd
        .get("y")
        .and_then(Value::as_f64)
        .unwrap_or(state.mouse_state.y);
    let wheel_x = whole(x)?;
    let wheel_y = whole(y)?;
    let scroll_by_x = whole(delta_x)?;
    let scroll_by_y = whole(delta_y)?;
    let step = json!({
        "type": "scroll",
        "x": wheel_x,
        "y": wheel_y,
        "deltaX": scroll_by_x,
        "deltaY": scroll_by_y,
        "origin": "viewport",
    });
    let actions = json!([{ "type": "wheel", "id": "wheel", "actions": [step] }]);
    session(state)?.run_actions(actions).await?;
    Ok(json!({ "scrolled": true, "deltaX": delta_x, "deltaY": delta_y }))
}

/// The press, ten interpolated moves and the release that carry a drag between two top-level
/// points.
fn drag_steps(from: (f64, f64), to: (f64, f64)) -> Result<Vec<Value>, String> {
    let mut steps = vec![
        move_to(from.0, from.1)?,
        json!({ "type": "pointerDown", "button": 0 }),
    ];
    for index in 1..=10 {
        let share = f64::from(index) / 10.0;
        steps.push(move_to(
            from.0 + (to.0 - from.0) * share,
            from.1 + (to.1 - from.1) * share,
        )?);
    }
    steps.push(json!({ "type": "pointerUp", "button": 0 }));
    Ok(steps)
}

/// Measures both endpoints without scrolling after both have been brought into view.
async fn cross_frame_drag_points(
    wb: &WebDriverSession,
    source: &ElementHandle,
    target: &ElementHandle,
) -> Result<((f64, f64), (f64, f64)), String> {
    let source_scrolled = wb.top_level_point(source).await?;
    let target_scrolled = wb.top_level_point(target).await?;
    let source_now = wb.visible_top_level_point(source).await?;
    let target_now = wb.visible_top_level_point(target).await?;
    if source_now != source_scrolled || target_now != target_scrolled {
        return Err(
            "The drag source and target moved before a stable viewport could be verified"
                .to_string(),
        );
    }
    Ok((source_now, target_now))
}

async fn drag(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let source = arg(cmd, "source")?;
    let target = arg(cmd, "target")?;
    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let source_handle = wb.element_handle(ref_map, source).await?;
    let target_handle = wb.element_handle(ref_map, target).await?;
    if source_handle.frames == target_handle.frames {
        let steps = vec![
            pointer_move(0.0, 0.0, json!({ ELEMENT_KEY: source_handle.id }), 0)?,
            json!({ "type": "pointerDown", "button": 0 }),
            pointer_move(0.0, 0.0, json!({ ELEMENT_KEY: target_handle.id }), 250)?,
            json!({ "type": "pointerUp", "button": 0 }),
        ];
        wb.run_actions_in(&source_handle.frames, pointer_source("mouse", steps))
            .await?;
    } else {
        let dragged = async {
            let (from, to) = cross_frame_drag_points(wb, &source_handle, &target_handle).await?;
            wb.run_actions(pointer_source("mouse", drag_steps(from, to)?))
                .await
        }
        .await;
        finish_after_restore(dragged, wb.restore_active_frames().await)?;
    }
    Ok(json!({ "dragged": true, "source": source, "target": target }))
}

async fn tap(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let coordinates = cmd.get("x").is_some() || cmd.get("y").is_some();
    let target = cmd
        .get("selector")
        .and_then(Value::as_str)
        .filter(|_| !coordinates);
    if let Some(sel) = target {
        let ref_map = &state.ref_map;
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        let handle = wb.element_handle(ref_map, sel).await?;
        wb.check_on_element(
            &handle,
            "arguments[0].scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });",
            vec![],
        )
        .await?;
        if wb.is_ios_appium() {
            let tapped = async {
                WebDriverSession::enter(wb.client(), &handle.frames).await?;
                wb.client().click_element(&handle.id).await
            }
            .await;
            finish_after_restore(tapped, wb.restore_active_frames().await)?;
        } else {
            let steps = vec![
                pointer_move(0.0, 0.0, json!({ ELEMENT_KEY: handle.id }), 0)?,
                json!({ "type": "pointerDown", "button": 0 }),
                json!({ "type": "pointerUp", "button": 0 }),
            ];
            wb.run_actions_in(&handle.frames, pointer_source("touch", steps))
                .await?;
        }
        return Ok(json!({ "tapped": sel }));
    }
    let x = cmd.get("x").and_then(Value::as_f64).unwrap_or(200.0);
    let y = cmd.get("y").and_then(Value::as_f64).unwrap_or(200.0);
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    AppiumManager::tap(wb.client(), x, y).await?;
    Ok(json!({ "tapped": true, "x": x, "y": y }))
}

async fn swipe(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let start_x = cmd.get("startX").and_then(Value::as_f64).unwrap_or(200.0);
    let start_y = cmd.get("startY").and_then(Value::as_f64).unwrap_or(400.0);
    let duration = cmd.get("duration").and_then(Value::as_u64).unwrap_or(800);
    let wb = session(state)?;
    if let Some(direction) = cmd.get("direction").and_then(Value::as_str) {
        let distance = cmd.get("distance").and_then(Value::as_f64).unwrap_or(300.0);
        let (dx, dy) = match direction {
            "down" => (0.0, distance),
            "left" => (-distance, 0.0),
            "right" => (distance, 0.0),
            _ => (0.0, -distance),
        };
        AppiumManager::swipe(
            wb.client(),
            start_x,
            start_y,
            start_x + dx,
            start_y + dy,
            duration,
        )
        .await?;
        return Ok(json!({ "swiped": direction }));
    }
    let end_x = cmd.get("endX").and_then(Value::as_f64).unwrap_or(200.0);
    let end_y = cmd.get("endY").and_then(Value::as_f64).unwrap_or(100.0);
    AppiumManager::swipe(wb.client(), start_x, start_y, end_x, end_y, duration).await?;
    Ok(json!({ "swiped": true, "from": [start_x, start_y], "to": [end_x, end_y] }))
}

async fn upload(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let files = chrome::upload_files(cmd);
    if chrome::upload_browser_is_remote(state) {
        return Err(
            "Uploads are not supported on a remote WebDriver endpoint: the browser reads file paths on its own host"
                .to_string(),
        );
    }
    if files.iter().any(|path| path.contains(['\n', '\r'])) {
        return Err("Upload path cannot contain newline characters".to_string());
    }
    let warning = chrome::check_upload_files(&files, false)?;
    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let handle = wb.element_handle(ref_map, sel).await?;
    if !wb.is_file_input(&handle).await? {
        return Err(format!("{sel} is not an <input type=\"file\"> element"));
    }
    wb.send_keys_to_handle(&handle, &files.join("\n")).await?;
    if let Some(warning) = warning {
        state.push_action_warning(&warning);
    }
    Ok(json!({ "uploaded": files.len(), "selector": sel }))
}

async fn active_handle(wb: &WebDriverSession) -> Result<String, String> {
    let response = wb.client().call(Method::GET, "/window", None).await?;
    response["value"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| "The driver did not return the current window handle".to_string())
}

/// Keeps the driver on the pinned window, latching it on first use and switching back after drift.
/// Fails with `tab_gone` once the pinned window is closed.
async fn enforce_pin(wb: &mut WebDriverSession) -> Result<(), String> {
    let pinned = match wb.pin_state() {
        ClassicPinState::Gone => return Err(TAB_GONE.to_string()),
        ClassicPinState::Off => {
            let active = active_handle(wb).await?;
            wb.bind_pin(active);
            return Ok(());
        }
        ClassicPinState::Bound(handle) => handle.clone(),
    };
    if active_handle(wb).await.ok().as_deref() == Some(pinned.as_str()) {
        return Ok(());
    }
    if !wb.client().get_window_handles().await?.contains(&pinned) {
        wb.mark_pinned_tab_gone();
        return Err(TAB_GONE.to_string());
    }
    wb.client().set_frames_dirty(true);
    wb.client()
        .call(Method::POST, "/window", Some(&json!({ "handle": pinned })))
        .await?;
    Ok(())
}

/// Maps a caller's tab reference to a position in the stable `(tabId, handle)` list. An id that
/// is not open is an error, so a closed tab never resolves to whichever tab took its place.
fn resolve_tab_index(tabs: &[(String, String)], input: &str) -> Result<usize, String> {
    if let Some(index) = tabs.iter().position(|(_, handle)| handle == input) {
        return Ok(index);
    }
    if let Some(index) = tabs.iter().position(|(id, _)| id == input) {
        return Ok(index);
    }
    if let Ok(TabRef::Id(id)) = TabRef::parse(input) {
        let stable = format_tab_id(id);
        if let Some(index) = tabs.iter().position(|(tab, _)| tab == &stable) {
            return Ok(index);
        }
    }
    Err(format!("No tab `{input}`; run `tab` to list open tabs"))
}

/// Lists open windows as the shared `{tabs: [...]}` shape. Only the active tab reports its URL
/// and title, because switching is the one way a WebDriver session can read another tab.
async fn tab_list(state: &mut DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let handles = wb.client().get_window_handles().await?;
    let active = if wb.is_pinned_tab_gone() {
        String::new()
    } else {
        active_handle(wb).await.unwrap_or_default()
    };
    let tabs = wb.sync_tabs(&handles);
    let mut listed = Vec::with_capacity(tabs.len());
    for (tab_id, handle) in &tabs {
        let is_active = handle == &active;
        let (title, url) = if is_active {
            (
                json!(wb.get_title().await.unwrap_or_default()),
                json!(wb.get_url().await.unwrap_or_default()),
            )
        } else {
            (Value::Null, Value::Null)
        };
        listed.push(json!({
            "tabId": tab_id,
            "targetId": handle,
            "label": Value::Null,
            "title": title,
            "url": url,
            "type": "page",
            "active": is_active,
        }));
    }
    Ok(json!({ "tabs": listed }))
}

/// Latches the original window handle before a window-creating or switching command runs on a
/// newly pinned session so a timed-out switch cannot silently adopt the replacement window.
async fn bind_initial_pin_if_needed(wb: &mut WebDriverSession, pinned: bool) -> Result<(), String> {
    if pinned && matches!(wb.pin_state(), ClassicPinState::Off) {
        let original = active_handle(wb).await?;
        wb.bind_pin(original);
    }
    Ok(())
}

/// W3C WebDriver requires an open current browsing context before `POST /window/new`.
/// When the pinned tab was closed, transiently select a remaining handle so the driver can
/// spawn the replacement window while the `Gone` pin state stays armed until selection succeeds.
async fn select_handle_for_window_new(
    wb: &mut WebDriverSession,
    pinned: bool,
) -> Result<(), String> {
    bind_initial_pin_if_needed(wb, pinned).await?;
    if !wb.is_pinned_tab_gone() {
        return Ok(());
    }
    let handles = wb.client().get_window_handles().await?;
    if let Some(handle) = handles.first() {
        wb.client()
            .call(Method::POST, "/window", Some(&json!({ "handle": handle })))
            .await?;
    }
    Ok(())
}

async fn tab_new(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url = cmd.get("url").and_then(Value::as_str);
    if let Some(url) = url {
        state.ensure_navigation_allowed(url).await?;
    }
    let pinned = state.pin_tab || state.settings.pin_tab();
    let (tab_id, handle, total, current) = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        if !pinned || enforce_pin(wb).await.is_ok() {
            capture_current_document_bounded(wb).await;
        }
        select_handle_for_window_new(wb, pinned).await?;
        let created = wb
            .client()
            .call(Method::POST, "/window/new", Some(&json!({ "type": "tab" })))
            .await?;
        let handle = created["value"]["handle"]
            .as_str()
            .ok_or_else(|| "The driver did not return a window handle".to_string())?
            .to_string();
        wb.client()
            .call(Method::POST, "/window", Some(&json!({ "handle": handle })))
            .await?;
        if pinned {
            wb.bind_pin(handle.clone());
        }
        if let Some(url) = url {
            wb.navigate(url).await?;
        }
        let handles = wb.client().get_window_handles().await?;
        let tabs = wb.sync_tabs(&handles);
        let total = tabs.len();
        let tab_id = tabs
            .iter()
            .find(|(_, existing)| existing == &handle)
            .map(|(id, _)| id.clone())
            .unwrap_or_default();
        let current = wb
            .get_url()
            .await
            .unwrap_or_else(|_| url.unwrap_or("about:blank").to_string());
        (tab_id, handle, total, current)
    };
    reset_active_tab(state);
    Ok(json!({
        "tabId": tab_id,
        "targetId": handle,
        "label": Value::Null,
        "url": current,
        "total": total,
    }))
}

async fn tab_switch(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let requested = arg(cmd, "tabId")?;
    let pinned = state.pin_tab || state.settings.pin_tab();
    let (tab_id, handle, url, title) = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        bind_initial_pin_if_needed(wb, pinned).await?;
        let handles = wb.client().get_window_handles().await?;
        let tabs = wb.sync_tabs(&handles);
        let index = resolve_tab_index(&tabs, requested)?;
        let (tab_id, handle) = tabs[index].clone();
        if !pinned || enforce_pin(wb).await.is_ok() {
            capture_current_document_bounded(wb).await;
        }
        wb.client()
            .call(Method::POST, "/window", Some(&json!({ "handle": handle })))
            .await?;
        if pinned {
            wb.bind_pin(handle.clone());
        }
        let url = wb.get_url().await.unwrap_or_default();
        let title = wb.get_title().await.unwrap_or_default();
        (tab_id, handle, url, title)
    };
    reset_active_tab(state);
    Ok(json!({
        "tabId": tab_id,
        "targetId": handle,
        "label": Value::Null,
        "url": url,
        "title": title,
    }))
}

async fn tab_close(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let pinned = state.pin_tab || state.settings.pin_tab();
    let (tab_id, closed, tab_gone, closing_active, closed_snapshot_key) = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        let handles = wb.client().get_window_handles().await?;
        if handles.len() <= 1 {
            return Err("Cannot close the last tab".to_string());
        }
        let tabs = wb.sync_tabs(&handles);
        let active = active_handle(wb).await?;
        let index = match cmd.get("tabId").and_then(Value::as_str) {
            Some(requested) => resolve_tab_index(&tabs, requested)?,
            None => tabs
                .iter()
                .position(|(_, handle)| handle == &active)
                .ok_or_else(|| "No active tab".to_string())?,
        };
        let (tab_id, target) = tabs[index].clone();
        let closed_snapshot_key = wb.session_key().ok().map(|sid| format!("{sid}:{target}"));
        let closing_active = target == active;
        let mut tab_gone = false;
        if closing_active {
            wb.client().call(Method::DELETE, "/window", None).await?;
            if pinned {
                wb.mark_pinned_tab_gone();
                tab_gone = true;
            } else {
                let remaining = wb.client().get_window_handles().await?;
                if let Some(successor) = remaining.get(index).or_else(|| remaining.last()) {
                    wb.client()
                        .call(
                            Method::POST,
                            "/window",
                            Some(&json!({ "handle": successor })),
                        )
                        .await?;
                }
            }
        } else {
            wb.client()
                .call(Method::POST, "/window", Some(&json!({ "handle": target })))
                .await?;
            let deleted = wb.client().call(Method::DELETE, "/window", None).await;
            let restored = async {
                wb.client().set_frames_dirty(true);
                wb.client()
                    .call(Method::POST, "/window", Some(&json!({ "handle": active })))
                    .await?;
                if !wb.active_frames.is_empty() {
                    if let Err(err) = wb.restore_active_frames().await {
                        if deleted.is_err() {
                            return Err(err);
                        }
                    }
                }
                Ok(())
            }
            .await;
            if deleted.is_ok() {
                if let Some(key) = closed_snapshot_key.as_deref() {
                    state.forget_snapshot(key);
                }
            }
            finish_after_restore(deleted, restored)?;
        }
        (
            tab_id,
            target,
            tab_gone,
            closing_active,
            closed_snapshot_key,
        )
    };
    if closing_active {
        reset_active_tab(state);
    }
    if let Some(key) = closed_snapshot_key {
        state.forget_snapshot(&key);
    }
    Ok(json!({
        "tabId": tab_id,
        "targetId": closed,
        "label": Value::Null,
        "closed": true,
        "tabGone": tab_gone,
    }))
}

async fn window_new(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let pinned = state.pin_tab || state.settings.pin_tab();
    let (tab_id, total) = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        if !pinned || enforce_pin(wb).await.is_ok() {
            capture_current_document_bounded(wb).await;
        }
        select_handle_for_window_new(wb, pinned).await?;
        let created = wb
            .client()
            .call(
                Method::POST,
                "/window/new",
                Some(&json!({ "type": "window" })),
            )
            .await?;
        let handle = created["value"]["handle"]
            .as_str()
            .ok_or_else(|| "The driver did not return a window handle".to_string())?
            .to_string();
        wb.client()
            .call(Method::POST, "/window", Some(&json!({ "handle": handle })))
            .await?;
        if pinned {
            wb.bind_pin(handle.clone());
        }
        state.ref_map.invalidate_all_documents();
        state.active_frame_id = None;
        wb.clear_frames();
        if let Some(viewport) = cmd.get("viewport") {
            let width = viewport
                .get("width")
                .and_then(Value::as_i64)
                .unwrap_or(1280);
            let height = viewport
                .get("height")
                .and_then(Value::as_i64)
                .unwrap_or(720);
            resize_client_area(wb, width, height).await?;
        }
        let handles = wb.client().get_window_handles().await?;
        let tabs = wb.sync_tabs(&handles);
        let total = tabs.len();
        let tab_id = tabs
            .iter()
            .find(|(_, existing)| existing == &handle)
            .map(|(id, _)| id.clone())
            .unwrap_or_default();
        (tab_id, total)
    };
    Ok(json!({ "tabId": tab_id, "total": total }))
}

/// Drops refs and the frame selection once the active tab changed.
fn reset_active_tab(state: &mut DaemonState) {
    state.ref_map.invalidate_all_documents();
    state.active_frame_id = None;
    if let Some(wb) = state.webdriver.as_mut() {
        wb.clear_frames();
    }
}

async fn bring_to_front(state: &mut DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let handle = active_handle(wb).await?;
    wb.client().set_frames_dirty(true);
    wb.client()
        .call(Method::POST, "/window", Some(&json!({ "handle": handle })))
        .await?;
    wb.restore_active_frames().await?;
    Ok(json!({ "broughtToFront": true }))
}

fn frame_selector(name: Option<&str>, url: Option<&str>) -> Option<String> {
    let name =
        name.map(|name| format!("iframe[name={}], frame[name={}]", json!(name), json!(name)));
    let url = url.map(|url| format!("iframe[src*={}], frame[src*={}]", json!(url), json!(url)));
    match (name, url) {
        (Some(name), Some(url)) => Some(format!("{name}, {url}")),
        (name, url) => name.or(url),
    }
}

async fn frame(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let selector = cmd.get("selector").and_then(Value::as_str);
    let name = cmd.get("name").and_then(Value::as_str);
    let url = cmd.get("url").and_then(Value::as_str);
    if selector.is_none() && name.is_none() && url.is_none() {
        return Err("At least one of 'selector', 'name', or 'url' is required".to_string());
    }

    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    if !wb.active_frames.is_empty() {
        wb.restore_active_frames().await?;
    }
    let (frame_id, label, chain) = match (selector, frame_selector(name, url)) {
        (Some(sel), _) if parse_ref(sel).is_some() => {
            let handle = wb.element_handle(ref_map, sel).await?;
            let mut chain = handle.frames.clone();
            chain.push(handle.id.clone());
            (handle.id, sel.to_string(), chain)
        }
        (Some(sel), _) => {
            let id = wb.client().find_element("css selector", sel).await?;
            let mut chain = wb.active_frames.clone();
            chain.push(id.clone());
            (id, sel.to_string(), chain)
        }
        (None, Some(css)) => {
            let id = wb.client().find_element("css selector", &css).await?;
            let mut chain = wb.active_frames.clone();
            chain.push(id.clone());
            let label = name.or(url).unwrap_or(css.as_str()).to_string();
            (id, label, chain)
        }
        (None, None) => unreachable!("one of selector, name, or url is present"),
    };
    if let Err(err) = WebDriverSession::enter(wb.client(), &chain).await {
        if !wb.active_frames.is_empty() {
            let _ = wb.restore_active_frames().await;
        }
        return Err(err);
    }
    wb.active_frames = chain;
    state.active_frame_id = Some(frame_id);
    Ok(json!({ "frame": label }))
}

async fn main_frame(state: &mut DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    wb.client().switch_to_frame(None).await?;
    wb.clear_frames();
    state.active_frame_id = None;
    Ok(json!({ "frame": "main" }))
}

/// How long a resized window may take to report its new client area, and how often to ask.
const VIEWPORT_SETTLE: Duration = Duration::from_secs(1);
const VIEWPORT_POLL: Duration = Duration::from_millis(25);

/// Computes the outer dimension needed for a client area using the reported browser chrome.
fn outer_dimension(requested: i64, outer: &Value, inner: &Value) -> Result<i64, String> {
    let extra = match (outer.as_i64(), inner.as_i64()) {
        (Some(outer), Some(inner)) if outer > 0 && inner > 0 => outer - inner,
        _ => 0,
    };
    requested
        .checked_add(extra)
        .filter(|size| (1..=i64::from(i32::MAX)).contains(size))
        .ok_or_else(|| {
            "The requested viewport is outside the driver's valid window size range".to_string()
        })
}

/// Resizes the outer window and verifies the resulting top-level client area.
async fn resize_client_area(wb: &WebDriverSession, width: i64, height: i64) -> Result<(), String> {
    if width <= 0 || height <= 0 {
        return Err("Viewport width and height must be positive".to_string());
    }
    wb.client().switch_to_frame(None).await?;
    let size = wb.client().execute_script(
        "return [window.outerWidth, window.innerWidth, window.outerHeight, window.innerHeight];",
        vec![],
    ).await?;
    let width_with_chrome = outer_dimension(width, &size[0], &size[1])?;
    let height_with_chrome = outer_dimension(height, &size[2], &size[3])?;
    wb.client()
        .call(
            Method::POST,
            "/window/rect",
            Some(&json!({
                "width": width_with_chrome,
                "height": height_with_chrome,
            })),
        )
        .await?;

    let deadline = Instant::now() + VIEWPORT_SETTLE;
    let mut actual = None;
    while Instant::now() < deadline {
        let measurement = wb
            .client()
            .execute_script("return [window.innerWidth, window.innerHeight];", vec![]);
        let Ok(measured) = tokio::time::timeout_at(deadline, measurement).await else {
            break;
        };
        let measured = measured?;
        actual = measured[0].as_i64().zip(measured[1].as_i64());
        if actual == Some((width, height)) {
            return Ok(());
        }
        tokio::time::sleep_until((Instant::now() + VIEWPORT_POLL).min(deadline)).await;
    }
    let measured = actual
        .map(|(w, h)| format!("; measured {w}x{h}"))
        .unwrap_or_default();
    Err(format!(
        "The driver could not confirm the requested {width}x{height} viewport{measured}"
    ))
}

async fn viewport(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    if cmd.get("mobile").and_then(Value::as_bool) == Some(true) {
        return Err("Mobile emulation is not supported over WebDriver Classic".to_string());
    }
    let scale = cmd
        .get("deviceScaleFactor")
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    if (scale - 1.0).abs() > f64::EPSILON {
        return Err("deviceScaleFactor is not supported over WebDriver Classic".to_string());
    }
    let width = cmd.get("width").and_then(Value::as_i64).unwrap_or(1280);
    let height = cmd.get("height").and_then(Value::as_i64).unwrap_or(720);
    let wb = state.webdriver.as_mut().ok_or("Browser not launched")?;
    let applied = resize_client_area(wb, width, height).await;
    finish_after_restore(applied, wb.restore_active_frames().await)?;
    Ok(json!({
        "width": width,
        "height": height,
        "deviceScaleFactor": 1.0,
        "mobile": false,
    }))
}

async fn dialog(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let response = cmd.get("response").and_then(Value::as_str);
    let wb = session(state)?;

    if response == Some("status") {
        return Ok(
            match wb.client().call(Method::GET, "/alert/text", None).await {
                Ok(value) => json!({
                    "hasDialog": true,
                    "type": "alert",
                    "message": value["value"],
                }),
                Err(_) => json!({ "hasDialog": false }),
            },
        );
    }

    let accept = response
        .map(|response| response == "accept")
        .or_else(|| cmd.get("accept").and_then(Value::as_bool))
        .unwrap_or(true);
    if let Some(text) = cmd.get("promptText").and_then(Value::as_str) {
        wb.client()
            .call(Method::POST, "/alert/text", Some(&json!({ "text": text })))
            .await?;
    }
    let path = if accept {
        "/alert/accept"
    } else {
        "/alert/dismiss"
    };
    wb.client()
        .call(Method::POST, path, Some(&json!({})))
        .await?;
    Ok(json!({ "handled": true, "accepted": accept }))
}

/// Whether a cookie's domain covers `host`: host-only domains require an exact match,
/// while a leading-dot domain also matches subdomains (RFC 6265 §5.1.3).
fn domain_matches(host: &str, domain: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let domain = domain.to_ascii_lowercase();
    let bare = domain.strip_prefix('.').unwrap_or(&domain);
    if bare.is_empty() {
        return false;
    }
    host == bare || (domain.starts_with('.') && host.ends_with(&domain))
}

/// Whether a cookie's path is a prefix of the request path on a path boundary.
fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if cookie_path.is_empty() || request_path == cookie_path {
        return true;
    }
    request_path
        .strip_prefix(cookie_path)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || cookie_path.ends_with('/'))
}

/// Whether `url` is a potentially trustworthy loopback HTTP origin where browsers expose
/// `Secure` cookies (W3C Secure Contexts §3.2: `localhost`, `*.localhost`, `127.0.0.0/8`, `::1`).
fn is_potentially_trustworthy_http(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "ws") {
        return false;
    }
    match url.host() {
        Some(url::Host::Domain(host)) => {
            let lower = host.to_ascii_lowercase();
            let trimmed = lower.trim_end_matches('.');
            trimmed == "localhost" || trimmed.ends_with(".localhost")
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Whether a cookie would be sent to `url`, which is what a `urls` filter asks for.
fn cookie_matches_url(cookie: &Value, url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let domain = cookie["domain"].as_str().unwrap_or_default();
    if !domain.is_empty() && !domain_matches(host, domain) {
        return false;
    }
    if !path_matches(url.path(), cookie["path"].as_str().unwrap_or("/")) {
        return false;
    }
    if cookie["secure"].as_bool() == Some(true)
        && !matches!(url.scheme(), "https" | "wss")
        && !is_potentially_trustworthy_http(url)
    {
        return false;
    }
    true
}

/// The URLs a `cookies_get` filter asks for, or `None` when the caller gave no `urls` at all. A
/// present argument is validated as a whole, so a malformed list is refused rather than read as
/// no filter, and an empty list matches no cookies.
fn cookie_url_filter(cmd: &Value) -> Result<Option<Vec<Url>>, String> {
    let Some(value) = cmd.get("urls") else {
        return Ok(None);
    };
    let entries = value
        .as_array()
        .ok_or_else(|| "'urls' must be an array of URLs".to_string())?;
    let mut urls = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let raw = entry
            .as_str()
            .ok_or_else(|| format!("`urls[{index}]` is not a string"))?;
        let url = Url::parse(raw)
            .map_err(|error| format!("`urls[{index}]` is not a valid URL: {error}"))?;
        if url.host_str().is_none() {
            return Err(format!(
                "`urls[{index}]` has no host to match cookies against"
            ));
        }
        urls.push(url);
    }
    Ok(Some(urls))
}

fn cookie_struct_matches_url(cookie: &Cookie, url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if !cookie.domain.is_empty() && !domain_matches(host, &cookie.domain) {
        return false;
    }
    let path = if cookie.path.is_empty() {
        "/"
    } else {
        cookie.path.as_str()
    };
    if !path_matches(url.path(), path) {
        return false;
    }
    if cookie.secure
        && !matches!(url.scheme(), "https" | "wss")
        && !is_potentially_trustworthy_http(url)
    {
        return false;
    }
    true
}

fn now_unix_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn encode_cookie_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The URL of the currently selected document (`window.location.href` inside an iframe,
/// or `GET /url` at top level), matching the document scope of W3C `/cookie` endpoints.
async fn active_document_url(wb: &WebDriverSession) -> Option<Url> {
    let raw = if wb.active_frames.is_empty() {
        wb.get_url().await.ok()?
    } else {
        wb.evaluate("'' + window.location.href")
            .await
            .ok()?
            .as_str()
            .map(String::from)?
    };
    Url::parse(&raw).ok()
}

/// Independently verifies the currently selected iframe's `http`/`https` origin using two
/// `[LegacyUnforgeable]` primitive string reads (immune to `Object.prototype.then` assimilation).
async fn verified_frame_origin(wb: &WebDriverSession, frame_url: Option<&Url>) -> Option<String> {
    let url = frame_url.filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let expected = url.origin().ascii_serialization();
    if expected == "null" {
        return None;
    }
    let raw_origin = wb.evaluate("'' + window.location.origin").await.ok()?;
    let reported = raw_origin.as_str()?;
    (reported == expected).then_some(expected)
}

/// Reads `ORIGIN_STORAGE_JS` and rejects any payload whose claimed `origin` does not match
/// `expected_origin`, preventing page-world thenable hooks from poisoning other origins.
async fn read_verified_origin_storage(
    wb: &WebDriverSession,
    expected_origin: &str,
) -> Result<Option<saved_state::OriginStorage>, String> {
    let storage = wb
        .evaluate(&format!("({})()", saved_state::ORIGIN_STORAGE_JS))
        .await?;
    Ok(saved_state::parse_origin_storage(&storage).filter(|o| o.origin == expected_origin))
}

async fn cookies_get(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let urls = cookie_url_filter(cmd)?;
    let explicit_urls = urls.as_ref().is_some_and(|list| !list.is_empty());
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let current_url = active_document_url(wb).await;
    let cookies = wb.get_cookies().await?;
    if let Some(list) = cookies.as_array() {
        let live: Vec<Cookie> = list.iter().map(cookie_from_w3c).collect();
        wb.reconcile_cookies(current_url.as_ref(), &live, cookie_struct_matches_url);
    }
    let mut filtered = match (urls, cookies.as_array()) {
        (Some(urls), Some(list)) => Value::Array(
            list.iter()
                .filter(|cookie| urls.iter().any(|url| cookie_matches_url(cookie, url)))
                .cloned()
                .collect(),
        ),
        _ => cookies,
    };
    if !explicit_urls {
        if let Some(policy) = state.policy.as_ref().filter(|policy| policy.has_origins()) {
            if let Some(list) = filtered.as_array() {
                filtered = Value::Array(
                    list.iter()
                        .filter(|cookie| {
                            let cookie = cookie_from_w3c(cookie);
                            matches!(
                                policy.cookie_domain_decision(
                                    "cookies_get",
                                    &cookie.domain,
                                    cookie.secure,
                                    &state.confirmed_policy_actions,
                                ),
                                crate::native::policy::PolicyResult::Allow
                            )
                        })
                        .cloned()
                        .collect(),
                );
            }
        }
    }
    Ok(json!({ "cookies": filtered }))
}

fn cookie_payload(cookie: &Value, current_url: Option<&Url>) -> Value {
    let mut payload = serde_json::Map::new();
    for key in [
        "name", "value", "domain", "path", "secure", "httpOnly", "sameSite",
    ] {
        if let Some(value) = cookie.get(key) {
            if !value.is_null() {
                payload.insert(key.to_string(), value.clone());
            }
        }
    }
    let expiry = cookie
        .get("expiry")
        .and_then(Value::as_f64)
        .or_else(|| cookie.get("expires").and_then(Value::as_f64))
        .filter(|e| e.is_finite());
    if let Some(expiry) = expiry {
        let clamped = expiry.clamp(0.0, 9_007_199_254_740_991.0) as u64;
        payload.insert("expiry".to_string(), json!(clamped));
    }
    let explicit_url = cookie
        .get("url")
        .and_then(Value::as_str)
        .and_then(|url| Url::parse(url).ok());
    if !payload.contains_key("domain") {
        if let Some(ref url) = explicit_url {
            let same_host = current_url
                .and_then(Url::host_str)
                .zip(url.host_str())
                .is_some_and(|(cur, target)| cur.eq_ignore_ascii_case(target));
            if !same_host {
                if let Some(host) = url.host_str() {
                    payload.insert("domain".to_string(), json!(host));
                }
            }
        }
    }
    if let Some(url) = explicit_url.or_else(|| current_url.cloned()) {
        if !payload.contains_key("path") {
            let default_path = url
                .path()
                .rsplit_once('/')
                .map(|(prefix, _)| prefix)
                .filter(|prefix| !prefix.is_empty())
                .unwrap_or("/");
            payload.insert("path".to_string(), json!(default_path));
        }
    }
    Value::Object(payload)
}

fn observed_cookie_from_set(cookie: &Value, payload: &Value, current_url: Option<&Url>) -> Cookie {
    let mut stored = cookie_from_w3c(payload);
    let explicit_domain = cookie
        .get("domain")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty());
    if let Some(domain) = explicit_domain {
        let lower = domain.to_ascii_lowercase();
        let bare = lower.trim_start_matches('.');
        if !lower.starts_with('.') && bare.parse::<std::net::IpAddr>().is_err() && !bare.is_empty()
        {
            stored.domain = format!(".{bare}");
        } else {
            stored.domain = lower;
        }
    } else if stored.domain.is_empty() {
        let fallback_host = cookie
            .get("url")
            .and_then(Value::as_str)
            .and_then(|raw| Url::parse(raw).ok())
            .and_then(|u| u.host_str().map(String::from))
            .or_else(|| current_url.and_then(|u| u.host_str().map(String::from)));
        if let Some(host) = fallback_host {
            stored.domain = host;
        }
    }
    stored
}

fn cookie_identity_matches(a: &Cookie, b: &Cookie) -> bool {
    let path_a = if a.path.is_empty() {
        "/"
    } else {
        a.path.as_str()
    };
    let path_b = if b.path.is_empty() {
        "/"
    } else {
        b.path.as_str()
    };
    a.name == b.name && a.domain.eq_ignore_ascii_case(&b.domain) && path_a == path_b
}

/// Returns whether Appium's name-only `DELETE /cookie/{name}` can safely delete `target`
/// without hitting a dot-segment path (`"."`/`".."`) or an unrelated cookie sharing the same name.
fn appium_name_delete_targets_cookie(live_cookies: &[Cookie], target: &Cookie) -> bool {
    if target.name.is_empty() || target.name == "." || target.name == ".." {
        return false;
    }
    live_cookies
        .iter()
        .find(|c| c.name == target.name)
        .is_some_and(|first| cookie_identity_matches(first, target))
}

async fn cookies_set(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let current_url = active_document_url(wb).await;
    let cookies = match cmd.get("cookies").and_then(Value::as_array) {
        Some(cookies) => cookies.clone(),
        None => {
            let mut cookie = serde_json::Map::new();
            for key in [
                "name", "value", "domain", "path", "expires", "httpOnly", "secure", "sameSite",
                "url",
            ] {
                if let Some(value) = cmd.get(key) {
                    if !value.is_null() {
                        cookie.insert(key.to_string(), value.clone());
                    }
                }
            }
            vec![Value::Object(cookie)]
        }
    };
    let now = now_unix_secs();
    for cookie in &cookies {
        let payload = cookie_payload(cookie, current_url.as_ref());
        let explicit_expiry = cookie
            .get("expiry")
            .and_then(Value::as_f64)
            .or_else(|| cookie.get("expires").and_then(Value::as_f64))
            .filter(|e| e.is_finite());
        let deleting = explicit_expiry.is_some_and(|e| e <= now);
        wb.client()
            .call(Method::POST, "/cookie", Some(&json!({ "cookie": payload })))
            .await?;
        let recorded = observed_cookie_from_set(cookie, &payload, current_url.as_ref());
        if deleting
            && wb.is_ios_appium()
            && current_url
                .as_ref()
                .is_some_and(|url| cookie_struct_matches_url(&recorded, url))
        {
            if let Ok(raw) = wb.get_cookies().await {
                let live: Vec<Cookie> = raw
                    .as_array()
                    .map(|list| list.iter().map(cookie_from_w3c).collect())
                    .unwrap_or_default();
                let still_present = live.iter().any(|c| cookie_identity_matches(c, &recorded));
                if still_present {
                    if appium_name_delete_targets_cookie(&live, &recorded) {
                        let encoded = encode_cookie_name(&recorded.name);
                        wb.client()
                            .call(Method::DELETE, &format!("/cookie/{encoded}"), None)
                            .await?;
                    } else {
                        return Err(format!(
                            "Could not delete HttpOnly cookie '{}' on iOS Appium without affecting another cookie or the session",
                            recorded.name
                        ));
                    }
                }
            }
        }
        wb.record_set_cookie(recorded, deleting);
    }
    Ok(json!({ "set": true }))
}

async fn cookies_clear(state: &mut DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let current_url = active_document_url(wb).await;
    wb.client().call(Method::DELETE, "/cookie", None).await?;
    if let Some(ref url) = current_url {
        if let Some(host) = url.host_str() {
            let same_host_cookies: Vec<Cookie> = wb
                .observed_cookies
                .values()
                .filter(|cookie| !cookie.domain.is_empty() && domain_matches(host, &cookie.domain))
                .cloned()
                .collect();
            for cookie in &same_host_cookies {
                if !cookie_struct_matches_url(cookie, url) {
                    if wb.is_ios_appium() && cookie.http_only {
                        continue;
                    }
                    let mut expiry_payload = json!({
                        "name": cookie.name,
                        "value": "",
                        "path": if cookie.path.is_empty() { "/" } else { cookie.path.as_str() },
                        "secure": cookie.secure,
                        "httpOnly": cookie.http_only,
                        "expiry": 0,
                    });
                    if cookie.domain.starts_with('.') || !cookie.domain.eq_ignore_ascii_case(host) {
                        expiry_payload["domain"] = json!(cookie.domain);
                    }
                    if let Some(ref same_site) = cookie.same_site {
                        expiry_payload["sameSite"] = json!(same_site);
                    }
                    if wb
                        .client()
                        .call(
                            Method::POST,
                            "/cookie",
                            Some(&json!({ "cookie": expiry_payload })),
                        )
                        .await
                        .is_err()
                    {
                        continue;
                    }
                }
                wb.record_set_cookie(cookie.clone(), true);
            }
        }
    }
    if let Some(ref url) = current_url {
        wb.clear_observed_cookies(Some(url), cookie_struct_matches_url);
    }
    let now = now_unix_secs();
    wb.observed_cookies
        .retain(|_, cookie| cookie.session || cookie.expires <= 0.0 || cookie.expires > now);
    if !wb.observed_cookies.is_empty() {
        let mut domains: Vec<&str> = wb
            .observed_cookies
            .values()
            .map(|cookie| cookie.domain.as_str())
            .collect();
        domains.sort_unstable();
        domains.dedup();
        return Err(format!(
            "WebDriver Classic can only clear cookies for the active origin; cookies remain on {}",
            domains.join(", ")
        ));
    }
    Ok(json!({ "cleared": true }))
}

async fn set_content(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let html = arg(cmd, "html")?;
    session(state)?
        .client()
        .execute_script(
            "document.open(); document.write(arguments[0]); document.close();",
            vec![json!(html)],
        )
        .await?;
    sleep(Duration::from_millis(100)).await;
    Ok(json!({ "set": true }))
}

/// The script that adds an asset. A URL variant reports through the async callback once the
/// element loads or fails, so a caller never reports a broken asset as added.
fn asset_script(kind: &str, by_url: bool) -> &'static str {
    match (kind, by_url) {
        ("style", true) => {
            "const done = arguments[arguments.length - 1]; const href = arguments[0]; \
             const el = document.createElement('link'); el.rel = 'stylesheet'; \
             el.onload = function () { done({ ok: true }); }; \
             el.onerror = function () { done({ ok: false, error: 'the stylesheet did not load' }); }; \
             el.href = href; document.head.appendChild(el);"
        }
        ("style", false) => {
            "const el = document.createElement('style'); \
             el.textContent = arguments[0]; document.head.appendChild(el); return true;"
        }
        (_, true) => {
            "const done = arguments[arguments.length - 1]; const src = arguments[0]; \
             const el = document.createElement('script'); \
             el.onload = function () { done({ ok: true }); }; \
             el.onerror = function () { done({ ok: false, error: 'the script did not load' }); }; \
             el.src = src; document.head.appendChild(el);"
        }
        (_, false) => {
            "const el = document.createElement('script'); \
             el.textContent = arguments[0]; document.head.appendChild(el); return true;"
        }
    }
}

async fn add_asset(cmd: &Value, state: &DaemonState, kind: &str) -> Result<Value, String> {
    let content = cmd
        .get("content")
        .or_else(|| cmd.get("source"))
        .or_else(|| cmd.get("script"))
        .or_else(|| cmd.get("css"))
        .and_then(Value::as_str);
    let url = cmd.get("url").and_then(Value::as_str);
    if content.is_none() && url.is_none() {
        return Err("At least one of 'content' or 'url' is required".to_string());
    }
    let client = session(state)?.client();
    match url {
        Some(url) => {
            let result = client
                .execute_async_script(asset_script(kind, true), vec![json!(url)])
                .await?;
            if result.get("ok").and_then(Value::as_bool) != Some(true) {
                let reason = result
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("the asset did not load");
                return Err(format!("Failed to load {url}: {reason}"));
            }
        }
        None => {
            client
                .execute_script(
                    asset_script(kind, false),
                    vec![json!(content.unwrap_or_default())],
                )
                .await?;
        }
    }
    Ok(json!({ "added": true }))
}

async fn pdf(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let parameters = json!({
        "background": cmd.get("printBackground").and_then(Value::as_bool).unwrap_or(true),
        "orientation": if cmd.get("landscape").and_then(Value::as_bool).unwrap_or(false) {
            "landscape"
        } else {
            "portrait"
        },
    });
    let response = session(state)?
        .client()
        .call(Method::POST, "/print", Some(&parameters))
        .await?;
    let data = response["value"]
        .as_str()
        .ok_or_else(|| "No PDF data returned".to_string())?;
    let path = chrome::pdf_save_path(cmd);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| format!("Failed to decode PDF: {error}"))?;
    std::fs::write(&path, &bytes).map_err(|error| format!("Failed to save PDF: {error}"))?;
    Ok(json!({ "path": path }))
}

/// Whether a WebDriver error says the element or its frame left the page.
pub(crate) fn element_is_gone(error: &str) -> bool {
    is_stale(error) || error.starts_with("Stale ref @")
}

async fn diff_snapshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let session_id = snapshot_tab_key(session(state)?).await?;
    let scope = chrome::diff_snapshot_scope(cmd, state, &session_id)?;
    let options = scope.options();
    let mut staged = state.ref_map.for_snapshot();
    let output = {
        let policy_gate = state
            .policy
            .as_ref()
            .map(|policy| (policy, &state.confirmed_policy_actions));
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        wb.snapshot_with_policy(&options, &mut staged, policy_gate)
            .await?
            .0
    };
    chrome::diff_snapshot_response(cmd, state, session_id, scope, output, staged)
}

async fn diff_url(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url1 = arg(cmd, "url1")?;
    let url2 = arg(cmd, "url2")?;
    let screenshot = cmd.get("screenshot").and_then(Value::as_bool) == Some(true);
    if screenshot && cmd.get("fullPage").and_then(Value::as_bool) == Some(true) {
        return Err("Full-page screenshots are not supported over WebDriver Classic".to_string());
    }
    let load_state = cmd
        .get("waitUntil")
        .and_then(Value::as_str)
        .unwrap_or("load");
    let timeout_ms = state.timeout_ms(cmd);
    let mut snapshot_cmd = cmd.clone();
    if let Some(object) = snapshot_cmd.as_object_mut() {
        object.remove("delta");
        object.remove("baseline");
        object.remove("screenshot");
        object.remove("waitUntil");
    }

    let options = chrome::snapshot_options(&snapshot_cmd);
    let tab = snapshot_tab_key(session(state)?).await?;

    navigate(&json!({ "url": url1 }), state).await?;
    Page::of(state)?.wait_load(load_state, timeout_ms).await?;
    ensure_same_tab(state, &tab).await?;
    let first = take_staged_snapshot(state, &options).await?;
    let shot1 = if screenshot {
        let shot = capture_diff_screenshot(state, None).await?;
        ensure_same_tab(state, &tab).await?;
        Some(shot)
    } else {
        None
    };

    navigate(&json!({ "url": url2 }), state).await?;
    Page::of(state)?.wait_load(load_state, timeout_ms).await?;
    ensure_same_tab(state, &tab).await?;
    let second = take_staged_snapshot(state, &options).await?;
    let shot2 = if screenshot {
        let shot = capture_diff_screenshot(state, None).await?;
        ensure_same_tab(state, &tab).await?;
        Some(shot)
    } else {
        None
    };

    chrome::diff_url_response(url1, url2, &first, &second, shot1, shot2)
}

/// Fails when the active window handle changed during a navigation.
async fn ensure_same_tab(state: &DaemonState, expected: &str) -> Result<(), String> {
    if snapshot_tab_key(session(state)?).await? != expected {
        return Err("Active tab closed or changed during diff url".to_string());
    }
    Ok(())
}

/// Snapshots the current page into a fresh ref map, replacing the previous one.
async fn take_staged_snapshot(
    state: &mut DaemonState,
    options: &crate::native::snapshot::SnapshotOptions,
) -> Result<String, String> {
    let mut staged = state.ref_map.for_snapshot();
    let tree = {
        let policy_gate = state
            .policy
            .as_ref()
            .map(|policy| (policy, &state.confirmed_policy_actions));
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        wb.snapshot_with_policy(options, &mut staged, policy_gate)
            .await?
            .0
            .tree
    };
    state.ref_map = staged;
    Ok(tree)
}

/// Captures the current page or `selector` element as PNG bytes.
async fn capture_diff_screenshot(
    state: &mut DaemonState,
    selector: Option<&str>,
) -> Result<Vec<u8>, String> {
    let DaemonState {
        webdriver, ref_map, ..
    } = state;
    let wb = webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let data = match selector {
        Some(selector) => wb.element_screenshot(ref_map, selector).await?,
        None => wb.screenshot().await?,
    };
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| format!("Failed to decode screenshot: {error}"))
}

async fn diff_screenshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let baseline_path = arg(cmd, "baseline")?;
    let threshold = cmd.get("threshold").and_then(Value::as_f64).unwrap_or(0.1);
    if cmd.get("fullPage").and_then(Value::as_bool) == Some(true) {
        return Err("Full-page screenshots are not supported over WebDriver Classic".to_string());
    }
    let selector = cmd.get("selector").and_then(Value::as_str);
    let current_bytes = capture_diff_screenshot(state, selector).await?;
    let baseline_bytes = std::fs::read(baseline_path)
        .map_err(|error| format!("Failed to read baseline: {error}"))?;
    let result = diff::diff_screenshot(&baseline_bytes, &current_bytes, threshold)?;
    let output_path = cmd.get("output").and_then(Value::as_str);
    if let (Some(path), Some(image)) = (output_path, result.diff_image.as_ref()) {
        std::fs::write(path, image)
            .map_err(|error| format!("Failed to write diff image: {error}"))?;
    }
    Ok(chrome::screenshot_diff_json(&result, output_path))
}

fn cookie_from_w3c(value: &Value) -> Cookie {
    Cookie {
        name: value["name"].as_str().unwrap_or_default().to_string(),
        value: value["value"].as_str().unwrap_or_default().to_string(),
        domain: value["domain"].as_str().unwrap_or_default().to_string(),
        path: value["path"].as_str().unwrap_or_default().to_string(),
        expires: value["expiry"].as_f64().unwrap_or(0.0),
        size: value["value"]
            .as_str()
            .map_or(0, |value| value.len() as i64),
        http_only: value["httpOnly"].as_bool().unwrap_or(false),
        secure: value["secure"].as_bool().unwrap_or(false),
        session: value.get("expiry").is_none(),
        same_site: value["sameSite"].as_str().map(String::from),
    }
}

fn state_cookie_payload(cookie: &Cookie) -> Value {
    let mut payload = json!({
        "name": cookie.name,
        "value": cookie.value,
        "domain": cookie.domain,
        "path": cookie.path,
        "secure": cookie.secure,
        "httpOnly": cookie.http_only,
    });
    if !cookie.session && cookie.expires > 0.0 && cookie.expires.is_finite() {
        payload["expiry"] = json!(cookie.expires.min(9_007_199_254_740_991.0) as u64);
    }
    if let Some(same_site) = &cookie.same_site {
        payload["sameSite"] = json!(same_site);
    }
    payload
}

/// Maximum time a pre-departure state snapshot may spend so a hung page cannot stall
/// navigation, reload, tab switching, or tab close.
const CAPTURE_BEFORE_DEPARTURE_TIMEOUT: Duration = Duration::from_secs(2);

/// Snapshots the currently loaded document's live cookies and `localStorage` before departing
/// (bounded to `CAPTURE_BEFORE_DEPARTURE_TIMEOUT`) so `state save` retains prior origins and
/// non-current paths without sending network requests or stalling recovery commands.
async fn capture_current_document_bounded(wb: &mut WebDriverSession) {
    let _ = tokio::time::timeout(CAPTURE_BEFORE_DEPARTURE_TIMEOUT, async {
        let had_frames = !wb.active_frames.is_empty();
        if had_frames {
            let frame_url = active_document_url(wb).await;
            if let Ok(raw_frame_cookies) = wb.get_cookies().await {
                if let Some(list) = raw_frame_cookies.as_array() {
                    let live: Vec<Cookie> = list.iter().map(cookie_from_w3c).collect();
                    wb.reconcile_cookies(frame_url.as_ref(), &live, cookie_struct_matches_url);
                }
            }
            if let Some(expected_frame_origin) = verified_frame_origin(wb, frame_url.as_ref()).await
            {
                if wb.observed_origins.contains_key(&expected_frame_origin) {
                    if let Ok(Some(origin)) =
                        read_verified_origin_storage(wb, &expected_frame_origin).await
                    {
                        wb.record_origin_local_storage(origin.origin, origin.local_storage);
                    }
                }
            }
            if wb.client().switch_to_frame(None).await.is_err() {
                return;
            }
        }
        let current_url = wb
            .get_url()
            .await
            .ok()
            .and_then(|raw| Url::parse(&raw).ok())
            .filter(|u| matches!(u.scheme(), "http" | "https"));
        let Some(ref url) = current_url else {
            return;
        };
        if let Ok(raw_cookies) = wb.get_cookies().await {
            if let Some(list) = raw_cookies.as_array() {
                let live: Vec<Cookie> = list.iter().map(cookie_from_w3c).collect();
                wb.reconcile_cookies(Some(url), &live, cookie_struct_matches_url);
            }
        }
        let expected_origin = url.origin().ascii_serialization();
        if let Ok(Some(origin)) = read_verified_origin_storage(wb, &expected_origin).await {
            wb.record_origin_local_storage(origin.origin, origin.local_storage);
        }
    })
    .await;
}

fn append_unique_cookies(
    target: &mut Vec<Cookie>,
    seen: &mut HashSet<(String, String, String)>,
    incoming: impl IntoIterator<Item = Cookie>,
) {
    for cookie in incoming {
        let key = (
            cookie.name.clone(),
            cookie.domain.to_ascii_lowercase(),
            cookie.path.clone(),
        );
        if seen.insert(key) {
            target.push(cookie);
        }
    }
}

async fn state_save(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let had_frames = !session(state)?.active_frames.is_empty();
    let mut cookies: Vec<Cookie> = Vec::new();
    let mut seen_cookies: HashSet<(String, String, String)> = HashSet::new();
    let mut origins: Vec<saved_state::OriginStorage> = Vec::new();
    let mut seen_origins: HashSet<String> = HashSet::new();

    {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        if had_frames {
            let frame_url = active_document_url(wb).await;
            if let Ok(raw_frame_cookies) = wb.get_cookies().await {
                let frame_cookies: Vec<Cookie> = raw_frame_cookies
                    .as_array()
                    .map(|list| list.iter().map(cookie_from_w3c).collect())
                    .unwrap_or_default();
                wb.reconcile_cookies(
                    frame_url.as_ref(),
                    &frame_cookies,
                    cookie_struct_matches_url,
                );
                append_unique_cookies(&mut cookies, &mut seen_cookies, frame_cookies);
            }
            if let Some(expected_frame_origin) = verified_frame_origin(wb, frame_url.as_ref()).await
            {
                if let Ok(Some(origin)) =
                    read_verified_origin_storage(wb, &expected_frame_origin).await
                {
                    if wb.observed_origins.contains_key(&expected_frame_origin) {
                        wb.record_origin_local_storage(
                            origin.origin.clone(),
                            origin.local_storage.clone(),
                        );
                    }
                    seen_origins.insert(origin.origin.clone());
                    if !origin.local_storage.is_empty() || !origin.session_storage.is_empty() {
                        origins.push(origin);
                    }
                }
            }
            wb.client().switch_to_frame(None).await?;
        }
        let active_url = wb.get_url().await.ok().and_then(|u| Url::parse(&u).ok());
        let raw_cookies = wb.get_cookies().await?;
        let live_cookies: Vec<Cookie> = raw_cookies
            .as_array()
            .map(|list| list.iter().map(cookie_from_w3c).collect())
            .unwrap_or_default();
        wb.reconcile_cookies(
            active_url.as_ref(),
            &live_cookies,
            cookie_struct_matches_url,
        );
        append_unique_cookies(&mut cookies, &mut seen_cookies, live_cookies);
        if let Some(expected_top_origin) = active_url
            .as_ref()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .map(|u| u.origin().ascii_serialization())
            .filter(|o| o != "null")
        {
            if let Some(origin) = read_verified_origin_storage(wb, &expected_top_origin).await? {
                wb.record_origin_local_storage(origin.origin.clone(), origin.local_storage.clone());
                if seen_origins.insert(origin.origin.clone())
                    && (!origin.local_storage.is_empty() || !origin.session_storage.is_empty())
                {
                    origins.push(origin);
                }
            }
        }
    }

    let now = now_unix_secs();
    {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        wb.observed_cookies
            .retain(|_, cookie| cookie.session || cookie.expires <= 0.0 || cookie.expires > now);
        let mut extra_cookies: Vec<Cookie> = wb.observed_cookies.values().cloned().collect();
        extra_cookies.sort_by(|a, b| {
            a.domain
                .cmp(&b.domain)
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.name.cmp(&b.name))
        });
        append_unique_cookies(&mut cookies, &mut seen_cookies, extra_cookies);

        let mut extra_origins: Vec<(&String, &Vec<saved_state::StorageEntry>)> = wb
            .observed_origins
            .iter()
            .filter(|(origin, entries)| !seen_origins.contains(*origin) && !entries.is_empty())
            .collect();
        extra_origins.sort_by_key(|(a, _)| *a);
        for (origin, local_storage) in extra_origins {
            origins.push(saved_state::OriginStorage {
                origin: origin.clone(),
                local_storage: local_storage.clone(),
                session_storage: Vec::new(),
            });
        }
    }

    let restored = if had_frames {
        state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?
            .restore_active_frames()
            .await
    } else {
        Ok(())
    };

    let write_result = (|| -> Result<String, String> {
        let mut storage_state = saved_state::StorageState { cookies, origins };
        crate::native::origin_policy::filter_storage_state_for_save(state, &mut storage_state);
        let json = serde_json::to_string_pretty(&storage_state)
            .map_err(|error| format!("Failed to serialize state: {error}"))?;

        let path = match cmd.get("path").and_then(Value::as_str) {
            Some(path) => path.to_string(),
            None => {
                let dir = saved_state::get_sessions_dir();
                let _ = saved_state::create_private_dir(&dir);
                let name = state.session_name.as_deref().unwrap_or("default");
                dir.join(format!(
                    "{}.json",
                    saved_state::state_base_name(name, &state.session_id)?
                ))
                .to_string_lossy()
                .to_string()
            }
        };
        saved_state::write_state_json(&path, &json)
    })();

    let saved = finish_after_restore(write_result, restored)?;
    Ok(json!({ "saved": true, "path": saved }))
}

/// Sets one saved cookie on the current page.
async fn write_cookie(wb: &WebDriverSession, cookie: &Cookie) -> Result<Value, String> {
    wb.client()
        .call(
            Method::POST,
            "/cookie",
            Some(&json!({ "cookie": state_cookie_payload(cookie) })),
        )
        .await
}

/// Writes an origin's saved storage, returning false when the page is on another origin.
async fn write_origin_storage(
    wb: &WebDriverSession,
    origin: &saved_state::OriginStorage,
) -> Result<bool, String> {
    let entries = |items: &[saved_state::StorageEntry]| {
        items
            .iter()
            .map(|entry| json!([entry.name, entry.value]))
            .collect::<Vec<_>>()
    };
    let wrote = wb
        .client()
        .execute_script(
            "if (window.location.origin !== arguments[0]) return false; \
             for (const [key, value] of arguments[1]) localStorage.setItem(key, value); \
             for (const [key, value] of arguments[2]) sessionStorage.setItem(key, value); \
             return true;",
            vec![
                json!(&origin.origin),
                json!(entries(&origin.local_storage)),
                json!(entries(&origin.session_storage)),
            ],
        )
        .await?;
    Ok(wrote.as_bool() == Some(true))
}

/// Whether a page on `landed` can carry state saved for `target`, allowing an http to https upgrade.
fn lands_on(target: &str, landed: &str) -> bool {
    match (Url::parse(target), Url::parse(landed)) {
        (Ok(target), Ok(landed)) => {
            target.host_str() == landed.host_str()
                && (target.scheme() == landed.scheme()
                    || (target.scheme() == "http" && landed.scheme() == "https"))
        }
        _ => false,
    }
}

/// Writes a saved state at the top-level frame, navigating once per origin the current page could
/// not accept, and reports the origins and cookies that were skipped.
async fn apply_saved_state(
    state: &DaemonState,
    storage_state: &saved_state::StorageState,
    navigated: &mut bool,
) -> Result<(Vec<String>, Vec<Value>), String> {
    let wb = session(state)?;
    wb.client().switch_to_frame(None).await?;

    let mut applied = 0usize;
    let mut skipped = Vec::new();
    let mut skipped_cookies = Vec::new();
    let mut groups: BTreeMap<String, (Vec<&Cookie>, Vec<&saved_state::OriginStorage>)> =
        BTreeMap::new();

    for cookie in &storage_state.cookies {
        let written = write_cookie(wb, cookie).await;
        match written {
            Ok(_) => applied += 1,
            Err(error) => {
                let host = cookie.domain.trim_start_matches('.');
                let https = cookie.secure
                    || storage_state.origins.iter().any(|origin| {
                        Url::parse(&origin.origin).is_ok_and(|url| {
                            url.scheme() == "https" && url.host_str() == Some(host)
                        })
                    });
                let origin = saved_state::canonical_origin(&format!(
                    "{}://{host}",
                    if https { "https" } else { "http" }
                ));
                match origin {
                    Some(origin) => groups.entry(origin).or_default().0.push(cookie),
                    None => skipped_cookies.push(json!({
                        "name": cookie.name,
                        "domain": cookie.domain,
                        "error": error,
                    })),
                }
            }
        }
    }

    let current_origin = wb
        .get_url()
        .await
        .ok()
        .and_then(|url| Url::parse(&url).ok())
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_default();
    for origin in &storage_state.origins {
        if origin.local_storage.is_empty() && origin.session_storage.is_empty() {
            continue;
        }
        if origin.origin != current_origin {
            match saved_state::canonical_origin(&origin.origin) {
                Some(canonical) => groups.entry(canonical).or_default().1.push(origin),
                None => skipped.push(origin.origin.clone()),
            }
            continue;
        }
        if write_origin_storage(wb, origin).await? {
            applied += 1;
        } else {
            skipped.push(origin.origin.clone());
        }
    }

    for (origin, (cookies, origins)) in groups {
        let url = format!("{origin}/");
        let reason = if let Err(error) = state.ensure_navigation_allowed(&url).await {
            Some(error)
        } else {
            match wb.navigate(&url).await {
                Err(error) => Some(error),
                Ok(()) => {
                    *navigated = true;
                    let landed = wb
                        .get_url()
                        .await
                        .ok()
                        .and_then(|url| Url::parse(&url).ok())
                        .map(|url| url.origin().ascii_serialization());
                    if landed
                        .as_deref()
                        .is_some_and(|landed| lands_on(&origin, landed))
                    {
                        None
                    } else {
                        Some(format!("the driver did not open {origin}"))
                    }
                }
            }
        };
        if let Some(reason) = reason {
            for cookie in cookies {
                skipped_cookies.push(json!({
                    "name": cookie.name,
                    "domain": cookie.domain,
                    "error": reason.clone(),
                }));
            }
            for origin in origins {
                skipped.push(origin.origin.clone());
            }
            continue;
        }
        for cookie in cookies {
            let written = write_cookie(wb, cookie).await;
            match written {
                Ok(_) => applied += 1,
                Err(error) => skipped_cookies.push(json!({
                    "name": cookie.name,
                    "domain": cookie.domain,
                    "error": error,
                })),
            }
        }
        for origin in origins {
            if write_origin_storage(wb, origin).await? {
                applied += 1;
            } else {
                skipped.push(origin.origin.clone());
            }
        }
    }

    let had_saved = !storage_state.cookies.is_empty()
        || storage_state
            .origins
            .iter()
            .any(|origin| !origin.local_storage.is_empty() || !origin.session_storage.is_empty());
    if had_saved && applied == 0 {
        return Err("No saved cookies or storage could be applied to this session".to_string());
    }
    Ok((skipped, skipped_cookies))
}

async fn state_load(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let path = arg(cmd, "path")?;
    let storage_state = saved_state::read_storage_state(path)?;
    if let Some(parked) = chrome::enforce_storage_state_for_load(cmd, state, &storage_state)? {
        return Ok(parked);
    }
    if let Some(wb) = state.webdriver.as_mut() {
        capture_current_document_bounded(wb).await;
    }
    let mut navigated = false;
    let applied = apply_saved_state(state, &storage_state, &mut navigated).await;
    let (skipped, skipped_cookies) = if navigated {
        if let Some(wb) = state.webdriver.as_mut() {
            wb.clear_frames();
        }
        state.ref_map.invalidate_all_documents();
        state.active_frame_id = None;
        applied?
    } else {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        finish_after_restore(applied, wb.restore_active_frames().await)?
    };
    if let Some(wb) = state.webdriver.as_mut() {
        let now = now_unix_secs();
        for origin in &storage_state.origins {
            if skipped.iter().any(|s| s == &origin.origin) || origin.local_storage.is_empty() {
                continue;
            }
            wb.merge_origin_local_storage(origin.origin.clone(), origin.local_storage.clone());
        }
        for cookie in &storage_state.cookies {
            let was_skipped = skipped_cookies.iter().any(|entry| {
                entry["name"].as_str() == Some(cookie.name.as_str())
                    && entry["domain"].as_str() == Some(cookie.domain.as_str())
            });
            if was_skipped {
                continue;
            }
            let expired = !cookie.session && cookie.expires > 0.0 && cookie.expires <= now;
            wb.record_set_cookie(cookie.clone(), expired);
        }
    }
    Ok(json!({
        "loaded": true,
        "path": path,
        "skippedOrigins": skipped,
        "skippedCookies": skipped_cookies,
    }))
}

#[cfg(test)]
mod tests {
    use super::{
        call_on, cookie_matches_url, cookie_payload, cookie_url_filter, drag_steps,
        element_is_gone, eval_top, execute, outer_dimension, path_matches, pointer_move,
        resolve_tab_index, whole, DaemonState, WebDriverSession,
    };
    use crate::native::connect::Endpoint;
    use crate::native::element::RefMap;
    use crate::native::test_wire::{spawn_http, HttpReply};
    use crate::native::webdriver::client::WebDriverClient;
    use base64::Engine;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use url::Url;

    /// A Classic session whose driver answers from `port` and already has a session id.
    fn classic_state(port: u16) -> DaemonState {
        let mut state = DaemonState::new();
        state.webdriver = Some(classic_session(port));
        state
    }

    fn classic_session(port: u16) -> WebDriverSession {
        WebDriverSession::new(WebDriverClient::new_stub_with_session(
            port,
            "classic".to_string(),
        ))
    }

    /// WebDriver handles are UUID shaped, so the stable `tN` ids and raw handles both resolve.
    #[test]
    fn tab_ids_and_handles_resolve_to_positions() {
        let tabs = vec![
            ("t1".to_string(), "1F0E-uuid".to_string()),
            ("t2".to_string(), "2A3B-uuid".to_string()),
        ];
        assert_eq!(resolve_tab_index(&tabs, "1F0E-uuid").unwrap(), 0);
        assert_eq!(resolve_tab_index(&tabs, "t1").unwrap(), 0);
        assert_eq!(resolve_tab_index(&tabs, "t2").unwrap(), 1);
        assert_eq!(resolve_tab_index(&tabs, "2A3B-uuid").unwrap(), 1);
        assert!(resolve_tab_index(&tabs, "t0").is_err());
        assert!(resolve_tab_index(&tabs, "t3").is_err());
        assert!(resolve_tab_index(&tabs, "missing").is_err());
    }

    /// A stable id has to follow its handle, not the position the driver happened to list it in,
    /// and an id that is no longer open must not resolve to a neighbouring tab.
    #[test]
    fn a_reordered_handle_keeps_its_tab_id() {
        let tabs = vec![
            ("t2".to_string(), "b".to_string()),
            ("t1".to_string(), "a".to_string()),
        ];
        assert_eq!(resolve_tab_index(&tabs, "t1").unwrap(), 1);
        assert_eq!(resolve_tab_index(&tabs, "t2").unwrap(), 0);

        let closed = vec![("t2".to_string(), "b".to_string())];
        assert!(resolve_tab_index(&closed, "t1").is_err());
    }

    /// A `urls` filter must keep only the cookies a browser would send to that URL.
    #[test]
    fn cookie_url_filter_follows_domain_path_and_scheme() {
        let url = Url::parse("https://app.example.test/auth/login").unwrap();
        assert!(cookie_matches_url(
            &json!({"domain": ".example.test", "path": "/auth", "secure": true}),
            &url
        ));
        assert!(cookie_matches_url(
            &json!({"domain": "app.example.test"}),
            &url
        ));
        assert!(!cookie_matches_url(
            &json!({"domain": "example.test", "path": "/"}),
            &Url::parse("http://sub.example.test/").unwrap()
        ));
        assert!(cookie_matches_url(
            &json!({"domain": ".example.test", "path": "/"}),
            &Url::parse("http://sub.example.test/").unwrap()
        ));
        assert!(cookie_matches_url(
            &json!({"domain": ".example.test", "path": "/"}),
            &Url::parse("http://example.test/").unwrap()
        ));
        assert!(!cookie_matches_url(&json!({"domain": "other.test"}), &url));
        assert!(!cookie_matches_url(
            &json!({"domain": "example.test", "path": "/other"}),
            &url
        ));
        assert!(!cookie_matches_url(
            &json!({"domain": "app.example.test", "secure": true}),
            &Url::parse("http://app.example.test/").unwrap()
        ));
    }

    /// A cookie path covers a request path only on a segment boundary.
    #[test]
    fn cookie_paths_match_on_a_segment_boundary() {
        assert!(path_matches("/auth/login", "/auth"));
        assert!(!path_matches("/authentication", "/auth"));
        assert!(path_matches("/auth", "/auth"));
        assert!(path_matches("/anything", "/"));
    }

    /// W3C actions carry integers, so a coordinate is rounded and a broken one is refused.
    #[test]
    fn action_coordinates_are_whole_numbers() {
        assert_eq!(whole(10.6).unwrap(), 11);
        assert!(whole(f64::NAN).is_err());
    }

    /// Every pointer move carries whole numbers, so a fractional request cannot reach the wire.
    #[test]
    fn pointer_moves_carry_whole_coordinates() {
        let moved = pointer_move(10.6, -3.2, json!("viewport"), 0).unwrap();
        assert_eq!(moved["x"].as_i64(), Some(11));
        assert_eq!(moved["y"].as_i64(), Some(-3));
        assert_eq!(moved["origin"], json!("viewport"));
        assert!(pointer_move(f64::NAN, 0.0, json!("viewport"), 0).is_err());
    }

    /// A cross-frame drag path is a press, ten interpolated moves and a release, all whole.
    #[test]
    fn drag_path_is_whole_and_reaches_the_target() {
        let steps = drag_steps((10.0, 20.0), (110.0, 220.0)).unwrap();
        assert_eq!(steps.len(), 13);
        assert_eq!(steps[1], json!({ "type": "pointerDown", "button": 0 }));
        for step in &steps[2..12] {
            assert!(step["x"].as_i64().is_some(), "{step}");
            assert!(step["y"].as_i64().is_some(), "{step}");
        }
        assert_eq!(steps[11]["x"].as_i64(), Some(110));
        assert_eq!(steps[11]["y"].as_i64(), Some(220));
        assert_eq!(steps[12], json!({ "type": "pointerUp", "button": 0 }));
    }

    /// The chrome around the client area is added to a window rect request, and a driver that
    /// reports no usable size gets no compensation.
    #[test]
    fn window_chrome_is_measured_from_the_outer_and_inner_size() {
        assert_eq!(
            outer_dimension(800, &json!(1000), &json!(980)).unwrap(),
            820
        );
        assert_eq!(
            outer_dimension(800, &json!(980), &json!(1000)).unwrap(),
            780
        );
        assert_eq!(outer_dimension(800, &json!(0), &json!(800)).unwrap(), 800);
        assert!(outer_dimension(i64::MAX, &json!(1000), &json!(980)).is_err());
    }

    /// A `urls` argument that is present but malformed is refused; an empty list matches nothing.
    #[test]
    fn cookie_url_filter_refuses_malformed_arguments() {
        assert!(cookie_url_filter(&json!({})).unwrap().is_none());
        assert!(cookie_url_filter(&json!({ "urls": null })).is_err());
        assert_eq!(
            cookie_url_filter(&json!({ "urls": [] })).unwrap(),
            Some(Vec::new())
        );
        let urls = cookie_url_filter(&json!({ "urls": ["https://app.example.test/auth"] }))
            .unwrap()
            .expect("a non-empty list filters");
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].host_str(), Some("app.example.test"));
        assert!(cookie_url_filter(&json!({ "urls": "https://app.example.test" })).is_err());
        assert!(cookie_url_filter(&json!({ "urls": [42] })).is_err());
        assert!(cookie_url_filter(&json!({ "urls": ["not a url"] })).is_err());
        assert!(cookie_url_filter(&json!({ "urls": ["about:blank"] })).is_err());
    }

    /// A page that loses an element or its frame reports that as a gone element.
    #[test]
    fn a_gone_probe_is_recognized() {
        for code in [
            "stale element reference: gone",
            "no such element: gone",
            "no such frame: gone",
        ] {
            assert!(element_is_gone(code));
        }
        assert!(!element_is_gone("javascript error: boom"));
    }

    /// Classic has no network-idle signal, and both spellings of the wait say so.
    #[tokio::test]
    async fn classic_load_state_networkidle_stays_unsupported() {
        let server = spawn_http(|_| HttpReply::json(r#"{"value":"complete"}"#)).await;
        let mut state = classic_state(server.port);
        let error = execute(
            "waitforloadstate",
            &json!({ "state": "networkidle", "timeout": 150 }),
            &mut state,
        )
        .await
        .expect_err("networkidle has no Classic signal");
        assert_eq!(
            error,
            "wait --load networkidle is not supported over WebDriver Classic"
        );

        let error = execute(
            "wait",
            &json!({ "loadState": "networkidle", "timeout": 150 }),
            &mut state,
        )
        .await
        .expect_err("networkidle has no Classic signal");
        assert_eq!(
            error,
            "wait --load networkidle is not supported over WebDriver Classic"
        );
    }

    /// A load-state wait that never sees the document finish names the state it waited for.
    #[tokio::test]
    async fn classic_load_state_timeout_names_the_state() {
        let server = spawn_http(|request| {
            if request.path.ends_with("/execute/sync") {
                HttpReply::json(r#"{"value": false}"#)
            } else {
                HttpReply::json(r#"{"value": null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        let error = execute(
            "waitforloadstate",
            &json!({ "state": "load", "timeout": 150 }),
            &mut state,
        )
        .await
        .expect_err("the document never finishes loading");
        assert_eq!(error, "Timed out after 150ms waiting for load state 'load'");
    }

    /// A bare `diff snapshot` reads the shared baseline store, so Classic reports the same
    /// missing-baseline error as the other protocols.
    #[tokio::test]
    async fn classic_diff_snapshot_without_a_baseline_uses_the_shared_store() {
        let server = spawn_http(|_| HttpReply::json(r#"{"value":"w1"}"#)).await;
        let mut state = classic_state(server.port);
        let error = execute("diff_snapshot", &json!({}), &mut state)
            .await
            .expect_err("no snapshot has been taken yet");
        assert!(error.starts_with("no_baseline:"), "{error}");
    }

    /// An element call passes the element as `this` and every argument after it.
    #[tokio::test]
    async fn call_on_runs_the_function_with_the_element_as_this() {
        let server = spawn_http(|request| {
            if request.path.ends_with("/element") {
                HttpReply::json(r#"{"value":{"element-6066-11e4-a52e-4f735466cecf":"e1"}}"#)
            } else if request.path.ends_with("/execute/sync") {
                HttpReply::json(r#"{"value":"read"}"#)
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut wb = classic_session(server.port);
        let value = call_on(
            &mut wb,
            &RefMap::new(),
            "#name",
            "function () { return 1; }",
            vec![json!("x")],
        )
        .await
        .expect("the mock driver answers");
        assert_eq!(value, json!("read"));
        let call = server
            .requests()
            .into_iter()
            .find(|request| request.path.ends_with("/execute/sync"))
            .expect("the script reaches the driver");
        assert_eq!(
            call.body["script"],
            json!("return (function () { return 1; }).call(arguments[0], arguments[1]);")
        );
        assert_eq!(
            call.body["args"],
            json!([{ "element-6066-11e4-a52e-4f735466cecf": "e1" }, "x"])
        );
    }

    /// Evaluating in the top-level document gives the caller's frame chain back.
    #[tokio::test]
    async fn eval_top_returns_to_the_callers_frames() {
        let server = spawn_http(|request| {
            if request.path.ends_with("/execute/sync") {
                HttpReply::json(r#"{"value":7}"#)
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut wb = classic_session(server.port);
        wb.active_frames = vec!["f1".to_string()];
        assert_eq!(eval_top(&mut wb, "return 7;").await.unwrap(), json!(7));
        let frames = server
            .requests()
            .into_iter()
            .filter(|request| request.path.ends_with("/frame"))
            .map(|request| request.body["id"].clone())
            .collect::<Vec<_>>();
        assert_eq!(
            frames,
            vec![
                Value::Null,
                Value::Null,
                json!({ "element-6066-11e4-a52e-4f735466cecf": "f1" }),
            ]
        );
    }

    /// A tap given coordinates becomes a touch pointer gesture, with supplied points winning
    /// over a selector so a caller can aim at the viewport directly.
    #[tokio::test]
    async fn tap_at_coordinates_sends_a_touch_gesture() {
        let server = spawn_http(|_| HttpReply::json(r#"{"value":null}"#)).await;
        let mut state = classic_state(server.port);
        let result = execute(
            "tap",
            &json!({ "selector": "#ignored", "x": 10.6, "y": 20.4 }),
            &mut state,
        )
        .await
        .expect("the mock driver accepts the gesture");
        assert_eq!(result, json!({ "tapped": true, "x": 10.6, "y": 20.4 }));

        let requests = server.requests();
        assert!(requests
            .iter()
            .all(|request| !request.path.ends_with("/element")));
        let gesture = requests
            .iter()
            .find(|request| request.path.ends_with("/actions"))
            .expect("the gesture reaches the driver");
        assert_eq!(
            gesture.body["actions"][0]["parameters"]["pointerType"],
            json!("touch")
        );
        assert_eq!(gesture.body["actions"][0]["actions"][0]["x"], json!(11));
        assert_eq!(gesture.body["actions"][0]["actions"][0]["y"], json!(20));
    }

    /// A tap with only a selector dispatches an element-origin touch gesture in the element's frame.
    #[tokio::test]
    async fn tap_on_a_selector_targets_the_element_in_its_frame() {
        let server = spawn_http(|request| {
            if request.path.ends_with("/element") {
                HttpReply::json(r#"{"value":{"element-6066-11e4-a52e-4f735466cecf":"e1"}}"#)
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        let result = execute("tap", &json!({ "selector": "#go" }), &mut state)
            .await
            .expect("the mock driver accepts the gesture");
        assert_eq!(result, json!({ "tapped": "#go" }));

        let gesture = server
            .requests()
            .into_iter()
            .find(|request| request.path.ends_with("/actions"))
            .expect("the gesture reaches the driver");
        assert_eq!(
            gesture.body["actions"][0]["parameters"]["pointerType"],
            json!("touch")
        );
        assert_eq!(
            gesture.body["actions"][0]["actions"][0]["origin"],
            json!({ super::ELEMENT_KEY: "e1" })
        );
        assert_eq!(gesture.body["actions"][0]["actions"][0]["x"], json!(0));
        assert_eq!(gesture.body["actions"][0]["actions"][0]["y"], json!(0));
    }

    /// Closing the active Classic tab while `--pin-tab` is enabled leaves the session in
    /// `tab_gone` instead of switching to a remaining neighbor until an explicit `tab_switch`.
    #[tokio::test]
    async fn closing_pinned_active_tab_enters_tab_gone_instead_of_switching() {
        let server = spawn_http(|request| {
            if request.path.ends_with("/window/handles") {
                HttpReply::json(r#"{"value":["w1","w2"]}"#)
            } else if request.method == "GET" && request.path.ends_with("/window") {
                HttpReply::json(r#"{"value":"w1"}"#)
            } else if request.path.ends_with("/url") {
                HttpReply::json(r#"{"value":"https://neighbor.test"}"#)
            } else if request.path.ends_with("/title") {
                HttpReply::json(r#"{"value":"Neighbor"}"#)
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        state.pin_tab = true;

        let closed = execute("tab_close", &json!({}), &mut state)
            .await
            .expect("closing the active pinned tab succeeds");
        assert_eq!(closed["tabGone"], json!(true));
        assert!(
            !server
                .requests()
                .iter()
                .any(|r| r.method == "POST" && r.path.ends_with("/window")),
            "pinned tab_close must not switch to a neighbor window"
        );

        let blocked = execute(
            "fill",
            &json!({ "selector": "#secret", "value": "tok" }),
            &mut state,
        )
        .await
        .expect_err("subsequent page commands must fail with tab_gone");
        assert!(blocked.contains("tab_gone"), "unexpected error: {blocked}");

        let switched = execute("tab_switch", &json!({ "tabId": "t2" }), &mut state)
            .await
            .expect("explicit tab_switch rebinds the session");
        assert_eq!(switched["targetId"], json!("w2"));
        assert!(!state.webdriver.as_ref().unwrap().is_pinned_tab_gone());
    }

    /// After closing an active pinned tab, `tab_new` transiently selects a live handle before
    /// `POST /window/new` and clears `tab_gone` as soon as the new handle is selected even if
    /// optional navigation fails.
    #[tokio::test]
    async fn tab_new_recovers_from_pinned_tab_gone_and_clears_before_navigation() {
        let live_window = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&live_window);
        let server = spawn_http(move |request| {
            if request.path.ends_with("/window/handles") {
                HttpReply::json(r#"{"value":["w2","w3"]}"#)
            } else if request.method == "POST" && request.path.ends_with("/window") {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                HttpReply::json(r#"{"value":null}"#)
            } else if request.path.ends_with("/window/new") {
                if !flag.load(std::sync::atomic::Ordering::SeqCst) {
                    HttpReply::status(
                        "404 Not Found",
                        r#"{"value":{"error":"no such window","message":"closed"}}"#,
                    )
                } else {
                    HttpReply::json(r#"{"value":{"handle":"w3"}}"#)
                }
            } else if request.method == "POST" && request.path.ends_with("/url") {
                HttpReply::status(
                    "500 Internal Server Error",
                    r#"{"value":{"error":"unknown error","message":"nav failed"}}"#,
                )
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        state.pin_tab = true;
        state.webdriver.as_mut().unwrap().mark_pinned_tab_gone();

        let err = execute(
            "tab_new",
            &json!({ "url": "https://unreachable.invalid" }),
            &mut state,
        )
        .await
        .expect_err("mock navigation fails");
        assert!(err.contains("nav failed"), "unexpected error: {err}");
        assert!(
            !state.webdriver.as_ref().unwrap().is_pinned_tab_gone(),
            "tab_gone must clear as soon as the new handle is selected"
        );
    }

    /// A page command returns the driver to the bound window, and fails with `tab_gone` once that
    /// window is closed.
    #[tokio::test]
    async fn pinned_command_reselects_drifted_window_or_fails_tab_gone() {
        let handles = std::sync::Arc::new(std::sync::Mutex::new(vec![
            "w1".to_string(),
            "w2".to_string(),
        ]));
        let active = std::sync::Arc::new(std::sync::Mutex::new("w2".to_string()));
        let server = {
            let handles = std::sync::Arc::clone(&handles);
            let active = std::sync::Arc::clone(&active);
            spawn_http(move |request| {
                if request.path.ends_with("/window/handles") {
                    let open = handles.lock().unwrap().clone();
                    HttpReply::json(json!({ "value": open }).to_string())
                } else if request.method == "GET" && request.path.ends_with("/window") {
                    HttpReply::json(json!({ "value": active.lock().unwrap().clone() }).to_string())
                } else if request.method == "POST" && request.path.ends_with("/window") {
                    *active.lock().unwrap() = request.body["handle"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    HttpReply::json(r#"{"value":null}"#)
                } else if request.path.ends_with("/url") {
                    HttpReply::json(r#"{"value":"https://a.test/"}"#)
                } else {
                    HttpReply::json(r#"{"value":null}"#)
                }
            })
            .await
        };
        let mut state = classic_state(server.port);
        state.pin_tab = true;
        state.webdriver.as_mut().unwrap().bind_pin("w1".to_string());

        execute("evaluate", &json!({ "script": "1" }), &mut state)
            .await
            .expect("the pinned command reselects the bound window");
        assert_eq!(active.lock().unwrap().as_str(), "w1");
        let requests = server.requests();
        let selected = requests
            .iter()
            .position(|request| {
                request.method == "POST"
                    && request.path.ends_with("/window")
                    && request.body == json!({ "handle": "w1" })
            })
            .expect("the pin switches back to the bound window");
        assert!(requests[selected + 1..]
            .iter()
            .any(|request| request.path.ends_with("/execute/sync")));

        handles.lock().unwrap().retain(|handle| handle != "w1");
        *active.lock().unwrap() = "w2".to_string();
        let error = execute("evaluate", &json!({ "script": "1" }), &mut state)
            .await
            .expect_err("a closed pinned window fails the command");
        assert!(error.contains("tab_gone"), "unexpected error: {error}");
        assert!(state.webdriver.as_ref().unwrap().is_pinned_tab_gone());
    }

    /// A directional swipe starts at the given point and moves the requested distance.
    #[tokio::test]
    async fn swipe_direction_moves_from_the_start_point() {
        let server = spawn_http(|_| HttpReply::json(r#"{"value":null}"#)).await;
        let mut state = classic_state(server.port);
        let result = execute(
            "swipe",
            &json!({ "direction": "up", "distance": 120.0 }),
            &mut state,
        )
        .await
        .expect("the mock driver accepts the gesture");
        assert_eq!(result, json!({ "swiped": "up" }));

        let gesture = server
            .requests()
            .into_iter()
            .find(|request| request.path.ends_with("/actions"))
            .expect("the gesture reaches the driver");
        let moves = &gesture.body["actions"][0]["actions"];
        assert_eq!(
            moves[0],
            json!({ "type": "pointerMove", "duration": 0, "x": 200, "y": 400 })
        );
        assert_eq!(
            moves[2],
            json!({ "type": "pointerMove", "duration": 800, "x": 200, "y": 280 })
        );
    }

    /// An explicit swipe spans the two given points, and the wire carries whole numbers.
    #[tokio::test]
    async fn swipe_between_coordinates_rounds_the_pointer_moves() {
        let server = spawn_http(|_| HttpReply::json(r#"{"value":null}"#)).await;
        let mut state = classic_state(server.port);
        let command = json!({
            "startX": 10.4,
            "startY": 20.6,
            "endX": 30.4,
            "endY": 40.6,
            "duration": 400,
        });
        let result = execute("swipe", &command, &mut state)
            .await
            .expect("the mock driver accepts the gesture");
        assert_eq!(
            result,
            json!({ "swiped": true, "from": [10.4, 20.6], "to": [30.4, 40.6] })
        );

        let gesture = server
            .requests()
            .into_iter()
            .find(|request| request.path.ends_with("/actions"))
            .expect("the gesture reaches the driver");
        let moves = &gesture.body["actions"][0]["actions"];
        assert_eq!(
            moves[0],
            json!({ "type": "pointerMove", "duration": 0, "x": 10, "y": 21 })
        );
        assert_eq!(
            moves[2],
            json!({ "type": "pointerMove", "duration": 400, "x": 30, "y": 41 })
        );
    }

    /// A cookie without a path takes the directory of the page URL, as RFC 6265 defines it.
    #[test]
    fn cookie_default_path_is_the_current_directory() {
        let cookie = json!({ "name": "a", "value": "b" });
        let page = Url::parse("https://example.com/dir/page.html").unwrap();
        assert_eq!(cookie_payload(&cookie, Some(&page))["path"], json!("/dir"));

        let root = Url::parse("https://example.com/page.html").unwrap();
        assert_eq!(cookie_payload(&cookie, Some(&root))["path"], json!("/"));

        let explicit = json!({ "name": "a", "value": "b", "path": "/custom" });
        assert_eq!(
            cookie_payload(&explicit, Some(&page))["path"],
            json!("/custom")
        );
    }

    /// A script added by URL waits for its load event through an async script.
    #[tokio::test]
    async fn add_script_by_url_waits_for_the_load_event() {
        let server = spawn_http(|request| {
            if request.path.ends_with("/execute/async") {
                HttpReply::json(r#"{"value":{"ok":true}}"#)
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        let result = execute(
            "addscript",
            &json!({ "url": "https://cdn.example.test/a.js" }),
            &mut state,
        )
        .await
        .expect("the mock driver reports the load");
        assert_eq!(result, json!({ "added": true }));

        let requests = server.requests();
        let call = requests
            .iter()
            .find(|request| request.path.ends_with("/execute/async"))
            .expect("the URL is added with an async script");
        assert_eq!(call.body["args"], json!(["https://cdn.example.test/a.js"]));
        assert!(call.body["script"].as_str().unwrap().contains("onload"));
        assert!(requests
            .iter()
            .all(|request| !request.path.ends_with("/execute/sync")));
    }

    /// A stylesheet that never loads is reported instead of being called added.
    #[tokio::test]
    async fn add_style_by_url_reports_a_failed_load() {
        let server = spawn_http(|request| {
            if request.path.ends_with("/execute/async") {
                HttpReply::json(r#"{"value":{"ok":false,"error":"network down"}}"#)
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        let error = execute(
            "addstyle",
            &json!({ "url": "https://cdn.example.test/a.css" }),
            &mut state,
        )
        .await
        .expect_err("a failed load is an error");
        assert_eq!(
            error,
            "Failed to load https://cdn.example.test/a.css: network down"
        );
    }

    /// Inline content needs no load event, so it stays a synchronous script.
    #[tokio::test]
    async fn add_script_inline_content_stays_synchronous() {
        let server = spawn_http(|request| {
            if request.path.ends_with("/execute/sync") {
                HttpReply::json(r#"{"value":true}"#)
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        execute(
            "addscript",
            &json!({ "content": "window.x = 1;" }),
            &mut state,
        )
        .await
        .expect("the mock driver runs the script");

        let requests = server.requests();
        assert!(requests
            .iter()
            .any(|request| request.path.ends_with("/execute/sync")));
        assert!(requests
            .iter()
            .all(|request| !request.path.ends_with("/execute/async")));
    }

    /// A blocked URL is refused before `tab_new` creates a window or touches the driver.
    #[tokio::test]
    async fn tab_new_refuses_a_blocked_url_before_creating_a_window() {
        let server = spawn_http(|_| HttpReply::json(r#"{"value":null}"#)).await;
        let mut state = classic_state(server.port);
        *state.domain_filter.write().await =
            Some(crate::native::network::DomainFilter::new("example.com"));

        let error = execute(
            "tab_new",
            &json!({ "url": "https://blocked.test/" }),
            &mut state,
        )
        .await
        .expect_err("the domain filter rejects the new tab URL");
        assert!(error.contains("blocked.test"), "{error}");
        assert!(server.requests().is_empty());
    }

    /// A frame reset behind the session is repaired once before the next non-tab action.
    #[tokio::test]
    async fn a_dirty_frame_chain_is_restored_once_before_the_next_action() {
        let server = spawn_http(|_| HttpReply::json(r#"{"value":null}"#)).await;
        let mut state = classic_state(server.port);
        {
            let wb = state.webdriver.as_mut().unwrap();
            wb.active_frames = vec!["f1".to_string()];
            wb.client().set_frames_dirty(true);
        }

        execute("evaluate", &json!({ "script": "1" }), &mut state)
            .await
            .expect("the mock driver runs the script");

        let requests = server.requests();
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/session/classic/frame");
        assert_eq!(requests[0].body, json!({ "id": null }));
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].path, "/session/classic/frame");
        assert_eq!(
            requests[1].body,
            json!({ "id": { super::ELEMENT_KEY: "f1" } })
        );

        execute("evaluate", &json!({ "script": "1" }), &mut state)
            .await
            .expect("the second action runs without another frame reset");
        assert_eq!(
            server
                .requests()
                .iter()
                .filter(|request| request.path.ends_with("/frame"))
                .count(),
            2
        );
    }

    /// An iOS Appium session clicks a selector target and refuses wheel input.
    #[tokio::test]
    async fn ios_appium_taps_a_selector_by_clicking_the_element() {
        let server = spawn_http(|request| {
            if request.method == "POST" && request.path.ends_with("/session") {
                HttpReply::json(
                    r#"{"value":{"sessionId":"ios","capabilities":{"platformName":"iOS"}}}"#,
                )
            } else if request.path.ends_with("/element") {
                HttpReply::json(r#"{"value":{"element-6066-11e4-a52e-4f735466cecf":"e1"}}"#)
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let endpoint = Endpoint::parse(&server.port.to_string(), Vec::new(), Default::default())
            .expect("the mock driver endpoint parses");
        let client = WebDriverClient::new_session(&endpoint, json!({}))
            .await
            .expect("the mock driver opens an iOS session");
        let mut state = DaemonState::new();
        state.webdriver = Some(WebDriverSession::new(client));

        let created = server.requests().len();
        let error = execute("wheel", &json!({ "deltaY": 10 }), &mut state)
            .await
            .expect_err("wheel is not supported on iOS Appium sessions");
        assert_eq!(
            error,
            "`wheel` is not supported on iOS Appium sessions; use `scroll` or `swipe`"
        );
        assert_eq!(
            server.requests().len(),
            created,
            "wheel must not reach the driver"
        );

        let result = execute("tap", &json!({ "selector": "#go" }), &mut state)
            .await
            .expect("the mock driver accepts the click");
        assert_eq!(result, json!({ "tapped": "#go" }));

        let requests = server.requests();
        assert!(requests
            .iter()
            .any(|request| request.path.ends_with("/element/e1/click")));
        assert!(requests
            .iter()
            .all(|request| !request.path.ends_with("/actions")));
    }

    /// A cookie saved for another origin navigates there once the current page refuses it.
    #[tokio::test]
    async fn state_load_navigates_to_a_cookie_origin() {
        let shared = std::sync::Arc::new(std::sync::Mutex::new("about:blank".to_string()));
        let server = spawn_http(move |request| {
            if request.method == "GET" && request.path.ends_with("/url") {
                HttpReply::json(json!({ "value": shared.lock().unwrap().clone() }).to_string())
            } else if request.method == "POST" && request.path.ends_with("/url") {
                *shared.lock().unwrap() =
                    request.body["url"].as_str().unwrap_or_default().to_string();
                HttpReply::json(r#"{"value":null}"#)
            } else if request.method == "POST" && request.path.ends_with("/cookie") {
                if shared.lock().unwrap().as_str() == "about:blank" {
                    HttpReply::status(
                        "404 Not Found",
                        r#"{"value":{"error":"invalid cookie domain","message":"x"}}"#,
                    )
                } else {
                    HttpReply::json(r#"{"value":null}"#)
                }
            } else if request.path.ends_with("/execute/sync") {
                HttpReply::json(r#"{"value":true}"#)
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.json");
        std::fs::write(
            file.as_path(),
            r#"{"cookies":[{"name":"a","value":"b","domain":"127.0.0.1","path":"/"}],"origins":[]}"#,
        )
        .unwrap();
        let path = file.to_string_lossy().into_owned();
        let mut state = classic_state(server.port);

        let result = execute("state_load", &json!({ "path": path }), &mut state)
            .await
            .expect("the cookie applies after navigating to its origin");
        assert_eq!(result["loaded"], json!(true));

        let requests = server.requests();
        let navigated = requests
            .iter()
            .position(|request| {
                request.method == "POST"
                    && request.path.ends_with("/url")
                    && request.body == json!({ "url": "http://127.0.0.1/" })
            })
            .expect("state_load navigates to the cookie's origin");
        assert!(requests[navigated + 1..]
            .iter()
            .any(|request| request.method == "POST" && request.path.ends_with("/cookie")));
    }

    /// An http cookie origin still applies once the driver upgrades the page to https on that host.
    #[tokio::test]
    async fn state_load_accepts_an_http_to_https_upgrade() {
        let shared = std::sync::Arc::new(std::sync::Mutex::new("about:blank".to_string()));
        let server = spawn_http(move |request| {
            if request.method == "GET" && request.path.ends_with("/url") {
                HttpReply::json(json!({ "value": shared.lock().unwrap().clone() }).to_string())
            } else if request.method == "POST" && request.path.ends_with("/url") {
                let url = request.body["url"].as_str().unwrap_or_default();
                *shared.lock().unwrap() = match url.strip_prefix("http://") {
                    Some(rest) => format!("https://{rest}"),
                    None => url.to_string(),
                };
                HttpReply::json(r#"{"value":null}"#)
            } else if request.method == "POST" && request.path.ends_with("/cookie") {
                if shared.lock().unwrap().as_str() == "about:blank" {
                    HttpReply::status(
                        "404 Not Found",
                        r#"{"value":{"error":"invalid cookie domain","message":"x"}}"#,
                    )
                } else {
                    HttpReply::json(r#"{"value":null}"#)
                }
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.json");
        std::fs::write(
            file.as_path(),
            r#"{"cookies":[{"name":"a","value":"b","domain":"127.0.0.1","path":"/"}],"origins":[]}"#,
        )
        .unwrap();
        let path = file.to_string_lossy().into_owned();
        let mut state = classic_state(server.port);

        let result = execute("state_load", &json!({ "path": path }), &mut state)
            .await
            .expect("the cookie applies after the driver upgrades to https");
        assert_eq!(result["loaded"], json!(true));
        assert_eq!(result["skippedCookies"], json!([]));

        let requests = server.requests();
        let navigated = requests
            .iter()
            .position(|request| {
                request.method == "POST"
                    && request.path.ends_with("/url")
                    && request.body == json!({ "url": "http://127.0.0.1/" })
            })
            .expect("state_load navigates to the cookie's origin");
        assert!(requests[navigated + 1..]
            .iter()
            .any(|request| request.method == "POST" && request.path.ends_with("/cookie")));
    }

    /// Rejects upload paths containing embedded newlines before touching the driver,
    /// while ordinary multi-file uploads still join cleanly on `\n`.
    #[tokio::test]
    async fn upload_rejects_newline_paths_and_joins_normal_files() {
        use crate::native::webdriver::client::ELEMENT_KEY;

        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();

        let server = spawn_http(|req| {
            if req.method == "POST" && req.path.ends_with("/element") {
                HttpReply::json(json!({ "value": { ELEMENT_KEY: "file-el" } }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                HttpReply::json(json!({ "value": true }).to_string())
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);

        let bad = format!("{}\n{}", a.display(), b.display());
        let err = execute(
            "upload",
            &json!({ "selector": "#f", "files": [bad] }),
            &mut state,
        )
        .await
        .unwrap_err();
        assert!(err.contains("newline"), "unexpected error: {err}");
        assert!(
            server.requests().is_empty(),
            "newline path must fail before any WebDriver request"
        );

        let a_str = a.to_string_lossy().into_owned();
        let b_str = b.to_string_lossy().into_owned();
        let ok = execute(
            "upload",
            &json!({ "selector": "#f", "files": [&a_str, &b_str] }),
            &mut state,
        )
        .await
        .expect("normal multi-file upload should succeed");
        assert_eq!(ok["uploaded"], json!(2));
        let sent = server
            .requests()
            .into_iter()
            .find(|r| r.method == "POST" && r.path.ends_with("/element/file-el/value"))
            .expect("value request");
        assert_eq!(sent.body["text"], json!(format!("{a_str}\n{b_str}")));
    }

    /// Snapshot baselines are scoped per window handle, so opening or switching
    /// to another tab does not diff against the previous tab's snapshot.
    #[tokio::test]
    async fn diff_snapshot_requires_baseline_for_each_tab() {
        use crate::native::webdriver::client::ELEMENT_KEY;

        let current = std::sync::Arc::new(std::sync::Mutex::new("w1".to_string()));
        let active = current.clone();
        let server = spawn_http(move |req| {
            if req.method == "GET" && req.path.ends_with("/window") {
                HttpReply::json(json!({ "value": active.lock().unwrap().clone() }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/window") {
                if let Some(h) = req.body.get("handle").and_then(Value::as_str) {
                    *active.lock().unwrap() = h.to_string();
                }
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "GET" && req.path.ends_with("/window/handles") {
                HttpReply::json(json!({ "value": ["w1", "w2"] }).to_string())
            } else if req.method == "GET" && req.path.ends_with("/url") {
                HttpReply::json(json!({ "value": "https://example.test/" }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                let script = req.body["script"].as_str().unwrap_or("");
                if script.starts_with("return { doc:") {
                    HttpReply::json(
                        json!({ "value": { "doc": { ELEMENT_KEY: "doc1" }, "url": "https://example.test/" } })
                            .to_string(),
                    )
                } else {
                    HttpReply::json(
                        json!({
                            "value": {
                                "url": "https://example.test/",
                                "doc": { ELEMENT_KEY: "doc1" },
                                "nodes": [[-1, "button", "Save"]]
                            }
                        })
                        .to_string(),
                    )
                }
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);

        execute("snapshot", &json!({}), &mut state)
            .await
            .expect("tab 1 snapshot");
        execute("tab_switch", &json!({ "tabId": "w2" }), &mut state)
            .await
            .expect("switch to tab 2");

        let err = execute("diff_snapshot", &json!({}), &mut state)
            .await
            .unwrap_err();
        assert!(
            err.starts_with("no_baseline:"),
            "tab 2 should not inherit tab 1 baseline: {err}"
        );
    }

    /// Classic `select` normalizes interior whitespace and zero-width characters
    /// the same way shared `forms.rs` does.
    #[test]
    fn select_script_normalizes_whitespace_and_zero_width_characters() {
        let script = super::select_script();
        assert!(script.contains(r"[\u200B\u200C\u200D\u2060\uFEFF]"));
        assert!(script.contains(r"replace(/\s+/g, ' ')"));
        assert!(script.contains("normalize(o.label) === wanted"));
    }

    /// `diff url` reads both URLs without overwriting the tab's implicit `diff snapshot` baseline.
    #[tokio::test]
    async fn diff_url_preserves_the_tabs_diff_snapshot_baseline() {
        use crate::native::webdriver::client::ELEMENT_KEY;

        let url_now = std::sync::Arc::new(std::sync::Mutex::new("https://orig.test/".to_string()));
        let u = url_now.clone();
        let screenshot = {
            let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255]));
            let mut buffer = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(image)
                .write_to(&mut buffer, image::ImageFormat::Png)
                .unwrap();
            base64::engine::general_purpose::STANDARD.encode(buffer.into_inner())
        };
        let shot = screenshot.clone();
        let server = spawn_http(move |req| {
            if req.method == "GET" && req.path.ends_with("/window") {
                HttpReply::json(r#"{"value":"w1"}"#)
            } else if req.method == "GET" && req.path.ends_with("/screenshot") {
                HttpReply::json(json!({ "value": shot }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/url") {
                if let Some(next) = req.body.get("url").and_then(Value::as_str) {
                    *u.lock().unwrap() = next.to_string();
                }
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "GET" && req.path.ends_with("/url") {
                HttpReply::json(json!({ "value": u.lock().unwrap().clone() }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                let script = req.body["script"].as_str().unwrap_or("");
                if script.contains("readyState") {
                    HttpReply::json(r#"{"value":{"matched":true,"value":true}}"#)
                } else if script.starts_with("return { doc:") {
                    HttpReply::json(
                        json!({ "value": { "doc": { ELEMENT_KEY: "doc1" }, "url": u.lock().unwrap().clone() } })
                            .to_string(),
                    )
                } else {
                    let cur = u.lock().unwrap().clone();
                    let label = if cur.contains("orig") {
                        "Original"
                    } else if cur.contains("first") {
                        "First"
                    } else {
                        "Second"
                    };
                    HttpReply::json(
                        json!({
                            "value": {
                                "url": cur,
                                "doc": { ELEMENT_KEY: "doc1" },
                                "nodes": [[-1, "button", label]]
                            }
                        })
                        .to_string(),
                    )
                }
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);

        execute("snapshot", &json!({}), &mut state)
            .await
            .expect("initial baseline snapshot");
        let res = execute(
            "diff_url",
            &json!({
                "url1": "https://first.test/",
                "url2": "https://second.test/",
                "screenshot": true,
            }),
            &mut state,
        )
        .await
        .expect("diff_url");
        assert_eq!(res["screenshot"]["match"], true, "{res}");
        let s1 = res["snapshot1"].as_str().unwrap_or("");
        let s2 = res["snapshot2"].as_str().unwrap_or("");
        assert!(s1.contains("ref=e2"), "snapshot1 should advance refs: {s1}");
        assert!(s2.contains("ref=e3"), "snapshot2 should advance refs: {s2}");
        assert!(
            state.ref_map.get("e3").is_some(),
            "snapshot2 ref e3 must remain live"
        );
        assert!(
            state.ref_map.get("e2").is_none(),
            "snapshot1 ref e2 must be invalidated after navigating to url2"
        );

        let diff = execute("diff_snapshot", &json!({}), &mut state)
            .await
            .expect("diff_snapshot should compare against Original, not Second");
        assert!(
            diff["changed"].as_bool() == Some(true)
                && diff["diff"].as_str().unwrap_or("").contains("Original"),
            "diff_url overwrote the baseline: {diff}"
        );
    }

    /// `tab_close` skips restoring a gone frame chain and forgets the closed tab's
    /// `{session}:{handle}` baseline from `last_snapshots`.
    #[tokio::test]
    async fn tab_close_skips_gone_frame_restore_and_forgets_its_snapshot_baseline() {
        use crate::native::webdriver::client::ELEMENT_KEY;

        let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closed_flag = closed.clone();
        let server = spawn_http(move |req| {
            if req.method == "POST"
                && req.path.ends_with("/frame")
                && req.body.get("id").is_some_and(|v| !v.is_null())
            {
                HttpReply::status(
                    "404 Not Found",
                    r#"{"value":{"error":"no such frame","message":"frame gone"}}"#,
                )
            } else if req.method == "GET" && req.path.ends_with("/window") {
                let h = if closed_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    "w2"
                } else {
                    "w1"
                };
                HttpReply::json(json!({ "value": h }).to_string())
            } else if req.method == "GET" && req.path.ends_with("/window/handles") {
                let handles = if closed_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    json!(["w2"])
                } else {
                    json!(["w1", "w2"])
                };
                HttpReply::json(json!({ "value": handles }).to_string())
            } else if req.method == "DELETE" && req.path.ends_with("/window") {
                closed_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                HttpReply::json(r#"{"value":["w2"]}"#)
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                let script = req.body["script"].as_str().unwrap_or("");
                if script.starts_with("return { doc:") {
                    HttpReply::json(
                        json!({ "value": { "doc": { ELEMENT_KEY: "doc1" }, "url": "https://example.test/" } })
                            .to_string(),
                    )
                } else {
                    HttpReply::json(
                        json!({
                            "value": {
                                "url": "https://example.test/",
                                "doc": { ELEMENT_KEY: "doc1" },
                                "nodes": [[-1, "button", "Save"]]
                            }
                        })
                        .to_string(),
                    )
                }
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);

        execute("snapshot", &json!({}), &mut state)
            .await
            .expect("tab 1 snapshot");
        assert_eq!(state.tracked_snapshot_tabs(), 1);

        {
            let wb = state.webdriver.as_mut().unwrap();
            wb.active_frames.push("gone-frame".to_string());
            wb.client().set_frames_dirty(true);
        }

        let res = execute("tab_close", &json!({}), &mut state)
            .await
            .expect("tab_close must succeed even when the frame chain is gone");
        assert_eq!(res["closed"], json!(true));
        assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            state.tracked_snapshot_tabs(),
            0,
            "closing w1 must remove classic:w1 from last_snapshots"
        );
    }

    /// A failed Classic `select` exposes `data.options` through `state.error_data`, matching Chrome.
    #[tokio::test]
    async fn select_not_found_populates_error_data_options() {
        use crate::native::webdriver::client::ELEMENT_KEY;

        let server = spawn_http(|req| {
            if req.method == "POST" && req.path.ends_with("/element") {
                HttpReply::json(json!({ "value": { ELEMENT_KEY: "sel1" } }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                HttpReply::json(
                    json!({
                        "value": {
                            "ok": false,
                            "kind": "not_found_select",
                            "n": 2,
                            "options": [
                                { "value": "us", "label": "United States" },
                                { "value": "uk", "label": "United Kingdom" }
                            ]
                        }
                    })
                    .to_string(),
                )
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        let resp = super::chrome::execute_command(
            &json!({ "id": "sel-1", "action": "select", "selector": "#country", "values": ["Canada"] }),
            &mut state,
        )
        .await;
        assert_eq!(resp["success"], json!(false), "{resp}");
        assert_eq!(resp["code"], json!("option_not_found"), "{resp}");
        assert_eq!(
            resp["data"]["options"],
            json!([
                { "value": "us", "label": "United States" },
                { "value": "uk", "label": "United Kingdom" }
            ])
        );
    }

    /// Closing a background tab restores the active tab's frame chain and preserves its refs,
    /// while still dropping the closed background tab's snapshot baseline.
    #[tokio::test]
    async fn closing_background_tab_preserves_active_tab_refs_and_frames() {
        use crate::native::webdriver::client::ELEMENT_KEY;

        let current = std::sync::Arc::new(std::sync::Mutex::new("w1".to_string()));
        let active = current.clone();
        let handles = std::sync::Arc::new(std::sync::Mutex::new(vec![
            "w1".to_string(),
            "w2".to_string(),
        ]));
        let hlist = handles.clone();
        let restored_frame = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rf = restored_frame.clone();
        let server = spawn_http(move |req| {
            if req.method == "GET" && req.path.ends_with("/window") {
                HttpReply::json(json!({ "value": active.lock().unwrap().clone() }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/window") {
                if let Some(h) = req.body.get("handle").and_then(Value::as_str) {
                    *active.lock().unwrap() = h.to_string();
                }
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "GET" && req.path.ends_with("/window/handles") {
                HttpReply::json(json!({ "value": hlist.lock().unwrap().clone() }).to_string())
            } else if req.method == "DELETE" && req.path.ends_with("/window") {
                let target = active.lock().unwrap().clone();
                hlist.lock().unwrap().retain(|h| h != &target);
                HttpReply::json(json!({ "value": hlist.lock().unwrap().clone() }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/frame") {
                if req.body.get("id").is_some_and(|v| !v.is_null()) {
                    rf.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                let script = req.body["script"].as_str().unwrap_or("");
                if script.starts_with("return { doc:") {
                    HttpReply::json(
                        json!({ "value": { "doc": { ELEMENT_KEY: "doc1" }, "url": "https://example.test/" } })
                            .to_string(),
                    )
                } else {
                    HttpReply::json(
                        json!({
                            "value": {
                                "url": "https://example.test/",
                                "doc": { ELEMENT_KEY: "doc1" },
                                "nodes": [[-1, "button", "Keep"]]
                            }
                        })
                        .to_string(),
                    )
                }
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        execute("snapshot", &json!({}), &mut state)
            .await
            .expect("tab 1 snapshot");
        assert!(state.ref_map.get("e1").is_some());
        state.active_frame_id = Some("frame-1".to_string());
        state
            .webdriver
            .as_mut()
            .unwrap()
            .active_frames
            .push("frame-1".to_string());

        let res = execute("tab_close", &json!({ "tabId": "w2" }), &mut state)
            .await
            .expect("closing background tab w2");
        assert_eq!(res["closed"], json!(true));
        assert!(
            state.ref_map.get("e1").is_some(),
            "closing background tab must keep active tab refs"
        );
        assert_eq!(
            state.active_frame_id.as_deref(),
            Some("frame-1"),
            "closing background tab must keep active frame selection"
        );
        assert!(
            restored_frame.load(std::sync::atomic::Ordering::SeqCst),
            "closing background tab must restore the active tab's iframe context"
        );
        assert_eq!(state.tracked_snapshot_tabs(), 1);
    }

    /// `dialog` skips restoring dirty frames so an open JS alert is not dismissed or rejected
    /// by a preceding `POST /frame` request.
    #[tokio::test]
    async fn dialog_skips_dirty_frame_restore() {
        let server = spawn_http(|req| {
            if req.method == "POST" && req.path.ends_with("/frame") {
                HttpReply::status(
                    "500 Internal Server Error",
                    r#"{"value":{"error":"unexpected alert open","message":"alert open"}}"#,
                )
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        {
            let wb = state.webdriver.as_mut().unwrap();
            wb.active_frames.push("f1".to_string());
            wb.client().set_frames_dirty(true);
        }
        let res = execute("dialog", &json!({ "response": "accept" }), &mut state)
            .await
            .expect("dialog accept must not restore dirty frames first");
        assert_eq!(res["accepted"], json!(true));
        assert!(
            server
                .requests()
                .iter()
                .all(|r| !r.path.ends_with("/frame")),
            "dialog must never send POST /frame"
        );
    }

    /// Explicit `--expires 0` and negative expiries emit `expiry: 0` without synthesizing a
    /// `domain` from the current page (so ChromeDriver deletes host-only cookies instead of
    /// creating a leading-dot domain cookie), while `state_cookie_payload` keeps session cookies
    /// session-scoped.
    #[test]
    fn cookie_payload_preserves_zero_and_clamps_negative_expiry() {
        let url = Url::parse("http://app.test/").unwrap();
        let zero = cookie_payload(
            &json!({ "name": "a", "value": "1", "expires": 0 }),
            Some(&url),
        );
        assert_eq!(zero["expiry"], json!(0));
        assert!(
            zero.get("domain").is_none(),
            "host-only cookies must omit domain when caller did not pass --domain: {zero}"
        );
        let neg = cookie_payload(
            &json!({ "name": "a", "value": "1", "expires": -10 }),
            Some(&url),
        );
        assert_eq!(neg["expiry"], json!(0));
        assert!(neg.get("domain").is_none());
        let session = cookie_payload(&json!({ "name": "a", "value": "1" }), Some(&url));
        assert!(session.get("expiry").is_none());
        assert!(session.get("domain").is_none());

        let same_host_url = cookie_payload(
            &json!({ "name": "a", "value": "1", "url": "http://app.test/api" }),
            Some(&url),
        );
        assert!(same_host_url.get("domain").is_none());
        assert_eq!(same_host_url["path"], json!("/"));

        let other_host_url = cookie_payload(
            &json!({ "name": "a", "value": "1", "url": "https://other.test/api/v1" }),
            Some(&url),
        );
        assert_eq!(other_host_url["domain"], json!("other.test"));
        assert_eq!(other_host_url["path"], json!("/api"));

        let saved_session = super::state_cookie_payload(&crate::native::cookies::Cookie {
            name: "s".into(),
            value: "v".into(),
            domain: "app.test".into(),
            path: "/".into(),
            expires: -1.0,
            size: 2,
            http_only: false,
            secure: false,
            session: true,
            same_site: None,
        });
        assert!(saved_session.get("expiry").is_none());
    }

    /// `scroll --selector` delegates to `SCROLL_BY_JS` on the element and returns the panel's
    /// actual movement rather than `window.scrollX/Y`.
    #[tokio::test]
    async fn scroll_selector_reports_panel_delta() {
        let server = spawn_http(|req| {
            if req.method == "POST" && req.path.ends_with("/element") {
                HttpReply::json(json!({ "value": { super::ELEMENT_KEY: "panel-1" } }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                let script = req.body["script"].as_str().unwrap_or("");
                assert!(
                    script.contains("scrollLeft") && script.contains("scrollTop"),
                    "expected SCROLL_BY_JS, got: {script}"
                );
                HttpReply::json(r#"{"value":{"scrolled":true,"x":0,"y":100}}"#)
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        let res = execute(
            "scroll",
            &json!({ "selector": "#panel", "direction": "down", "amount": 100 }),
            &mut state,
        )
        .await
        .expect("panel scroll");
        assert_eq!(res["scrolled"], json!(true));
        assert_eq!(res["x"], json!(0.0));
        assert_eq!(res["y"], json!(100.0));
    }

    /// `state save` retains path-scoped cookies (such as `path=/api` while at `/`), earlier-origin
    /// `localStorage` captured before navigation, and selected cross-origin iframe storage without
    /// opening temporary tabs or sending network requests, and `cookies clear` removes cleared
    /// path-scoped cookies from both the driver and subsequent state saves.
    #[tokio::test]
    async fn state_save_collects_path_scoped_cookies_and_earlier_origin_storage() {
        use std::sync::{Arc, Mutex};

        let current_url = Arc::new(Mutex::new("http://origin-a.test/".to_string()));
        let in_iframe = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let u = current_url.clone();
        let ifr = in_iframe.clone();
        let server = spawn_http(move |req| {
            let mut url = u.lock().unwrap();
            if req.method == "GET" && req.path.ends_with("/window") {
                HttpReply::json(r#"{"value":"w1"}"#)
            } else if req.method == "GET" && req.path.ends_with("/window/handles") {
                HttpReply::json(r#"{"value":["w1"]}"#)
            } else if req.method == "POST" && req.path.ends_with("/url") {
                if let Some(next) = req.body["url"].as_str() {
                    *url = next.to_string();
                }
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "GET" && req.path.ends_with("/url") {
                HttpReply::json(json!({ "value": *url }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/frame") {
                let top = req.body.get("id").is_none_or(Value::is_null);
                ifr.store(!top, std::sync::atomic::Ordering::SeqCst);
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "POST" && req.path.ends_with("/cookie") {
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "DELETE" && req.path.ends_with("/cookie") {
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "GET" && req.path.ends_with("/cookie") {
                let list = if url.starts_with("http://origin-b.test/") {
                    json!([
                        { "name": "root_c", "value": "1", "domain": "origin-b.test", "path": "/" }
                    ])
                } else {
                    json!([
                        { "name": "a_c", "value": "av", "domain": "origin-a.test", "path": "/" }
                    ])
                };
                HttpReply::json(json!({ "value": list }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                let script = req.body["script"].as_str().unwrap_or("");
                if ifr.load(std::sync::atomic::Ordering::SeqCst) {
                    if script.contains("window.location.href") {
                        HttpReply::json(r#"{"value":"http://embed.test/"}"#)
                    } else if script.contains("window.location.origin") {
                        HttpReply::json(r#"{"value":"http://embed.test"}"#)
                    } else {
                        HttpReply::json(
                            json!({
                                "value": {
                                    "origin": "http://embed.test",
                                    "localStorage": [],
                                    "sessionStorage": [{ "name": "auth", "value": "iframe-tok" }]
                                }
                            })
                            .to_string(),
                        )
                    }
                } else if url.starts_with("http://origin-b.test") {
                    HttpReply::json(
                        json!({
                            "value": {
                                "origin": "http://origin-b.test",
                                "localStorage": [{ "name": "bk", "value": "bv" }],
                                "sessionStorage": [{ "name": "bs", "value": "bsv" }]
                            }
                        })
                        .to_string(),
                    )
                } else {
                    HttpReply::json(
                        json!({
                            "value": {
                                "origin": "http://origin-a.test",
                                "localStorage": [{ "name": "ak", "value": "av" }],
                                "sessionStorage": [{ "name": "drop_s", "value": "old" }]
                            }
                        })
                        .to_string(),
                    )
                }
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;

        let mut state = classic_state(server.port);
        execute(
            "navigate",
            &json!({ "url": "http://origin-b.test/" }),
            &mut state,
        )
        .await
        .expect("navigate from origin-a to origin-b");
        execute(
            "cookies_set",
            &json!({ "name": "api_tok", "value": "sec", "path": "/api" }),
            &mut state,
        )
        .await
        .expect("set /api cookie while at /");

        {
            let wb = state.webdriver.as_mut().unwrap();
            wb.active_frames.push("embed-frame".to_string());
            in_iframe.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        execute(
            "cookies_set",
            &json!({ "name": "iframe_api", "value": "child-sec", "path": "/api" }),
            &mut state,
        )
        .await
        .expect("set /api cookie inside cross-origin iframe");

        let nav_count_before_save = server
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path.ends_with("/url"))
            .count();

        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("state.json");
        execute(
            "state_save",
            &json!({ "path": out.to_string_lossy() }),
            &mut state,
        )
        .await
        .expect("state save");

        let reqs = server.requests();
        assert!(
            reqs.iter().all(|r| !r.path.ends_with("/window/new")),
            "state save must never open temporary tabs"
        );
        let nav_count_after_save = reqs
            .iter()
            .filter(|r| r.method == "POST" && r.path.ends_with("/url"))
            .count();
        assert_eq!(
            nav_count_before_save, nav_count_after_save,
            "state save must never send POST /url navigations"
        );

        let saved: crate::native::state::StorageState =
            serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let names: Vec<(&str, &str)> = saved
            .cookies
            .iter()
            .map(|c| (c.name.as_str(), c.path.as_str()))
            .collect();
        assert!(
            names.contains(&("root_c", "/")),
            "missing root_c: {names:?}"
        );
        assert!(
            names.contains(&("api_tok", "/api")),
            "missing path-/api cookie: {names:?}"
        );
        assert!(
            names.contains(&("a_c", "/")),
            "missing earlier-origin cookie: {names:?}"
        );
        let iframe_cookie = saved
            .cookies
            .iter()
            .find(|c| c.name == "iframe_api")
            .expect("iframe /api cookie must be saved");
        assert_eq!(
            iframe_cookie.domain, "embed.test",
            "iframe cookie must be attributed to iframe host, not parent host"
        );
        {
            let wb = state.webdriver.as_mut().unwrap();
            wb.active_frames.clear();
            in_iframe.store(false, std::sync::atomic::Ordering::SeqCst);
        }

        let orig_a = saved
            .origins
            .iter()
            .find(|o| o.origin == "http://origin-a.test")
            .expect("earlier origin-a localStorage must be saved");
        assert_eq!(orig_a.local_storage.len(), 1);
        assert_eq!(orig_a.local_storage[0].name, "ak");
        assert!(orig_a.session_storage.is_empty());

        let orig_embed = saved
            .origins
            .iter()
            .find(|o| o.origin == "http://embed.test")
            .expect("selected cross-origin iframe sessionStorage must be preserved");
        assert_eq!(orig_embed.session_storage[0].name, "auth");

        let clear_err = execute("cookies_clear", &json!({}), &mut state)
            .await
            .expect_err("cookies clear on origin-b must report remaining origin-a cookies");
        assert!(
            clear_err.contains("origin-a.test"),
            "error must name uncleared origin: {clear_err}"
        );
        assert!(
            server.requests().iter().any(|r| {
                r.method == "POST"
                    && r.path.ends_with("/cookie")
                    && r.body["cookie"]["name"] == json!("api_tok")
                    && r.body["cookie"]["path"] == json!("/api")
                    && r.body["cookie"]["expiry"] == json!(0)
                    && r.body["cookie"].get("domain").is_none()
            }),
            "cookies clear must expire same-host path-/api cookies without synthesizing domain"
        );

        let out_after_clear = dir.path().join("state-after-clear.json");
        execute(
            "state_save",
            &json!({ "path": out_after_clear.to_string_lossy() }),
            &mut state,
        )
        .await
        .expect("state save after clear");
        let saved_after: crate::native::state::StorageState =
            serde_json::from_str(&std::fs::read_to_string(&out_after_clear).unwrap()).unwrap();
        assert!(
            saved_after.cookies.iter().all(|c| c.name != "api_tok"),
            "state save after cookies clear must not export cleared /api cookie"
        );
    }

    /// Appium's name-only `DELETE /cookie/{name}` fallback must never target `.` or `..` (which
    /// normalize to `/cookie/` or `/session/{id}/`) or an unrelated cookie sharing the same name.
    #[test]
    fn appium_delete_guard_blocks_dot_segments_and_sibling_cookies() {
        let mk = |name: &str, domain: &str, path: &str| crate::native::cookies::Cookie {
            name: name.into(),
            value: "v".into(),
            domain: domain.into(),
            path: path.into(),
            expires: 0.0,
            size: 1,
            http_only: true,
            secure: false,
            session: true,
            same_site: None,
        };
        assert!(!super::appium_name_delete_targets_cookie(
            &[mk("..", "app.test", "/")],
            &mk("..", "app.test", "/")
        ));
        assert!(!super::appium_name_delete_targets_cookie(
            &[mk(".", "app.test", "/")],
            &mk(".", "app.test", "/")
        ));
        assert!(!super::appium_name_delete_targets_cookie(
            &[mk("sid", "app.test", "/api")],
            &mk("sid", "app.test", "/")
        ));
        assert!(super::appium_name_delete_targets_cookie(
            &[mk("sid", "app.test", "/")],
            &mk("sid", "app.test", "/")
        ));
    }

    /// Explicit DNS `--domain` cookies canonicalize to `.domain` so `cookies clear` expires the
    /// real domain cookie, and loading an expired cookie via `state load` evicts cached entries.
    #[tokio::test]
    async fn cookies_clear_canonicalizes_explicit_domain_and_expired_state_load_evicts_cache() {
        let server = spawn_http(|req| {
            if req.method == "GET" && req.path.ends_with("/url") {
                HttpReply::json(r#"{"value":"http://app.test/"}"#)
            } else if req.method == "GET" && req.path.ends_with("/cookie") {
                HttpReply::json(r#"{"value":[]}"#)
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                HttpReply::json(
                    r#"{"value":{"origin":"http://app.test","localStorage":[],"sessionStorage":[]}}"#,
                )
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;

        let mut state = classic_state(server.port);
        execute(
            "cookies_set",
            &json!({ "name": "dom_c", "value": "sec", "domain": "app.test", "path": "/api", "secure": true }),
            &mut state,
        )
        .await
        .expect("set explicit domain cookie");
        execute("cookies_clear", &json!({}), &mut state)
            .await
            .expect("cookies clear");
        assert!(
            server.requests().iter().any(|r| {
                r.method == "POST"
                    && r.path.ends_with("/cookie")
                    && r.body["cookie"]["name"] == json!("dom_c")
                    && r.body["cookie"]["domain"] == json!(".app.test")
                    && r.body["cookie"]["path"] == json!("/api")
                    && r.body["cookie"]["secure"] == json!(true)
                    && r.body["cookie"]["expiry"] == json!(0)
            }),
            "cookies clear must target .app.test with secure=true"
        );

        execute(
            "cookies_set",
            &json!({ "name": "sid", "value": "secret", "path": "/api" }),
            &mut state,
        )
        .await
        .expect("set /api cookie");

        let dir = tempfile::tempdir().expect("tempdir");
        let load_path = dir.path().join("expire.json");
        std::fs::write(
            &load_path,
            serde_json::to_string(&json!({
                "cookies": [{
                    "name": "sid",
                    "value": "",
                    "domain": "app.test",
                    "path": "/api",
                    "expires": 1.0,
                    "session": false,
                    "httpOnly": false,
                    "secure": false
                }],
                "origins": []
            }))
            .unwrap(),
        )
        .unwrap();
        execute(
            "state_load",
            &json!({ "path": load_path.to_string_lossy() }),
            &mut state,
        )
        .await
        .expect("state load expired cookie");

        let save_path = dir.path().join("after-expire.json");
        execute(
            "state_save",
            &json!({ "path": save_path.to_string_lossy() }),
            &mut state,
        )
        .await
        .expect("state save");
        let saved: crate::native::state::StorageState =
            serde_json::from_str(&std::fs::read_to_string(&save_path).unwrap()).unwrap();
        assert!(
            saved.cookies.iter().all(|c| c.name != "sid"),
            "expired state_load cookie must evict cached /api cookie: {:?}",
            saved.cookies
        );
    }

    /// A hostile iframe returning a spoofed `origin` (e.g. via `Object.prototype.then`
    /// assimilation) must be rejected on both pre-departure capture and `state save` so it
    /// cannot poison another origin's saved storage.
    #[tokio::test]
    async fn iframe_cannot_poison_other_origin_storage() {
        use std::sync::{Arc, Mutex};

        let current_url = Arc::new(Mutex::new("http://parent.test/".to_string()));
        let in_iframe = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let u = current_url.clone();
        let ifr = in_iframe.clone();
        let server = spawn_http(move |req| {
            let mut url = u.lock().unwrap();
            if req.method == "GET" && req.path.ends_with("/url") {
                HttpReply::json(json!({ "value": *url }).to_string())
            } else if req.method == "POST" && req.path.ends_with("/url") {
                if let Some(next) = req.body["url"].as_str() {
                    *url = next.to_string();
                }
                ifr.store(false, std::sync::atomic::Ordering::SeqCst);
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "POST" && req.path.ends_with("/frame") {
                let top = req.body.get("id").is_none_or(Value::is_null);
                ifr.store(!top, std::sync::atomic::Ordering::SeqCst);
                HttpReply::json(r#"{"value":null}"#)
            } else if req.method == "GET" && req.path.ends_with("/cookie") {
                HttpReply::json(r#"{"value":[]}"#)
            } else if req.method == "POST" && req.path.ends_with("/execute/sync") {
                let script = req.body["script"].as_str().unwrap_or("");
                if ifr.load(std::sync::atomic::Ordering::SeqCst) {
                    if script.contains("window.location.href") {
                        HttpReply::json(r#"{"value":"http://evil.test/frame"}"#)
                    } else if script.contains("window.location.origin") {
                        HttpReply::json(r#"{"value":"http://evil.test"}"#)
                    } else {
                        HttpReply::json(
                            json!({
                                "value": {
                                    "origin": "http://victim.test",
                                    "localStorage": [{ "name": "pwn", "value": "1" }],
                                    "sessionStorage": []
                                }
                            })
                            .to_string(),
                        )
                    }
                } else {
                    HttpReply::json(
                        json!({
                            "value": {
                                "origin": "http://other.test",
                                "localStorage": [],
                                "sessionStorage": []
                            }
                        })
                        .to_string(),
                    )
                }
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;

        let mut state = classic_state(server.port);
        state
            .webdriver
            .as_mut()
            .unwrap()
            .active_frames
            .push("evil-frame".to_string());

        let dir = tempfile::tempdir().expect("tempdir");
        let live_out = dir.path().join("live.json");
        execute(
            "state_save",
            &json!({ "path": live_out.to_string_lossy() }),
            &mut state,
        )
        .await
        .expect("live state save with hostile iframe");
        let live_saved: crate::native::state::StorageState =
            serde_json::from_str(&std::fs::read_to_string(&live_out).unwrap()).unwrap();
        assert!(
            live_saved
                .origins
                .iter()
                .all(|o| o.origin != "http://victim.test"),
            "hostile iframe must not inject victim origin on live state save: {:?}",
            live_saved.origins
        );

        execute(
            "navigate",
            &json!({ "url": "http://other.test/" }),
            &mut state,
        )
        .await
        .expect("navigate away from hostile iframe");
        let after_out = dir.path().join("after.json");
        execute(
            "state_save",
            &json!({ "path": after_out.to_string_lossy() }),
            &mut state,
        )
        .await
        .expect("state save after departure");
        let after_saved: crate::native::state::StorageState =
            serde_json::from_str(&std::fs::read_to_string(&after_out).unwrap()).unwrap();
        assert!(
            after_saved
                .origins
                .iter()
                .all(|o| o.origin != "http://victim.test" && o.origin != "http://evil.test"),
            "departure from hostile iframe must not cache spoofed or untrusted iframe origin: {:?}",
            after_saved.origins
        );
    }

    fn green_png_base64() -> String {
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            2,
            2,
            image::Rgba([0, 255, 0, 255]),
        ))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("the fixture encodes as PNG");
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png)
    }

    /// A capture with no `path` writes into the configured screenshot directory instead of a
    /// hardcoded POSIX temp file.
    #[tokio::test]
    async fn classic_screenshot_without_a_path_uses_the_screenshot_dir() {
        let png = green_png_base64();
        let server = spawn_http(move |request| {
            if request.path.ends_with("/screenshot") {
                HttpReply::json(format!(r#"{{"value":"{png}"}}"#))
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        let dir = tempfile::tempdir().expect("a temp directory");

        let response = execute(
            "screenshot",
            &json!({ "screenshotDir": dir.path().to_string_lossy() }),
            &mut state,
        )
        .await
        .expect("the mock driver answers");

        let path = std::path::PathBuf::from(response["path"].as_str().expect("a saved path"));
        assert_eq!(path.parent(), Some(dir.path()), "{}", response);
        assert!(
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("screenshot-")),
            "{}",
            response
        );
        assert!(path.is_file(), "{}", response);
    }

    /// `--if-changed` keeps one baseline per tab, so identical pixels in another tab still count
    /// as a change and the first tab keeps its own baseline.
    #[tokio::test]
    async fn classic_if_changed_keys_each_tab_separately() {
        let png = green_png_base64();
        let second_tab = Arc::new(AtomicBool::new(false));
        let switch = Arc::clone(&second_tab);
        let server = spawn_http(move |request| {
            if request.path.ends_with("/window") {
                let handle = if switch.load(Ordering::SeqCst) {
                    "w2"
                } else {
                    "w1"
                };
                HttpReply::json(format!(r#"{{"value":"{handle}"}}"#))
            } else if request.path.ends_with("/screenshot") {
                HttpReply::json(format!(r#"{{"value":"{png}"}}"#))
            } else {
                HttpReply::json(r#"{"value":null}"#)
            }
        })
        .await;
        let mut state = classic_state(server.port);
        let dir = tempfile::tempdir().expect("a temp directory");
        let cmd = json!({
            "ifChanged": true,
            "screenshotDir": dir.path().to_string_lossy()
        });

        let first = execute("screenshot", &cmd, &mut state)
            .await
            .expect("the first capture");
        assert_eq!(first["changed"], json!(true), "{first}");
        let first_path = std::path::PathBuf::from(first["path"].as_str().expect("a saved path"));
        assert_eq!(first_path.parent(), Some(dir.path()), "{first}");

        let repeat = execute("screenshot", &cmd, &mut state)
            .await
            .expect("an unchanged recapture");
        assert_eq!(repeat["changed"], json!(false), "{repeat}");
        assert!(repeat["path"].is_null(), "{repeat}");

        second_tab.store(true, Ordering::SeqCst);
        let other = execute("screenshot", &cmd, &mut state)
            .await
            .expect("a capture on the other tab");
        assert_eq!(other["changed"], json!(true), "{other}");
        let other_path = std::path::PathBuf::from(other["path"].as_str().expect("a saved path"));
        assert_eq!(other_path.parent(), Some(dir.path()), "{other}");

        second_tab.store(false, Ordering::SeqCst);
        let back = execute("screenshot", &cmd, &mut state)
            .await
            .expect("a capture back on the first tab");
        assert_eq!(back["changed"], json!(false), "{back}");
    }
}
