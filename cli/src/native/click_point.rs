//! Placement of a ref's click point in the viewport that receives the input.
//!
//! Page script measures an element inside one origin, so its frame walk stops
//! at an origin boundary and cannot follow a frame drawn with a transform. The
//! browser reports an element's content quads in the viewport of the session
//! that owns its frame, which stays correct through both, so the pressed point
//! comes from there.
//!
//! That point is then the only point that gets checked and pressed: the browser
//! names the node and frame that would receive it, and the click proceeds only
//! when that receiver is the ref itself, an element that activates it, or the
//! frame the ref embeds. A receiver elsewhere, including an unrelated frame
//! nested inside the ref's frame, refuses the press.

use std::collections::HashMap;

use serde_json::{json, Value};

use super::cdp::client::CdpClient;
use super::element::{intercepted_error, PressCheck};

/// A point in the viewport of a CDP session, in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClickPoint {
    pub x: f64,
    pub y: f64,
}

/// A saved drop point expressed in the target's own document.
#[derive(Debug, Clone, Copy)]
pub enum DropPoint {
    ViewportPixels(ClickPoint),
    FrameFraction { x: f64, y: f64 },
}

/// The node and frame the browser says would receive a press at a point.
struct Receiver {
    backend_node_id: i64,
    frame_id: String,
}

/// Place a ref's press point in the viewport of `dispatch_session` and confirm
/// the browser would deliver it to the ref. `measured` is the page-script point
/// inside the ref's own frame, used only when the browser reports no box for an
/// element in the session's root frame. A fractional drop destination keeps
/// its precision so the caller can check the nearby whole-pixel positions.
pub async fn place_in_dispatch_viewport(
    client: &CdpClient,
    dispatch_session: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    measured: &mut ClickPoint,
    target: &str,
    check: PressCheck,
) -> Result<(), String> {
    place_in_dispatch_viewport_with_relation(
        client,
        dispatch_session,
        frame_id,
        backend_node_id,
        measured,
        target,
        RELATION_JS,
        check,
    )
    .await
}

