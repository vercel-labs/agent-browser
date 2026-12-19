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
//! frame the ref embeds. An overlay link to the destination the ref itself links
//! to opens the same page, so a plain left click is placed on the overlay. A
//! native checkbox or radio covered by its own non-interactive drawn face cannot
//! be reached by any pointer press, so the caller focuses it and activates it
//! with a Space key press instead, as long as no press handler on the pointer
//! path would run page code for a different event. A receiver elsewhere,
//! including an unrelated frame nested inside the ref's frame, refuses the press.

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
    /// The element, anything inside it, a link to the same destination, or a
    /// label that activates it.
    Element,
    /// Form controls: the control, a non-interactive descendant of it, an
    /// associated label with no interactive element in between, or the
    /// control's own non-interactive drawn face.
    FormControl,
}

impl Relation {
    /// The relation as a `function(receiver, allowOverlay) { .. }` source for
    /// `Runtime.callFunctionOn`. Both relations first normalize a genuine
    /// pseudo-element to the element that generates it, and both report what
    /// accepted the press: `'self'` for the element's own subtree, the covering
    /// link itself for another link to the same destination (only when the
    /// caller allows it), `'label'` for a label that activates it, `'keyboard'`
    /// for a control whose own drawn face covers the point, and `''` for
    /// anything else.
    fn source(self) -> String {
        let body = match self {
            Self::Element => ELEMENT_RELATION_BODY_JS,
            Self::FormControl => FORM_CONTROL_RELATION_BODY_JS,
        };
        format!(
            "function(other, allowOverlay) {{{PSEUDO_ELEMENT_RECEIVER_JS}{RELATION_HELPERS_JS}{SAME_DESTINATION_JS}{OVERLAY_REACHES_JS}{DRAWN_FACE_JS}{body}}}"
        )
    }
}

/// How a placed press reaches the element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// A pointer press at the placed point lands on the element or inside it.
    Pointer,
    /// A pointer press lands on a label that activates the element by itself.
    Label,
    /// The point is covered by the control's own non-interactive drawn face, so
    /// no pointer press can reach the element. The caller focuses the control
    /// and presses Space, the way a person's keyboard does.
    Keyboard,
}

/// A placed press: how it reaches the element, and which element covers the
/// point when only the keyboard can.
#[derive(Clone, Debug)]
pub(crate) struct PlacedPress {
    pub delivery: Delivery,
    pub cover: Option<String>,
}

impl PlacedPress {
    fn plain(delivery: Delivery) -> Self {
        Self {
            delivery,
            cover: None,
        }
    }
}

/// Reads the relation script's verdict.
fn delivery_of(value: Option<&Value>) -> Option<Delivery> {
    match value.and_then(Value::as_str) {
        Some("self") => Some(Delivery::Pointer),
        Some("label") => Some(Delivery::Label),
        Some("keyboard") => Some(Delivery::Keyboard),
        _ => None,
    }
}

/// Place a ref's press point in the viewport of `dispatch_session` and confirm
/// how the browser would deliver it: `measured` is the page-script point inside
/// the ref's own frame, used only when the browser reports no box for an element
/// in the session's root frame. `allow_overlay` accepts an overlay link to the
/// ref's own destination, which only a plain left click may do.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn place_with_relation(
    client: &CdpClient,
    dispatch_session: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    measured: &mut ClickPoint,
    target: &str,
    relation: Relation,
    allow_overlay: bool,
) -> Result<PlacedPress, String> {
    place_in_dispatch_viewport_with_relation(
        client,
        dispatch_session,
        frame_id,
        backend_node_id,
        measured,
        target,
        relation,
        allow_overlay,
    )
    .await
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
        let receiver =
            hit_test(client, dispatch_session, point, origin_x, origin_y, target).await?;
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
            false,
        )
        .await
        {
            // A label press must reach the control through the label; a face
            // that hides the control is no label.
            Ok(placed) if matches!(placed.delivery, Delivery::Pointer | Delivery::Label) => {
                return Ok(point)
            }
            Ok(_) => {
                refusal = Some(format!(
                    "Element '{}' cannot be clicked safely: no point on its associated label would reach it.",
                    target
                ))
            }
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

#[allow(clippy::too_many_arguments)]
async fn place_in_dispatch_viewport_with_relation(
    client: &CdpClient,
    dispatch_session: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    measured: &mut ClickPoint,
    target: &str,
    relation: Relation,
    allow_overlay: bool,
) -> Result<PlacedPress, String> {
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
    let receiver = hit_test(client, dispatch_session, point, origin_x, origin_y, target).await?;
    // Placement never changes the page: a keyboard activation focuses the
    // control in the caller, right before the key press it belongs to.
    let placed = confirm_receiver(
        client,
        dispatch_session,
        &tree,
        ref_frame,
        &receiver,
        point,
        backend_node_id,
        target,
        relation,
        allow_overlay,
    )
    .await?;
    *measured = point;
    Ok(placed)
}

/// Whether the browser would deliver a press at `point` to `backend_node_id`,
/// either directly or through an element `relation` accepts (a label that
/// activates it, a frame it embeds). The delivery says whether a pointer press
/// reaches the element, activates it through a label, or cannot reach it at all
/// because its own drawn face covers the point.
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
    allow_overlay: bool,
) -> Result<PlacedPress, String> {
    if receiver.backend_node_id == backend_node_id {
        return Ok(PlacedPress::plain(Delivery::Pointer));
    }
    if receiver.frame_id == ref_frame {
        if let Some(delivery) = node_activates_ref(
            client,
            session,
            ref_frame,
            receiver,
            backend_node_id,
            target,
            relation,
            allow_overlay,
        )
        .await?
        {
            let cover = match delivery {
                // Name the face that hides the control, so a caller that cannot
                // press a key can say what covers the point.
                Delivery::Keyboard => {
                    Some(describe_node(client, session, receiver.backend_node_id).await)
                }
                Delivery::Pointer | Delivery::Label => None,
            };
            return Ok(PlacedPress { delivery, cover });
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
        return Ok(PlacedPress::plain(Delivery::Pointer));
    }
    Err(format!(
        "Element '{}' cannot be clicked safely: a click at ({}, {}) would land in a frame inside it that the element does not embed, so the input could reach a different element. Open that frame's own URL to interact with it.",
        target, point.x, point.y
    ))
}

/// Focuses the element a keyboard activation goes to. `DOM.focus` reaches the
/// element by node id, so a page that moved it during measurement cannot swap in
/// another node. Only a caller that is about to press a key focuses anything;
/// placement itself never changes the page.
pub(crate) async fn focus_node(
    client: &CdpClient,
    session: &str,
    backend_node_id: i64,
    target: &str,
) -> Result<(), String> {
    client
        .send_command(
            "DOM.focus",
            Some(serde_json::json!({ "backendNodeId": backend_node_id })),
            Some(session),
        )
        .await
        .map(|_| ())
        .map_err(|error| {
            format!(
                "Element '{}' cannot be activated safely: its own drawn face covers the click point and the element could not be focused for a key press: {}",
                target, error
            )
        })
}

/// Whether the element a key press would reach is still the one the press is
/// meant for: it is the active element of its own root, and every shadow host up
/// to the document is active in its own root. Focus can be moved by an inline
/// handler, an autofocus, or a trap, and a Space press would then toggle or
/// activate whatever took it. The check runs in the isolated world, so page
/// script cannot answer for the tree accessors.
const ACTIVE_CLAIM_JS: &str = r#"function() {
    let node = this;
    let root = node.getRootNode ? node.getRootNode() : null;
    if (!root || root.activeElement !== node) return false;
    while (root && root.host) {
        node = root.host;
        root = node.getRootNode ? node.getRootNode() : null;
        if (!root || root.activeElement !== node) return false;
    }
    return Boolean(node.ownerDocument) && root === node.ownerDocument;
}"#;

/// Confirms, immediately before a key press, that `backend_node_id` is the
/// element the press will reach. `frame_id` is the element's own frame, or the
/// session's root frame when it has none.
pub(crate) async fn confirm_focus(
    client: &CdpClient,
    session: &str,
    frame_id: Option<&str>,
    backend_node_id: i64,
    target: &str,
) -> Result<(), String> {
    let frame = match frame_id {
        Some(frame) => frame.to_string(),
        None => {
            let tree = frame_tree(client, session).await?;
            root_frame_id(&tree)
                .ok_or_else(|| {
                    "Cannot read the page frame tree: it names no root frame".to_string()
                })?
                .to_string()
        }
    };
    let refusal = format!(
        "Element '{}' cannot be activated safely: its own drawn face covers the click point, but the keyboard focus is not on it any more, so a key press could reach a different control.",
        target
    );
    let context_id = isolated_context(client, session, &frame).await?;
    let Some(object) = resolve_in_context(client, session, backend_node_id, context_id).await
    else {
        return Err(refusal);
    };
    let response = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": object,
                "functionDeclaration": ACTIVE_CLAIM_JS,
                "returnByValue": true,
            })),
            Some(session),
        )
        .await
        .map_err(|error| {
            format!(
                "Element '{}' cannot be activated safely: the keyboard focus could not be confirmed: {}",
                target, error
            )
        })?;
    if response.pointer("/result/value").and_then(Value::as_bool) != Some(true) {
        return Err(refusal);
    }
    Ok(())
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

