//! The one implementation of the page commands CDP, WebDriver BiDi and WebDriver Classic share.

use std::time::Duration;

use serde_json::{json, Map, Value};

use super::actions::{selector_probe_expression, DaemonState};
use super::command_spec::PageCommand;
use super::element::{self, parse_ref};
use super::interaction;
use super::page::{Call, Page, Probe, Scope};

/// Settings read from the daemon before the page borrows it.
struct Env {
    timeout_ms: u64,
    smooth_scrolling: bool,
}

/// Runs `command` on whichever protocol `state` is driving, answering with the CDP response shape.
pub(crate) async fn run(
    command: PageCommand,
    cmd: &Value,
    state: &mut DaemonState,
) -> Result<Value, String> {
    let env = Env {
        timeout_ms: state.timeout_ms(cmd),
        smooth_scrolling: state.settings.smooth_scrolling(),
    };
    let mut page = Page::of(state)?;
    let page = &mut page;
    match command {
        PageCommand::GetText => {
            let text = read_text(page, cmd, &element::element_text_js()).await?;
            Ok(json!({ "text": text, "origin": origin(page).await }))
        }
        PageCommand::InnerText => {
            let text = read_text(page, cmd, element::ELEMENT_INNER_TEXT_JS).await?;
            Ok(json!({ "text": text }))
        }
        PageCommand::InnerHtml => {
            let html = read_text(page, cmd, element::ELEMENT_INNER_HTML_JS).await?;
            Ok(json!({ "html": html }))
        }
        PageCommand::InputValue => {
            let value = read_text(page, cmd, element::ELEMENT_INPUT_VALUE_JS).await?;
            Ok(json!({ "value": value }))
        }
        PageCommand::GetAttribute => {
            let target = arg(cmd, "selector")?;
            let attribute = arg(cmd, "attribute")?;
            let function = format!(
                "function() {{ return this.getAttribute({}); }}",
                serde_json::to_string(attribute).unwrap_or_default()
            );
            let value = read(page, target, &function).await?;
            Ok(json!({ "value": value, "origin": origin(page).await }))
        }
        PageCommand::IsVisible => {
            let visible = read_flag(page, cmd, element::ELEMENT_VISIBLE_JS, false).await?;
            Ok(json!({ "visible": visible, "origin": origin(page).await }))
        }
        PageCommand::IsEnabled => {
            let enabled = read_flag(page, cmd, element::ELEMENT_ENABLED_JS, true).await?;
            Ok(json!({ "enabled": enabled, "origin": origin(page).await }))
        }
        PageCommand::IsChecked => {
            let checked = read_flag(page, cmd, element::ELEMENT_CHECKED_JS, false).await?;
            Ok(json!({ "checked": checked, "origin": origin(page).await }))
        }
        PageCommand::BoundingBox => {
            let target = arg(cmd, "selector")?;
            let bbox = read(page, target, element::ELEMENT_BOUNDING_BOX_JS).await?;
            if bbox.is_null() {
                return Err(format!("Could not get bounding box for: {target}"));
            }
            Ok(bbox)
        }
        PageCommand::Styles => {
            let target = arg(cmd, "selector")?;
            let properties = cmd.get("properties").and_then(Value::as_array).map(|list| {
                list.iter()
                    .filter_map(|value| value.as_str().map(String::from))
                    .collect::<Vec<_>>()
            });
            let function = match properties {
                Some(properties) => element::styles_js(&properties),
                None => element::ELEMENT_STYLES_ALL_JS.to_string(),
            };
            Ok(json!({ "styles": read(page, target, &function).await? }))
        }
        PageCommand::Focus => {
            let target = arg(cmd, "selector")?;
            let completed = act(page, target, interaction::FOCUS_JS, Vec::new()).await?;
            let mut data = json!({ "focused": target });
            if !completed {
                data["dialogOpened"] = json!(true);
            }
            Ok(data)
        }
        PageCommand::Clear => {
            let target = arg(cmd, "selector")?;
            act(page, target, interaction::CLEAR_VALUE_JS, Vec::new()).await?;
            Ok(json!({ "cleared": target }))
        }
        PageCommand::SelectAll => {
            let target = arg(cmd, "selector")?;
            act(page, target, interaction::SELECT_ALL_JS, Vec::new()).await?;
            Ok(json!({ "selected": target }))
        }
        PageCommand::Highlight => {
            let target = arg(cmd, "selector")?;
            act(page, target, interaction::HIGHLIGHT_JS, Vec::new()).await?;
            Ok(json!({ "highlighted": target }))
        }
        PageCommand::Dispatch => {
            let target = arg(cmd, "selector")?;
            let event = cmd
                .get("event")
                .or_else(|| cmd.get("eventType"))
                .and_then(Value::as_str)
                .ok_or("Missing 'event' parameter")?;
            let function = interaction::dispatch_event_js(event, cmd.get("eventInit"));
            act(page, target, &function, Vec::new()).await?;
            Ok(json!({ "dispatched": event, "selector": target }))
        }
        PageCommand::ScrollIntoView => {
            let target = arg(cmd, "selector")?;
            let args = vec![json!(env.smooth_scrolling)];
            act(page, target, interaction::SCROLL_INTO_VIEW_JS, args).await?;
            Ok(json!({ "scrolled": target }))
        }
        PageCommand::SetValue => {
            let target = arg(cmd, "selector")?;
            let value = arg(cmd, "value")?;
            let function = format!(
                "function() {{ this.value = {}; this.dispatchEvent(new Event('input', {{bubbles: true}})); this.dispatchEvent(new Event('change', {{bubbles: true}})); }}",
                serde_json::to_string(value).unwrap_or_default()
            );
            act(page, target, &function, Vec::new()).await?;
            Ok(json!({ "set": target, "value": value }))
        }
        PageCommand::Count => {
            let selector = arg(cmd, "selector")?;
            let expression = element::build_count_elements_js(selector);
            let count = page.eval(&expression, Scope::Frame).await?;
            Ok(json!({ "count": count.as_i64().unwrap_or(0), "selector": selector }))
        }
        PageCommand::Url => Ok(json!({ "url": page.url().await? })),
        PageCommand::Title => Ok(json!({ "title": page.title().await? })),
        PageCommand::StorageGet => {
            let scope = storage_scope(page);
            let store = storage_object(cmd);
            match cmd.get("key").and_then(Value::as_str) {
                Some(key) => {
                    let expression = format!(
                        "{}.getItem({})",
                        store,
                        serde_json::to_string(key).unwrap_or_default()
                    );
                    let value = page.eval(&expression, scope).await?;
                    Ok(json!({ "key": key, "value": value }))
                }
                None => {
                    let entries = page.eval(&storage_entries_js(store), scope).await?;
                    Ok(json!({ "data": storage_entries_to_object(entries) }))
                }
            }
        }
        PageCommand::StorageSet => {
            let scope = storage_scope(page);
            let key = arg(cmd, "key")?;
            let value = arg(cmd, "value")?;
            let expression = format!(
                "{}.setItem({}, {})",
                storage_object(cmd),
                serde_json::to_string(key).unwrap_or_default(),
                serde_json::to_string(value).unwrap_or_default(),
            );
            page.eval(&expression, scope).await?;
            Ok(json!({ "set": true }))
        }
        PageCommand::StorageClear => {
            let scope = storage_scope(page);
            let expression = format!("{}.clear()", storage_object(cmd));
            page.eval(&expression, scope).await?;
            Ok(json!({ "cleared": true }))
        }
        PageCommand::Wait => wait(page, cmd, env.timeout_ms).await,
        PageCommand::WaitForUrl => {
            let pattern = arg(cmd, "url")?;
            let timed_out = wait_timed_out(env.timeout_ms);
            let url = page
                .poll(Probe::Url(pattern), env.timeout_ms, &timed_out)
                .await?;
            Ok(json!({ "url": url }))
        }
        PageCommand::WaitForLoadState => {
            let load_state = cmd.get("state").and_then(Value::as_str).unwrap_or("load");
            page.wait_load(load_state, env.timeout_ms).await?;
            Ok(json!({ "state": load_state }))
        }
        PageCommand::WaitForFunction => {
            let expression = arg(cmd, "expression")?;
            let timed_out = wait_timed_out(env.timeout_ms);
            let result = page
                .poll(Probe::Expr(expression), env.timeout_ms, &timed_out)
                .await?;
            Ok(json!({ "result": result }))
        }
    }
}