/// Same viewport placement as [`place_in_dispatch_viewport`], but with strict
/// receiver validation for form controls: accepts only the control itself, a
/// non-interactive descendant of the control, or an associated `<label>` with
/// no intervening interactive element (link, button, other input, etc.).
pub async fn place_form_control_in_dispatch_viewport(
    client: &CdpClient,
    dispatch_session: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    measured: &mut ClickPoint,
    target: &str,
) -> Result<(), String> {
    place_in_dispatch_viewport_with_relation(
        client,
        dispatch_session,
        frame_id,
        backend_node_id,
        measured,
        target,
        FORM_CONTROL_RELATION_JS,
        PressCheck::Click,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn place_in_dispatch_viewport_with_relation(
    client: &CdpClient,
    dispatch_session: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    measured: &mut ClickPoint,
    target: &str,
    relation_js: &str,
    check: PressCheck,
) -> Result<(), String> {
    let tree = frame_tree(client, dispatch_session).await?;
    let root_frame = root_frame_id(&tree)
        .ok_or_else(|| "Cannot read the page frame tree: it names no root frame".to_string())?
        .to_string();
    let ref_frame = frame_id.unwrap_or(&root_frame);
    let center = dispatch_center(
        client,
        dispatch_session,
        backend_node_id,
        *measured,
        ref_frame == root_frame,
        target,
    )
    .await?;
    let point = whole_pixels(center);
    let check_blocker = check.checks_blocker();
    // Fractional drop points are verified by select_drop_position before
    // movement, including the frame that receives each candidate.
    if !check_blocker && (ref_frame == root_frame || center != point) {
        *measured = center;
        return Ok(());
    }
    let (origin_x, origin_y) = viewport_origin(client, dispatch_session).await?;
    let verify = async |point| {
        let receiver =
            hit_test(client, dispatch_session, point, origin_x, origin_y, target).await?;
        if receiver.backend_node_id == backend_node_id {
            return Ok(());
        }
        if receiver.frame_id == ref_frame {
            if !check_blocker
                || node_activates_ref(
                    client,
                    dispatch_session,
                    ref_frame,
                    &receiver,
                    backend_node_id,
                    relation_js,
                )
                .await?
            {
                return Ok(());
            }
            let covering = describe_node(client, dispatch_session, receiver.backend_node_id).await;
            return Err(intercepted_error(target, &covering));
        }
        if !frame_subtree_contains(&tree, ref_frame, &receiver.frame_id) {
            let covering = describe_node(client, dispatch_session, receiver.backend_node_id).await;
            return Err(format!(
                "Element '{}' is covered by <{}> and cannot be clicked safely: a click at ({}, {}) would land outside its frame, so the input could reach a different element. Open the frame's own URL to interact with it.",
                target, covering, point.x, point.y
            ));
        }
        if frame_owner_is(
            client,
            dispatch_session,
            &receiver.frame_id,
            backend_node_id,
        )
        .await
        {
            return Ok(());
        }
        Err(format!(
            "Element '{}' cannot be clicked safely: a click at ({}, {}) would land in a frame inside it that the element does not embed, so the input could reach a different element. Open that frame's own URL to interact with it.",
            target, point.x, point.y
        ))
    };
    let Err(error) = verify(point).await else {
        *measured = point;
        return Ok(());
    };
    if matches!(check, PressCheck::DragTarget) && center != point {
        for candidate in whole_pixel_candidates(center).filter(|&candidate| candidate != point) {
            if verify(candidate).await.is_ok() {
                *measured = candidate;
                return Ok(());
            }
        }
    }
    Err(error)
}

/// The point to press in the dispatch viewport: the center of the element's
/// largest content quad, so a press reaches the element rather than a box the
/// page script computed. An element in the session's root frame keeps its
/// page-script point when the browser reports no box, since that point is
/// already in the dispatch viewport.
async fn dispatch_center(
    client: &CdpClient,
    dispatch_session: &str,
    backend_node_id: i64,
    measured: ClickPoint,
    in_root_frame: bool,
    target: &str,
) -> Result<ClickPoint, String> {
    if let Some(center) = content_quad_center(
        client,
        dispatch_session,
        serde_json::json!({ "backendNodeId": backend_node_id }),
    )
    .await?
    {
        return Ok(center);
    }
    if in_root_frame {
        return Ok(measured);
    }
    Err(format!(
        "Element '{}' cannot be clicked safely: the browser reports no box for it, so its position inside the frame is unknown. Open the frame's own URL to interact with it.",
        target
    ))
}

/// Center of the largest of the element's content quads, in CSS pixels of
/// `session`'s root viewport. A browser reports one quad per line box, so the
/// largest is the piece a press is most likely to reach.
pub(super) async fn content_quad_center(
    client: &CdpClient,
    session: &str,
    node: Value,
) -> Result<Option<ClickPoint>, String> {
    let response = client
        .send_command("DOM.getContentQuads", Some(node), Some(session))
        .await
        .map_err(|error| format!("Cannot read where the element sits in the page: {}", error))?;
    Ok(response
        .get("quads")
        .and_then(Value::as_array)
        .and_then(|quads| largest_quad_center(quads.iter().filter_map(quad))))
}

fn largest_quad_center(quads: impl Iterator<Item = [f64; 8]>) -> Option<ClickPoint> {
    quads
        .max_by(|left, right| quad_area(left).total_cmp(&quad_area(right)))
        .map(|quad| quad_center(&quad))
}

fn quad(value: &Value) -> Option<[f64; 8]> {
    let numbers = value.as_array()?;
    if numbers.len() != 8 {
        return None;
    }
    let mut quad = [0.0; 8];
    for (slot, number) in quad.iter_mut().zip(numbers) {
        *slot = number.as_f64()?;
    }
    Some(quad)
}

fn quad_center(quad: &[f64; 8]) -> ClickPoint {
    let mut x = 0.0;
    let mut y = 0.0;
    for corner in 0..4 {
        x += quad[corner * 2];
        y += quad[corner * 2 + 1];
    }
    ClickPoint {
        x: x / 4.0,
        y: y / 4.0,
    }
}

fn quad_area(quad: &[f64; 8]) -> f64 {
    let mut sum = 0.0;
    for corner in 0..4 {
        let next = (corner + 1) % 4;
        sum += quad[corner * 2] * quad[next * 2 + 1] - quad[next * 2] * quad[corner * 2 + 1];
    }
    (sum / 2.0).abs()
}

/// Whole pixels keep the pressed point and the hit-tested point identical.
fn whole_pixels(point: ClickPoint) -> ClickPoint {
    ClickPoint {
        x: point.x.round(),
        y: point.y.round(),
    }
}

/// The neighboring whole pixels, ordered by distance from the measured center.
pub(super) fn whole_pixel_candidates(center: ClickPoint) -> impl Iterator<Item = ClickPoint> {
    let (left, right) = (center.x.floor(), center.x.ceil());
    let (top, bottom) = (center.y.floor(), center.y.ceil());
    let mut candidates = [
        ClickPoint { x: left, y: top },
        ClickPoint { x: right, y: top },
        ClickPoint { x: left, y: bottom },
        ClickPoint {
            x: right,
            y: bottom,
        },
    ];
    let distance = |point: &ClickPoint| (point.x - center.x).hypot(point.y - center.y);
    candidates.sort_by(|a, b| distance(a).total_cmp(&distance(b)));
    candidates
        .into_iter()
        .enumerate()
        .filter_map(move |(index, point)| (!candidates[..index].contains(&point)).then_some(point))
}

/// Translate a gesture point up to the page session. When a page point has
/// already been moved to, check the live geometry and receiver of every frame.
pub(super) async fn drag_point_in_page(
    client: &CdpClient,
    page_session: &str,
    session: &str,
    iframe_sessions: &HashMap<String, String>,
    mut point: ClickPoint,
    expected_page_point: Option<ClickPoint>,
    target: &str,
) -> Result<ClickPoint, String> {
    let mut session = session;
    let missing_frame = || format!("Cannot locate the iframe for drag element '{target}'");
    for _ in 0..=iframe_sessions.len() {
        if session == page_session {
            if expected_page_point.is_some_and(|expected| expected != point) {
                return Err(format!("The iframe for '{target}' moved during the drag"));
            }
            return Ok(point);
        }
        let frame_id = iframe_sessions
            .iter()
            .find_map(|(frame, owner)| (owner == session).then_some(frame.as_str()))
            .ok_or_else(missing_frame)?;
        let (parent, owner) = frame_owner_in_ancestor_session(
            client,
            page_session,
            session,
            frame_id,
            iframe_sessions,
        )
        .await
        .ok_or_else(missing_frame)?;
        let (width, height) = frame_viewport_size(client, session, frame_id).await?;
        let content = frame_content_quad(client, parent, owner)
            .await?
            .ok_or_else(missing_frame)?;
        point = FrameProjection::new(content)
            .and_then(|projection| projection.project(point.x / width, point.y / height))
            .ok_or_else(missing_frame)?;
        if expected_page_point.is_some() {
            let (origin_x, origin_y) = viewport_origin(client, parent).await?;
            let receiver = hit_test(client, parent, point, origin_x, origin_y, target).await?;
            if receiver.backend_node_id != owner {
                let covering = describe_node(client, parent, receiver.backend_node_id).await;
                return Err(intercepted_error(target, &covering));
            }
        }
        session = parent;
    }
    Err(missing_frame())
}

async fn frame_viewport_size(
    client: &CdpClient,
    session: &str,
    frame_id: &str,
) -> Result<(f64, f64), String> {
    let context_id = isolated_context(client, session, frame_id).await?;
    let size = client
        .send_command(
            "Runtime.evaluate",
            Some(json!({
                "expression": "[innerWidth, innerHeight]",
                "contextId": context_id,
                "returnByValue": true
            })),
            Some(session),
        )
        .await?;
    let width = size.pointer("/result/value/0").and_then(Value::as_f64);
    let height = size.pointer("/result/value/1").and_then(Value::as_f64);
    match (width, height) {
        (Some(width), Some(height)) if width > 0.0 && height > 0.0 => Ok((width, height)),
        _ => Err("Cannot read the iframe viewport size for drag".to_string()),
    }
}

async fn frame_content_quad(
    client: &CdpClient,
    session: &str,
    backend_node_id: i64,
) -> Result<Option<[f64; 8]>, String> {
    let model = client
        .send_command(
            "DOM.getBoxModel",
            Some(json!({ "backendNodeId": backend_node_id })),
            Some(session),
        )
        .await?;
    Ok(model.pointer("/model/content").and_then(quad))
}

/// Localize a saved dispatch point using the current iframe content quad.
/// Hit-test the dispatch point too, since an ancestor can cover the frame.
pub(super) async fn drop_point_in_document(
    client: &CdpClient,
    session: &str,
    frame_id: Option<&str>,
    target_object: &str,
    target: &str,
    point: ClickPoint,
) -> Result<DropPoint, String> {
    let tree = frame_tree(client, session).await?;
    let root_frame = root_frame_id(&tree)
        .ok_or_else(|| "Cannot read the page frame tree: it names no root frame".to_string())?;
    let frame_id = frame_id.unwrap_or(root_frame);
    let (origin_x, origin_y) = viewport_origin(client, session).await?;
    let receiver = hit_test(client, session, point, origin_x, origin_y, target).await?;
    let described = client
        .send_command(
            "DOM.describeNode",
            Some(serde_json::json!({ "backendNodeId": receiver.backend_node_id, "depth": 0 })),
            Some(session),
        )
        .await?;
    let receiver_node = &described["node"];
    // An out-of-process frame reports its owner node in the containing document.
    let receiver_owns_frame = receiver_node["frameId"].is_string();
    if receiver.frame_id != frame_id || receiver_owns_frame {
        // A target iframe can receive input through the document it embeds.
        let frame_owner = if receiver_owns_frame {
            (receiver.frame_id == frame_id).then_some(receiver.backend_node_id)
        } else if frame_subtree_contains(&tree, frame_id, &receiver.frame_id) {
            frame_owner_backend_node_id(client, session, &receiver.frame_id).await
        } else {
            None
        };
        let owns_receiver = if let Some(owner) = frame_owner {
            let node = client
                .send_command(
                    "DOM.describeNode",
                    Some(serde_json::json!({ "objectId": target_object, "depth": 0 })),
                    Some(session),
                )
                .await?;
            node.pointer("/node/backendNodeId").and_then(Value::as_i64) == Some(owner)
        } else {
            false
        };
        if !owns_receiver {
            return Err(intercepted_error(target, &node_description(receiver_node)));
        }
    }

    if frame_id == root_frame {
        return Ok(DropPoint::ViewportPixels(point));
    }

    let unknown_point =
        || format!("Cannot locate the saved drop point in the frame for '{target}'");
    let backend_node_id = frame_owner_backend_node_id(client, session, frame_id)
        .await
        .ok_or_else(unknown_point)?;
    let content = frame_content_quad(client, session, backend_node_id)
        .await?
        .ok_or_else(unknown_point)?;
    let (x, y) = frame_fraction(content, point).ok_or_else(unknown_point)?;
    Ok(DropPoint::FrameFraction { x, y })
}

/// Project between an iframe's normalized coordinates and its content quad.
struct FrameProjection {
    origin: ClickPoint,
    right: ClickPoint,
    bottom: ClickPoint,
    perspective_x: f64,
    perspective_y: f64,
}

impl FrameProjection {
    fn new([x0, y0, x1, y1, x2, y2, x3, y3]: [f64; 8]) -> Option<Self> {
        // Use coordinates relative to the top-left corner so the determinant
        // stays independent of the frame's distance from the document origin.
        let (x1, y1, x2, y2, x3, y3) = (x1 - x0, y1 - y0, x2 - x0, y2 - y0, x3 - x0, y3 - y0);
        let (dx1, dy1) = (x1 - x2, y1 - y2);
        let (dx2, dy2) = (x3 - x2, y3 - y2);
        let (dx3, dy3) = (x2 - x1 - x3, y2 - y1 - y3);
        let det = dx1 * dy2 - dx2 * dy1;
        if det == 0.0 {
            return None;
        }
        Some(Self {
            origin: ClickPoint { x: x0, y: y0 },
            right: ClickPoint { x: x1, y: y1 },
            bottom: ClickPoint { x: x3, y: y3 },
            perspective_x: (dx3 * dy2 - dx2 * dy3) / det,
            perspective_y: (dx1 * dy3 - dx3 * dy1) / det,
        })
    }

    fn project(&self, x: f64, y: f64) -> Option<ClickPoint> {
        let denominator = 1.0 + self.perspective_x * x + self.perspective_y * y;
        let x_weight = x * (1.0 + self.perspective_x);
        let y_weight = y * (1.0 + self.perspective_y);
        let point = ClickPoint {
            x: self.origin.x + (self.right.x * x_weight + self.bottom.x * y_weight) / denominator,
            y: self.origin.y + (self.right.y * x_weight + self.bottom.y * y_weight) / denominator,
        };
        (point.x.is_finite() && point.y.is_finite()).then_some(point)
    }

    fn fraction(&self, point: ClickPoint) -> Option<(f64, f64)> {
        let (px, py) = (point.x - self.origin.x, point.y - self.origin.y);
        let a = self.right.x + (self.right.x - px) * self.perspective_x;
        let b = self.bottom.x + (self.bottom.x - px) * self.perspective_y;
        let c = self.right.y + (self.right.y - py) * self.perspective_x;
        let d = self.bottom.y + (self.bottom.y - py) * self.perspective_y;
        let det = a * d - b * c;
        if det == 0.0 {
            return None;
        }
        let x = (px * d - b * py) / det;
        let y = (a * py - px * c) / det;
        ((0.0..1.0).contains(&x) && (0.0..1.0).contains(&y)).then_some((x, y))
    }
}

fn frame_fraction(content: [f64; 8], point: ClickPoint) -> Option<(f64, f64)> {
    FrameProjection::new(content)?.fraction(point)
}

/// Document coordinates of the dispatch session's viewport origin. Box geometry
/// and input events are viewport-relative, while `DOM.getNodeForLocation` takes
/// document coordinates, so a scrolled page differs by this offset.
async fn viewport_origin(client: &CdpClient, session: &str) -> Result<(f64, f64), String> {
    let metrics = client
        .send_command_no_params("Page.getLayoutMetrics", Some(session))
        .await
        .map_err(|error| format!("Cannot read the page viewport origin: {}", error))?;
    let viewport = metrics
        .get("visualViewport")
        .or_else(|| metrics.get("cssVisualViewport"));
    let x = viewport
        .and_then(|viewport| viewport.get("pageX"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let y = viewport
        .and_then(|viewport| viewport.get("pageY"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Ok((x, y))
}

async fn hit_test(
    client: &CdpClient,
    session: &str,
    point: ClickPoint,
    origin_x: f64,
    origin_y: f64,
    target: &str,
) -> Result<Receiver, String> {
    let refusal = |detail: &str| {
        format!(
            "Cannot confirm which element would receive a click at ({}, {}), so the click on '{}' was refused: {}",
            point.x, point.y, target, detail
        )
    };
    let hit = client
        .send_command(
            "DOM.getNodeForLocation",
            Some(serde_json::json!({
                "x": point.x as i64 + origin_x.round() as i64,
                "y": point.y as i64 + origin_y.round() as i64,
                "includeUserAgentShadowDOM": false,
                "ignorePointerEventsNone": false,
            })),
            Some(session),
        )
        .await
        .map_err(|error| refusal(&error.to_string()))?;
    let frame_id = hit
        .get("frameId")
        .and_then(Value::as_str)
        .ok_or_else(|| refusal("the browser named no frame"))?;
    let backend_node_id = hit
        .get("backendNodeId")
        .and_then(Value::as_i64)
        .ok_or_else(|| refusal("the browser named no node"))?;
    Ok(Receiver {
        backend_node_id,
        frame_id: frame_id.to_string(),
    })
}

/// Whether a press on the receiver drives the ref: the receiver is the ref, an
/// element inside it, or a label that activates it. The comparison runs in an
/// isolated world, so page script cannot redefine the tree accessors it reads.
async fn node_activates_ref(
    client: &CdpClient,
    session: &str,
    ref_frame: &str,
    receiver: &Receiver,
    backend_node_id: i64,
    relation_js: &str,
) -> Result<bool, String> {
    let context_id = isolated_context(client, session, ref_frame).await?;
    let Some(ref_object) = resolve_in_context(client, session, backend_node_id, context_id).await
    else {
        return Ok(false);
    };
    let Some(receiver_object) =
        resolve_in_context(client, session, receiver.backend_node_id, context_id).await
    else {
        return Ok(false);
    };
    let response = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": ref_object,
                "functionDeclaration": relation_js,
                "arguments": [{ "objectId": receiver_object }],
                "returnByValue": true,
            })),
            Some(session),
        )
        .await
        .map_err(|error| {
            format!(
                "Cannot compare the element with the one at the click point: {}",
                error
            )
        })?;
    Ok(response
        .get("result")
        .and_then(|result| result.get("value"))
        .and_then(Value::as_bool)
        .unwrap_or(false))
}

async fn isolated_context(
    client: &CdpClient,
    session: &str,
    frame_id: &str,
) -> Result<i64, String> {
    let world = client
        .send_command(
            "Page.createIsolatedWorld",
            Some(serde_json::json!({
                "frameId": frame_id,
                "worldName": "agent-browser-click",
                "grantUniveralAccess": false,
            })),
            Some(session),
        )
        .await
        .map_err(|error| format!("Cannot inspect the element's own frame: {}", error))?;
    world
        .get("executionContextId")
        .and_then(Value::as_i64)
        .ok_or_else(|| "Cannot inspect the element's own frame: no context".to_string())
}

async fn resolve_in_context(
    client: &CdpClient,
    session: &str,
    backend_node_id: i64,
    context_id: i64,
) -> Option<String> {
    let resolved = client
        .send_command(
            "DOM.resolveNode",
            Some(serde_json::json!({
                "backendNodeId": backend_node_id,
                "executionContextId": context_id,
            })),
            Some(session),
        )
        .await
        .ok()?;
    resolved
        .get("object")
        .and_then(|object| object.get("objectId"))
        .and_then(Value::as_str)
        .map(String::from)
}

const RELATION_JS: &str = r#"function(other) {
    if (!other) return false;
    if (other === this) return true;
    const up = (n) => n.parentNode || n.host || (n.getRootNode && n.getRootNode().host) || null;
    for (let n = other; n; n = up(n)) { if (n === this) return true; }
    const receiverLabel = other.closest ? other.closest('label') : null;
    if (receiverLabel && (receiverLabel.control === this || receiverLabel.contains(this))) return true;
    const refLabel = this.closest ? this.closest('label') : null;
    return Boolean(refLabel && refLabel.contains(other));
}"#;

const FORM_CONTROL_RELATION_JS: &str = r#"function(other) {
    if (!other) return false;
    if (other === this) return true;
    const INTERACTIVE = 'a[href], button, input, select, textarea, summary, [role="button"], [role="link"], [contenteditable]:not([contenteditable="false"])';
    const isInteractive = (n) => Boolean(n && n.nodeType === 1 && n.matches && n.matches(INTERACTIVE));
    const up = (n) => n.parentNode || n.host || (n.getRootNode && n.getRootNode().host) || null;
    // Allow non-interactive descendants of the target control itself (e.g. custom role="checkbox").
    for (let n = other; n; n = up(n)) {
        if (n === this) return true;
        if (isInteractive(n)) break;
    }
    // Allow an associated <label> only when no other interactive element sits
    // between the hit-test receiver and that label.
    const receiverLabel = other.closest ? other.closest('label') : null;
    if (!receiverLabel || receiverLabel.control !== this) return false;
    for (let n = other; n && n !== receiverLabel; n = up(n)) {
        if (n !== this && isInteractive(n)) return false;
    }
    return true;
}"#;

