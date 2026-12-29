//! `diff url` and `diff screenshot` over WebDriver BiDi.

use serde_json::{json, Value};

use super::capture::capture_png;
use super::snapshot::stage_snapshot;
use crate::native::actions::{self as chrome, DaemonState};
use crate::native::diff;

/// The active tab's context id.
fn active_tab(state: &DaemonState) -> Result<String, String> {
    Ok(state
        .bidi
        .as_ref()
        .ok_or("Browser not launched")?
        .contexts
        .active_tab()
        .to_string())
}

/// Ensures the tab stayed the same after a navigation or capture.
fn ensure_active_tab(state: &DaemonState, expected: &str) -> Result<(), String> {
    if active_tab(state)? != expected {
        return Err("Active tab closed or changed during diff url".to_string());
    }
    Ok(())
}

/// Re-reads lifecycle events so the active tab reflects a popup or a close.
async fn drain_lifecycle(state: &mut DaemonState) -> Result<(), String> {
    state.drain_bidi_events();
    let DaemonState {
        bidi,
        pending_dialog,
        pending_pointer_release,
        ..
    } = state;
    if let Some(ff) = bidi.as_mut() {
        ff.reconcile_event_loss(pending_dialog, pending_pointer_release)
            .await?;
    }
    Ok(())
}

/// A capture command for `diff url`, where `selector` scopes snapshots only.
fn screenshot_command(cmd: &Value) -> Value {
    let mut shot = cmd.clone();
    if let Some(object) = shot.as_object_mut() {
        object.remove("selector");
    }
    shot
}

async fn navigate(url: &str, wait_until: &str, state: &mut DaemonState) -> Result<(), String> {
    let landing =
        super::page::navigate(&json!({ "url": url, "waitUntil": wait_until }), state).await?;
    if landing.get("dialogOpened").and_then(Value::as_bool) == Some(true) {
        return Err(
            "diff url cannot continue while a JavaScript dialog is open; dismiss it and retry"
                .to_string(),
        );
    }
    Ok(())
}

/// Compares two pages by navigating to each in turn and diffing snapshots and
/// optional screenshots.
pub async fn diff_url(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url1 = cmd
        .get("url1")
        .and_then(Value::as_str)
        .ok_or("Missing 'url1' parameter")?
        .to_string();
    let url2 = cmd
        .get("url2")
        .and_then(Value::as_str)
        .ok_or("Missing 'url2' parameter")?
        .to_string();
    let wait_until = cmd
        .get("waitUntil")
        .and_then(Value::as_str)
        .unwrap_or("load");
    let screenshot = cmd
        .get("screenshot")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let options = chrome::snapshot_options(cmd);
    let shot_cmd = screenshot_command(cmd);
    let tab = active_tab(state)?;

    navigate(&url1, wait_until, state).await?;
    drain_lifecycle(state).await?;
    ensure_active_tab(state, &tab)?;
    let (first, first_refs) = stage_snapshot(state, &options, state.ref_map.for_snapshot()).await?;
    ensure_active_tab(state, &tab)?;
    let shot1 = if screenshot {
        Some(capture_png(&shot_cmd, state).await?)
    } else {
        None
    };
    ensure_active_tab(state, &tab)?;

    navigate(&url2, wait_until, state).await?;
    drain_lifecycle(state).await?;
    ensure_active_tab(state, &tab)?;
    let (second, refs) = stage_snapshot(state, &options, first_refs.for_snapshot()).await?;
    ensure_active_tab(state, &tab)?;
    let shot2 = if screenshot {
        Some(capture_png(&shot_cmd, state).await?)
    } else {
        None
    };
    ensure_active_tab(state, &tab)?;

    let response =
        chrome::diff_url_response(&url1, &url2, &first.tree, &second.tree, shot1, shot2)?;
    let session_id = active_tab(state)?;
    ensure_active_tab(state, &tab)?;
    state.ref_map.commit_snapshot(refs, &session_id);
    Ok(response)
}