/// Whether a press on the receiver drives the ref, and how: the receiver is the
/// ref, an element inside it, another link to the same destination, a label that
/// activates it, or the ref's own non-interactive drawn face. The comparison
/// runs in an isolated world, so page script cannot redefine the tree accessors
/// it reads. An accepted covering link, and a drawn face that would be reached
/// with a key press, are then checked for press handlers on the whole path the
/// press bubbles along before it is called equivalent.
#[allow(clippy::too_many_arguments)]
async fn node_activates_ref(
    client: &CdpClient,
    session: &str,
    ref_frame: &str,
    receiver: &Receiver,
    backend_node_id: i64,
    target: &str,
    relation: Relation,
    allow_overlay: bool,
) -> Result<Option<Delivery>, String> {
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
                "arguments": [
                    { "objectId": receiver_object.clone() },
                    { "value": allow_overlay },
                ],
                // The relation answers with a verdict string, or with the
                // covering link itself when it accepts that link, so the
                // listener check below inspects the node the comparator
                // validated in this same call.
                "returnByValue": false,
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
    if let Some(overlay_object) = response
        .pointer("/result/objectId")
        .and_then(Value::as_str)
        .map(String::from)
    {
        // A listener added with `addEventListener` makes the press run page code
        // that the comparator's inline attribute check cannot see, so both paths
        // are inspected. The press now lands on the hit-tested node inside the
        // overlay and bubbles through the overlay and its ancestors; the press
        // the agent asked for would have started on the covered link and bubbled
        // through that link's own ancestors. A handler anywhere on either path
        // runs on one press and not on the other, so both must be passive.
        let handlers =
            press_handlers_on_both_paths(client, session, &receiver_object, &ref_object).await;
        release_object(client, session, &overlay_object).await;
        return match handlers {
            // The covering link opens the same page and runs nothing of its own,
            // and the covered link would have run nothing either.
            PressHandlers::None => Ok(Some(Delivery::Pointer)),
            // A handler runs on one of the two presses, so they are not the same
            // press.
            PressHandlers::Present => Ok(None),
            // Without both listener lists the two presses cannot be shown
            // equivalent.
            PressHandlers::Unknown => Err(format!(
                "Cannot confirm that the link covering '{}' at the click point opens the same page without running a press handler of its own, so the click was refused: the browser did not report the event listeners of the press.",
                target
            )),
        };
    }
    let delivery = delivery_of(
        response
            .get("result")
            .and_then(|result| result.get("value")),
    );
    if delivery == Some(Delivery::Keyboard) {
        // A Space activation dispatches no mousedown, mouseup, pointerdown or
        // pointerup, and the click it bubbles targets the control rather than
        // the face. So the face only stands in for the press when nothing on
        // the pointer path runs page code: the face's own node and every
        // ancestor above it, from the container that holds both it and the
        // control up to the document, where a delegated click handler would see
        // the control instead of the face.
        return Ok(
            (press_handlers_along_chain(client, session, &receiver_object).await
                == PressHandlers::None)
                .then_some(Delivery::Keyboard),
        );
    }
    Ok(delivery)
}

/// What the browser reported about the press handlers of a node, or of every
/// node on a press path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PressHandlers {
    /// The browser returned a complete listener list with no press handler.
    None,
    /// A listener would run on a press, so the node is not a passive cover.
    Present,
    /// The browser could not report the listeners, or its answer was malformed.
    Unknown,
}

/// The listener types that would run page code on a pointer press: the press
/// itself, and its release, which runs a handler added for `mouseup` or
/// `pointerup` on the pressed element or anywhere above it.
const PRESS_EVENTS: [&str; 5] = ["click", "mousedown", "pointerdown", "mouseup", "pointerup"];

/// The most ancestors one press inspects. A path deeper than this cannot have
/// every step verified, so the caller refuses instead of assuming the rest of
/// the path is passive.
const MAX_PRESS_CHAIN: usize = 512;

/// The path a press bubbles along: the hit-tested node and every ancestor up to
/// its document, shadow hosts included. Page script can replace `parentNode`,
/// `contains` and `getRootNode`, so the walk runs in the isolated world. The
/// document's window, the last stop of the press, is not a node, so
/// [`press_chain_handlers`] reads it from the document the walk ends on.
const PRESS_CHAIN_JS: &str = r#"function() {
    let node = this;
    if (typeof CSSPseudoElement !== 'undefined' && node instanceof CSSPseudoElement) node = node.element;
    const chain = [];
    for (; node; node = node.parentNode || node.host || (node.getRootNode && node.getRootNode().host) || null) {
        chain.push(node);
    }
    return chain;
}"#;

/// Whether a press delivered to `object_id` runs press handlers of its own, on
/// the node or anywhere on the path the press bubbles along: up to its document,
/// and the document's window, where a press listener sees every press in the
/// page and can cancel or redirect it.
///
/// The path is enumerated in the isolated world, so page-overridable tree
/// accessors cannot hide an ancestor. Each node it names is then resolved into
/// the page's own world, which is used only to read that node's listeners: a
/// link or face inspected as the isolated world's wrapper would hide the page's
/// handlers. Only a complete, well-formed listener list with no press handler at
/// any step counts as `None`; a failed command or an unexpected reply is
/// `Unknown`, so the caller refuses rather than assuming the path is passive.
pub(crate) async fn press_handlers_along_chain(
    client: &CdpClient,
    session: &str,
    object_id: &str,
) -> PressHandlers {
    let Some(chain) = press_chain(client, session, object_id).await else {
        return PressHandlers::Unknown;
    };
    let verdict = press_chain_handlers(client, session, &chain).await;
    release_object(client, session, &chain).await;
    verdict
}

/// Whether a press on either of two nodes would run page code: the press the
/// agent asked for and the press it would get instead. A handler on the first
/// path already settles it, so the second is read only when the first is quiet or
/// unread.
async fn press_handlers_on_both_paths(
    client: &CdpClient,
    session: &str,
    first: &str,
    second: &str,
) -> PressHandlers {
    let first_verdict = press_handlers_along_chain(client, session, first).await;
    if first_verdict == PressHandlers::Present {
        return PressHandlers::Present;
    }
    let second_verdict = press_handlers_along_chain(client, session, second).await;
    worse_press_handlers(first_verdict, second_verdict)
}

/// The ancestors a press on `object_id` bubbles through, read in the isolated
/// world as one array handle.
async fn press_chain(client: &CdpClient, session: &str, object_id: &str) -> Option<String> {
    let response = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": object_id,
                "functionDeclaration": PRESS_CHAIN_JS,
                "returnByValue": false,
            })),
            Some(session),
        )
        .await
        .ok()?;
    response
        .pointer("/result/objectId")
        .and_then(Value::as_str)
        .map(String::from)
}

/// Reads the press handlers of every node on `chain`, stopping at the first
/// press handler and remembering an unanswered step otherwise. When the walk
/// ends on a document, that document's window is read too: the press bubbles on
/// to it, so a window listener runs on the press exactly as one on the document
/// does.
async fn press_chain_handlers(client: &CdpClient, session: &str, chain: &str) -> PressHandlers {
    let Some(length) = press_chain_length(client, session, chain).await else {
        return PressHandlers::Unknown;
    };
    if length == 0 || length > MAX_PRESS_CHAIN {
        return PressHandlers::Unknown;
    }
    let mut verdict = PressHandlers::None;
    for index in 0..length {
        let Some(node) = press_chain_node(client, session, chain, index).await else {
            return PressHandlers::Unknown;
        };
        let handlers = if index + 1 == length {
            isolated_node_and_window_press_handlers(client, session, &node).await
        } else {
            isolated_node_press_handlers(client, session, &node).await
        };
        release_object(client, session, &node).await;
        match handlers {
            PressHandlers::Present => return PressHandlers::Present,
            PressHandlers::Unknown => verdict = PressHandlers::Unknown,
            PressHandlers::None => {}
        }
    }
    verdict
}

/// The `nodeType` the browser reports for a document.
const DOCUMENT_NODE: i64 = 9;

/// The window of the document `this` names, read in the page's own world. The
/// function is not strict, so a call without a receiver sees the realm's global
/// object, which page script cannot replace; `document` on that global is
/// unforgeable, so comparing it with `this` confirms the window belongs to this
/// document without trusting a page-overridable `defaultView` getter.
const DOCUMENT_WINDOW_JS: &str = r#"function() {
    const global = (function() { return this; })();
    return global && global.document === this ? global : null;
}"#;

async fn press_chain_length(client: &CdpClient, session: &str, chain: &str) -> Option<usize> {
    let response = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": chain,
                "functionDeclaration": "function() { return this.length; }",
                "returnByValue": true,
            })),
            Some(session),
        )
        .await
        .ok()?;
    let length = response.pointer("/result/value")?.as_u64()?;
    usize::try_from(length).ok()
}

async fn press_chain_node(
    client: &CdpClient,
    session: &str,
    chain: &str,
    index: usize,
) -> Option<String> {
    let response = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": chain,
                "functionDeclaration": "function(index) { return this[index]; }",
                "arguments": [{ "value": index }],
                "returnByValue": false,
            })),
            Some(session),
        )
        .await
        .ok()?;
    response
        .pointer("/result/objectId")
        .and_then(Value::as_str)
        .map(String::from)
}

/// Whether one node found in the isolated world runs press handlers in the
/// page's own world. `DOM.describeNode` names the node by its backend id, and
/// `DOM.resolveNode` gives the page-world handle the listener read needs.
async fn isolated_node_press_handlers(
    client: &CdpClient,
    session: &str,
    isolated_object: &str,
) -> PressHandlers {
    let Some((main_object, _)) = page_world_node(client, session, isolated_object).await else {
        return PressHandlers::Unknown;
    };
    let handlers = overlay_press_handlers(client, session, &main_object).await;
    release_object(client, session, &main_object).await;
    handlers
}

/// [`isolated_node_press_handlers`] for the last node on a press path, which
/// also reads the window when that node is a document. The browser's own
/// `nodeType` decides, so page script cannot make its document look like
/// something else and skip the window.
async fn isolated_node_and_window_press_handlers(
    client: &CdpClient,
    session: &str,
    isolated_object: &str,
) -> PressHandlers {
    let Some((main_object, node_type)) = page_world_node(client, session, isolated_object).await
    else {
        return PressHandlers::Unknown;
    };
    let mut handlers = overlay_press_handlers(client, session, &main_object).await;
    if handlers != PressHandlers::Present && node_type == Some(DOCUMENT_NODE) {
        match document_window_press_handlers(client, session, &main_object).await {
            PressHandlers::None => {}
            other => handlers = other,
        }
    }
    release_object(client, session, &main_object).await;
    handlers
}

/// The page-world handle of a node found in the isolated world, with the
/// `nodeType` the browser reports for it.
async fn page_world_node(
    client: &CdpClient,
    session: &str,
    isolated_object: &str,
) -> Option<(String, Option<i64>)> {
    let described = client
        .send_command(
            "DOM.describeNode",
            Some(serde_json::json!({ "objectId": isolated_object })),
            Some(session),
        )
        .await
        .ok()?;
    let backend_node_id = described
        .pointer("/node/backendNodeId")
        .and_then(Value::as_i64)?;
    let node_type = described.pointer("/node/nodeType").and_then(Value::as_i64);
    let resolved = client
        .send_command(
            "DOM.resolveNode",
            Some(serde_json::json!({ "backendNodeId": backend_node_id })),
            Some(session),
        )
        .await
        .ok()?;
    let main_object = resolved
        .pointer("/object/objectId")
        .and_then(Value::as_str)
        .map(String::from)?;
    Some((main_object, node_type))
}

