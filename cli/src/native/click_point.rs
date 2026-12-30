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

use serde_json::Value;

use super::cdp::client::CdpClient;
use super::element::intercepted_error;

/// A point in the viewport of a CDP session, in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClickPoint {
    pub x: f64,
    pub y: f64,
}

/// The node and frame the browser says would receive a press at a point.
struct Receiver {
    backend_node_id: i64,
    frame_id: String,
}

/// How a receiver is judged to deliver the press to the element.
#[derive(Clone, Copy)]
pub(crate) enum Relation {
    /// The element, anything inside it, or a label that activates it.
    Element,
    /// Form controls: the control, a non-interactive descendant of it, or an
    /// associated label with no interactive element in between.
    FormControl,
}

impl Relation {
    /// The relation as a `function(receiver) { .. }` source for
    /// `Runtime.callFunctionOn`. Both relations first normalize a genuine
    /// pseudo-element to the element that generates it, and both report what
    /// accepted the press: `'self'` for the element's own subtree, `'label'`
    /// for a label that activates it, and `''` for anything else.
    fn source(self) -> String {
        let body = match self {
            Self::Element => ELEMENT_RELATION_BODY_JS,
            Self::FormControl => FORM_CONTROL_RELATION_BODY_JS,
        };
        format!("function(other) {{{PSEUDO_ELEMENT_RECEIVER_JS}{body}}}")
    }
}

/// What accepted a press as reaching the element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AcceptedBy {
    /// The element itself or something inside it.
    Element,
    /// A label that activates the element.
    Label,
}

/// Reads the relation script's verdict.
fn accepted_by(value: Option<&Value>) -> Option<AcceptedBy> {
    match value.and_then(Value::as_str) {
        Some("self") => Some(AcceptedBy::Element),
        Some("label") => Some(AcceptedBy::Label),
        _ => None,
    }
}

