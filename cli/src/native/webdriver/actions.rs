//! Core agent actions on a W3C WebDriver Classic session.

use std::time::Duration;

use base64::Engine;
use reqwest::Method;
use serde_json::{json, Value};
use tokio::time::{sleep, Instant};
use url::Url;

use super::backend::{SnapshotBaseline, WebDriverSession};
use crate::native::actions::{self as chrome, DaemonState};
use crate::native::bidi::input;
use crate::native::browser::{format_tab_id, TabRef};
use crate::native::cookies::Cookie;
use crate::native::diff;
use crate::native::element::{self, parse_ref, RefMap};
use crate::native::forms;
use crate::native::interaction;
use crate::native::pointer::{ClickPlan, MouseButton};
use crate::native::screenshot::{self, screenshot_options};
use crate::native::snapshot::SnapshotOptions;
use crate::native::state as saved_state;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Actions this backend answers.
pub fn handles(action: &str) -> bool {
    matches!(
        action,
        "navigate"
            | "url"
            | "title"
            | "content"
            | "evaluate"
            | "snapshot"
            | "screenshot"
            | "click"
            | "dblclick"
            | "fill"
            | "hover"
            | "back"
            | "forward"
            | "reload"
            | "cookies_get"
            | "cookies_set"
            | "cookies_clear"
            | "gettext"
            | "innertext"
            | "innerhtml"
            | "getattribute"
            | "inputvalue"
            | "isvisible"
            | "isenabled"
            | "ischecked"
            | "boundingbox"
            | "count"
            | "styles"
            | "type"
            | "press"
            | "keydown"
            | "keyup"
            | "keyboard"
            | "inserttext"
            | "clear"
            | "selectall"
            | "setvalue"
            | "select"
            | "multiselect"
            | "check"
            | "uncheck"
            | "focus"
            | "dispatch"
            | "highlight"
            | "scrollintoview"
            | "scroll"
            | "mouse"
            | "mousemove"
            | "mousedown"
            | "mouseup"
            | "wheel"
            | "drag"
            | "tap"
            | "swipe"
            | "upload"
            | "tab_list"
            | "tab_new"
            | "tab_switch"
            | "tab_close"
            | "window_new"
            | "bringtofront"
            | "frame"
            | "mainframe"
            | "viewport"
            | "dialog"
            | "storage_get"
            | "storage_set"
            | "storage_clear"
            | "setcontent"
            | "addscript"
            | "addstyle"
            | "pdf"
            | "wait"
            | "waitforurl"
            | "waitforloadstate"
            | "waitforfunction"
            | "diff_snapshot"
            | "diff_url"
            | "diff_screenshot"
            | "state_save"
            | "state_load"
    )
}

