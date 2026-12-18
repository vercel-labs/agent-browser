use base64::Engine;
use serde_json::{json, Value};

use super::client::remote_to_json;
use super::daemon::session;
use super::frame_transform;
use super::query;
use super::target::{resolve_target, Target};
use crate::native::actions::{pdf_save_path, DaemonState};
use crate::native::screenshot::{
    annotation_overlay_js, annotation_removal_js, filter_annotations, parse_rect,
    project_annotations, save_screenshot, screenshot_format, screenshot_options, RawAnnotation,
    Rect, ScreenshotOptions,
};
use crate::native::snapshot::SnapshotOptions;

const NOT_YET: &str = "not yet supported on Firefox";

fn reject_unsupported_screenshot_options(cmd: &Value) -> Result<(), String> {
    if cmd
        .get("ifChanged")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(format!(
            "Conditional screenshots (`ifChanged`) are {NOT_YET}"
        ));
    }
    Ok(())
}

/// The BiDi parameters for a viewport or full-page screenshot of `context`.
fn screenshot_params(cmd: &Value, context: &str) -> Result<Value, String> {
    reject_unsupported_screenshot_options(cmd)?;
    let format = screenshot_format(cmd)?;
    let mime = match format.as_str() {
        "png" => "image/png",
        "jpeg" => "image/jpeg",
        other => return Err(format!("Unsupported screenshot format on Firefox: {other}")),
    };
    let full_page = cmd
        .get("fullPage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut params = json!({
        "context": context,
        "origin": if full_page { "document" } else { "viewport" },
        "format": { "type": mime },
    });
    if format == "jpeg" {
        let quality = cmd.get("quality").and_then(Value::as_i64).unwrap_or(80);
        params["format"]["quality"] = json!(quality as f64 / 100.0);
    }
    Ok(params)
}

/// The BiDi `element` clip for `shared_id`.
fn element_clip(shared_id: &str) -> Value {
    json!({"type": "element", "element": {"sharedId": shared_id}})
}

/// The BiDi parameters for a PDF of `context`, following Chrome's `handle_pdf` options.
fn pdf_params(cmd: &Value, context: &str) -> Value {
    let landscape = cmd
        .get("landscape")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prefer_css_page_size = cmd
        .get("preferCSSPageSize")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    json!({
        "context": context,
        "background": cmd.get("printBackground").and_then(Value::as_bool).unwrap_or(true),
        "orientation": if landscape { "landscape" } else { "portrait" },
        "shrinkToFit": !prefer_css_page_size,
    })
}

async fn evaluate(
    ff: &super::session::BidiSession,
    context: &str,
    expression: &str,
) -> Result<Value, String> {
    let r = ff
        .bidi
        .send(
            "script.evaluate",
            json!({
                "expression": expression,
                "target": {"context": context},
                "awaitPromise": true,
                "resultOwnership": "none",
            }),
        )
        .await?;
    if r["type"] == "exception" {
        return Err(format!(
            "Evaluation error: {}",
            r["exceptionDetails"]["text"]
                .as_str()
                .unwrap_or("script exception")
        ));
    }
    Ok(r["result"].clone())
}

async fn target_rect(state: &DaemonState, target: &Target) -> Option<Rect> {
    let ff = state.bidi.as_ref()?;
    let value = query::element_rect(&ff.bidi, target).await.ok().flatten()?;
    parse_rect(&value)
}