/// Place a ref's press point in the viewport of `dispatch_session` and confirm
/// the browser would deliver it to the ref. `measured` is the page-script point
/// inside the ref's own frame, used only when the browser reports no box for an
/// element in the session's root frame.
pub async fn place_in_dispatch_viewport(
    client: &CdpClient,
    dispatch_session: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    measured: &mut ClickPoint,
    target: &str,
) -> Result<bool, String> {
    place_in_dispatch_viewport_with_relation(
        client,
        dispatch_session,
        frame_id,
        backend_node_id,
        measured,
        target,
        Relation::Element,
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
) -> Result<bool, String> {
    place_in_dispatch_viewport_with_relation(
        client,
        dispatch_session,
        frame_id,
        backend_node_id,
        measured,
        target,
        Relation::FormControl,
    )
    .await
}

/// Same placement as [`place_form_control_in_dispatch_viewport`], for a press
/// that must land on `relation`'s element.
pub(crate) async fn place_with_relation(
    client: &CdpClient,
    dispatch_session: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    measured: &mut ClickPoint,
    target: &str,
    relation: Relation,
) -> Result<bool, String> {
    match relation {
        Relation::Element => {
            place_in_dispatch_viewport(
                client,
                dispatch_session,
                frame_id,
                backend_node_id,
                measured,
                target,
            )
            .await
        }
        Relation::FormControl => {
            place_form_control_in_dispatch_viewport(
                client,
                dispatch_session,
                frame_id,
                backend_node_id,
                measured,
                target,
            )
            .await
        }
    }
}

/// Place a press on the geometry of a hidden control's associated label. The
/// label supplies only the point: the browser must still deliver the press to
/// `backend_node_id` through the label association, checked with the strict
/// form relation, or the press is refused.
pub async fn place_label_in_dispatch_viewport(
    client: &CdpClient,
    dispatch_session: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    label_backend_node_id: i64,
    target: &str,
) -> Result<ClickPoint, String> {
    let tree = frame_tree(client, dispatch_session).await?;
    let root_frame = root_frame_id(&tree)
        .ok_or_else(|| "Cannot read the page frame tree: it names no root frame".to_string())?
        .to_string();
    let ref_frame = frame_id.unwrap_or(&root_frame);
    let mut points = label_quad_centers(client, dispatch_session, label_backend_node_id).await?;
    if points.is_empty() {
        return Err(format!(
            "Element '{}' cannot be clicked safely: its associated label has no box the browser could press.",
            target
        ));
    }
    let (origin_x, origin_y) = viewport_origin(client, dispatch_session).await?;
    let mut refusal = None;
    for point in points.drain(..) {
        let receiver = hit_test(
            client,
            dispatch_session,
            &root_frame,
            point,
            origin_x,
            origin_y,
            target,
        )
        .await?;
        match confirm_receiver(
            client,
            dispatch_session,
            &tree,
            ref_frame,
            &receiver,
            point,
            backend_node_id,
            target,
            Relation::FormControl,
        )
        .await
        {
            Ok(_) => return Ok(point),
            Err(error) => refusal = Some(error),
        }
    }
    Err(refusal.unwrap_or_else(|| {
        format!(
            "Element '{}' cannot be clicked safely: no point on its associated label would reach it.",
            target
        )
    }))
}

async fn place_in_dispatch_viewport_with_relation(
    client: &CdpClient,
    dispatch_session: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    measured: &mut ClickPoint,
    target: &str,
    relation: Relation,
) -> Result<bool, String> {
    let tree = frame_tree(client, dispatch_session).await?;
    let root_frame = root_frame_id(&tree)
        .ok_or_else(|| "Cannot read the page frame tree: it names no root frame".to_string())?
        .to_string();
    let ref_frame = frame_id.unwrap_or(&root_frame);
    let point = dispatch_point(
        client,
        dispatch_session,
        backend_node_id,
        *measured,
        ref_frame == root_frame,
        target,
    )
    .await?;
    let (origin_x, origin_y) = viewport_origin(client, dispatch_session).await?;
    let receiver = hit_test(
        client,
        dispatch_session,
        &root_frame,
        point,
        origin_x,
        origin_y,
        target,
    )
    .await?;
    let through_label = confirm_receiver(
        client,
        dispatch_session,
        &tree,
        ref_frame,
        &receiver,
        point,
        backend_node_id,
        target,
        relation,
    )
    .await?;
    *measured = point;
    Ok(through_label)
}

/// Whether the browser would deliver a press at `point` to `backend_node_id`,
/// either directly or through an element `relation` accepts (a label that
/// activates it, a frame it embeds). The bool says the press landed on an
/// associated label, which activates the element by itself.
#[allow(clippy::too_many_arguments)]
async fn confirm_receiver(
    client: &CdpClient,
    session: &str,
    tree: &Value,
    ref_frame: &str,
    receiver: &Receiver,
    point: ClickPoint,
    backend_node_id: i64,
    target: &str,
    relation: Relation,
) -> Result<bool, String> {
    if receiver.backend_node_id == backend_node_id {
        return Ok(false);
    }
    if receiver.frame_id == ref_frame {
        if let Some(accepted) = node_activates_ref(
            client,
            session,
            ref_frame,
            receiver,
            backend_node_id,
            relation,
        )
        .await?
        {
            return Ok(matches!(accepted, AcceptedBy::Label));
        }
        let covering = describe_node(client, session, receiver.backend_node_id).await;
        return Err(intercepted_error(target, &covering));
    }
    if !frame_subtree_contains(tree, ref_frame, &receiver.frame_id) {
        let covering = describe_node(client, session, receiver.backend_node_id).await;
        return Err(format!(
            "Element '{}' is covered by <{}> and cannot be clicked safely: a click at ({}, {}) would land outside its frame, so the input could reach a different element. Open the frame's own URL to interact with it.",
            target, covering, point.x, point.y
        ));
    }
    if frame_owner_is(client, session, &receiver.frame_id, backend_node_id).await {
        return Ok(false);
    }
    Err(format!(
        "Element '{}' cannot be clicked safely: a click at ({}, {}) would land in a frame inside it that the element does not embed, so the input could reach a different element. Open that frame's own URL to interact with it.",
        target, point.x, point.y
    ))
}

/// The point to press in the dispatch viewport: the center of the element's
/// largest content quad, so a press reaches the element rather than a box the
/// page script computed. An element in the session's root frame keeps its
/// page-script point when the browser reports no box, since that point is
/// already in the dispatch viewport.
async fn dispatch_point(
    client: &CdpClient,
    dispatch_session: &str,
    backend_node_id: i64,
    measured: ClickPoint,
    in_root_frame: bool,
    target: &str,
) -> Result<ClickPoint, String> {
    if let Some(center) = content_quad_center(client, dispatch_session, backend_node_id).await? {
        return Ok(whole_pixels(center));
    }
    if in_root_frame {
        return Ok(whole_pixels(measured));
    }
    Err(format!(
        "Element '{}' cannot be clicked safely: the browser reports no box for it, so its position inside the frame is unknown. Open the frame's own URL to interact with it.",
        target
    ))
}

/// Center of the largest of the element's content quads, in CSS pixels of
/// `session`'s root viewport. A browser reports one quad per line box, so the
/// largest is the piece a press is most likely to reach.
async fn content_quad_center(
    client: &CdpClient,
    session: &str,
    backend_node_id: i64,
) -> Result<Option<ClickPoint>, String> {
    let response = client
        .send_command(
            "DOM.getContentQuads",
            Some(serde_json::json!({ "backendNodeId": backend_node_id })),
            Some(session),
        )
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

/// Centers of the label's content quads in `session`'s root viewport, largest
/// first. The label supplies geometry only; whether a press there reaches the
/// control is decided by the strict form relation.
async fn label_quad_centers(
    client: &CdpClient,
    session: &str,
    backend_node_id: i64,
) -> Result<Vec<ClickPoint>, String> {
    let response = client
        .send_command(
            "DOM.getContentQuads",
            Some(serde_json::json!({ "backendNodeId": backend_node_id })),
            Some(session),
        )
        .await
        .map_err(|error| format!("Cannot read where the element sits in the page: {}", error))?;
    Ok(ordered_quad_centers(
        response
            .get("quads")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(quad),
    ))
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

/// The node and frame the browser says would receive a press at `point`.
/// A browser that does not implement `DOM.getNodeForLocation` (Lightpanda) is
/// asked through the page's own hit test instead; any other failure refuses
/// the press.
async fn hit_test(
    client: &CdpClient,
    session: &str,
    root_frame: &str,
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
    let hit = match client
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
    {
        Ok(hit) => hit,
        Err(error) if is_missing_node_for_location(&error) => {
            return page_hit_test(client, session, root_frame, point)
                .await
                .map_err(|detail| refusal(&detail));
        }
        Err(error) => return Err(refusal(&error)),
    };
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

/// Whether `DOM.getNodeForLocation` failed because the browser does not
/// implement it, as opposed to failing for this point. Only the whole error
/// that `send_command` returns for an unknown method matches.
fn is_missing_node_for_location(error: &str) -> bool {
    matches!(
        error.strip_prefix("CDP error (DOM.getNodeForLocation): "),
        Some("'DOM.getNodeForLocation' wasn't found" | "Method not found")
    )
}

/// The receiver of a press at `point`, named by `document.elementFromPoint`
/// in an isolated world of the session's root frame, so page script cannot
/// redefine it. It takes the same viewport coordinates as the press. It cannot
/// see into a child frame: a point over a frame names the frame's owner in the
/// root frame, so a ref inside a child frame is refused, never pressed
/// unconfirmed.
async fn page_hit_test(
    client: &CdpClient,
    session: &str,
    root_frame: &str,
    point: ClickPoint,
) -> Result<Receiver, String> {
    let context_id = isolated_context(client, session, root_frame).await?;
    let hit = client
        .send_command(
            "Runtime.evaluate",
            Some(serde_json::json!({
                "expression": format!("document.elementFromPoint({}, {})", point.x, point.y),
                "contextId": context_id,
                "returnByValue": false,
            })),
            Some(session),
        )
        .await?;
    let Some(object_id) = hit
        .pointer("/result/objectId")
        .and_then(Value::as_str)
        .map(String::from)
    else {
        return Err("the page names no element at that point".to_string());
    };
    let described = client
        .send_command(
            "DOM.describeNode",
            Some(serde_json::json!({ "objectId": object_id, "depth": 0 })),
            Some(session),
        )
        .await;
    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(serde_json::json!({ "objectId": object_id })),
            Some(session),
        )
        .await;
    let backend_node_id = described?
        .pointer("/node/backendNodeId")
        .and_then(Value::as_i64)
        .ok_or_else(|| "the page named no node".to_string())?;
    Ok(Receiver {
        backend_node_id,
        frame_id: root_frame.to_string(),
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
    relation: Relation,
) -> Result<Option<AcceptedBy>, String> {
    let context_id = isolated_context(client, session, ref_frame).await?;
    let Some(ref_object) = resolve_in_context(client, session, backend_node_id, context_id).await
    else {
        return Ok(None);
    };
    let Some(receiver_object) =
        resolve_in_context(client, session, receiver.backend_node_id, context_id).await
    else {
        return Ok(None);
    };
    let response = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": ref_object,
                "functionDeclaration": relation.source(),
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
    Ok(accepted_by(
        response
            .get("result")
            .and_then(|result| result.get("value")),
    ))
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

/// Normalizes a hit-test receiver to a DOM element. A genuine
/// `CSSPseudoElement` (::before/::after) stands for the element that generates
/// it; an owner that is not a real `Element`, or any other non-node object,
/// fails closed so a press is refused rather than accepted on the pseudo-element.
const PSEUDO_ELEMENT_RECEIVER_JS: &str = r#"
    const receiverOf = (receiver) => {
        if (!receiver) return null;
        if (typeof CSSPseudoElement !== 'undefined' && receiver instanceof CSSPseudoElement) {
            const element = receiver.element;
            return typeof Element !== 'undefined' && element instanceof Element ? element : null;
        }
        return receiver.nodeType === 1 ? receiver : null;
    };
"#;

const ELEMENT_RELATION_BODY_JS: &str = r#"
    const receiver = receiverOf(other);
    if (!receiver) return '';
    if (receiver === this) return 'self';
    const up = (n) => n.parentNode || n.host || (n.getRootNode && n.getRootNode().host) || null;
    for (let n = receiver; n; n = up(n)) { if (n === this) return 'self'; }
    const receiverLabel = receiver.closest ? receiver.closest('label') : null;
    if (receiverLabel && (receiverLabel.control === this || receiverLabel.contains(this))) return 'label';
    const refLabel = this.closest ? this.closest('label') : null;
    return refLabel && refLabel.contains(receiver) ? 'label' : '';
"#;

const FORM_CONTROL_RELATION_BODY_JS: &str = r#"
    const receiver = receiverOf(other);
    if (!receiver) return '';
    if (receiver === this) return 'self';
    const INTERACTIVE = 'a[href], button, input, select, textarea, summary, video[controls], audio[controls], [role="button"], [role="link"], [contenteditable]:not([contenteditable="false"])';
    const isInteractive = (n) => Boolean(n && n.nodeType === 1 && n.matches && n.matches(INTERACTIVE));
    const up = (n) => n.parentNode || n.host || (n.getRootNode && n.getRootNode().host) || null;
    // Allow non-interactive descendants of the target control itself (e.g. custom role="checkbox").
    for (let n = receiver; n; n = up(n)) {
        if (n === this) return 'self';
        if (isInteractive(n)) break;
    }
    // Allow an associated <label> only when no other interactive element sits
    // between the hit-test receiver and that label.
    const receiverLabel = receiver.closest ? receiver.closest('label') : null;
    if (!receiverLabel || receiverLabel.control !== this) return '';
    for (let n = receiver; n && n !== receiverLabel; n = up(n)) {
        if (n !== this && isInteractive(n)) return '';
    }
    return 'label';
"#;

/// Centers of an element's content quads, largest first, rounded to whole
/// pixels and deduplicated: the points a press on it can try.
fn ordered_quad_centers(quads: impl Iterator<Item = [f64; 8]>) -> Vec<ClickPoint> {
    let mut quads = quads.collect::<Vec<_>>();
    quads.sort_by(|left, right| quad_area(right).total_cmp(&quad_area(left)));
    let mut points: Vec<ClickPoint> = Vec::new();
    for quad in quads {
        let point = whole_pixels(quad_center(&quad));
        if !points.contains(&point) {
            points.push(point);
        }
    }
    points
}

/// Whether the frame that would receive the press is the one the ref embeds.
/// Clicking an iframe element presses into the frame it owns, and a frame owned
/// by anything else is a different receiver.
async fn frame_owner_is(
    client: &CdpClient,
    session: &str,
    frame_id: &str,
    backend_node_id: i64,
) -> bool {
    client
        .send_command(
            "DOM.getFrameOwner",
            Some(serde_json::json!({ "frameId": frame_id })),
            Some(session),
        )
        .await
        .ok()
        .and_then(|owner| owner.get("backendNodeId").and_then(Value::as_i64))
        == Some(backend_node_id)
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
    let node = described.get("node");
    let name = node
        .and_then(|node| node.get("localName"))
        .and_then(Value::as_str)
        .unwrap_or("element");
    let attributes = node
        .and_then(|node| node.get("attributes"))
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

    // -----------------------------------------------------------------------
    // Campaign: click resolution
    // -----------------------------------------------------------------------

    #[test]
    fn campaign_pseudo_element_receiver_normalized_on_both_relations() {
        for relation in [Relation::Element, Relation::FormControl] {
            let js = relation.source();
            assert!(js.starts_with("function(other) {"));
            assert_eq!(
                js.matches("instanceof CSSPseudoElement").count(),
                1,
                "one guard per relation"
            );
            assert!(js.contains("const element = receiver.element;"));
            assert!(
                js.contains(
                    "return typeof Element !== 'undefined' && element instanceof Element ? element : null;"
                ),
                "a pseudo-element with no branded Element owner fails closed"
            );
            assert!(
                js.contains("return receiver.nodeType === 1 ? receiver : null;"),
                "a non-node receiver is never accepted"
            );
            let guard = js.find("receiverOf(other)").unwrap();
            assert!(guard < js.find("if (receiver === this) return 'self';").unwrap());
            assert!(!js.contains("other === this"));
            assert!(!js.contains("other.closest"));
            // The verdict says whether a label activated the element, so a
            // press delivered to a label is known not to be a missed press.
            assert!(js.contains("return 'self';"));
            assert!(js.contains("return 'label';"));
            assert!(js.contains("return '';"));
        }
    }

    #[test]
    fn campaign_relation_verdicts_map_to_delivery() {
        let verdict = |text: &str| Value::String(text.to_string());
        assert_eq!(
            accepted_by(Some(&verdict("self"))),
            Some(AcceptedBy::Element)
        );
        assert_eq!(
            accepted_by(Some(&verdict("label"))),
            Some(AcceptedBy::Label)
        );
        assert_eq!(accepted_by(Some(&verdict(""))), None);
        assert_eq!(accepted_by(Some(&verdict("true"))), None);
        assert_eq!(accepted_by(Some(&Value::Bool(true))), None);
        assert_eq!(accepted_by(None), None);
    }

    #[test]
    fn campaign_label_quad_centers_try_largest_first_and_dedupe() {
        let small = [0.0, 0.0, 2.0, 0.0, 2.0, 2.0, 0.0, 2.0];
        let large = [10.0, 10.0, 30.0, 10.0, 30.0, 20.0, 10.0, 20.0];
        assert_eq!(
            ordered_quad_centers([small, large, large].into_iter()),
            vec![
                ClickPoint { x: 20.0, y: 15.0 },
                ClickPoint { x: 1.0, y: 1.0 }
            ]
        );
        assert!(ordered_quad_centers(std::iter::empty()).is_empty());
    }

    #[test]
    fn missing_node_for_location_matches_only_an_unknown_method() {
        assert!(is_missing_node_for_location(
            "CDP error (DOM.getNodeForLocation): 'DOM.getNodeForLocation' wasn't found"
        ));
        assert!(is_missing_node_for_location(
            "CDP error (DOM.getNodeForLocation): Method not found"
        ));
        for error in [
            "CDP error (DOM.getNodeForLocation): No node found at given location",
            "CDP command timed out: DOM.getNodeForLocation",
            "CDP error (DOM.getNodeForLocation): Target closed: CDP session S1 detached",
            "CDP error (DOM.getContentQuads): 'DOM.getNodeForLocation' wasn't found",
            "'DOM.getNodeForLocation' wasn't found",
        ] {
            assert!(!is_missing_node_for_location(error), "{error}");
        }
    }

    /// A CDP endpoint shaped like Lightpanda for a click on node 42 in the root
    /// frame. `node_for_location` answers `DOM.getNodeForLocation`, and
    /// `page_hit` is the node `document.elementFromPoint` names. The relation
    /// script accepts nothing, so only a hit on node 42 itself passes.
    async fn hit_test_server(
        node_for_location: Value,
        page_hit: i64,
    ) -> (crate::native::test_wire::MockServer, CdpClient) {
        use serde_json::json;
        let server = crate::native::test_wire::spawn_ws(move |message: Value| {
            let id = message.get("id").cloned()?;
            let method = message["method"].as_str().unwrap_or_default();
            let reply = match method {
                "DOM.getNodeForLocation" => {
                    let mut reply = node_for_location.clone();
                    reply["id"] = id;
                    return Some(reply);
                }
                "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "FRAME-ROOT" } } }),
                "DOM.getContentQuads" => json!({ "quads": [[0, 20, 38, 20, 38, 40, 0, 40]] }),
                "Page.getLayoutMetrics" => json!({ "visualViewport": { "pageX": 0, "pageY": 0 } }),
                "Page.createIsolatedWorld" => json!({ "executionContextId": 7 }),
                "Runtime.evaluate" => json!({ "result": { "type": "object", "objectId": "HIT" } }),
                "DOM.describeNode" => {
                    json!({ "node": { "backendNodeId": page_hit, "localName": "div" } })
                }
                "DOM.resolveNode" => json!({ "object": { "type": "object", "objectId": "NODE" } }),
                "Runtime.callFunctionOn" => json!({ "result": { "type": "string", "value": "" } }),
                _ => json!({}),
            };
            Some(json!({ "id": id, "result": reply }))
        })
        .await;
        let client = CdpClient::connect(&format!(
            "ws://127.0.0.1:{}/devtools/browser/mock",
            server.port
        ))
        .await
        .unwrap();
        (server, client)
    }

    fn sent(server: &crate::native::test_wire::MockServer, method: &str) -> Vec<Value> {
        server
            .messages()
            .into_iter()
            .filter(|message| message["method"] == method)
            .collect()
    }

    fn missing_method() -> Value {
        serde_json::json!({
            "error": { "code": -32601, "message": "'DOM.getNodeForLocation' wasn't found" }
        })
    }

    #[tokio::test]
    async fn a_browser_without_node_for_location_confirms_the_press_in_the_page() {
        let (server, client) = hit_test_server(missing_method(), 42).await;
        let mut point = ClickPoint { x: 1.0, y: 1.0 };
        let through_label = place_in_dispatch_viewport(&client, "S1", None, 42, &mut point, "@e1")
            .await
            .expect("the page's own hit test names the ref");
        assert!(!through_label);
        assert_eq!(point, ClickPoint { x: 19.0, y: 30.0 });
        let evaluated = sent(&server, "Runtime.evaluate");
        assert_eq!(evaluated.len(), 1, "{evaluated:?}");
        assert_eq!(
            evaluated[0]["params"]["expression"],
            "document.elementFromPoint(19, 30)"
        );
        assert_eq!(evaluated[0]["params"]["contextId"], 7);
        assert_eq!(sent(&server, "Runtime.releaseObject").len(), 1);
    }

    #[tokio::test]
    async fn a_browser_without_node_for_location_still_refuses_a_covered_press() {
        let (_server, client) = hit_test_server(missing_method(), 9).await;
        let mut point = ClickPoint { x: 1.0, y: 1.0 };
        let error = place_in_dispatch_viewport(&client, "S1", None, 42, &mut point, "@e1")
            .await
            .expect_err("a press the page hit test names another node for is refused");
        assert!(error.contains("is covered by <div>"), "{error}");
    }

    #[tokio::test]
    async fn a_failed_node_for_location_refuses_the_press_without_a_page_hit_test() {
        let failure = serde_json::json!({
            "error": { "code": -32000, "message": "No node found at given location" }
        });
        let (server, client) = hit_test_server(failure, 42).await;
        let mut point = ClickPoint { x: 1.0, y: 1.0 };
        let error = place_in_dispatch_viewport(&client, "S1", None, 42, &mut point, "@e1")
            .await
            .expect_err("a hit test that fails for this point refuses the press");
        assert!(
            error.starts_with("Cannot confirm which element would receive a click at (19, 30)"),
            "{error}"
        );
        assert!(sent(&server, "Runtime.evaluate").is_empty());
    }
}