/// Runs one action against the WebDriver session in `state`.
pub async fn execute(action: &str, cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    match action {
        "navigate" => navigate(cmd, state).await,
        "url" => url(state).await,
        "title" => title(state).await,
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
        "cookies_get" => cookies_get(state).await,
        "cookies_set" => cookies_set(cmd, state).await,
        "cookies_clear" => cookies_clear(state).await,
        "gettext" => gettext(cmd, state).await,
        "innertext" => read_text(cmd, state, element::ELEMENT_INNER_TEXT_JS, "text").await,
        "innerhtml" => read_text(cmd, state, element::ELEMENT_INNER_HTML_JS, "html").await,
        "getattribute" => getattribute(cmd, state).await,
        "inputvalue" => read_text(cmd, state, element::ELEMENT_INPUT_VALUE_JS, "value").await,
        "isvisible" => read_flag(cmd, state, element::ELEMENT_VISIBLE_JS, "visible", false).await,
        "isenabled" => read_flag(cmd, state, element::ELEMENT_ENABLED_JS, "enabled", true).await,
        "ischecked" => read_flag(cmd, state, element::ELEMENT_CHECKED_JS, "checked", false).await,
        "boundingbox" => boundingbox(cmd, state).await,
        "count" => count(cmd, state).await,
        "styles" => styles(cmd, state).await,
        "type" => type_text(cmd, state).await,
        "press" => press(cmd, state).await,
        "keydown" => key_event(cmd, state, "keyDown").await,
        "keyup" => key_event(cmd, state, "keyUp").await,
        "keyboard" => keyboard(cmd, state).await,
        "inserttext" => insert_text(cmd, state).await,
        "clear" => run_element(cmd, state, interaction::CLEAR_VALUE_JS, "cleared").await,
        "selectall" => run_element(cmd, state, interaction::SELECT_ALL_JS, "selected").await,
        "setvalue" => setvalue(cmd, state).await,
        "select" => select(cmd, state, false).await,
        "multiselect" => select(cmd, state, true).await,
        "check" => set_checked(cmd, state, true).await,
        "uncheck" => set_checked(cmd, state, false).await,
        "focus" => focus(cmd, state).await,
        "dispatch" => dispatch(cmd, state).await,
        "highlight" => run_element(cmd, state, interaction::HIGHLIGHT_JS, "highlighted").await,
        "scrollintoview" => scroll_into_view(cmd, state).await,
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
        "storage_get" => storage_get(cmd, state).await,
        "storage_set" => storage_set(cmd, state).await,
        "storage_clear" => storage_clear(cmd, state).await,
        "setcontent" => set_content(cmd, state).await,
        "addscript" => add_asset(cmd, state, "script").await,
        "addstyle" => add_asset(cmd, state, "style").await,
        "pdf" => pdf(cmd, state).await,
        "wait" => wait(cmd, state).await,
        "waitforurl" => wait_for_url_action(cmd, state).await,
        "waitforloadstate" => wait_for_load_state(cmd, state).await,
        "waitforfunction" => wait_for_function(cmd, state).await,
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

fn pointer_source(kind: &str, actions: Vec<Value>) -> Value {
    json!([{
        "type": "pointer",
        "id": kind,
        "parameters": { "pointerType": kind },
        "actions": actions,
    }])
}

fn move_to(x: f64, y: f64) -> Value {
    json!({ "type": "pointerMove", "x": x, "y": y, "origin": "viewport" })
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

async fn element_center(
    wb: &WebDriverSession,
    ref_map: &RefMap,
    selector: &str,
) -> Result<(f64, f64), String> {
    let script =
        "arguments[0].scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); \
                  const r = arguments[0].getBoundingClientRect(); \
                  return { x: r.x + r.width / 2, y: r.y + r.height / 2 };";
    let value = wb
        .call_on_element(ref_map, selector, script, vec![])
        .await?;
    Ok((
        value["x"].as_f64().unwrap_or(0.0),
        value["y"].as_f64().unwrap_or(0.0),
    ))
}

async fn navigate(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url = arg(cmd, "url")?;

    state.ensure_navigation_allowed(url).await?;

    state.webmcp.clear_invocations();
    state.ref_map.invalidate_all_documents();
    let wb = session(state)?;
    wb.navigate(url).await?;
    let new_url = wb.get_url().await.unwrap_or_else(|_| url.to_string());
    let title = wb.get_title().await.unwrap_or_default();
    Ok(json!({ "url": new_url, "title": title }))
}

async fn url(state: &DaemonState) -> Result<Value, String> {
    let url = session(state)?.get_url().await?;
    Ok(json!({ "url": url }))
}

async fn title(state: &DaemonState) -> Result<Value, String> {
    let title = session(state)?.get_title().await?;
    Ok(json!({ "title": title }))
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
    remember_baseline(state, &options, &output.tree);
    chrome::snapshot_response(cmd, state, session_id, &options, previous_refs, output, url)
}

fn scope_key(options: &SnapshotOptions) -> String {
    format!(
        "{:?}|{}|{}|{:?}|{}",
        options.selector, options.interactive, options.compact, options.depth, options.urls
    )
}

fn remember_baseline(state: &mut DaemonState, options: &SnapshotOptions, tree: &str) {
    let baseline = SnapshotBaseline {
        tree: tree.to_string(),
        frame: state.active_frame_id.clone(),
        scope: scope_key(options),
    };
    if let Some(wb) = state.webdriver.as_mut() {
        wb.baseline = Some(baseline);
    }
}

fn forget_baseline(state: &mut DaemonState) {
    if let Some(wb) = state.webdriver.as_mut() {
        wb.baseline = None;
    }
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
    let wb = session(state)?;

    if annotate {
        return Err(
            "Annotated screenshots are not yet implemented on the WebDriver backend".to_string(),
        );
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

    let mut base64 = wb.screenshot().await?;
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

async fn click(cmd: &Value, state: &DaemonState, default_count: u8) -> Result<Value, String> {
    let plan = ClickPlan::from_command(cmd, default_count)?;
    let sel = selector(cmd)?;
    let wb = session(state)?;
    match plan {
        ClickPlan::Pointer(spec) if spec.button == MouseButton::Left && spec.modifiers.mask() == 0 => {
            wb.click_count(&state.ref_map, sel, spec.count).await?;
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

async fn fill(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let value = arg(cmd, "value")?;
    session(state)?.fill(&state.ref_map, sel, value).await?;
    Ok(json!({ "filled": sel }))
}

async fn hover(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    session(state)?.hover(&state.ref_map, sel).await?;
    Ok(json!({ "hovered": sel }))
}

async fn history(state: &mut DaemonState, delta: i64) -> Result<Value, String> {
    let wb = session(state)?;
    if delta < 0 {
        wb.back().await?;
    } else {
        wb.forward().await?;
    }
    sleep(Duration::from_millis(500)).await;
    let url = wb.get_url().await.unwrap_or_default();
    state.ref_map.invalidate_all_documents();
    Ok(json!({ "url": url, "refsValid": false }))
}

async fn reload(state: &mut DaemonState) -> Result<Value, String> {
    let wb = session(state)?;
    wb.reload().await?;
    sleep(Duration::from_millis(1000)).await;
    let url = wb.get_url().await.unwrap_or_default();
    state.ref_map.invalidate_all_documents();
    Ok(json!({ "url": url }))
}

async fn gettext(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let wb = session(state)?;
    let text = wb
        .call_on_element(
            &state.ref_map,
            sel,
            &call_fn(element::ELEMENT_TEXT_JS, 0),
            vec![],
        )
        .await?;
    let url = wb.get_url().await.unwrap_or_default();
    Ok(json!({ "text": text.as_str().unwrap_or(""), "origin": url }))
}

async fn read_text(cmd: &Value, state: &DaemonState, js: &str, key: &str) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let wb = session(state)?;
    let value = wb
        .call_on_element(&state.ref_map, sel, &call_fn(js, 0), vec![])
        .await?;
    Ok(json!({ key: value.as_str().unwrap_or("") }))
}

async fn getattribute(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let attribute = arg(cmd, "attribute")?;
    let wb = session(state)?;
    let value = wb
        .call_on_element(
            &state.ref_map,
            sel,
            "return arguments[0].getAttribute(arguments[1]);",
            vec![json!(attribute)],
        )
        .await?;
    let url = wb.get_url().await.unwrap_or_default();
    Ok(json!({ "value": value, "origin": url }))
}

async fn read_flag(
    cmd: &Value,
    state: &DaemonState,
    js: &str,
    key: &str,
    default: bool,
) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let wb = session(state)?;
    let value = wb
        .call_on_element(&state.ref_map, sel, &call_fn(js, 0), vec![])
        .await?;
    let url = wb.get_url().await.unwrap_or_default();
    Ok(json!({ key: value.as_bool().unwrap_or(default), "origin": url }))
}

async fn boundingbox(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let wb = session(state)?;
    let value = wb
        .call_on_element(
            &state.ref_map,
            sel,
            &call_fn(element::ELEMENT_BOUNDING_BOX_JS, 0),
            vec![],
        )
        .await?;
    if value.is_null() {
        return Err(format!("Could not get bounding box for: {sel}"));
    }
    Ok(value)
}

async fn count(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let value = session(state)?
        .evaluate(&element::build_count_elements_js(sel))
        .await?;
    Ok(json!({ "count": value.as_i64().unwrap_or(0), "selector": sel }))
}

async fn styles(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let properties = cmd.get("properties").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect::<Vec<_>>()
    });
    let js = match &properties {
        Some(props) => element::styles_js(props),
        None => element::ELEMENT_STYLES_ALL_JS.to_string(),
    };
    let value = session(state)?
        .call_on_element(&state.ref_map, sel, &call_fn(&js, 0), vec![])
        .await?;
    Ok(json!({ "styles": value }))
}

async fn type_text(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let text = arg(cmd, "text")?;
    let clear = cmd.get("clear").and_then(Value::as_bool).unwrap_or(false);
    let delay = cmd.get("delay").and_then(Value::as_u64);
    let wb = session(state)?;
    if clear {
        wb.call_on_element(
            &state.ref_map,
            sel,
            &call_fn(interaction::CLEAR_VALUE_JS, 0),
            vec![],
        )
        .await?;
    }
    match delay.filter(|delay| *delay > 0) {
        Some(delay) => {
            for ch in text.chars() {
                wb.send_keys_to(&state.ref_map, sel, &ch.to_string())
                    .await?;
                sleep(Duration::from_millis(delay)).await;
            }
        }
        None => wb.send_keys_to(&state.ref_map, sel, text).await?,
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

async fn keyboard(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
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

async fn insert_text(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let text = arg(cmd, "text")?;
    session(state)?
        .client()
        .execute_script(
            "document.execCommand('insertText', false, arguments[0]);",
            vec![json!(text)],
        )
        .await?;
    Ok(json!({ "inserted": true }))
}

async fn run_element(
    cmd: &Value,
    state: &DaemonState,
    js: &str,
    key: &str,
) -> Result<Value, String> {
    let sel = selector(cmd)?;
    session(state)?
        .call_on_element(&state.ref_map, sel, &call_fn(js, 0), vec![])
        .await?;
    Ok(json!({ key: sel }))
}

async fn setvalue(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let value = arg(cmd, "value")?;
    let script = "arguments[0].value = arguments[1]; \
                  arguments[0].dispatchEvent(new Event('input', { bubbles: true })); \
                  arguments[0].dispatchEvent(new Event('change', { bubbles: true }));";
    session(state)?
        .call_on_element(&state.ref_map, sel, script, vec![json!(value)])
        .await?;
    Ok(json!({ "set": sel, "value": value }))
}

/// Selects values in a native select, reporting the same failure kinds as the shared form code.
fn select_script() -> &'static str {
    r#"(() => {
    const el = arguments[0];
    const vals = arguments[1] || [];
    const by = arguments[2];
    if (!(el && el.options)) return { kind: 'not_select' };
    if (el.matches(':disabled')) return { kind: 'select_disabled' };
    if (vals.length > 1 && !el.multiple) return { kind: 'not_multiple' };
    const options = Array.from(el.options);
    const labelOf = (o) => (o.label || '').trim();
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
            return { kind: 'not_found_select', n: options.length, options: options.map((o) => ({ value: o.value, label: labelOf(o) })) };
        }
        if (r.ambiguous) {
            const seen = new Set();
            const candidates = r.found.filter((o) => !seen.has(o.value) && seen.add(o.value));
            return { kind: 'ambiguous_select', n: candidates.length, value: vals.indexOf(value) };
        }
        for (const opt of r.found) wanted.add(opt);
    }
    if (wanted.size === 0) {
        return { kind: 'not_found_select', n: options.length, options: options.map((o) => ({ value: o.value, label: labelOf(o) })) };
    }
    for (const opt of options) opt.selected = wanted.has(opt);
    el.dispatchEvent(new Event('change', { bubbles: true }));
    return { matched: wanted.size, selected: Array.from(el.selectedOptions).map((o) => o.value) };
})()"#
}

async fn select(cmd: &Value, state: &DaemonState, multiple: bool) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let values = chrome::select_values(cmd);
    let by = chrome::select_by(cmd)?;
    let value = session(state)?
        .call_on_element(
            &state.ref_map,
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
    if multiple {
        Ok(json!({ "selected": value.get("selected").cloned().unwrap_or_else(|| json!([])) }))
    } else {
        Ok(json!({ "selected": values }))
    }
}

async fn set_checked(cmd: &Value, state: &DaemonState, want: bool) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let wb = session(state)?;
    let checked = wb
        .call_on_element(
            &state.ref_map,
            sel,
            &call_fn(element::ELEMENT_CHECKED_JS, 0),
            vec![],
        )
        .await?
        .as_bool()
        .unwrap_or(false);
    if checked != want {
        wb.click_count(&state.ref_map, sel, 1).await?;
    }
    let key = if want { "checked" } else { "unchecked" };
    Ok(json!({ key: sel }))
}

async fn focus(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    session(state)?
        .call_on_element(&state.ref_map, sel, "arguments[0].focus();", vec![])
        .await?;
    Ok(json!({ "focused": sel }))
}

async fn dispatch(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let event_type = cmd
        .get("event")
        .or_else(|| cmd.get("eventType"))
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing 'event' parameter".to_string())?;
    let js = interaction::dispatch_event_js(event_type, cmd.get("eventInit"));
    session(state)?
        .call_on_element(&state.ref_map, sel, &call_fn(&js, 0), vec![])
        .await?;
    Ok(json!({ "dispatched": event_type, "selector": sel }))
}

async fn scroll_into_view(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let smooth = state.settings.smooth_scrolling();
    session(state)?
        .call_on_element(
            &state.ref_map,
            sel,
            &call_fn(interaction::SCROLL_INTO_VIEW_JS, 1),
            vec![json!(smooth)],
        )
        .await?;
    Ok(json!({ "scrolled": sel }))
}

async fn scroll(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let (delta_x, delta_y) = interaction::scroll_delta(cmd);
    let wb = session(state)?;
    let (x, y) = match cmd.get("selector").and_then(Value::as_str) {
        Some(sel) => element_center(wb, &state.ref_map, sel).await?,
        None => {
            let center = wb
                .evaluate("[window.innerWidth / 2, window.innerHeight / 2]")
                .await?;
            (
                center[0].as_f64().unwrap_or(0.0),
                center[1].as_f64().unwrap_or(0.0),
            )
        }
    };
    let actions = json!([{
        "type": "wheel",
        "id": "wheel",
        "actions": [{
            "type": "scroll",
            "x": x,
            "y": y,
            "deltaX": delta_x,
            "deltaY": delta_y,
            "origin": "viewport",
        }],
    }]);
    wb.run_actions(actions).await?;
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
    let mut steps = vec![move_to(x, y)];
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
    let options = chrome::PointerMoveOptions::from_cmd(cmd, state);
    let steps =
        chrome::plan_pointer_move((state.mouse_state.x, state.mouse_state.y), (x, y), &options);
    let actions = steps
        .into_iter()
        .map(|(x, y, duration)| {
            json!({
                "type": "pointerMove",
                "x": x,
                "y": y,
                "origin": "viewport",
                "duration": duration,
            })
        })
        .collect();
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
        .run_actions(pointer_source("mouse", vec![move_to(x, y), action]))
        .await?;
    let key = if pressed { "pressed" } else { "released" };
    Ok(json!({ key: true }))
}

async fn wheel(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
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
    let actions = json!([{
        "type": "wheel",
        "id": "wheel",
        "actions": [{
            "type": "scroll",
            "x": x,
            "y": y,
            "deltaX": delta_x,
            "deltaY": delta_y,
            "origin": "viewport",
        }],
    }]);
    session(state)?.run_actions(actions).await?;
    Ok(json!({ "scrolled": true, "deltaX": delta_x, "deltaY": delta_y }))
}

async fn drag(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let source = arg(cmd, "source")?;
    let target = arg(cmd, "target")?;
    let wb = session(state)?;
    let (sx, sy) = element_center(wb, &state.ref_map, source).await?;
    let (tx, ty) = element_center(wb, &state.ref_map, target).await?;
    let mut steps = vec![
        move_to(sx, sy),
        json!({ "type": "pointerDown", "button": 0 }),
    ];
    for index in 1..=10 {
        let share = f64::from(index) / 10.0;
        steps.push(move_to(sx + (tx - sx) * share, sy + (ty - sy) * share));
    }
    steps.push(json!({ "type": "pointerUp", "button": 0 }));
    wb.run_actions(pointer_source("mouse", steps)).await?;
    Ok(json!({ "dragged": true, "source": source, "target": target }))
}

async fn tap(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let wb = session(state)?;
    let (x, y) = element_center(wb, &state.ref_map, sel).await?;
    let steps = vec![
        move_to(x, y),
        json!({ "type": "pointerDown", "button": 0 }),
        json!({ "type": "pointerUp", "button": 0 }),
    ];
    wb.run_actions(pointer_source("touch", steps)).await?;
    Ok(json!({ "tapped": sel }))
}

async fn swipe(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let start_x = cmd.get("startX").and_then(Value::as_f64).unwrap_or(200.0);
    let start_y = cmd.get("startY").and_then(Value::as_f64).unwrap_or(400.0);
    let direction = cmd.get("direction").and_then(Value::as_str);
    let (end_x, end_y) = match direction {
        Some(direction) => {
            let distance = cmd.get("distance").and_then(Value::as_f64).unwrap_or(300.0);
            match direction {
                "down" => (start_x, start_y + distance),
                "left" => (start_x - distance, start_y),
                "right" => (start_x + distance, start_y),
                _ => (start_x, start_y - distance),
            }
        }
        None => (
            cmd.get("endX").and_then(Value::as_f64).unwrap_or(200.0),
            cmd.get("endY").and_then(Value::as_f64).unwrap_or(100.0),
        ),
    };
    let mut steps = vec![
        move_to(start_x, start_y),
        json!({ "type": "pointerDown", "button": 0 }),
    ];
    for index in 1..=10 {
        let share = f64::from(index) / 10.0;
        steps.push(move_to(
            start_x + (end_x - start_x) * share,
            start_y + (end_y - start_y) * share,
        ));
    }
    steps.push(json!({ "type": "pointerUp", "button": 0 }));
    session(state)?
        .run_actions(pointer_source("touch", steps))
        .await?;
    Ok(match direction {
        Some(direction) => json!({ "swiped": direction }),
        None => json!({ "swiped": true, "from": [start_x, start_y], "to": [end_x, end_y] }),
    })
}

async fn upload(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let sel = selector(cmd)?;
    let files = chrome::upload_files(cmd);
    let warning = chrome::check_upload_files(&files, false)?;
    session(state)?
        .send_keys_to(&state.ref_map, sel, &files.join("\n"))
        .await?;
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

fn resolve_tab_index(handles: &[String], input: &str) -> Result<usize, String> {
    if let Some(index) = handles.iter().position(|handle| handle == input) {
        return Ok(index);
    }
    if let Ok(TabRef::Id(id)) = TabRef::parse(input) {
        let index = id as usize;
        if index >= 1 && index <= handles.len() {
            return Ok(index - 1);
        }
    }
    Err(format!("No tab `{input}`; run `tab` to list open tabs"))
}

/// Lists open windows as the shared `{tabs: [...]}` shape. Only the active tab reports its URL
/// and title, because switching is the one way a WebDriver session can read another tab.
async fn tab_list(state: &DaemonState) -> Result<Value, String> {
    let wb = session(state)?;
    let handles = wb.client().get_window_handles().await?;
    let active = active_handle(wb).await.unwrap_or_default();
    let mut tabs = Vec::with_capacity(handles.len());
    for (index, handle) in handles.iter().enumerate() {
        let is_active = handle == &active;
        let (title, url) = if is_active {
            (
                json!(wb.get_title().await.unwrap_or_default()),
                json!(wb.get_url().await.unwrap_or_default()),
            )
        } else {
            (Value::Null, Value::Null)
        };
        tabs.push(json!({
            "tabId": format_tab_id((index + 1) as u32),
            "targetId": handle,
            "label": Value::Null,
            "title": title,
            "url": url,
            "type": "page",
            "active": is_active,
        }));
    }
    Ok(json!({ "tabs": tabs }))
}

async fn tab_new(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url = cmd.get("url").and_then(Value::as_str);
    let wb = session(state)?;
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
    if let Some(url) = url {
        wb.navigate(url).await?;
    }
    let handles = wb.client().get_window_handles().await?;
    let index = handles
        .iter()
        .position(|h| h == &handle)
        .map_or(handles.len(), |index| index + 1);
    let current = wb
        .get_url()
        .await
        .unwrap_or_else(|_| url.unwrap_or("about:blank").to_string());
    state.ref_map.invalidate_all_documents();
    state.active_frame_id = None;
    forget_baseline(state);
    Ok(json!({
        "tabId": format_tab_id(index as u32),
        "targetId": handle,
        "label": Value::Null,
        "url": current,
        "total": handles.len(),
    }))
}

async fn tab_switch(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let requested = arg(cmd, "tabId")?;
    let wb = session(state)?;
    let handles = wb.client().get_window_handles().await?;
    let index = resolve_tab_index(&handles, requested)?;
    let handle = handles[index].clone();
    wb.client()
        .call(Method::POST, "/window", Some(&json!({ "handle": handle })))
        .await?;
    let url = wb.get_url().await.unwrap_or_default();
    let title = wb.get_title().await.unwrap_or_default();
    state.ref_map.invalidate_all_documents();
    state.active_frame_id = None;
    forget_baseline(state);
    Ok(json!({
        "tabId": format_tab_id((index + 1) as u32),
        "targetId": handle,
        "label": Value::Null,
        "url": url,
        "title": title,
    }))
}

async fn tab_close(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let wb = session(state)?;
    let handles = wb.client().get_window_handles().await?;
    if handles.len() <= 1 {
        return Err("Cannot close the last tab".to_string());
    }
    let index = match cmd.get("tabId").and_then(Value::as_str) {
        Some(requested) => resolve_tab_index(&handles, requested)?,
        None => {
            let active = active_handle(wb).await?;
            handles
                .iter()
                .position(|handle| handle == &active)
                .ok_or_else(|| "No active tab".to_string())?
        }
    };
    let closed = handles[index].clone();
    wb.client().call(Method::DELETE, "/window", None).await?;
    let remaining = wb.client().get_window_handles().await?;
    if let Some(successor) = remaining.get(index).or_else(|| remaining.last()) {
        let _ = wb
            .client()
            .call(
                Method::POST,
                "/window",
                Some(&json!({ "handle": successor })),
            )
            .await;
    }
    state.ref_map.invalidate_all_documents();
    state.active_frame_id = None;
    forget_baseline(state);
    Ok(json!({
        "tabId": format_tab_id((index + 1) as u32),
        "targetId": closed,
        "label": Value::Null,
        "closed": true,
    }))
}

async fn window_new(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let wb = session(state)?;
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
    if let Some(viewport) = cmd.get("viewport") {
        let width = viewport
            .get("width")
            .and_then(Value::as_i64)
            .unwrap_or(1280);
        let height = viewport
            .get("height")
            .and_then(Value::as_i64)
            .unwrap_or(720);
        wb.client()
            .call(
                Method::POST,
                "/window/rect",
                Some(&json!({ "width": width, "height": height })),
            )
            .await?;
    }
    let handles = wb.client().get_window_handles().await?;
    let index = handles
        .iter()
        .position(|h| h == &handle)
        .map_or(handles.len(), |index| index + 1);
    state.ref_map.invalidate_all_documents();
    state.active_frame_id = None;
    forget_baseline(state);
    Ok(json!({ "tabId": format_tab_id(index as u32), "total": handles.len() }))
}

async fn bring_to_front(state: &DaemonState) -> Result<Value, String> {
    let wb = session(state)?;
    let handle = active_handle(wb).await?;
    wb.client()
        .call(Method::POST, "/window", Some(&json!({ "handle": handle })))
        .await?;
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

    let wb = session(state)?;
    let (frame_id, label) = match (selector, frame_selector(name, url)) {
        (Some(sel), _) if parse_ref(sel).is_some() => {
            let handle = wb.element_handle(&state.ref_map, sel).await?;
            WebDriverSession::enter(wb.client(), &handle.frames).await?;
            (handle.id, sel.to_string())
        }
        (Some(sel), _) => (
            wb.client().find_element("css selector", sel).await?,
            sel.to_string(),
        ),
        (None, Some(css)) => {
            let frame_id = wb.client().find_element("css selector", &css).await?;
            let label = name.or(url).unwrap_or(css.as_str()).to_string();
            (frame_id, label)
        }
        (None, None) => unreachable!("one of selector, name, or url is present"),
    };

    wb.client().switch_to_frame(Some(&frame_id)).await?;
    state.active_frame_id = Some(frame_id);
    Ok(json!({ "frame": label }))
}

async fn main_frame(state: &mut DaemonState) -> Result<Value, String> {
    session(state)?.client().switch_to_frame(None).await?;
    state.active_frame_id = None;
    Ok(json!({ "frame": "main" }))
}

async fn viewport(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let width = cmd.get("width").and_then(Value::as_i64).unwrap_or(1280);
    let height = cmd.get("height").and_then(Value::as_i64).unwrap_or(720);
    session(state)?
        .client()
        .call(
            Method::POST,
            "/window/rect",
            Some(&json!({ "width": width, "height": height })),
        )
        .await?;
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

async fn cookies_get(state: &DaemonState) -> Result<Value, String> {
    let cookies = session(state)?.get_cookies().await?;
    Ok(json!({ "cookies": cookies }))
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
        .or_else(|| cookie.get("expires").and_then(Value::as_f64));
    if let Some(expiry) = expiry {
        payload.insert("expiry".to_string(), json!(expiry as i64));
    }
    if !payload.contains_key("domain") {
        let url = cookie
            .get("url")
            .and_then(Value::as_str)
            .and_then(|url| Url::parse(url).ok())
            .or_else(|| current_url.cloned());
        if let Some(url) = url {
            if let Some(host) = url.host_str() {
                payload.insert("domain".to_string(), json!(host));
                let path = if url.path().is_empty() {
                    "/"
                } else {
                    url.path()
                };
                payload.insert("path".to_string(), json!(path));
            }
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

fn storage_name(cmd: &Value) -> &'static str {
    if cmd.get("type").and_then(Value::as_str) == Some("session") {
        "sessionStorage"
    } else {
        "localStorage"
    }
}

async fn storage_get(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let wb = session(state)?;
    let store = storage_name(cmd);
    match cmd.get("key").and_then(Value::as_str) {
        Some(key) => {
            let value = wb
                .evaluate(&format!("{store}.getItem({})", json!(key)))
                .await?;
            Ok(json!({ "key": key, "value": value }))
        }
        None => {
            let value = wb
                .evaluate(&format!(
                    "(() => {{ const s = {store}; const out = {{}}; \
                     for (let i = 0; i < s.length; i++) {{ const key = s.key(i); out[key] = s.getItem(key); }} \
                     return out; }})()"
                ))
                .await?;
            Ok(json!({ "data": value }))
        }
    }
}

async fn storage_set(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let key = arg(cmd, "key")?;
    let value = arg(cmd, "value")?;
    let store = storage_name(cmd);
    session(state)?
        .evaluate(&format!(
            "{store}.setItem({}, {})",
            json!(key),
            json!(value)
        ))
        .await?;
    Ok(json!({ "set": true }))
}

async fn storage_clear(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let store = storage_name(cmd);
    session(state)?
        .evaluate(&format!("{store}.clear()"))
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
    let script = match (kind, url) {
        ("style", Some(_)) => {
            "const el = document.createElement('link'); el.rel = 'stylesheet'; \
             el.href = arguments[0]; document.head.appendChild(el); return true;"
        }
        ("style", None) => {
            "const el = document.createElement('style'); \
             el.textContent = arguments[0]; document.head.appendChild(el); return true;"
        }
        (_, Some(_)) => {
            "const el = document.createElement('script'); \
             el.src = arguments[0]; document.head.appendChild(el); return true;"
        }
        (_, None) => {
            "const el = document.createElement('script'); \
             el.textContent = arguments[0]; document.head.appendChild(el); return true;"
        }
    };
    let value = url.or(content).unwrap_or_default();
    session(state)?
        .client()
        .execute_script(script, vec![json!(value)])
        .await?;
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

async fn wait_for_expression(
    wb: &WebDriverSession,
    expression: &str,
    timeout_ms: u64,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let ready = wb
            .evaluate(expression)
            .await
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if ready {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("Wait timed out after {timeout_ms}ms"));
        }
        sleep(POLL_INTERVAL).await;
    }
}

fn ready_state_expression(state: &str) -> &'static str {
    match state {
        "domcontentloaded" => "document.readyState !== 'loading'",
        _ => "document.readyState === 'complete'",
    }
}

async fn wait_for_url(wb: &WebDriverSession, pattern: &str, timeout_ms: u64) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if let Ok(url) = wb.get_url().await {
            if chrome::route_url_matches(pattern, &url) {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("Wait timed out after {timeout_ms}ms"));
        }
        sleep(POLL_INTERVAL).await;
    }
}

async fn wait(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let wb = session(state)?;
    let timeout_ms = state.timeout_ms(cmd);

    if let Some(text) = cmd.get("text").and_then(Value::as_str) {
        let expression = format!("(document.body.innerText || '').includes({})", json!(text));
        wait_for_expression(wb, &expression, timeout_ms).await?;
        return Ok(json!({ "waited": "text", "text": text }));
    }

    if let Some(selector) = cmd.get("selector").and_then(Value::as_str) {
        let state_name = cmd
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("visible");
        let expression = chrome::selector_state_expression(selector, state_name);
        wait_for_expression(wb, &expression, timeout_ms).await?;
        return Ok(json!({ "waited": "selector", "selector": selector }));
    }

    if let Some(pattern) = cmd.get("url").and_then(Value::as_str) {
        wait_for_url(wb, pattern, timeout_ms).await?;
        return Ok(json!({ "waited": "url", "url": pattern }));
    }

    if let Some(function) = cmd.get("function").and_then(Value::as_str) {
        wait_for_expression(wb, &format!("!!({function})"), timeout_ms).await?;
        return Ok(json!({ "waited": "function" }));
    }

    if let Some(load_state) = cmd.get("loadState").and_then(Value::as_str) {
        wait_for_expression(wb, ready_state_expression(load_state), timeout_ms).await?;
        return Ok(json!({ "waited": "load", "state": load_state }));
    }

    sleep(Duration::from_millis(timeout_ms)).await;
    Ok(json!({ "waited": "timeout", "ms": timeout_ms }))
}

async fn wait_for_url_action(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let pattern = arg(cmd, "url")?;
    let wb = session(state)?;
    wait_for_url(wb, pattern, state.timeout_ms(cmd)).await?;
    let url = wb.get_url().await.unwrap_or_default();
    Ok(json!({ "url": url }))
}

async fn wait_for_load_state(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let load_state = cmd.get("state").and_then(Value::as_str).unwrap_or("load");
    let wb = session(state)?;
    wait_for_expression(
        wb,
        ready_state_expression(load_state),
        state.timeout_ms(cmd),
    )
    .await?;
    Ok(json!({ "state": load_state }))
}

async fn wait_for_function(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let expression = arg(cmd, "expression")?;
    let wb = session(state)?;
    wait_for_expression(wb, &format!("!!({expression})"), state.timeout_ms(cmd)).await?;
    let result = wb.evaluate(&format!("({expression})")).await?;
    Ok(json!({ "result": result }))
}

fn baseline_text(cmd: &Value) -> Result<String, String> {
    let path = arg(cmd, "baseline")?;
    if !std::path::Path::new(path).exists() {
        return Err(format!("file_not_found: baseline {path} does not exist"));
    }
    let mut contents = std::fs::read_to_string(path)
        .map_err(|error| format!("Failed to read baseline: {error}"))?;
    if contents.ends_with('\n') {
        contents.pop();
        if contents.ends_with('\r') {
            contents.pop();
        }
    }
    Ok(contents)
}

fn snapshot_tree(response: &Value) -> Result<String, String> {
    response
        .get("snapshot")
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| "Snapshot returned no tree".to_string())
}