/// Waits for text, a selector, a URL, a function, a load state, or just the timeout.
async fn wait(page: &mut Page<'_>, cmd: &Value, timeout_ms: u64) -> Result<Value, String> {
    let field = |key: &str| cmd.get(key).and_then(Value::as_str);
    let timed_out = wait_timed_out(timeout_ms);
    if let Some(text) = field("text") {
        let expression = format!(
            "(document.body.innerText || '').includes({})",
            serde_json::to_string(text).unwrap_or_default()
        );
        page.poll(Probe::Bool(&expression), timeout_ms, &timed_out)
            .await?;
        return Ok(json!({ "waited": "text", "text": text }));
    }
    if let Some(selector) = field("selector") {
        let state = field("state").unwrap_or("visible");
        let expression;
        let probe = match parse_ref(selector) {
            Some(_) => Probe::Element {
                target: selector,
                state,
            },
            None => {
                expression = selector_probe_expression(selector, state);
                Probe::Selector {
                    selector,
                    expression: &expression,
                }
            }
        };
        page.poll(probe, timeout_ms, &timed_out).await?;
        return Ok(json!({ "waited": "selector", "selector": selector }));
    }
    if let Some(pattern) = field("url") {
        page.poll(Probe::Url(pattern), timeout_ms, &timed_out)
            .await?;
        return Ok(json!({ "waited": "url", "url": pattern }));
    }
    if let Some(function) = field("function") {
        page.poll(Probe::Bool(function), timeout_ms, &timed_out)
            .await?;
        return Ok(json!({ "waited": "function" }));
    }
    if let Some(load_state) = field("loadState") {
        page.wait_load(load_state, timeout_ms).await?;
        return Ok(json!({ "waited": "load", "state": load_state }));
    }
    tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
    Ok(json!({ "waited": "timeout", "ms": timeout_ms }))
}