/// Compares the current page, or its `selector` element, against a baseline image.
pub async fn diff_screenshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let baseline_path = cmd
        .get("baseline")
        .and_then(Value::as_str)
        .ok_or("Missing 'baseline' parameter")?;
    let threshold = cmd.get("threshold").and_then(Value::as_f64).unwrap_or(0.1);
    let current = capture_png(cmd, state).await?;
    let baseline = std::fs::read(baseline_path)
        .map_err(|error| format!("Failed to read baseline: {error}"))?;
    let result = diff::diff_screenshot(&baseline, &current, threshold)?;
    let output_path = cmd.get("output").and_then(Value::as_str);
    if let (Some(path), Some(image)) = (output_path, result.diff_image.as_ref()) {
        std::fs::write(path, image)
            .map_err(|error| format!("Failed to write diff image: {error}"))?;
    }
    Ok(chrome::screenshot_diff_json(&result, output_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::bidi::session::tests::fake_session_with;
    use crate::native::bidi::session::BidiSession;
    use base64::Engine;
    use std::sync::{Arc, Mutex};

    fn walker_reply(name: &str) -> Value {
        json!({"type": "success", "result": {"type": "object", "value": [
            ["nodes", {"type": "array", "value": [
                {"type": "array", "value": [
                    {"type": "number", "value": -1},
                    {"type": "string", "value": "RootWebArea"},
                    {"type": "string", "value": "Fixture"},
                    {"type": "node", "sharedId": "doc-el"}
                ]},
                {"type": "array", "value": [
                    {"type": "number", "value": 0},
                    {"type": "string", "value": "button"},
                    {"type": "string", "value": name},
                    {"type": "null"}
                ]},
            ]}],
            ["doc", {"type": "node", "sharedId": "doc-el"}],
            ["scoped", {"type": "array", "value": []}],
        ]}})
    }

    async fn page_session() -> BidiSession {
        let current = Arc::new(Mutex::new("https://a.test/one".to_string()));
        let seen = current.clone();
        let (ff, _tx, _calls) = fake_session_with(move |request: &Value| {
            match request["method"].as_str().unwrap_or_default() {
                "browsingContext.navigate" => {
                    if let Some(url) = request["params"]["url"].as_str() {
                        *seen.lock().unwrap() = url.to_string();
                    }
                    json!({ "url": seen.lock().unwrap().clone() })
                }
                "script.evaluate" => json!({ "type": "string", "value": "Title" }),
                "script.callFunction" => {
                    let js = request["params"]["functionDeclaration"]
                        .as_str()
                        .unwrap_or_default();
                    if js.contains("RootWebArea") {
                        let name = if seen.lock().unwrap().ends_with("one") {
                            "First"
                        } else {
                            "Second"
                        };
                        walker_reply(name)
                    } else if js.contains("shadowRoot") {
                        json!({ "type": "success", "result": { "type": "array", "value": [] } })
                    } else if js == "() => document" {
                        json!({ "type": "success", "result": { "type": "node", "sharedId": "doc-el" } })
                    } else {
                        json!({ "type": "success", "result": { "type": "undefined" } })
                    }
                }
                _ => json!({}),
            }
        })
        .await;
        ff
    }

    #[tokio::test]
    async fn diff_url_reports_both_snapshots_and_keeps_only_the_second_refs() {
        let mut state = DaemonState::new();
        state.bidi = Some(page_session().await);

        let result = diff_url(
            &json!({
                "url1": "https://a.test/one",
                "url2": "https://a.test/two",
                "waitUntil": "none",
            }),
            &mut state,
        )
        .await
        .unwrap();

        assert_eq!(result["snapshot"]["changed"], true, "{result}");
        assert!(result["snapshot1"].as_str().unwrap().contains("First"));
        assert!(result["snapshot1"].as_str().unwrap().contains("ref=e1"));
        assert!(result["snapshot2"].as_str().unwrap().contains("Second"));
        assert!(result["snapshot2"].as_str().unwrap().contains("ref=e2"));
        assert_eq!(result["url1"], "https://a.test/one");
        assert_eq!(result["url2"], "https://a.test/two");
        assert!(result.get("screenshot").is_none());
        assert!(state.ref_map.get("e1").is_none());
        assert_eq!(
            state.ref_map.get("e2").map(|entry| entry.name.as_str()),
            Some("Second")
        );
    }

    #[test]
    fn diff_url_screenshots_do_not_inherit_the_snapshot_selector() {
        let command = json!({ "selector": "#hero", "screenshot": true });

        assert!(screenshot_command(&command).get("selector").is_none());
        assert_eq!(command["selector"], "#hero");
    }

    #[tokio::test]
    async fn a_full_page_capture_ignores_an_unused_selector() {
        let encoded = base64::engine::general_purpose::STANDARD.encode([1_u8, 2, 3]);
        let (ff, _tx, _calls) = fake_session_with(move |request: &Value| {
            if request["method"] == "browsingContext.captureScreenshot" {
                json!({ "data": encoded })
            } else {
                json!({})
            }
        })
        .await;
        let mut state = DaemonState::new();
        state.bidi = Some(ff);

        let bytes = capture_png(
            &json!({ "fullPage": true, "selector": "#missing" }),
            &mut state,
        )
        .await
        .unwrap();

        assert_eq!(bytes, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn diff_screenshot_matches_an_identical_capture() {
        let png = {
            let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]));
            let mut buffer = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(image)
                .write_to(&mut buffer, image::ImageFormat::Png)
                .unwrap();
            buffer.into_inner()
        };
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        let (ff, _tx, _calls) = fake_session_with(move |request: &Value| {
            if request["method"] == "browsingContext.captureScreenshot" {
                json!({ "data": encoded })
            } else {
                json!({})
            }
        })
        .await;
        let mut state = DaemonState::new();
        state.bidi = Some(ff);
        let dir = tempfile::tempdir().unwrap();
        let baseline = dir.path().join("baseline.png");
        std::fs::write(&baseline, &png).unwrap();

        let result = diff_screenshot(
            &json!({ "baseline": baseline.to_string_lossy(), "threshold": 0.1 }),
            &mut state,
        )
        .await
        .unwrap();

        assert_eq!(result["match"], true);
        assert_eq!(result["differentPixels"], 0);
    }
}