async fn diff_snapshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let baseline = match cmd.get("baseline").and_then(Value::as_str) {
        Some(_) => baseline_text(cmd)?,
        None => {
            let scope = scope_key(&chrome::snapshot_options(cmd));
            let frame = state.active_frame_id.clone();
            let stored = session(state)?.baseline.as_ref().ok_or_else(|| {
                "no_baseline: no earlier snapshot on this tab; run `snapshot` first or pass --baseline <file>"
                    .to_string()
            })?;
            if stored.frame != frame {
                return Err(
                    "baseline_mismatch: the last snapshot was taken in a different frame; select that frame or run `snapshot` again, or pass --baseline <file>"
                        .to_string(),
                );
            }
            if stored.scope != scope {
                return Err(
                    "baseline_mismatch: the last snapshot used different options; run `snapshot` with the same options or pass --baseline <file>"
                        .to_string(),
                );
            }
            stored.tree.clone()
        }
    };
    let current = snapshot_tree(&snapshot(cmd, state).await?)?;
    let result = diff::diff_snapshots(
        &diff::snapshot_comparison_text(&baseline),
        &diff::snapshot_comparison_text(&current),
    );
    Ok(json!({
        "diff": result.diff,
        "additions": result.additions,
        "removals": result.removals,
        "unchanged": result.unchanged,
        "changed": result.changed,
    }))
}