/// Whether the frame that would receive the press is the one the ref embeds.
/// Clicking an iframe element presses into the frame it owns, and a frame owned
/// by anything else is a different receiver.
async fn frame_owner_is(
    client: &CdpClient,
    session: &str,
    frame_id: &str,
    backend_node_id: i64,
) -> bool {
    frame_owner_backend_node_id(client, session, frame_id).await == Some(backend_node_id)
}

async fn frame_owner_backend_node_id(
    client: &CdpClient,
    session: &str,
    frame_id: &str,
) -> Option<i64> {
    client
        .send_command(
            "DOM.getFrameOwner",
            Some(serde_json::json!({ "frameId": frame_id })),
            Some(session),
        )
        .await
        .ok()
        .and_then(|owner| owner.get("backendNodeId").and_then(Value::as_i64))
}

/// Find the CDP session that contains the iframe owner element.
pub(super) async fn frame_owner_in_ancestor_session<'a>(
    client: &CdpClient,
    page_session: &'a str,
    child_session: &str,
    frame_id: &str,
    iframe_sessions: &'a HashMap<String, String>,
) -> Option<(&'a str, i64)> {
    for session in std::iter::once(page_session).chain(iframe_sessions.values().map(String::as_str))
    {
        if session != child_session {
            if let Some(owner) = frame_owner_backend_node_id(client, session, frame_id).await {
                return Some((session, owner));
            }
        }
    }
    None
}