/// Boxes for every resolved ref, read through each node's handle and expressed in `capture` viewport
/// coordinates. A frame whose geometry the browser cannot confirm fails the screenshot, rather than
/// moving a box to a place it is not.
async fn collect_annotations(
    state: &DaemonState,
    capture: &str,
) -> Result<(Vec<RawAnnotation>, Vec<RawAnnotation>), String> {
    let Some(ff) = state.bidi.as_ref() else {
        return Ok((Vec::new(), Vec::new()));
    };
    let tree = frame_transform::tree(ff).await?;
    let mut annotations = Vec::new();
    let mut overlay_annotations = Vec::new();
    for (ref_id, entry) in state.ref_map.entries_sorted() {
        let Some(id) = entry.backend_node_id else {
            continue;
        };
        let Some(((context, shared_id, _), _)) = ff.refs.iter().find(|(_, value)| **value == id)
        else {
            continue;
        };
        let target = Target {
            context: context.clone(),
            shared_id: shared_id.clone(),
        };
        let Some(rect) = target_rect(state, &target).await else {
            continue;
        };
        let rect = if context != capture {
            let Some(hops) = frame_transform::chain(&tree, context, capture) else {
                continue;
            };
            let (x, y, width, height) =
                frame_transform::lift_rect(ff, &hops, (rect.x, rect.y, rect.width, rect.height))
                    .await?;
            Rect {
                x,
                y,
                width,
                height,
            }
        } else {
            rect
        };
        if rect.width <= 0.0 || rect.height <= 0.0 {
            continue;
        }
        let number = ref_id
            .strip_prefix('e')
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0);
        let annotation = RawAnnotation {
            ref_id,
            number,
            role: entry.role,
            name: (!entry.name.is_empty()).then_some(entry.name),
            rect,
            in_iframe: context != capture,
        };
        if context == capture {
            overlay_annotations.push(annotation.clone());
        }
        annotations.push(annotation);
    }
    Ok((annotations, overlay_annotations))
}

/// Viewport, full-page or element screenshot, with annotations drawn before capture.
/// Must return what Chrome's `handle_screenshot` returns for the same flags.
pub async fn screenshot(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    screenshot_params(cmd, "validate")?;
    let options = screenshot_options(cmd)?;
    if let Some(warning) = options.format_warning.as_deref() {
        state.push_action_warning(warning);
    }
    let annotate = options.annotate;
    let full_page = options.full_page;

    if annotate {
        state.ref_map.begin_snapshot();
        let mut snapshot_options = SnapshotOptions {
            interactive: true,
            ..SnapshotOptions::default()
        };
        super::snapshot::allow_permitted_contexts(state, &mut snapshot_options).await;
        let ff = state.bidi.as_mut().ok_or("Browser not launched")?;
        Box::pin(super::snapshot::take_snapshot(
            ff,
            &snapshot_options,
            &mut state.ref_map,
        ))
        .await?;
    }

    let target = match options.selector.as_deref() {
        Some(selector) => Some(resolve_target(state, selector).await?),
        None => None,
    };
    let clip_rect = match (&target, annotate) {
        (Some(target), true) => target_rect(state, target).await,
        _ => None,
    };
    let capture_context = match (&target, full_page) {
        (Some(target), false) => target.context.clone(),
        _ => session(state)?.contexts.active_tab().to_string(),
    };
    let (annotations, overlay_annotations) = if annotate {
        let (annotations, overlay_annotations) =
            collect_annotations(state, &capture_context).await?;
        (
            filter_annotations(annotations, clip_rect.as_ref()),
            filter_annotations(overlay_annotations, clip_rect.as_ref()),
        )
    } else {
        (Vec::new(), Vec::new())
    };

    let overlay = if annotate && !overlay_annotations.is_empty() {
        let ff = session(state)?;
        evaluate(
            ff,
            &capture_context,
            &annotation_overlay_js(&overlay_annotations),
        )
        .await?;
        true
    } else {
        false
    };
    let data = capture_base64(cmd, state, &options, target.as_ref(), &capture_context).await;
    if overlay {
        if let Ok(ff) = session(state) {
            let _ = evaluate(ff, &capture_context, &annotation_removal_js()).await;
        }
    }
    let data = data?;

    let mut response = json!({ "path": save_screenshot(&data, &options)? });
    if !annotations.is_empty() {
        let scroll = if full_page {
            let ff = session(state)?;
            let expression = "({x: window.scrollX || 0, y: window.scrollY || 0})";
            let value = evaluate(ff, &capture_context, expression).await?;
            let value = remote_to_json(&value);
            Some((
                value.get("x").and_then(Value::as_f64).unwrap_or(0.0),
                value.get("y").and_then(Value::as_f64).unwrap_or(0.0),
            ))
        } else {
            None
        };
        let projected = project_annotations(&annotations, clip_rect.as_ref(), scroll);
        response["annotations"] = serde_json::to_value(&projected)
            .map_err(|e| format!("Failed to serialize annotations: {}", e))?;
    }
    Ok(response)
}

