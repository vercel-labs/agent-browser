use serde_json::{json, Value};
use tokio::time::Duration;

use crate::native::actions::{self as chrome, DaemonState};
use crate::native::pointer::ClickPlan;
use crate::native::screenshot::{self, screenshot_options};
use crate::native::webdriver::appium::AppiumManager;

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
            | "fill"
            | "hover"
            | "back"
            | "forward"
            | "reload"
            | "cookies_get"
            | "tap"
            | "swipe"
    )
}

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
        "fill" => fill(cmd, state).await,
        "hover" => hover(cmd, state).await,
        "back" => history(state, -1).await,
        "forward" => history(state, 1).await,
        "reload" => reload(state).await,
        "cookies_get" => cookies_get(state).await,
        "tap" => tap(cmd, state).await,
        "swipe" => swipe(cmd, state).await,
        _ => Err(format!(
            "`{}` is not supported on the WebDriver backend",
            action
        )),
    }
}

async fn navigate(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url = cmd
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'url' parameter")?;

    state.ensure_navigation_allowed(url).await?;

    let wb = state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())?;
    state.webmcp.clear_invocations();
    state.ref_map.invalidate_all_documents();
    wb.navigate(url).await?;
    let new_url = wb.get_url().await.unwrap_or_else(|_| url.to_string());
    let title = wb.get_title().await.unwrap_or_default();
    Ok(json!({ "url": new_url, "title": title }))
}

async fn url(state: &DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let url = wb.get_url().await?;
    Ok(json!({ "url": url }))
}

async fn title(state: &DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let title = wb.get_title().await?;
    Ok(json!({ "title": title }))
}

async fn content(state: &DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let html = wb.get_content().await?;
    let url = wb.get_url().await.unwrap_or_default();
    Ok(json!({ "html": html, "origin": url }))
}

async fn evaluate(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let script = cmd
        .get("script")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'script' parameter")?;

    let wb = state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())?;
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
    let wb = state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())?;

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

async fn click(cmd: &Value, state: &mut DaemonState, default_count: u8) -> Result<Value, String> {
    let plan = ClickPlan::from_command(cmd, default_count)?;
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;

    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    match plan {
        ClickPlan::Pointer(spec) if spec.is_plain() => {
            wb.click(&state.ref_map, selector).await?;
            Ok(json!({ "clicked": selector }))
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
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;
    let value = cmd
        .get("value")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'value' parameter")?;

    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    wb.fill(&state.ref_map, selector, value).await?;
    Ok(json!({ "filled": selector }))
}

async fn hover(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let selector = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .ok_or("Missing 'selector' parameter")?;

    let wb = state
        .webdriver
        .as_mut()
        .ok_or_else(|| "Browser not launched".to_string())?;
    wb.hover(&state.ref_map, selector).await?;
    Ok(json!({ "hovered": selector }))
}

async fn history(state: &mut DaemonState, delta: i64) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())?;
    if delta < 0 {
        wb.back().await?;
    } else {
        wb.forward().await?;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let url = wb.get_url().await.unwrap_or_default();
    state.ref_map.invalidate_all_documents();
    Ok(json!({ "url": url, "refsValid": false }))
}

async fn reload(state: &mut DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())?;
    wb.reload().await?;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let url = wb.get_url().await.unwrap_or_default();
    state.ref_map.invalidate_all_documents();
    Ok(json!({ "url": url }))
}

async fn cookies_get(state: &DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let cookies_list = wb.get_cookies().await?;
    Ok(json!({ "cookies": cookies_list }))
}

async fn tap(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let has_coords = cmd.get("x").is_some() || cmd.get("y").is_some();
    if !has_coords {
        if let Some(sel) = cmd.get("selector").and_then(Value::as_str) {
            let ref_map = &state.ref_map;
            let wb = state
                .webdriver
                .as_mut()
                .ok_or_else(|| "Browser not launched".to_string())?;
            wb.click(ref_map, sel).await?;
            return Ok(json!({ "tapped": sel }));
        }
    }
    let wb = state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let x = cmd.get("x").and_then(Value::as_f64).unwrap_or(200.0);
    let y = cmd.get("y").and_then(Value::as_f64).unwrap_or(200.0);
    AppiumManager::tap(wb.client(), x, y).await?;
    Ok(json!({ "tapped": true, "x": x, "y": y }))
}

async fn swipe(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let wb = state
        .webdriver
        .as_ref()
        .ok_or_else(|| "Browser not launched".to_string())?;
    let start_x = cmd.get("startX").and_then(Value::as_f64).unwrap_or(200.0);
    let start_y = cmd.get("startY").and_then(Value::as_f64).unwrap_or(400.0);
    let end_x = cmd.get("endX").and_then(Value::as_f64).unwrap_or(200.0);
    let end_y = cmd.get("endY").and_then(Value::as_f64).unwrap_or(100.0);
    let duration = cmd.get("duration").and_then(Value::as_u64).unwrap_or(800);
    if let Some(direction) = cmd.get("direction").and_then(Value::as_str) {
        let distance = cmd.get("distance").and_then(Value::as_f64).unwrap_or(300.0);
        let (dx, dy) = match direction {
            "up" => (0.0, -distance),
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
    AppiumManager::swipe(wb.client(), start_x, start_y, end_x, end_y, duration).await?;
    Ok(json!({ "swiped": true, "from": [start_x, start_y], "to": [end_x, end_y] }))
}
