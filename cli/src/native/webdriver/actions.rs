//! Core agent actions on a W3C WebDriver Classic session.

use std::collections::BTreeMap;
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

/// Runs one action against the WebDriver session in `state`.
pub async fn execute(action: &str, cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let tab_action = matches!(
        action,
        "tab_list" | "tab_new" | "tab_switch" | "window_new" | "close"
    );
    let pinned = state.pin_tab || state.settings.pin_tab();
    if let Some(wb) = state.webdriver.as_mut() {
        if !pinned {
            wb.set_pin_off();
        } else if !tab_action {
            enforce_pin(wb).await?;
        }
        if !tab_action {
            wb.ensure_active_frames().await?;
        }
    }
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

async fn snapshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let options = chrome::snapshot_options(cmd);
    let previous_refs = state.ref_map.ref_ids();
    let mut staged = state.ref_map.for_snapshot();
    let (output, url, session_id) = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        let (output, url) = wb.snapshot(&options, &mut staged).await?;
        let session_id = wb.session_key()?;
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

    options.path.get_or_insert_with(|| {
        let ext = if options.format == "jpeg" {
            "jpg"
        } else {
            "png"
        };
        format!(
            "/tmp/screenshot-{}.{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0),
            ext
        )
    });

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
    let session_id = "webdriver-active".to_string();
    let mut response = if if_changed {
        chrome::observe_screenshot(
            state,
            session_id.clone(),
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
    const labelOf = (o) => (o.label || '').trim();
    const disabledOf = (o) => o.disabled || !!o.closest('optgroup[disabled]');
    const distinct = (found) => new Set(found.map((o) => o.value)).size;
    const resolve = (value) => {
        const byLabel = by === 'value' ? [] : options.filter((o) => value === labelOf(o));
        const byValue = by === 'label' ? [] : options.filter((o) => value === o.value);
        const all = byLabel.concat(byValue.filter((o) => !byLabel.includes(o)));
        if (all.length) return distinct(all) === 1 ? { found: all } : { found: all, ambiguous: true };
        return { found: [] };
    };
    const wanted = new Set();
    for (const value of vals) {
        const r = resolve(value);
        if (r.found.length === 0) {
            return { ok: false, kind: 'not_found_select', n: options.length, options: options.map((o) => ({ value: o.value, label: labelOf(o) })) };
        }
        if (r.ambiguous) {
            const seen = new Set();
            const candidates = r.found.filter((o) => !seen.has(o.value) && seen.add(o.value));
            return { ok: false, kind: 'ambiguous_select', n: candidates.length, value: vals.indexOf(value) };
        }
        for (const opt of r.found) wanted.add(opt);
    }
    if (wanted.size === 0) {
        return { ok: false, kind: 'not_found_select', n: options.length, options: options.map((o) => ({ value: o.value, label: labelOf(o) })) };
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
        return Err(match code {
            Some(code) => forms::form_error(code, message),
            None => message,
        });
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
    let target = cmd
        .get("selector")
        .and_then(Value::as_str)
        .map(String::from);
    let ref_map = &state.ref_map;
    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let scroll_by_x = whole(delta_x)?;
    let scroll_by_y = whole(delta_y)?;
    if let Some(sel) = target.as_deref() {
        let handle = wb.element_handle(ref_map, sel).await?;
        wb.check_on_element(
            &handle,
            "arguments[0].scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });",
            vec![],
        )
        .await?;
        if wb.is_ios_appium() {
            wb.check_on_element(
                &handle,
                "arguments[0].scrollBy(arguments[1], arguments[2]);",
                vec![json!(scroll_by_x), json!(scroll_by_y)],
            )
            .await?;
        } else {
            let step = json!({
                "type": "scroll",
                "x": 0,
                "y": 0,
                "deltaX": scroll_by_x,
                "deltaY": scroll_by_y,
                "origin": { ELEMENT_KEY: handle.id },
            });
            let actions = json!([{ "type": "wheel", "id": "wheel", "actions": [step] }]);
            wb.run_actions_in(&handle.frames, actions).await?;
        }
    } else if wb.is_ios_appium() {
        wb.evaluate(&format!("window.scrollBy({scroll_by_x}, {scroll_by_y})"))
            .await?;
    } else {
        let center = wb
            .evaluate("[window.innerWidth / 2, window.innerHeight / 2]")
            .await?;
        let wheel_x = whole(center[0].as_f64().unwrap_or(0.0))?;
        let wheel_y = whole(center[1].as_f64().unwrap_or(0.0))?;
        let step = json!({
            "type": "scroll",
            "x": wheel_x,
            "y": wheel_y,
            "deltaX": scroll_by_x,
            "deltaY": scroll_by_y,
            "origin": "viewport",
        });
        let actions = json!([{ "type": "wheel", "id": "wheel", "actions": [step] }]);
        wb.run_actions(actions).await?;
    }
    let position = wb.evaluate("[window.scrollX, window.scrollY]").await?;
    Ok(json!({
        "scrolled": delta_x != 0.0 || delta_y != 0.0,
        "x": position[0].as_f64().unwrap_or(0.0),
        "y": position[1].as_f64().unwrap_or(0.0),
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
    let (tab_id, closed, tab_gone) = {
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
        let mut tab_gone = false;
        if target == active {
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
                wb.client()
                    .call(Method::POST, "/window", Some(&json!({ "handle": active })))
                    .await?;
                if deleted.is_err() && !wb.active_frames.is_empty() {
                    wb.restore_active_frames().await?;
                }
                Ok(())
            }
            .await;
            finish_after_restore(deleted, restored)?;
        }
        (tab_id, target, tab_gone)
    };
    reset_active_tab(state);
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
    let (tab_id, total, session_key) = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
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
        let session_key = wb.session_key().ok();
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
        (tab_id, total, session_key)
    };
    if let Some(session_key) = session_key {
        state.forget_snapshot(&session_key);
    }
    Ok(json!({ "tabId": tab_id, "total": total }))
}

/// Drops refs, the frame selection and the `diff snapshot` baseline once the active tab changed.
fn reset_active_tab(state: &mut DaemonState) {
    state.ref_map.invalidate_all_documents();
    state.active_frame_id = None;
    let session_key = state.webdriver.as_mut().and_then(|wb| {
        wb.clear_frames();
        wb.session_key().ok()
    });
    if let Some(session_key) = session_key {
        state.forget_snapshot(&session_key);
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

/// Whether a cookie's domain covers `host`, matching a host-only cookie and a parent-domain one.
fn domain_matches(host: &str, domain: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let domain = domain.trim_start_matches('.').to_ascii_lowercase();
    if domain.is_empty() {
        return false;
    }
    host == domain || host.ends_with(&format!(".{domain}"))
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
    if cookie["secure"].as_bool() == Some(true) && url.scheme() != "https" {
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

async fn cookies_get(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let urls = cookie_url_filter(cmd)?;
    let cookies = session(state)?.get_cookies().await?;
    let filtered = match (urls, cookies.as_array()) {
        (Some(urls), Some(list)) => Value::Array(
            list.iter()
                .filter(|cookie| urls.iter().any(|url| cookie_matches_url(cookie, url)))
                .cloned()
                .collect(),
        ),
        _ => cookies,
    };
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
        .filter(|e| *e > 0.0);
    if let Some(expiry) = expiry {
        payload.insert("expiry".to_string(), json!(expiry as i64));
    }
    if let Some(url) = cookie
        .get("url")
        .and_then(Value::as_str)
        .and_then(|url| Url::parse(url).ok())
        .or_else(|| current_url.cloned())
    {
        if !payload.contains_key("domain") {
            if let Some(host) = url.host_str() {
                payload.insert("domain".to_string(), json!(host));
            }
        }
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

async fn cookies_set(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let wb = session(state)?;
    let current_url = wb
        .get_url()
        .await
        .ok()
        .and_then(|url| Url::parse(&url).ok());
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
    for cookie in &cookies {
        let payload = cookie_payload(cookie, current_url.as_ref());
        wb.client()
            .call(Method::POST, "/cookie", Some(&json!({ "cookie": payload })))
            .await?;
    }
    Ok(json!({ "set": true }))
}

async fn cookies_clear(state: &DaemonState) -> Result<Value, String> {
    session(state)?
        .client()
        .call(Method::DELETE, "/cookie", None)
        .await?;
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

fn snapshot_tree(response: &Value) -> Result<String, String> {
    response
        .get("snapshot")
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| "Snapshot returned no tree".to_string())
}

async fn diff_snapshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let session_id = session(state)?.session_key()?;
    let scope = chrome::diff_snapshot_scope(cmd, state, &session_id)?;
    let options = scope.options();
    let mut staged = state.ref_map.for_snapshot();
    let output = {
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        wb.snapshot(&options, &mut staged).await?.0
    };
    chrome::diff_snapshot_response(cmd, state, session_id, scope, output, staged)
}

async fn diff_url(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url1 = arg(cmd, "url1")?;
    let url2 = arg(cmd, "url2")?;
    if cmd.get("screenshot").and_then(Value::as_bool) == Some(true) {
        return Err(
            "`diff url --screenshot` is not supported over WebDriver Classic; compare snapshots"
                .to_string(),
        );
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

    navigate(&json!({ "url": url1 }), state).await?;
    Page::of(state)?.wait_load(load_state, timeout_ms).await?;
    let first = snapshot_tree(&snapshot(&snapshot_cmd, state).await?)?;
    navigate(&json!({ "url": url2 }), state).await?;
    Page::of(state)?.wait_load(load_state, timeout_ms).await?;
    let second = snapshot_tree(&snapshot(&snapshot_cmd, state).await?)?;

    let before = diff::snapshot_comparison_text(&first);
    let after = diff::snapshot_comparison_text(&second);
    let snapshot_diff = diff::diff_snapshots(&before, &after);
    Ok(json!({
        "diff": diff::diff_text(&before, &after),
        "snapshot": {
            "diff": snapshot_diff.diff,
            "additions": snapshot_diff.additions,
            "removals": snapshot_diff.removals,
            "unchanged": snapshot_diff.unchanged,
            "changed": snapshot_diff.changed,
        },
        "url1": url1,
        "url2": url2,
        "snapshot1": first,
        "snapshot2": second,
    }))
}

async fn diff_screenshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let baseline_path = arg(cmd, "baseline")?;
    let threshold = cmd.get("threshold").and_then(Value::as_f64).unwrap_or(0.1);
    if cmd.get("fullPage").and_then(Value::as_bool) == Some(true) {
        return Err("Full-page screenshots are not supported over WebDriver Classic".to_string());
    }
    let selector = cmd
        .get("selector")
        .and_then(Value::as_str)
        .map(String::from);
    let current = {
        let ref_map = &state.ref_map;
        let wb = state
            .webdriver
            .as_mut()
            .ok_or_else(|| "Browser not launched".to_string())?;
        match selector.as_deref() {
            Some(selector) => wb.element_screenshot(ref_map, selector).await?,
            None => wb.screenshot().await?,
        }
    };
    let current_bytes = base64::engine::general_purpose::STANDARD
        .decode(&current)
        .map_err(|error| format!("Failed to decode screenshot: {error}"))?;
    let baseline_bytes = std::fs::read(baseline_path)
        .map_err(|error| format!("Failed to read baseline: {error}"))?;
    let result = diff::diff_screenshot(&baseline_bytes, &current_bytes, threshold)?;
    let output_path = cmd.get("output").and_then(Value::as_str);
    if let (Some(path), Some(image)) = (output_path, result.diff_image.as_ref()) {
        std::fs::write(path, image)
            .map_err(|error| format!("Failed to write diff image: {error}"))?;
    }
    Ok(json!({
        "match": result.matched,
        "mismatchPercentage": result.mismatch_percentage,
        "totalPixels": result.total_pixels,
        "differentPixels": result.different_pixels,
        "diffPath": output_path,
        "dimensionMismatch": result.dimension_mismatch,
    }))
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
    if cookie.expires > 0.0 {
        payload["expiry"] = json!(cookie.expires as i64);
    }
    if let Some(same_site) = &cookie.same_site {
        payload["sameSite"] = json!(same_site);
    }
    payload
}

async fn state_save(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let wb = session(state)?;
    let cookies: Vec<Cookie> = wb
        .get_cookies()
        .await?
        .as_array()
        .map(|cookies| cookies.iter().map(cookie_from_w3c).collect())
        .unwrap_or_default();
    let storage = wb
        .evaluate(&format!("({})()", saved_state::ORIGIN_STORAGE_JS))
        .await?;
    let origins = saved_state::parse_origin_storage(&storage)
        .into_iter()
        .collect();
    let storage_state = saved_state::StorageState { cookies, origins };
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
    let saved = saved_state::write_state_json(&path, &json)?;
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
    let state_json = saved_state::read_state_json(path)?;
    let storage_state: saved_state::StorageState = serde_json::from_str(&state_json)
        .map_err(|error| format!("Invalid state file: {error}"))?;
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
    use serde_json::{json, Value};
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
        let mut state = classic_state(1);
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
}
