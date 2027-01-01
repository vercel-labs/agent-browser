//! Boxes and attributes for the refs of a snapshot, read in bulk.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use super::a11y::active_frame_sessions;
use super::cdp::client::CdpClient;
use super::element::RefMap;

const OBJECT_GROUP: &str = "agent-browser-ref-details";

/// Returns one entry per argument, in order. The box is the element's `getBoundingClientRect`, the
/// same numbers `get box` reports, so an element inside an iframe is measured in that iframe.
const READ_FUNCTION: &str = r#"function(boxes, attrs, ...elements) {
    // Read through the prototypes: a form field named like a DOM property hides it on the form.
    const isConnected = Object.getOwnPropertyDescriptor(Node.prototype, 'isConnected').get;
    return elements.map((element) => {
        if (!(element instanceof Element) || !isConnected.call(element)) return null;
        const details = {};
        if (boxes) {
            const { x, y, width, height } = Element.prototype.getBoundingClientRect.call(element);
            details.box = { x, y, width, height };
        }
        if (attrs.length > 0) {
            details.attrs = {};
            for (const name of attrs) {
                const value = Element.prototype.getAttribute.call(element, name);
                if (value !== null) details.attrs[name] = value;
            }
        }
        return details;
    });
}"#;

/// What `snapshot --boxes` and `snapshot --attr <name>` add to each ref in JSON output.
pub(crate) struct RefDetailsRequest {
    boxes: bool,
    attrs: Vec<String>,
}

impl RefDetailsRequest {
    /// `None` when the command asks for no details.
    pub(crate) fn from_command(cmd: &Value) -> Result<Option<Self>, String> {
        let boxes = cmd.get("boxes").and_then(Value::as_bool).unwrap_or(false);
        let attrs: Vec<String> = cmd
            .get("attrs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        if !boxes && attrs.is_empty() {
            return Ok(None);
        }
        if cmd.get("delta").and_then(Value::as_bool).unwrap_or(false) {
            return Err("--boxes and --attr cannot be combined with --delta".to_string());
        }
        Ok(Some(Self { boxes, attrs }))
    }

    /// Fails on protocols that cannot read details in bulk, instead of leaving them out silently.
    pub(crate) fn reject_unsupported(cmd: &Value, protocol: &str) -> Result<(), String> {
        match Self::from_command(cmd)? {
            Some(_) => Err(format!(
                "action_unsupported: `snapshot --boxes` and `snapshot --attr` require Chrome (CDP) and are not supported on {protocol}"
            )),
            None => Ok(()),
        }
    }
}

/// Reads the details of `refs`. A ref whose element is gone, or whose frame cannot be read, is
/// absent from the result.
pub(crate) async fn read_ref_details(
    client: &CdpClient,
    session_id: &str,
    iframe_sessions: &HashMap<String, String>,
    ref_map: &RefMap,
    refs: &HashSet<String>,
    request: &RefDetailsRequest,
) -> Result<HashMap<String, Map<String, Value>>, String> {
    // A function call only accepts elements of one JavaScript context, so each frame is one call.
    let mut by_frame: HashMap<Option<String>, Vec<(String, i64)>> = HashMap::new();
    for (ref_id, entry) in ref_map.entries_sorted() {
        let Some(node) = entry.backend_node_id.filter(|_| refs.contains(&ref_id)) else {
            continue;
        };
        by_frame
            .entry(entry.frame_id)
            .or_default()
            .push((ref_id, node));
    }
    let frame_sessions = if by_frame.keys().any(Option::is_some) {
        active_frame_sessions(client, session_id, iframe_sessions).await?
    } else {
        HashMap::new()
    };
    let reads = by_frame.iter().filter_map(|(frame_id, nodes)| {
        let session = match frame_id {
            Some(id) => frame_sessions.get(id)?.as_str(),
            None => session_id,
        };
        Some(read_frame(client, session, nodes, request))
    });
    Ok(futures_util::future::join_all(reads)
        .await
        .into_iter()
        .flatten()
        .collect())
}

async fn read_frame(
    client: &CdpClient,
    session_id: &str,
    nodes: &[(String, i64)],
    request: &RefDetailsRequest,
) -> Vec<(String, Map<String, Value>)> {
    let handles = nodes.iter().map(|(ref_id, node)| async move {
        let resolved = client
            .send_command(
                "DOM.resolveNode",
                Some(json!({ "backendNodeId": node, "objectGroup": OBJECT_GROUP })),
                Some(session_id),
            )
            .await
            .ok()?;
        let object_id = resolved.pointer("/object/objectId")?.as_str()?.to_string();
        Some((ref_id, object_id))
    });
    let handles: Vec<(&String, String)> = futures_util::future::join_all(handles)
        .await
        .into_iter()
        .flatten()
        .collect();
    let Some((_, this)) = handles.first() else {
        return Vec::new();
    };
    let mut arguments = vec![
        json!({ "value": request.boxes }),
        json!({ "value": request.attrs }),
    ];
    arguments.extend(
        handles
            .iter()
            .map(|(_, object_id)| json!({ "objectId": object_id })),
    );
    let result = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(json!({
                "objectId": this,
                "functionDeclaration": READ_FUNCTION,
                "arguments": arguments,
                "returnByValue": true,
            })),
            Some(session_id),
        )
        .await;
    let _ = client
        .send_command(
            "Runtime.releaseObjectGroup",
            Some(json!({ "objectGroup": OBJECT_GROUP })),
            Some(session_id),
        )
        .await;
    let Ok(mut result) = result else {
        return Vec::new();
    };
    let Some(Value::Array(values)) = result.pointer_mut("/result/value").map(Value::take) else {
        return Vec::new();
    };
    handles
        .into_iter()
        .zip(values)
        .filter_map(|((ref_id, _), value)| match value {
            Value::Object(details) => Some((ref_id.clone(), details)),
            _ => None,
        })
        .collect()
}

/// Adds `details` to the `refs` of a snapshot reply.
pub(crate) fn attach_ref_details(
    response: &mut Value,
    details: HashMap<String, Map<String, Value>>,
) {
    for (ref_id, fields) in details {
        if let Some(Value::Object(entry)) = response.pointer_mut(&format!("/refs/{ref_id}")) {
            entry.extend(fields);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_are_opt_in_and_reject_delta() {
        assert!(RefDetailsRequest::from_command(&json!({}))
            .unwrap()
            .is_none());
        let request =
            RefDetailsRequest::from_command(&json!({ "attrs": ["data-testid"] })).unwrap();
        assert!(request.is_some_and(|request| !request.boxes && request.attrs == ["data-testid"]));
        assert!(RefDetailsRequest::from_command(&json!({ "boxes": true, "delta": true })).is_err());
    }

    #[test]
    fn other_protocols_fail_instead_of_leaving_details_out() {
        assert!(RefDetailsRequest::reject_unsupported(&json!({}), "BiDi").is_ok());
        let error =
            RefDetailsRequest::reject_unsupported(&json!({ "boxes": true }), "BiDi").unwrap_err();
        assert!(error.starts_with("action_unsupported:"));
    }
}