/// The press handlers of the window that holds `document_object`, a page-world
/// document handle. A window the browser cannot name is `Unknown`.
async fn document_window_press_handlers(
    client: &CdpClient,
    session: &str,
    document_object: &str,
) -> PressHandlers {
    let Ok(response) = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": document_object,
                "functionDeclaration": DOCUMENT_WINDOW_JS,
                "returnByValue": false,
            })),
            Some(session),
        )
        .await
    else {
        return PressHandlers::Unknown;
    };
    if response.get("exceptionDetails").is_some() {
        return PressHandlers::Unknown;
    }
    let Some(window_object) = response
        .pointer("/result/objectId")
        .and_then(Value::as_str)
        .map(String::from)
    else {
        return PressHandlers::Unknown;
    };
    let handlers = overlay_press_handlers(client, session, &window_object).await;
    release_object(client, session, &window_object).await;
    handlers
}

/// The worse of two listener verdicts: a handler on either press path makes the
/// two presses differ, and an answer the browser did not report leaves them
/// unproven.
pub(crate) fn worse_press_handlers(first: PressHandlers, second: PressHandlers) -> PressHandlers {
    match (first, second) {
        (PressHandlers::Present, _) | (_, PressHandlers::Present) => PressHandlers::Present,
        (PressHandlers::Unknown, _) | (_, PressHandlers::Unknown) => PressHandlers::Unknown,
        (PressHandlers::None, PressHandlers::None) => PressHandlers::None,
    }
}

/// Whether `object_id`, a link the comparator accepted, runs a press handler of
/// its own. Only a reported, well-formed listener list without a press handler
/// counts as `None`: a failed command or an unexpected reply is `Unknown`, so
/// the caller refuses the equivalence instead of assuming the link is passive.
/// This reads that one node; a caller that can walk the press path uses
/// [`press_handlers_along_chain`], which inspects its ancestors too.
pub(crate) async fn overlay_press_handlers(
    client: &CdpClient,
    session: &str,
    object_id: &str,
) -> PressHandlers {
    let reported = client
        .send_command(
            "DOMDebugger.getEventListeners",
            Some(serde_json::json!({
                "objectId": object_id,
                "depth": 0,
                "pierce": false,
            })),
            Some(session),
        )
        .await;
    match reported {
        Ok(response) => press_handlers_from_response(&response),
        Err(_) => PressHandlers::Unknown,
    }
}

async fn release_object(client: &CdpClient, session: &str, object_id: &str) {
    let _ = client
        .send_command(
            "Runtime.releaseObject",
            Some(serde_json::json!({ "objectId": object_id })),
            Some(session),
        )
        .await;
}

/// Whether the node a press starts on still sits inside the link the measurement
/// accepted: `this` is the hit-tested node and the argument is the link. The walk
/// runs in the isolated world, so page script cannot hide an ancestor of the
/// link from it.
const HIT_INSIDE_OVERLAY_JS: &str = r#"function(overlay) {
    let node = this;
    if (typeof CSSPseudoElement !== 'undefined' && node instanceof CSSPseudoElement) node = node.element;
    for (; node; node = node.parentNode || node.host || (node.getRootNode && node.getRootNode().host) || null) {
        if (node === overlay) return true;
    }
    return false;
}"#;

/// The press path of the node a selector-path measurement hit-tested inside an
/// accepted overlay link. The node must still sit inside that link, and neither
/// it nor any ancestor the press bubbles through may run a press handler, so a
/// listener on a child of the link or above it refuses the equivalence exactly
/// as one on the link itself does. The covered element's own path is inspected
/// too: the press the agent asked for starts there, and a handler on it or above
/// it runs on one of the two presses and not the other.
///
/// The path is enumerated in an isolated world, so page-overridable tree
/// accessors cannot hide the link or an ancestor, and each node's listeners are
/// then read in the page's own world, exactly as [`press_handlers_along_chain`]
/// does. A browser answer that cannot place the node inside the link refuses the
/// equivalence outright, and one that does not report the listeners is
/// [`PressHandlers::Unknown`], so the caller refuses rather than assuming the
/// path is passive.
pub(crate) async fn overlay_hit_press_handlers(
    client: &CdpClient,
    session: &str,
    target: &str,
    hit_backend_node_id: i64,
    overlay_backend_node_id: i64,
    covered_backend_node_id: i64,
) -> Result<PressHandlers, String> {
    let tree = frame_tree(client, session).await?;
    let frame = root_frame_id(&tree)
        .ok_or_else(|| "Cannot read the page frame tree: it names no root frame".to_string())?
        .to_string();
    let context = isolated_context(client, session, &frame).await?;
    let Some(hit) = resolve_in_context(client, session, hit_backend_node_id, context).await else {
        return Err(overlay_hit_unconfirmed(target));
    };
    let Some(overlay) = resolve_in_context(client, session, overlay_backend_node_id, context).await
    else {
        release_object(client, session, &hit).await;
        return Err(overlay_hit_unconfirmed(target));
    };
    let inside = hit_inside_overlay(client, session, &hit, &overlay).await;
    release_object(client, session, &overlay).await;
    if inside != Some(true) {
        release_object(client, session, &hit).await;
        return Err(overlay_hit_unconfirmed(target));
    }
    let Some(covered) = resolve_in_context(client, session, covered_backend_node_id, context).await
    else {
        release_object(client, session, &hit).await;
        return Err(overlay_hit_unconfirmed(target));
    };
    let handlers = press_handlers_on_both_paths(client, session, &hit, &covered).await;
    release_object(client, session, &covered).await;
    release_object(client, session, &hit).await;
    Ok(handlers)
}

/// Whether `object_id` still sits inside `overlay_id`, both resolved in the same
/// isolated world. `None` when the browser did not answer.
async fn hit_inside_overlay(
    client: &CdpClient,
    session: &str,
    object_id: &str,
    overlay_id: &str,
) -> Option<bool> {
    let response = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(serde_json::json!({
                "objectId": object_id,
                "functionDeclaration": HIT_INSIDE_OVERLAY_JS,
                "arguments": [{ "objectId": overlay_id }],
                "returnByValue": true,
            })),
            Some(session),
        )
        .await
        .ok()?;
    response.pointer("/result/value")?.as_bool()
}

/// The refusal for a covering link that can no longer be shown to hold the node
/// the click point hit, so the press cannot be proven to reach the same place.
fn overlay_hit_unconfirmed(target: &str) -> String {
    format!(
        "Element '{}' is covered by a link to the same destination, but its click point no longer hit-tests inside that link, so the click was refused: the page may have changed while the point was being measured.",
        target
    )
}

/// Reads a `DOMDebugger.getEventListeners` reply. A press listener anywhere in
/// the list is `Present`; only a complete list of well-formed entries without
/// one is `None`.
pub(crate) fn press_handlers_from_response(response: &Value) -> PressHandlers {
    let Some(listeners) = response.get("listeners").and_then(Value::as_array) else {
        return PressHandlers::Unknown;
    };
    let mut malformed = false;
    for listener in listeners {
        match listener.get("type").and_then(Value::as_str) {
            Some(kind) if PRESS_EVENTS.contains(&kind) => return PressHandlers::Present,
            Some(_) => {}
            None => malformed = true,
        }
        // Every protocol `EventListener` carries `useCapture`, `passive`,
        // `once`, `scriptId`, `lineNumber`, and `columnNumber`. An entry without
        // them is not a listener the browser fully reported, so the list cannot
        // certify that the link is passive.
        if !listener_is_complete(listener) {
            malformed = true;
        }
    }
    if malformed {
        PressHandlers::Unknown
    } else {
        PressHandlers::None
    }
}