/// Captures a screenshot of `context`, or of `target` when it is given, as base64.
async fn capture_base64(
    cmd: &Value,
    state: &mut DaemonState,
    options: &ScreenshotOptions,
    target: Option<&Target>,
    context: &str,
) -> Result<String, String> {
    let mut params = screenshot_params(cmd, context)?;
    if !options.full_page {
        if let Some(target) = target {
            params["origin"] = json!("document");
            params["clip"] = element_clip(&target.shared_id);
        }
    }
    let ff = session(state)?;
    let result = ff
        .bidi
        .send("browsingContext.captureScreenshot", params)
        .await?;
    Ok(result
        .get("data")
        .and_then(Value::as_str)
        .ok_or("No screenshot data returned")?
        .to_string())
}

/// Captures the active page, or the `selector` element, as PNG bytes.
pub(crate) async fn capture_png(cmd: &Value, state: &mut DaemonState) -> Result<Vec<u8>, String> {
    let options = screenshot_options(cmd)?;
    let target = match (options.full_page, options.selector.as_deref()) {
        (false, Some(selector)) => Some(resolve_target(state, selector).await?),
        _ => None,
    };
    let context = match (&target, options.full_page) {
        (Some(target), false) => target.context.clone(),
        _ => session(state)?.contexts.active_tab().to_string(),
    };
    let data = capture_base64(cmd, state, &options, target.as_ref(), &context).await?;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("Failed to decode screenshot: {}", e))
}

/// PDF of the active tab (`browsingContext.print`). Must return what Chrome's `handle_pdf` returns.
pub async fn pdf(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let ff = session(state)?;
    let params = pdf_params(cmd, ff.contexts.active_tab());
    let result = ff.bidi.send("browsingContext.print", params).await?;
    let data = result
        .get("data")
        .and_then(Value::as_str)
        .ok_or("No PDF data returned")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("Failed to decode PDF: {}", e))?;
    let save_path = pdf_save_path(cmd);
    std::fs::write(&save_path, &bytes).map_err(|e| format!("Failed to save PDF: {}", e))?;
    Ok(json!({ "path": save_path }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn screenshot_params_map_options_to_bidi() {
        let params = screenshot_params(
            &json!({"fullPage": true, "format": "jpeg", "quality": 55}),
            "c",
        )
        .unwrap();
        assert_eq!(params["origin"], "document");
        assert_eq!(
            params["format"],
            json!({"type": "image/jpeg", "quality": 0.55})
        );
        let default = screenshot_params(&json!({"format": "jpeg"}), "c").unwrap();
        assert_eq!(default["format"]["quality"], 0.8);

        let params = screenshot_params(&json!({"type": "jpeg", "quality": 30}), "c").unwrap();
        assert_eq!(
            params["format"],
            json!({"type": "image/jpeg", "quality": 0.3})
        );
        let png = screenshot_params(&json!({"format": "png", "quality": 30}), "c").unwrap();
        assert_eq!(png["format"], json!({"type": "image/png"}));
        let e = screenshot_params(&json!({"format": "webp"}), "c").unwrap_err();
        assert!(e.contains("Unsupported screenshot format"), "{e}");

        let conditional = screenshot_params(&json!({"ifChanged": true}), "c").unwrap_err();
        assert!(
            conditional.contains("not yet supported on Firefox"),
            "{conditional}"
        );
    }

    #[test]
    fn element_and_annotated_screenshots_build_params() {
        let element = screenshot_params(&json!({"selector": "#main"}), "c").unwrap();
        assert_eq!(element["origin"], "viewport");
        let annotated = screenshot_params(&json!({"annotate": true}), "c").unwrap();
        assert_eq!(annotated["origin"], "viewport");
        let options = screenshot_options(&json!({"selector": "#main", "annotate": true})).unwrap();
        assert_eq!(options.selector.as_deref(), Some("#main"));
        assert!(options.annotate);
    }

    #[test]
    fn pdf_maps_chrome_options_to_bidi_print() {
        let defaults = pdf_params(&json!({}), "ctx-1");
        assert_eq!(
            defaults,
            json!({
                "context": "ctx-1",
                "background": true,
                "orientation": "portrait",
                "shrinkToFit": true,
            })
        );
        let custom = pdf_params(
            &json!({"printBackground": false, "landscape": true, "preferCSSPageSize": true}),
            "ctx-2",
        );
        assert_eq!(custom["background"], false);
        assert_eq!(custom["orientation"], "landscape");
        assert_eq!(custom["shrinkToFit"], false);
    }
}