/// Short browser-side description of the node that would take the press, for
/// the refusal message.
async fn describe_node(client: &CdpClient, session: &str, backend_node_id: i64) -> String {
    let Ok(described) = client
        .send_command(
            "DOM.describeNode",
            Some(serde_json::json!({ "backendNodeId": backend_node_id })),
            Some(session),
        )
        .await
    else {
        return "element".to_string();
    };
    node_description(&described["node"])
}

fn node_description(node: &Value) -> String {
    let name = node
        .get("localName")
        .and_then(Value::as_str)
        .unwrap_or("element");
    let attributes = node
        .get("attributes")
        .and_then(Value::as_array)
        .map(|values| values.as_slice())
        .unwrap_or(&[]);
    let mut description = name.to_string();
    match (attribute(attributes, "id"), attribute(attributes, "class")) {
        (Some(id), _) if !id.is_empty() => description.push_str(&format!("#{}", id)),
        (_, Some(classes)) => {
            for class in classes.split_whitespace().take(2) {
                description.push_str(&format!(".{}", class));
            }
        }
        _ => {}
    }
    description
}

fn attribute<'a>(attributes: &'a [Value], wanted: &str) -> Option<&'a str> {
    let mut index = 0;
    while index + 1 < attributes.len() {
        if attributes[index].as_str() == Some(wanted) {
            return attributes[index + 1].as_str();
        }
        index += 2;
    }
    None
}