/// Whether one `DOMDebugger.getEventListeners` entry carries the fields the CDP
/// `EventListener` type requires.
fn listener_is_complete(listener: &Value) -> bool {
    listener.get("type").and_then(Value::as_str).is_some()
        && listener
            .get("useCapture")
            .and_then(Value::as_bool)
            .is_some()
        && listener.get("passive").and_then(Value::as_bool).is_some()
        && listener.get("once").and_then(Value::as_bool).is_some()
        && listener.get("scriptId").and_then(Value::as_str).is_some()
        && listener.get("lineNumber").and_then(Value::as_i64).is_some()
        && listener
            .get("columnNumber")
            .and_then(Value::as_i64)
            .is_some()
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

/// Helpers shared by both relation bodies: shadow-including parents, the
/// element list that counts as an interactive control, the smallest element
/// that holds two nodes, and whether two links lead to the same place. The
/// selector-path blocker script in `element` embeds [`SAME_DESTINATION_JS`] and
/// [`OVERLAY_REACHES_JS`] unchanged, so both paths accept exactly the same
/// overlay links.
pub(crate) const RELATION_HELPERS_JS: &str = r#"
    const up = (n) => n.parentNode || n.host || (n.getRootNode && n.getRootNode().host) || null;
    const INTERACTIVE = 'a[href], area[href], button, input, select, textarea, summary, video[controls], audio[controls], [role="button"], [role="link"], [contenteditable]:not([contenteditable="false"])';
    const isInteractive = (n) => Boolean(n && n.nodeType === 1 && n.matches && n.matches(INTERACTIVE));
"#;

/// Whether `overlay` is `receiver`'s nearest link, with no control in between.
/// A span, image or run of text inside the link is its own face; a button,
/// input, nested link or other control inside it owns the press itself.
pub(crate) const OVERLAY_REACHES_JS: &str = r#"
    const overlayReaches = (receiver, overlay) => {
        if (!receiver || !overlay) return false;
        for (let n = receiver; n; n = up(n)) {
            if (n === overlay) return true;
            if (isInteractive(n)) return false;
        }
        return false;
    };
"#;

/// One conservative comparator for two `<a>` elements: both must sit in the
/// same document, navigate to a real page other than the one they sit in, carry
/// no inline handler, and agree exactly on the destination and on the
/// navigation's effect on the opener and on the referrer it sends. The flags
/// and the referrer policy are the browser's effective ones, not the spelled
/// attributes. A page also embeds this unchanged in `BLOCKER_BODY`, so both
/// paths agree.
pub(crate) const SAME_DESTINATION_JS: &str = r#"
    // Only the reserved keywords fold case: a named target is compared as the
    // author spelled it, since `_self` and `_Self` are the same place but
    // `Report` and `report` are two different windows.
    const RESERVED_TARGETS = ['_self', '_blank', '_parent', '_top'];
    // HTML separates tokens on ASCII whitespace only; JS `\s` would also split
    // on NBSP, which an attribute value keeps inside a token.
    const ASCII_WHITESPACE = /[\t\n\f\r ]+/;
    // "Get an element's target" keeps the attribute value as authored, even
    // when it is empty, and consults `<base target>` only when the attribute is
    // absent. A value that holds both an ASCII tab or newline and "<" is the
    // standard's legacy `_blank` case. ASCII tab or newline is TAB, LF, and CR;
    // a form feed is neither, so it stays part of the authored value here even
    // though it still separates `rel` tokens below.
    const declaredTarget = (a) => {
        if (a.hasAttribute('target')) return a.getAttribute('target');
        const doc = a.ownerDocument;
        if (!doc || !doc.querySelector) return null;
        const base = doc.querySelector('base[target]');
        return base ? base.getAttribute('target') : null;
    };
    const effectiveTarget = (a) => {
        let target = declaredTarget(a);
        if (target !== null && /[\t\n\r]/.test(target) && target.indexOf('<') !== -1) target = '_blank';
        if (target === null || target === '') return '_self';
        const folded = target.toLowerCase();
        return RESERVED_TARGETS.includes(folded) ? folded : target;
    };
    // The flags the browser applies to this link's navigation, per "get an
    // element's noopener": `noopener` or `noreferrer` make noopener true, and a
    // `_blank` target makes it true unless the author asked for `opener`. No
    // other target gets noopener implicitly, and an explicit `noopener` wins
    // over `opener` everywhere. `noreferrer` also changes the request, so it is
    // compared on its own.
    const relPolicy = (a) => {
        const tokens = (a.getAttribute('rel') || '').split(ASCII_WHITESPACE).map((token) => token.toLowerCase());
        const noreferrer = tokens.includes('noreferrer');
        const noopener = tokens.includes('noopener') || noreferrer
            || (effectiveTarget(a) === '_blank' && !tokens.includes('opener'));
        return { noopener: noopener, noreferrer: noreferrer };
    };
    // The referrer each link actually sends, per "get an element's referrer
    // policy": the link's own policy when the attribute names one, otherwise the
    // document's policy, otherwise the browser default. The attribute matches
    // ASCII case and is otherwise taken as authored, so a padded, unknown or
    // empty value is not a policy and leaves the document in charge. Two presses
    // that send different referrers are different navigations, so the overlay
    // may stand in for the covered link only when both policies agree.
    const REFERRER_POLICIES = ['no-referrer', 'no-referrer-when-downgrade', 'same-origin', 'origin',
        'strict-origin', 'origin-when-cross-origin', 'strict-origin-when-cross-origin', 'unsafe-url'];
    const referrerPolicy = (a) => {
        // `noreferrer` sends no referrer at all, so it overrides every policy
        // the link or its document declares.
        if (relPolicy(a).noreferrer) return 'no-referrer';
        const declared = String(a.getAttribute('referrerpolicy') || '').toLowerCase();
        if (REFERRER_POLICIES.includes(declared)) return declared;
        const doc = a.ownerDocument;
        const documentPolicy = doc && typeof doc.referrerPolicy === 'string'
            ? doc.referrerPolicy.toLowerCase()
            : '';
        if (REFERRER_POLICIES.includes(documentPolicy)) return documentPolicy;
        return 'strict-origin-when-cross-origin';
    };
    // A fragment link to the page it sits in opens nothing new: the press only
    // runs page script, which two different links would run differently.
    const sameDocument = (a) => {
        const doc = a.ownerDocument;
        const href = a.href;
        if (!doc || !doc.URL || !href) return false;
        return String(href).split('#')[0] === String(doc.URL).split('#')[0];
    };
    const inlineHandler = (a) => a.hasAttribute('onclick') || typeof a.onclick === 'function';
    const sameDestination = (overlay, link) => {
        if (!overlay || !link) return false;
        if (overlay.nodeType !== 1 || link.nodeType !== 1) return false;
        if (overlay.localName !== 'a' || link.localName !== 'a') return false;
        // Both links must be drawn in the same document. A link found by
        // descending into a same-origin iframe navigates that iframe, not the
        // document holding the covered link, so `_self` would open the page in
        // two different browsing contexts and the press would not be the same.
        if (!overlay.ownerDocument || overlay.ownerDocument !== link.ownerDocument) return false;
        const overlayHref = overlay.href;
        const linkHref = link.href;
        if (!overlayHref || !linkHref) return false;
        const scripted = ['javascript:', 'data:', 'blob:'];
        if (scripted.includes(overlay.protocol) || scripted.includes(link.protocol)) return false;
        if (sameDocument(overlay) || sameDocument(link)) return false;
        if (inlineHandler(overlay) || inlineHandler(link)) return false;
        if (overlayHref !== linkHref) return false;
        if (effectiveTarget(overlay) !== effectiveTarget(link)) return false;
        if (overlay.getAttribute('download') !== link.getAttribute('download')) return false;
        const overlayRel = relPolicy(overlay);
        const linkRel = relPolicy(link);
        if (overlayRel.noopener !== linkRel.noopener) return false;
        if (overlayRel.noreferrer !== linkRel.noreferrer) return false;
        if (referrerPolicy(overlay) !== referrerPolicy(link)) return false;
        return true;
    };
"#;

/// Whether `cover` is a drawn face of `control`: the smallest element holding
/// both is a local container that holds no other control, shadow host or custom
/// element, so the cover belongs to the control rather than to a banner, dialog
/// or unrelated link. Only a native checkbox or radio takes an activation that
/// the cover can stand in for, the cover must be drawn in the control's own
/// tree, and the container must not be the page itself. A role counts as another
/// control only when the role takes the press itself, so the `radiogroup`, group
/// or landmark a radio is routinely drawn inside is not one.
const DRAWN_FACE_JS: &str = r#"
    // A role only makes its element another control when the role itself takes
    // the press. A landmark, a group or `presentation` is not one: a radio is
    // routinely wrapped in `role="radiogroup"`, and that group is part of how
    // the control is drawn, so it cannot be what the press reaches instead.
    const CONTROL_ROLES = ['button', 'checkbox', 'combobox', 'gridcell', 'link', 'listbox', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'option', 'radio', 'scrollbar', 'searchbox', 'slider', 'spinbutton', 'switch', 'tab', 'textbox', 'treeitem'].map((role) => '[role~="' + role + '"]').join(', ');
    const OTHER_CONTROL = 'a[href], area[href], button, input, select, textarea, summary, details, iframe, embed, object, ' + CONTROL_ROLES + ', [onclick], [tabindex]:not([tabindex="-1"]), video[controls], audio[controls], [contenteditable=""], [contenteditable="true"]';
    const isOtherControl = (n) => Boolean(n && n.nodeType === 1 && n.matches && n.matches(OTHER_CONTROL)) || Boolean(n && typeof n.onclick === 'function');
    const isCustomElement = (n) => Boolean(n && n.nodeType === 1 && n.localName && n.localName.includes('-'));
    // A page-level backdrop is not a control's own face: only a container local
    // to the control can draw one.
    const isLocalContainer = (n) => {
        const doc = n.ownerDocument;
        return Boolean(doc) && n !== doc.body && n !== doc.documentElement;
    };
    const drawnFaceOf = (control, cover) => {
        if (!control.matches || !control.matches('input[type="checkbox"], input[type="radio"]')) return false;
        if (control.disabled) return false;
        if (!cover.matches || !cover.querySelectorAll) return false;
        // The face must be drawn in the control's own tree: a cover in another
        // document or shadow root belongs to some other tree's control.
        if (cover.getRootNode() !== control.getRootNode()) return false;
        // A label already stands for its control, and its own rules decide
        // whether the press reaches the control.
        if (cover.closest('label')) return false;
        if (isOtherControl(cover) || cover.closest(OTHER_CONTROL)) return false;
        const holders = new Set();
        for (let n = control; n; n = up(n)) holders.add(n);
        let smallest = null;
        for (let n = cover; n; n = up(n)) {
            if (!holders.has(n)) continue;
            smallest = n;
            break;
        }
        // The cover must be a face drawn inside the container that holds the
        // control. A press that falls through to the container itself is the
        // wrapper a clipped control leaves uncovered, not a face of its own.
        if (!smallest || smallest === cover || !smallest.querySelectorAll) return false;
        if (!isLocalContainer(smallest)) return false;
        for (const node of smallest.querySelectorAll('*')) {
            if (node === control || control.contains(node) || node.contains(control)) continue;
            if (isOtherControl(node) || typeof node.onclick === 'function') return false;
            // A shadow host or custom element holds a control of its own, so the
            // point is that control's, not this one's face.
            if (node.shadowRoot || isCustomElement(node)) return false;
        }
        return true;
    };
"#;

const ELEMENT_RELATION_BODY_JS: &str = r#"
    const receiver = receiverOf(other);
    if (!receiver) return '';
    if (receiver === this) return 'self';
    for (let n = receiver; n; n = up(n)) { if (n === this) return 'self'; }
    const receiverLabel = receiver.closest ? receiver.closest('label') : null;
    if (receiverLabel && (receiverLabel.control === this || receiverLabel.contains(this))) return 'label';
    const refLabel = this.closest ? this.closest('label') : null;
    if (refLabel && refLabel.contains(receiver)) return 'label';
    // A plain left click on a link covered by an overlay link to the same
    // destination opens the same page as the link it covers, so the press
    // reaches the same place. Other clicks, and the other paths that place a
    // point, pass allowOverlay false and keep refusing. The validated link is
    // returned itself, so the caller inspects that exact node instead of
    // looking one up again.
    const overlay = receiver.closest ? receiver.closest('a[href]') : null;
    if (allowOverlay && overlay && overlayReaches(receiver, overlay)
        && this.matches && this.matches('a[href]') && sameDestination(overlay, this)) return overlay;
    return '';
"#;

const FORM_CONTROL_RELATION_BODY_JS: &str = r#"
    const receiver = receiverOf(other);
    if (!receiver) return '';
    if (receiver === this) return 'self';
    // Allow non-interactive descendants of the target control itself (e.g. custom role="checkbox").
    for (let n = receiver; n; n = up(n)) {
        if (n === this) return 'self';
        if (isInteractive(n)) break;
    }
    // Allow an associated <label> only when no other interactive element sits
    // between the hit-test receiver and that label.
    const receiverLabel = receiver.closest ? receiver.closest('label') : null;
    if (receiverLabel && receiverLabel.control === this) {
        let clear = true;
        for (let n = receiver; n && n !== receiverLabel; n = up(n)) {
            if (n !== this && isInteractive(n)) {
                clear = false;
                break;
            }
        }
        if (clear) return 'label';
    }
    // The control's own drawn face covers the point, so only the keyboard can
    // reach the control.
    if (drawnFaceOf(this, receiver)) return 'keyboard';
    return '';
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
            assert!(js.starts_with("function(other, allowOverlay) {"));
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
        assert_eq!(delivery_of(Some(&verdict("self"))), Some(Delivery::Pointer));
        assert_eq!(delivery_of(Some(&verdict("label"))), Some(Delivery::Label));
        assert_eq!(
            delivery_of(Some(&verdict("keyboard"))),
            Some(Delivery::Keyboard)
        );
        assert_eq!(delivery_of(Some(&verdict(""))), None);
        assert_eq!(delivery_of(Some(&verdict("true"))), None);
        assert_eq!(delivery_of(Some(&Value::Bool(true))), None);
        assert_eq!(delivery_of(None), None);
        // A covering link is reported as the link itself, not as a verdict
        // string, and becomes a pointer press only after the listener check.
        assert_eq!(delivery_of(Some(&verdict("overlay"))), None);
    }

    #[test]
    fn campaign_click_allows_only_an_equivalent_overlay_link() {
        let js = Relation::Element.source();
        // The overlay rule compares the resolved href, the effective target,
        // the exact download attribute, and the effective opener and referrer
        // flags.
        assert!(js.contains("if (overlayHref !== linkHref) return false;"));
        // A link reached inside a same-origin iframe navigates that frame, not
        // the document holding the covered link, so the two must share their
        // document.
        assert!(js.contains(
            "if (!overlay.ownerDocument || overlay.ownerDocument !== link.ownerDocument) return false;"
        ));
        assert!(
            js.contains("if (effectiveTarget(overlay) !== effectiveTarget(link)) return false;")
        );
        assert!(js.contains(
            "if (overlay.getAttribute('download') !== link.getAttribute('download')) return false;"
        ));
        assert!(js.contains("if (overlayRel.noopener !== linkRel.noopener) return false;"));
        assert!(js.contains("if (overlayRel.noreferrer !== linkRel.noreferrer) return false;"));
        // The referrer the two presses send must match too: the link's own
        // policy, else the document's, else the browser default, with
        // `noreferrer` overriding all of them.
        assert!(js.contains("if (referrerPolicy(overlay) !== referrerPolicy(link)) return false;"));
        assert!(js.contains("if (relPolicy(a).noreferrer) return 'no-referrer';"));
        assert!(js.contains("const REFERRER_POLICIES = ['no-referrer',"));
        assert!(js.contains("'strict-origin-when-cross-origin', 'unsafe-url'];"));
        assert!(js.contains("a.getAttribute('referrerpolicy') || ''"));
        assert!(js.contains("typeof doc.referrerPolicy === 'string'"));
        assert!(
            js.contains("if (REFERRER_POLICIES.includes(documentPolicy)) return documentPolicy;")
        );
        assert!(js.contains("return 'strict-origin-when-cross-origin';"));
        // An explicit `noopener` or `noreferrer` wins over `opener`, and only a
        // `_blank` target gets `noopener` implicitly.
        assert!(js.contains("const noopener = tokens.includes('noopener') || noreferrer"));
        assert!(js.contains("(effectiveTarget(a) === '_blank' && !tokens.includes('opener'))"));
        // rel tokens split on HTML ASCII whitespace only, never on NBSP. A form
        // feed is HTML whitespace here.
        assert!(js.contains(r"const ASCII_WHITESPACE = /[\t\n\f\r ]+/;"));
        assert!(js.contains("(a.getAttribute('rel') || '').split(ASCII_WHITESPACE)"));
        // Only the reserved keywords fold case; a named target keeps its case
        // and its exact value, including spaces.
        assert!(js.contains("const RESERVED_TARGETS = ['_self', '_blank', '_parent', '_top'];"));
        assert!(js.contains("if (target === null || target === '') return '_self';"));
        assert!(js.contains("return RESERVED_TARGETS.includes(folded) ? folded : target;"));
        // The attribute value is kept as authored; `<base target>` applies only
        // when the link has no target attribute, and the tab or newline plus
        // "<" case follows the standard.
        assert!(js.contains("if (a.hasAttribute('target')) return a.getAttribute('target');"));
        assert!(js.contains("doc.querySelector('base[target]')"));
        assert!(js.contains("target.indexOf('<') !== -1) target = '_blank';"));
        // The legacy `_blank` case tests ASCII tab or newline, which is TAB, LF,
        // and CR, not form feed.
        assert!(js.contains("if (target !== null && /[\\t\\n\\r]/.test(target)"));
        assert!(!js.contains("/[\\t\\n\\f\\r]/.test(target)"));
        // A fragment-only link and an inline handler both make the press run
        // page script, so neither link may be one.
        assert!(js.contains("return String(href).split('#')[0] === String(doc.URL).split('#')[0];"));
        assert!(js.contains("if (sameDocument(overlay) || sameDocument(link)) return false;"));
        assert!(js.contains("if (inlineHandler(overlay) || inlineHandler(link)) return false;"));
        assert!(js.contains("const scripted = ['javascript:', 'data:', 'blob:'];"));
        // The receiver must reach the overlay with no other control between.
        assert!(js.contains("if (isInteractive(n)) return false;"));
        assert!(js.contains("if (allowOverlay && overlay && overlayReaches(receiver, overlay)"));
        // The relation answers with the validated link itself, so the listener
        // check inspects that node rather than looking one up again.
        assert!(js.contains("&& sameDestination(overlay, this)) return overlay;"));
        assert!(!js.contains("return 'overlay';"));
    }

    /// The opener and referrer policies the comparator applies, run over the
    /// real script against plain link objects: `cargo test` needs no browser for
    /// it.
    #[test]
    fn campaign_click_opener_policy_follows_the_html_standard() {
        const HARNESS: &str = r#"
__SAME_DESTINATION_JS__
const documentFor = (baseTarget, referrerPolicy) => ({
    URL: 'https://example.test/current',
    referrerPolicy: referrerPolicy || '',
    querySelector: () => (baseTarget ? { getAttribute: () => baseTarget } : null),
});
const link = (attrs, owner) => {
    return {
        nodeType: 1,
        localName: 'a',
        href: 'https://example.test/target',
        protocol: 'https:',
        ownerDocument: owner,
        getAttribute: (name) => (Object.prototype.hasOwnProperty.call(attrs, name) ? attrs[name] : null),
        hasAttribute: (name) => Object.prototype.hasOwnProperty.call(attrs, name),
    };
};
const cases = [
    { name: 'blank matches blank', overlay: { target: '_blank' }, ref: { target: '_blank' }, same: true },
    { name: 'opener drops the implicit noopener', overlay: { target: '_blank', rel: 'opener' }, ref: { target: '_blank' }, same: false },
    { name: 'explicit noopener beats opener', overlay: { target: '_blank', rel: 'opener noopener' }, ref: { target: '_blank', rel: 'opener' }, same: false },
    { name: 'explicit noopener matches the implicit one', overlay: { target: '_blank', rel: 'noopener' }, ref: { target: '_blank' }, same: true },
    { name: 'a named target gets no implicit noopener', overlay: { target: 'Report' }, ref: { target: 'Report', rel: 'noopener' }, same: false },
    { name: 'a named target keeps its noopener', overlay: { target: 'Report', rel: 'noopener' }, ref: { target: 'Report', rel: 'noopener' }, same: true },
    { name: 'noreferrer is compared on its own', overlay: { target: '_blank', rel: 'noreferrer' }, ref: { target: '_blank' }, same: false },
    { name: 'rel keywords fold ASCII case', overlay: { target: '_blank', rel: 'NOOPENER' }, ref: { target: '_blank' }, same: true },
    { name: 'NBSP does not separate rel tokens', overlay: { target: 'Report', rel: 'noopener\u00a0noreferrer' }, ref: { target: 'Report', rel: 'noreferrer' }, same: false },
    { name: 'a trailing NBSP stays in its token', overlay: { target: 'Report', rel: 'noreferrer\u00a0' }, ref: { target: 'Report' }, same: true },
    { name: 'reserved targets fold case', overlay: { target: '_SELF' }, ref: { target: '_self' }, same: true },
    { name: 'named targets keep their case', overlay: { target: 'Report' }, ref: { target: 'report' }, same: false },
    { name: 'a base target supplies the target', overlay: {}, overlayBase: '_blank', ref: { target: '_blank' }, same: true },
    { name: 'a base target still yields to opener', overlay: { rel: 'opener' }, overlayBase: '_blank', ref: { target: '_blank' }, same: false },
    // The target attribute value is compared as authored, with no trimming.
    { name: 'a trailing space keeps a named target distinct', overlay: { target: 'Report ' }, ref: { target: 'Report' }, same: false },
    { name: 'a leading space stops the _blank keyword', overlay: { target: ' _blank ' }, ref: { target: ' _blank ', rel: 'noopener' }, same: false },
    { name: 'a spaced _blank is not the keyword', overlay: { target: ' _blank ' }, ref: { target: '_blank' }, same: false },
    // An explicitly empty target is empty, so `<base target>` is not consulted.
    { name: 'an empty target matches _self', overlay: { target: '' }, ref: { target: '_self' }, same: true },
    { name: 'an empty target ignores the base target', overlay: { target: '' }, overlayBase: '_blank', ref: { target: '_blank' }, same: false },
    { name: 'a base target keeps its trailing space', overlay: {}, overlayBase: '_blank ', ref: { target: '_blank' }, same: false },
    // A target holding an ASCII tab or newline and "<" is the legacy _blank
    // case, even with unrelated text around them.
    { name: 'a tab and < select _blank', overlay: { target: 'a\tb<' }, ref: { target: '_blank' }, same: true },
    { name: 'a newline and < select _blank', overlay: { target: 'a\nb<' }, ref: { target: '_blank' }, same: true },
    { name: 'a tab alone stays a named target', overlay: { target: 'a\tb' }, ref: { target: '_blank' }, same: false },
    // A form feed is not ASCII tab or newline, so it never selects `_blank`,
    // whether the target is declared on the link or on `<base>`.
    { name: 'a form feed and < stay a named target', overlay: { target: 'a\fb<' }, ref: { target: '_blank' }, same: false },
    { name: 'a base form feed and < stay a named target', overlay: {}, overlayBase: 'a\fb<', ref: { target: 'a\fb<' }, same: true },
    // A base target with a tab and < still selects `_blank`.
    { name: 'a base tab and < select _blank', overlay: {}, overlayBase: 'a\tb<', ref: { target: '_blank' }, same: true },
    // A form feed does still separate `rel` tokens.
    { name: 'a form feed separates rel tokens', overlay: { target: 'Report', rel: 'noopener\fnoreferrer' }, ref: { target: 'Report', rel: 'noreferrer' }, same: true },
    // A link found by descending into a same-origin iframe navigates that frame,
    // never the document holding the link it would cover, so `_self` and a
    // default target both open the page in two different places.
    { name: 'a framed link never covers a link in the outer document', overlay: { target: '_self' }, crossDocument: true, same: false },
    { name: 'a framed default-target link never covers an outer link', overlay: {}, crossDocument: true, same: false },
    // The referrer each link sends is part of the press: an overlay that would
    // send a weaker or a fuller referrer than the selected link is a different
    // navigation, even to the same page.
    { name: 'a weaker overlay policy does not cover a no-referrer link', overlay: { referrerpolicy: 'unsafe-url' }, ref: { referrerpolicy: 'no-referrer' }, same: false },
    { name: 'a weaker overlay policy does not cover a same-origin link', overlay: { referrerpolicy: 'unsafe-url' }, ref: { referrerpolicy: 'same-origin' }, same: false },
    { name: 'a fuller overlay policy does not cover a no-referrer link', overlay: { referrerpolicy: 'strict-origin-when-cross-origin' }, ref: { referrerpolicy: 'no-referrer' }, same: false },
    { name: 'the same declared policy matches', overlay: { referrerpolicy: 'no-referrer' }, ref: { referrerpolicy: 'no-referrer' }, same: true },
    // An absent policy is the browser default, so it matches that policy spelled
    // out, and only that one.
    { name: 'an absent policy is the browser default', overlay: {}, ref: { referrerpolicy: 'strict-origin-when-cross-origin' }, same: true },
    { name: 'an absent policy is not no-referrer', overlay: {}, ref: { referrerpolicy: 'no-referrer' }, same: false },
    // An unknown value is not a policy: the document, then the browser default,
    // decide, so it never weakens the comparison.
    { name: 'an unknown policy falls back to the default', overlay: { referrerpolicy: 'bogus' }, ref: {}, same: true },
    { name: 'an empty policy falls back to the default', overlay: { referrerpolicy: '' }, ref: {}, same: true },
    { name: 'a padded policy is not a policy', overlay: { referrerpolicy: ' no-referrer ' }, ref: { referrerpolicy: 'no-referrer' }, same: false },
    // The attribute matches ASCII case.
    { name: 'the policy folds ASCII case', overlay: { referrerpolicy: 'UNSAFE-URL' }, ref: { referrerpolicy: 'unsafe-url' }, same: true },
    // `noreferrer` sends nothing whatever the attributes say, so it settles the
    // policy on both links.
    { name: 'noreferrer overrides the declared policy', overlay: { rel: 'noreferrer', referrerpolicy: 'unsafe-url' }, ref: { rel: 'noreferrer', referrerpolicy: 'no-referrer' }, same: true },
    // A document policy covers a link that declares none.
    { name: 'a document policy matches the same declared one', overlay: {}, overlayDocPolicy: 'same-origin', ref: { referrerpolicy: 'same-origin' }, same: true },
    { name: 'a document policy is not another declared one', overlay: {}, overlayDocPolicy: 'unsafe-url', ref: { referrerpolicy: 'no-referrer' }, same: false },
];
let failures = 0;
for (const test of cases) {
    const overlayDoc = documentFor(test.overlayBase, test.overlayDocPolicy);
    // The ref sits in its own document when the case puts the overlay in a
    // frame, so only the document check can keep the two apart.
    const refDoc = test.crossDocument ? documentFor(test.refBase, test.refDocPolicy) : overlayDoc;
    const actual = sameDestination(link(test.overlay, overlayDoc), link(test.ref, refDoc));
    if (actual !== test.same) {
        failures += 1;
        console.log('mismatch: ' + test.name + ' expected ' + test.same + ' got ' + actual);
    }
}
console.log('checked ' + cases.length + ' cases');
if (failures > 0) process.exitCode = 1;
"#;
        let node_available = std::process::Command::new("node")
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !node_available {
            return;
        }
        let script = HARNESS.replace("__SAME_DESTINATION_JS__", SAME_DESTINATION_JS);
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(&script)
            .output()
            .expect("node runs the opener policy harness");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("checked 42 cases"),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    fn campaign_click_overlay_listener_report_counts_only_a_complete_list() {
        // The fields the CDP EventListener type requires.
        let listener = |kind: &str| {
            serde_json::json!({
                "type": kind,
                "useCapture": false,
                "passive": false,
                "once": false,
                "scriptId": "3",
                "lineNumber": 12,
                "columnNumber": 4,
            })
        };
        // A reported list without a press handler is a verified passive link.
        assert_eq!(
            press_handlers_from_response(&serde_json::json!({ "listeners": [] })),
            PressHandlers::None
        );
        assert_eq!(
            press_handlers_from_response(&serde_json::json!({
                "listeners": [listener("focus"), listener("keydown")]
            })),
            PressHandlers::None
        );
        for press in ["click", "mousedown", "pointerdown", "mouseup", "pointerup"] {
            assert_eq!(
                press_handlers_from_response(&serde_json::json!({
                    "listeners": [listener("focus"), listener(press)]
                })),
                PressHandlers::Present,
                "{press}"
            );
        }
        // A type alone still names a press handler, so it is not passive, but a
        // type-only entry with no press type cannot certify the list.
        assert_eq!(
            press_handlers_from_response(&serde_json::json!({
                "listeners": [{ "type": "click" }]
            })),
            PressHandlers::Present
        );
        assert_eq!(
            press_handlers_from_response(&serde_json::json!({
                "listeners": [{ "type": "focus" }]
            })),
            PressHandlers::Unknown
        );
        // Anything that is not a complete, well-formed listener list leaves the
        // answer unverified rather than counting as no listener.
        for malformed in [
            serde_json::json!({}),
            serde_json::json!({ "listeners": "none" }),
            serde_json::json!({ "listeners": { "length": 0 } }),
            serde_json::json!({ "listeners": [4] }),
            serde_json::json!({ "listeners": [{ "type": 4 }] }),
            serde_json::json!({ "listeners": [{ "listener": {} }] }),
            serde_json::json!({ "listeners": [{ "type": "focus", "useCapture": false, "passive": false, "once": false, "scriptId": "3" }] }),
            serde_json::json!({ "listeners": [{ "type": "focus", "useCapture": false, "passive": false, "once": false, "lineNumber": 12 }] }),
            serde_json::json!({ "listeners": [{ "type": "focus", "useCapture": "no", "passive": false, "once": false, "scriptId": "3", "lineNumber": 12 }] }),
            serde_json::json!({ "listeners": [{ "type": "focus", "useCapture": false, "passive": false, "once": false, "scriptId": 3, "lineNumber": 12, "columnNumber": 4 }] }),
            serde_json::json!({ "listeners": [{ "type": "focus", "useCapture": false, "passive": false, "once": false, "scriptId": "3", "lineNumber": "12", "columnNumber": 4 }] }),
            // `columnNumber` is required and must be an integer: an entry that
            // carries the other five fields without it, or with a non-integer,
            // is not a listener the browser fully reported.
            serde_json::json!({ "listeners": [{ "type": "focus", "useCapture": false, "passive": false, "once": false, "scriptId": "3", "lineNumber": 12 }] }),
            serde_json::json!({ "listeners": [{ "type": "focus", "useCapture": false, "passive": false, "once": false, "scriptId": "3", "lineNumber": 12, "columnNumber": "4" }] }),
            serde_json::json!({ "listeners": [{ "type": "focus", "useCapture": false, "passive": false, "once": false, "scriptId": "3", "lineNumber": 12, "columnNumber": 4.5 }] }),
        ] {
            assert_eq!(
                press_handlers_from_response(&malformed),
                PressHandlers::Unknown,
                "{malformed}"
            );
        }
    }

    /// A complete CDP `EventListener` entry for `kind`.
    fn reported(kind: &str) -> Value {
        serde_json::json!({
            "type": kind,
            "useCapture": false,
            "passive": false,
            "once": false,
            "scriptId": "3",
            "lineNumber": 12,
            "columnNumber": 4,
        })
    }

    /// A mock browser for `node_activates_ref`: the relation answers with
    /// `verdict`, and the press path that starts on the receiver holds one node
    /// per entry in `listeners`, each with its own
    /// `DOMDebugger.getEventListeners` answer. The path is read as the isolated
    /// chain array; its node `i` is `isolated-i` in that world and
    /// `main-<200 + i>` in the page world, so a test can see which world served
    /// each call. Nodes are numbered deeply enough to show an ancestor above the
    /// face's own container. The covered link's own path is all quiet.
    async fn press_chain_check(
        verdict: Value,
        listeners: Vec<Result<Value, String>>,
    ) -> (
        Result<Option<Delivery>, String>,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    ) {
        press_chain_check_full(verdict, listeners, None, None).await
    }

    /// [`press_chain_check`] where the path ends on a document, whose window
    /// the page world names with `window.0` and whose listeners answer with
    /// `window.1`. Without `window`, the last node is not a document.
    async fn press_chain_check_with_window(
        verdict: Value,
        listeners: Vec<Result<Value, String>>,
        window: Option<(Value, Result<Value, String>)>,
    ) -> (
        Result<Option<Delivery>, String>,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    ) {
        press_chain_check_full(verdict, listeners, None, window).await
    }

    /// [`press_chain_check_with_window`] where the covered link's own path holds
    /// one node per entry in `covered`, with the same answers as the receiver's
    /// path: node `i` there is `max_covered-i` and `main-<300 + i>`. `None`
    /// keeps that path as long as the receiver's and quiet, so a test names only
    /// the path it is about.
    async fn press_chain_check_full(
        verdict: Value,
        listeners: Vec<Result<Value, String>>,
        covered: Option<Vec<Result<Value, String>>>,
        window: Option<(Value, Result<Value, String>)>,
    ) -> (
        Result<Option<Delivery>, String>,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    ) {
        let count = listeners.len();
        let listeners = std::sync::Arc::new(listeners);
        let covered_count = covered.as_ref().map(Vec::len).unwrap_or(count);
        let covered = std::sync::Arc::new(covered);
        let window = std::sync::Arc::new(window);
        // The receiver's chain is read from the receiver handle, the covered
        // link's from the ref handle, so each walk gets its own nodes.
        let quiet = || Ok(serde_json::json!({ "listeners": [] }));
        let (client, calls) = crate::native::test_support::mock_cdp(move |request| {
            let params = &request["params"];
            match request["method"].as_str().unwrap_or_default() {
                "Page.createIsolatedWorld" => Ok(serde_json::json!({ "executionContextId": 7 })),
                "DOM.resolveNode" => {
                    let id = params["backendNodeId"].as_i64().unwrap_or_default();
                    // The page world's context is the one the browser picks when
                    // no isolated context is named.
                    let world = if params.get("executionContextId").is_some() {
                        "node"
                    } else {
                        "main"
                    };
                    Ok(serde_json::json!({ "object": { "objectId": format!("{world}-{id}") } }))
                }
                "Runtime.callFunctionOn" => {
                    if params["functionDeclaration"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("allowOverlay")
                    {
                        return Ok(serde_json::json!({ "result": verdict }));
                    }
                    if params["functionDeclaration"] == DOCUMENT_WINDOW_JS {
                        return match window.as_ref() {
                            Some((named, _)) => Ok(named.clone()),
                            None => Err("the window was read for a non-document".to_string()),
                        };
                    }
                    let chain = params["objectId"].as_str().unwrap_or_default();
                    let covered_chain = chain == "chain-covered";
                    if params["returnByValue"] == true {
                        let length = if covered_chain { covered_count } else { count };
                        return Ok(serde_json::json!({
                            "result": { "type": "number", "value": length }
                        }));
                    }
                    if params["arguments"]
                        .as_array()
                        .is_some_and(|arguments| !arguments.is_empty())
                    {
                        let index = params["arguments"][0]["value"].as_u64().unwrap_or_default();
                        let prefix = if covered_chain { "max_covered" } else { "isolated" };
                        return Ok(serde_json::json!({
                            "result": {
                                "type": "object",
                                "subtype": "node",
                                "objectId": format!("{prefix}-{index}"),
                            }
                        }));
                    }
                    let handle = if chain == "node-42" {
                        "chain-covered"
                    } else {
                        "chain"
                    };
                    Ok(serde_json::json!({
                        "result": { "type": "object", "subtype": "array", "className": "Array", "objectId": handle }
                    }))
                }
                "DOM.describeNode" => {
                    let object = params["objectId"].as_str().unwrap_or_default();
                    let (base, length) = if object.starts_with("max_covered-") {
                        (300, covered_count)
                    } else {
                        (200, count)
                    };
                    let prefix = if base == 300 { "max_covered-" } else { "isolated-" };
                    let index: i64 = object.trim_start_matches(prefix).parse().unwrap_or(-1);
                    if window.is_some() && index + 1 == length as i64 {
                        return Ok(serde_json::json!({
                            "node": { "backendNodeId": base + index, "nodeType": DOCUMENT_NODE }
                        }));
                    }
                    Ok(serde_json::json!({ "node": { "backendNodeId": base + index } }))
                }
                "DOMDebugger.getEventListeners" => {
                    let object = params["objectId"].as_str().unwrap_or_default();
                    if object == "page-window" {
                        return match window.as_ref() {
                            Some((_, answer)) => answer.clone(),
                            None => Err("an unexpected window was inspected".to_string()),
                        };
                    }
                    let backend = object
                        .trim_start_matches("main-")
                        .parse::<i64>()
                        .unwrap_or(-1);
                    if backend >= 300 {
                        let index = backend - 300;
                        return match covered.as_ref() {
                            Some(list) => list
                                .get(usize::try_from(index).unwrap_or(usize::MAX))
                                .cloned()
                                .unwrap_or_else(|| {
                                    Err("an unexpected covered node was inspected".to_string())
                                }),
                            None => quiet(),
                        };
                    }
                    let index = backend - 200;
                    listeners
                        .get(usize::try_from(index).unwrap_or(usize::MAX))
                        .cloned()
                        .unwrap_or_else(|| Err("an unexpected node was inspected".to_string()))
                }
                _ => Ok(serde_json::json!({})),
            }
        })
        .await;
        let receiver = Receiver {
            backend_node_id: 43,
            frame_id: "frame-1".to_string(),
        };
        let delivery = node_activates_ref(
            &client,
            "session",
            "frame-1",
            &receiver,
            42,
            "a#ref",
            Relation::FormControl,
            true,
        )
        .await;
        (delivery, calls)
    }

    fn covering_link() -> Value {
        serde_json::json!({
            "type": "object",
            "subtype": "node",
            "className": "HTMLAnchorElement",
            "objectId": "overlay-in-frame",
        })
    }

    #[tokio::test]
    async fn campaign_click_overlay_listener_check_walks_the_press_path_in_the_page_world() {
        let (delivery, calls) = press_chain_check(
            covering_link(),
            vec![
                Ok(serde_json::json!({ "listeners": [] })),
                Ok(serde_json::json!({ "listeners": [reported("focus")] })),
                Ok(serde_json::json!({ "listeners": [reported("keydown")] })),
            ],
        )
        .await;
        assert_eq!(delivery, Ok(Some(Delivery::Pointer)));
        let calls = calls.lock().unwrap();
        // Every node on both paths is inspected: the node the press lands on
        // inside the overlay with the overlay and its ancestors, then the covered
        // link and its ancestors. Each listener read runs on the page-world
        // handle rather than the isolated world's wrapper, which would hide the
        // page's handlers.
        let inspected: Vec<&Value> = calls
            .iter()
            .filter(|call| call["method"] == "DOMDebugger.getEventListeners")
            .collect();
        assert_eq!(
            inspected.len(),
            6,
            "the child, the link and the document, then the covered link and its path"
        );
        let expected = [200, 201, 202, 300, 301, 302];
        for (call, backend) in inspected.iter().zip(expected) {
            assert_eq!(
                call["params"]["objectId"],
                format!("main-{backend}"),
                "the listener read uses the page world"
            );
        }
        // The paths are enumerated in the isolated world, one describe per node.
        let described: Vec<&Value> = calls
            .iter()
            .filter(|call| call["method"] == "DOM.describeNode")
            .collect();
        assert_eq!(described.len(), 6);
        for (call, node) in described.iter().zip([
            "isolated-0",
            "isolated-1",
            "isolated-2",
            "max_covered-0",
            "max_covered-1",
            "max_covered-2",
        ]) {
            assert_eq!(call["params"]["objectId"], node);
        }
        // Each isolated node is resolved into the page world: those resolutions
        // name no isolated context.
        let page_world: Vec<&Value> = calls
            .iter()
            .filter(|call| call["method"] == "DOM.resolveNode")
            .filter(|call| call["params"].get("executionContextId").is_none())
            .collect();
        assert_eq!(page_world.len(), 6);
        for (call, backend) in page_world.iter().zip(expected) {
            assert_eq!(call["params"]["backendNodeId"], backend as i64);
        }
        // One relation call, which answers with the covering link itself.
        let relations: Vec<&Value> = calls
            .iter()
            .filter(|call| call["method"] == "Runtime.callFunctionOn")
            .filter(|call| {
                call["params"]["functionDeclaration"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("allowOverlay")
            })
            .collect();
        assert_eq!(relations.len(), 1);
        // The path walk is the isolated tree walk, not the relation body.
        assert!(PRESS_CHAIN_JS.contains("node.parentNode"));
        assert!(PRESS_CHAIN_JS.contains("getRootNode"));
    }

    #[tokio::test]
    async fn campaign_click_overlay_listener_check_accounts_for_every_answer() {
        // A handler on the hit-tested child, not the link itself, still makes the
        // covering link a different press.
        for press in ["click", "mousedown", "pointerdown", "mouseup", "pointerup"] {
            let (present, _) = press_chain_check(
                covering_link(),
                vec![
                    Ok(serde_json::json!({ "listeners": [reported(press)] })),
                    Ok(serde_json::json!({ "listeners": [] })),
                ],
            )
            .await;
            assert_eq!(
                present,
                Ok(None),
                "a {press} handler on the hit-tested child refuses the equivalence"
            );
        }

        // A command that fails or a reply that is not a listener list cannot
        // verify the link, so the equivalence is refused with a reason.
        for unavailable in [
            Err("DOMDebugger.getEventListeners is not supported".to_string()),
            Ok(serde_json::json!({})),
            Ok(serde_json::json!({ "listeners": { "length": 0 } })),
            Ok(serde_json::json!({ "listeners": [{ "type": null }] })),
        ] {
            let (delivery, _) = press_chain_check(
                covering_link(),
                vec![Ok(serde_json::json!({ "listeners": [] })), unavailable],
            )
            .await;
            let error = delivery.expect_err("an unverified covering link is refused");
            assert!(
                error.contains("did not report the event listeners of the press"),
                "{error}"
            );
            assert!(error.contains("a#ref"), "{error}");
        }
    }

    #[tokio::test]
    async fn campaign_click_overlay_listener_check_reads_the_covered_links_own_path() {
        // The press the agent asked for starts on the covered link, so a handler
        // added with `addEventListener` there runs on that press and not on the
        // press the overlay receives. The comparator's inline attribute check
        // cannot see it, so the covered link's own path is inspected too.
        let quiet_overlay = || {
            vec![
                Ok(serde_json::json!({ "listeners": [] })),
                Ok(serde_json::json!({ "listeners": [] })),
                Ok(serde_json::json!({ "listeners": [] })),
            ]
        };
        let (delivery, _) = press_chain_check_full(
            covering_link(),
            quiet_overlay(),
            Some(quiet_overlay()),
            None,
        )
        .await;
        assert_eq!(delivery, Ok(Some(Delivery::Pointer)));

        // A handler on the covered link itself, and one on an ancestor above it,
        // both refuse the equivalence: neither would run on the overlay's press.
        for position in [0, 1] {
            let mut covered = quiet_overlay();
            covered[position] = Ok(serde_json::json!({ "listeners": [reported("click")] }));
            let (delivery, _) =
                press_chain_check_full(covering_link(), quiet_overlay(), Some(covered), None).await;
            assert_eq!(
                delivery,
                Ok(None),
                "a click handler at position {position} of the covered path refuses the press"
            );
        }

        // A covered path the browser does not report leaves the two presses
        // unproven, so the click is refused with a reason rather than accepted.
        let mut unreported = quiet_overlay();
        unreported[0] = Ok(serde_json::json!({}));
        let (delivery, _) =
            press_chain_check_full(covering_link(), quiet_overlay(), Some(unreported), None).await;
        let error = delivery.expect_err("an unverified covered path refuses the overlay");
        assert!(
            error.contains("did not report the event listeners of the press"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn campaign_click_drawn_face_needs_a_quiet_path_above_its_container() {
        // The face, the container that holds it and the control, and the
        // document: the path a pointer press bubbles along.
        let quiet = || {
            vec![
                Ok(serde_json::json!({ "listeners": [] })),
                Ok(serde_json::json!({ "listeners": [] })),
                Ok(serde_json::json!({ "listeners": [reported("focus")] })),
            ]
        };
        let keyboard = || serde_json::json!({ "type": "string", "value": "keyboard" });

        // No handler anywhere on the path keeps the Space activation.
        let (delivery, _) = press_chain_check(keyboard(), quiet()).await;
        assert_eq!(delivery, Ok(Some(Delivery::Keyboard)));

        // A handler above the common container, on the document itself, still
        // sees the click the Space press bubbles, so the face no longer stands
        // in for a pointer press.
        for press in ["click", "mouseup", "pointerup"] {
            let (delivery, _) = press_chain_check(
                keyboard(),
                vec![
                    Ok(serde_json::json!({ "listeners": [] })),
                    Ok(serde_json::json!({ "listeners": [] })),
                    Ok(serde_json::json!({ "listeners": [reported(press)] })),
                ],
            )
            .await;
            assert_eq!(
                delivery,
                Ok(None),
                "a {press} handler above the container refuses the keyboard path"
            );
        }

        // The face's own handler refuses the keyboard path as well.
        let (delivery, _) = press_chain_check(
            keyboard(),
            vec![
                Ok(serde_json::json!({ "listeners": [reported("click")] })),
                Ok(serde_json::json!({ "listeners": [] })),
                Ok(serde_json::json!({ "listeners": [] })),
            ],
        )
        .await;
        assert_eq!(delivery, Ok(None));

        // An unreported listener list leaves the path unverified, so the press is
        // refused rather than routed to the keyboard.
        let (delivery, _) = press_chain_check(
            keyboard(),
            vec![
                Ok(serde_json::json!({ "listeners": [] })),
                Ok(serde_json::json!({})),
                Ok(serde_json::json!({ "listeners": [] })),
            ],
        )
        .await;
        assert_eq!(delivery, Ok(None));
    }

    fn page_window() -> Value {
        serde_json::json!({
            "result": { "type": "object", "className": "Window", "objectId": "page-window" }
        })
    }

    #[tokio::test]
    async fn campaign_click_overlay_listener_check_reads_the_window_above_the_document() {
        // The child, the link and the document are quiet, and so is the window
        // the press bubbles on to: the covering link is the same press.
        let quiet = || {
            vec![
                Ok(serde_json::json!({ "listeners": [] })),
                Ok(serde_json::json!({ "listeners": [] })),
                Ok(serde_json::json!({ "listeners": [] })),
            ]
        };
        let (delivery, calls) = press_chain_check_with_window(
            covering_link(),
            quiet(),
            Some((
                page_window(),
                Ok(serde_json::json!({ "listeners": [reported("keydown")] })),
            )),
        )
        .await;
        assert_eq!(delivery, Ok(Some(Delivery::Pointer)));
        {
            let calls = calls.lock().unwrap();
            // The window is named from each document's page-world handle, and its
            // listeners are read on that page-world window.
            let named: Vec<&Value> = calls
                .iter()
                .filter(|call| call["params"]["functionDeclaration"] == DOCUMENT_WINDOW_JS)
                .collect();
            assert_eq!(named.len(), 2, "both paths end on the document");
            assert_eq!(named[0]["params"]["objectId"], "main-202");
            assert_eq!(named[1]["params"]["objectId"], "main-302");
            assert!(calls.iter().any(|call| {
                call["method"] == "DOMDebugger.getEventListeners"
                    && call["params"]["objectId"] == "page-window"
            }));
        }

        // A press handler on the window sees the press and can cancel or
        // redirect it, so the covering link is a different press.
        for press in PRESS_EVENTS {
            let (delivery, _) = press_chain_check_with_window(
                covering_link(),
                quiet(),
                Some((
                    page_window(),
                    Ok(serde_json::json!({ "listeners": [reported(press)] })),
                )),
            )
            .await;
            assert_eq!(
                delivery,
                Ok(None),
                "a window {press} handler refuses the overlay"
            );
        }

        // The face's keyboard path refuses a window click handler as well.
        let (delivery, _) = press_chain_check_with_window(
            serde_json::json!({ "type": "string", "value": "keyboard" }),
            quiet(),
            Some((
                page_window(),
                Ok(serde_json::json!({ "listeners": [reported("click")] })),
            )),
        )
        .await;
        assert_eq!(delivery, Ok(None));

        // A window the browser cannot name, or whose listeners it does not
        // report, leaves the path unverified.
        for (named, answer) in [
            (
                serde_json::json!({ "result": { "type": "object", "subtype": "null", "value": null } }),
                Ok(serde_json::json!({ "listeners": [] })),
            ),
            (
                serde_json::json!({
                    "result": { "type": "object" },
                    "exceptionDetails": { "text": "Uncaught" }
                }),
                Ok(serde_json::json!({ "listeners": [] })),
            ),
            (page_window(), Ok(serde_json::json!({}))),
            (page_window(), Err("not supported".to_string())),
        ] {
            let (delivery, _) =
                press_chain_check_with_window(covering_link(), quiet(), Some((named, answer)))
                    .await;
            let error = delivery.expect_err("an unverified window refuses the overlay");
            assert!(error.contains("did not report"), "{error}");
        }
    }

    #[test]
    fn campaign_click_window_read_does_not_trust_page_getters() {
        // The window comes from the realm's own global, not `defaultView`, and
        // is checked against the document through the unforgeable `document`.
        assert!(!DOCUMENT_WINDOW_JS.contains("defaultView"));
        assert!(!DOCUMENT_WINDOW_JS.contains("use strict"));
        assert!(DOCUMENT_WINDOW_JS.contains("(function() { return this; })()"));
        assert!(DOCUMENT_WINDOW_JS.contains("global.document === this"));
    }

    #[test]
    fn campaign_click_selector_path_shares_the_overlay_comparator() {
        // Both paths accept exactly the same overlay links, so the selector
        // blocker script embeds the one comparator unchanged.
        let blocker = crate::native::element::blocker_at_js();
        assert!(blocker.contains(SAME_DESTINATION_JS.trim()));
        assert!(blocker.contains(OVERLAY_REACHES_JS.trim()));
    }

    #[test]
    fn campaign_click_selector_path_treats_media_controls_as_interactive() {
        // `overlayReaches` runs on each path's own interactive list. Media with
        // native controls owns the press on the ref path, so the selector path's
        // list names it too, and a covering link whose hit child is
        // `<audio controls>` is refused on both paths instead of operating the
        // player.
        let list = |source: &str, name: &str| {
            let start = source
                .find(name)
                .unwrap_or_else(|| panic!("{name} is defined"));
            let rest = &source[start..];
            let open = rest.find('\'').unwrap() + 1;
            let close = open + rest[open..].find('\'').unwrap();
            rest[open..close]
                .split(", ")
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        let reference = list(RELATION_HELPERS_JS, "const INTERACTIVE =");
        let blocker = crate::native::element::blocker_at_js();
        let selector = list(&blocker, "const interactiveSel =");
        for media in ["video[controls]", "audio[controls]"] {
            assert!(reference.iter().any(|entry| entry == media), "{media}");
            assert!(selector.iter().any(|entry| entry == media), "{media}");
        }
        // The overlay rules embedded in the blocker use that same list.
        let reaches = blocker.find("const overlayReaches").unwrap();
        let defined = blocker.find("const isInteractive").unwrap();
        assert!(defined < reaches);
    }

    #[test]
    fn campaign_click_drawn_face_is_only_accepted_for_a_native_check_control() {
        let js = Relation::FormControl.source();
        assert!(js.contains("input[type=\"checkbox\"], input[type=\"radio\"]"));
        assert!(js.contains("return 'keyboard';"));
        // The cover must not be a control itself, sit inside one, or sit in a
        // label, and the smallest holder of both must hold nothing else and must
        // be a container the face is drawn in, not the cover itself.
        assert!(js.contains("cover.closest(OTHER_CONTROL)"));
        assert!(js.contains("cover.closest('label')"));
        assert!(js.contains("smallest === cover"));
        assert!(js.contains("for (const node of smallest.querySelectorAll('*'))"));
        // A face must be drawn in the control's own tree, the container must
        // be local to the control, and another tree's control inside the
        // container keeps the point for itself.
        assert!(js.contains("if (cover.getRootNode() !== control.getRootNode()) return false;"));
        assert!(js.contains("if (!isLocalContainer(smallest)) return false;"));
        assert!(js.contains("n !== doc.body && n !== doc.documentElement"));
        assert!(js.contains("if (node.shadowRoot || isCustomElement(node)) return false;"));
        assert!(js.contains("n.localName.includes('-')"));
        // The element relation never turns a press into a key activation.
        assert!(!Relation::Element.source().contains("'keyboard'"));
    }

    #[test]
    fn campaign_click_drawn_face_counts_only_roles_that_take_the_press() {
        // A radio is drawn inside `role="radiogroup"`, `group` or a landmark, so
        // a bare `[role]` in the control list refuses the very markup the rule
        // exists for. Only a widget role takes the press the face would stand in
        // for, and each one is matched as a token so `role="checkbox switch"`
        // still counts.
        let js = Relation::FormControl.source();
        assert!(!js.contains(", [role],"));
        assert!(js.contains("'[role~=\"' + role + '\"]'"));
        for role in [
            "button", "checkbox", "radio", "switch", "slider", "link", "textbox",
        ] {
            assert!(js.contains(&format!("'{role}'")), "{role}");
        }
        for grouping in [
            "radiogroup",
            "group",
            "presentation",
            "none",
            "region",
            "main",
        ] {
            assert!(!js.contains(&format!("'{grouping}'")), "{grouping}");
        }
        assert!(js.contains("const OTHER_CONTROL = 'a[href], area[href], button"));
        assert!(js.contains("+ CONTROL_ROLES +"));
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
}