async fn diff_url(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url1 = arg(cmd, "url1")?;
    let url2 = arg(cmd, "url2")?;
    let mut snapshot_cmd = cmd.clone();
    if let Some(object) = snapshot_cmd.as_object_mut() {
        object.remove("delta");
        object.remove("baseline");
    }

    navigate(&json!({ "url": url1 }), state).await?;
    let first = snapshot_tree(&snapshot(&snapshot_cmd, state).await?)?;
    navigate(&json!({ "url": url2 }), state).await?;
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

async fn diff_screenshot(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let baseline_path = arg(cmd, "baseline")?;
    let threshold = cmd.get("threshold").and_then(Value::as_f64).unwrap_or(0.1);
    let current = session(state)?.screenshot().await?;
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

async fn state_load(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let path = arg(cmd, "path")?;
    let json = saved_state::read_state_json(path)?;
    let storage_state: saved_state::StorageState =
        serde_json::from_str(&json).map_err(|error| format!("Invalid state file: {error}"))?;
    let wb = session(state)?;

    for cookie in &storage_state.cookies {
        let _ = wb
            .client()
            .call(
                Method::POST,
                "/cookie",
                Some(&json!({ "cookie": state_cookie_payload(cookie) })),
            )
            .await;
    }

    let current_origin = wb
        .get_url()
        .await
        .ok()
        .and_then(|url| Url::parse(&url).ok())
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_default();
    let mut skipped = Vec::new();
    for origin in &storage_state.origins {
        if origin.origin != current_origin {
            skipped.push(origin.origin.clone());
            continue;
        }
        let local: Vec<Value> = origin
            .local_storage
            .iter()
            .map(|entry| json!([entry.name, entry.value]))
            .collect();
        let session_entries: Vec<Value> = origin
            .session_storage
            .iter()
            .map(|entry| json!([entry.name, entry.value]))
            .collect();
        wb.client()
            .execute_script(
                "for (const [key, value] of arguments[0]) localStorage.setItem(key, value); \
                 for (const [key, value] of arguments[1]) sessionStorage.setItem(key, value);",
                vec![Value::Array(local), Value::Array(session_entries)],
            )
            .await?;
    }
    Ok(json!({ "loaded": true, "path": path, "skippedOrigins": skipped }))
}

#[cfg(test)]
mod tests {
    use super::resolve_tab_index;

    /// WebDriver handles are UUID shaped, so `tN` ids and raw handles both have to resolve.
    #[test]
    fn tab_ids_and_handles_resolve_to_positions() {
        let handles = vec!["1F0E-uuid".to_string(), "2A3B-uuid".to_string()];
        assert_eq!(resolve_tab_index(&handles, "t1").unwrap(), 0);
        assert_eq!(resolve_tab_index(&handles, "t2").unwrap(), 1);
        assert_eq!(resolve_tab_index(&handles, "2A3B-uuid").unwrap(), 1);
        assert!(resolve_tab_index(&handles, "t0").is_err());
        assert!(resolve_tab_index(&handles, "t3").is_err());
        assert!(resolve_tab_index(&handles, "missing").is_err());
    }
}