async fn frame_tree(client: &CdpClient, session: &str) -> Result<Value, String> {
    client
        .send_command_no_params("Page.getFrameTree", Some(session))
        .await
        .map_err(|error| format!("Cannot read the page frame tree: {}", error))
}

fn root_frame_id(tree: &Value) -> Option<&str> {
    tree.get("frameTree")
        .and_then(|root| root.get("frame"))
        .and_then(|frame| frame.get("id"))
        .and_then(Value::as_str)
}

/// Whether `frame` is `ancestor` or sits inside it.
fn frame_subtree_contains(tree: &Value, ancestor: &str, frame: &str) -> bool {
    tree.get("frameTree")
        .and_then(|root| find_frame_node(root, ancestor))
        .is_some_and(|node| subtree_has_frame(node, frame))
}

fn find_frame_node<'a>(node: &'a Value, frame_id: &str) -> Option<&'a Value> {
    if frame_id_of(node) == Some(frame_id) {
        return Some(node);
    }
    child_frames(node).find_map(|child| find_frame_node(child, frame_id))
}

fn subtree_has_frame(node: &Value, frame_id: &str) -> bool {
    frame_id_of(node) == Some(frame_id)
        || child_frames(node).any(|child| subtree_has_frame(child, frame_id))
}

fn frame_id_of(node: &Value) -> Option<&str> {
    node.get("frame")
        .and_then(|frame| frame.get("id"))
        .and_then(Value::as_str)
}