fn wait_timed_out(timeout_ms: u64) -> String {
    format!("Wait timed out after {timeout_ms}ms")
}

/// Where a storage command runs: the top-level document over CDP, the selected frame elsewhere.
fn storage_scope(page: &Page<'_>) -> Scope {
    if matches!(page, Page::Cdp { .. }) {
        Scope::Top
    } else {
        Scope::Frame
    }
}

fn arg<'c>(cmd: &'c Value, key: &str) -> Result<&'c str, String> {
    cmd.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing '{key}' parameter"))
}

/// The URL reported as a read's `origin`, empty when the page cannot say.
async fn origin(page: &mut Page<'_>) -> String {
    page.url().await.unwrap_or_default()
}

async fn read(page: &mut Page<'_>, target: &str, function: &str) -> Result<Value, String> {
    let value = page
        .call_on(target, function, Vec::new(), Call::Read)
        .await?;
    Ok(value.unwrap_or_default())
}

async fn read_text(page: &mut Page<'_>, cmd: &Value, function: &str) -> Result<String, String> {
    let value = read(page, arg(cmd, "selector")?, function).await?;
    Ok(value.as_str().unwrap_or_default().to_string())
}

async fn read_flag(
    page: &mut Page<'_>,
    cmd: &Value,
    function: &str,
    default: bool,
) -> Result<bool, String> {
    let value = read(page, arg(cmd, "selector")?, function).await?;
    Ok(value.as_bool().unwrap_or(default))
}

/// Runs an element action; `false` means a dialog opened before it finished.
async fn act(
    page: &mut Page<'_>,
    target: &str,
    function: &str,
    args: Vec<Value>,
) -> Result<bool, String> {
    Ok(page
        .call_on(target, function, args, Call::Act)
        .await?
        .is_some())
}

/// The storage a command's `type` names: session storage, otherwise local storage.
fn storage_object(cmd: &Value) -> &'static str {
    match cmd.get("type").and_then(Value::as_str) {
        Some("session") => "sessionStorage",
        _ => "localStorage",
    }
}

/// Reads every storage entry as `[key, value]` pairs, so keys like `__proto__` survive.
fn storage_entries_js(store: &str) -> String {
    format!(
        r#"(() => {{
                const s = {};
                const entries = [];
                for (let i = 0; i < s.length; i++) {{
                    const key = s.key(i);
                    entries.push([key, s.getItem(key)]);
                }}
                return entries;
            }})()"#,
        store
    )
}

fn storage_entries_to_object(entries: Value) -> Value {
    let mut map = Map::new();
    for pair in entries.as_array().into_iter().flatten() {
        if let Some([key, value]) = pair.as_array().map(Vec::as_slice) {
            if let Some(key) = key.as_str() {
                map.insert(key.to_string(), value.clone());
            }
        }
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_entries_to_object_preserves_proto_and_constructor_keys() {
        let entries = json!([
            ["ordinary", "control"],
            ["__proto__", "fixture"],
            ["constructor", "ctor"],
            ["toString", "str"]
        ]);
        let obj = storage_entries_to_object(entries);
        let map = obj.as_object().expect("should build JSON object");
        assert_eq!(map.len(), 4);
        assert_eq!(map.get("ordinary"), Some(&json!("control")));
        assert_eq!(map.get("__proto__"), Some(&json!("fixture")));
        assert_eq!(map.get("constructor"), Some(&json!("ctor")));
        assert_eq!(map.get("toString"), Some(&json!("str")));
    }
}