fn child_frames(node: &Value) -> impl Iterator<Item = &Value> {
    node.get("childFrames")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: ClickPoint, expected: ClickPoint) {
        assert!(
            (actual.x - expected.x).abs() < 0.001 && (actual.y - expected.y).abs() < 0.001,
            "expected {expected:?}, got {actual:?}"
        );
    }

    #[test]
    fn test_frame_fraction_inverts_a_projected_content_quad() {
        for (perspective_x, perspective_y) in [(0.0, 0.0), (0.2, -0.15)] {
            let project = |x: f64, y: f64| {
                let scale = 1.0 + perspective_x * x + perspective_y * y;
                ClickPoint {
                    x: 202.0 + (320.0 * x - 42.0 * y) / scale,
                    y: 387.0 + (68.0 * x + 224.0 * y) / scale,
                }
            };
            let [tl, tr, br, bl] = [
                project(0.0, 0.0),
                project(1.0, 0.0),
                project(1.0, 1.0),
                project(0.0, 1.0),
            ];
            let content = [tl.x, tl.y, tr.x, tr.y, br.x, br.y, bl.x, bl.y];
            let (x, y) = frame_fraction(content, project(0.42, 0.68)).unwrap();
            close(ClickPoint { x, y }, ClickPoint { x: 0.42, y: 0.68 });
            assert_eq!(frame_fraction(content, project(-0.1, 0.5)), None);
        }
        assert_eq!(
            frame_fraction([0.0; 8], ClickPoint { x: 0.0, y: 0.0 }),
            None
        );
    }

    #[test]
    fn test_quad_center_follows_a_rotated_frame() {
        let square = [0.0, 0.0, 10.0, 0.0, 10.0, 10.0, 0.0, 10.0];
        close(quad_center(&square), ClickPoint { x: 5.0, y: 5.0 });
        let angle = std::f64::consts::FRAC_PI_6;
        let (sin, cos) = angle.sin_cos();
        let rotate = |x: f64, y: f64| (x * cos - y * sin + 100.0, x * sin + y * cos + 50.0);
        let rotated = [
            rotate(0.0, 0.0),
            rotate(10.0, 0.0),
            rotate(10.0, 10.0),
            rotate(0.0, 10.0),
        ];
        let quad = [
            rotated[0].0,
            rotated[0].1,
            rotated[1].0,
            rotated[1].1,
            rotated[2].0,
            rotated[2].1,
            rotated[3].0,
            rotated[3].1,
        ];
        let center = rotate(5.0, 5.0);
        close(
            quad_center(&quad),
            ClickPoint {
                x: center.0,
                y: center.1,
            },
        );
        assert!((quad_area(&quad) - 100.0).abs() < 0.001);
    }

    #[test]
    fn test_largest_quad_center_picks_the_biggest_line_box() {
        let short = [0.0, 0.0, 20.0, 0.0, 20.0, 10.0, 0.0, 10.0];
        let long = [0.0, 10.0, 200.0, 10.0, 200.0, 20.0, 0.0, 20.0];
        close(
            largest_quad_center([short, long].into_iter()).unwrap(),
            ClickPoint { x: 100.0, y: 15.0 },
        );
        assert_eq!(largest_quad_center(std::iter::empty()), None);
    }

    #[test]
    fn test_quad_rejects_values_that_are_not_four_corners() {
        assert_eq!(quad(&serde_json::json!([0, 0, 1, 1])), None);
        assert_eq!(quad(&serde_json::json!("0 0 1 1")), None);
        assert!(quad(&serde_json::json!([0, 0, 1, 0, 1, 1, 0, 1])).is_some());
    }

    #[test]
    fn test_frame_subtree_contains_accepts_a_nested_frame_only() {
        let tree = serde_json::json!({
            "frameTree": {
                "frame": { "id": "root" },
                "childFrames": [{
                    "frame": { "id": "outer" },
                    "childFrames": [{
                        "frame": { "id": "inner" },
                        "childFrames": [{ "frame": { "id": "deep" } }]
                    }]
                }, {
                    "frame": { "id": "sibling" }
                }]
            }
        });
        assert_eq!(root_frame_id(&tree), Some("root"));
        assert!(frame_subtree_contains(&tree, "outer", "outer"));
        assert!(frame_subtree_contains(&tree, "outer", "inner"));
        assert!(frame_subtree_contains(&tree, "outer", "deep"));
        assert!(!frame_subtree_contains(&tree, "outer", "sibling"));
        assert!(!frame_subtree_contains(&tree, "outer", "root"));
        assert!(!frame_subtree_contains(&tree, "missing", "root"));
    }
}
