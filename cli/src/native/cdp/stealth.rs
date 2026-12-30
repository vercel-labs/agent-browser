//! Opt-in stealth attach for [`CdpClient`](super::client::CdpClient).
//!
//! Two things an attached client normally does are visible to the page:
//!
//! - `Runtime.enable` makes Chrome serialize the arguments of every console
//!   call for the client, so a page can log an object with a getter (an
//!   `Error` with a `stack` getter, for example) and notice that something
//!   read it.
//! - `Runtime.evaluate` without a context runs in the page's main world, so
//!   page code that wraps DOM methods sees the client's calls.
//!
//! With stealth attach on, the client answers `Runtime.enable` locally without
//! sending it, and runs `Runtime.evaluate` and `DOM.resolveNode` calls that name
//! no execution context in an isolated world of the target's main frame. The
//! world is created with `Page.createIsolatedWorld` and found again through
//! `Page.getFrameTree`, so no `Runtime` events are needed to know its id.
//! Objects returned from the isolated world keep `Runtime.callFunctionOn` and
//! friends in that world too.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde_json::{json, Value};

/// Name of the isolated world agent-browser evaluates in.
pub(super) const WORLD_NAME: &str = "agent-browser";

/// What stealth attach does with an outgoing command.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Route {
    /// Answer locally with an empty result; nothing reaches the browser.
    Suppress,
    /// Send it with the isolated world's id in the named parameter.
    Isolate(&'static str),
    /// Send it unchanged.
    Forward,
}

/// The isolated world created for one document of a target's main frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct World {
    pub frame_id: String,
    pub loader_id: String,
    pub context_id: i64,
}

/// Per-client stealth attach state.
#[derive(Default)]
pub(super) struct StealthAttach {
    enabled: AtomicBool,
    /// Session id ("" for a direct page connection) to its main frame's world.
    worlds: Mutex<HashMap<String, World>>,
}

impl StealthAttach {
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
        if !enabled {
            self.worlds
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    /// The world cached for `session`, if it still belongs to the document
    /// identified by `frame_id` and `loader_id`. A new document gets a new
    /// loader id, and its old world is gone with it.
    pub fn world_for(&self, session: &str, frame_id: &str, loader_id: &str) -> Option<i64> {
        self.worlds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session)
            .filter(|world| world.frame_id == frame_id && world.loader_id == loader_id)
            .map(|world| world.context_id)
    }

    pub fn remember(&self, session: &str, world: World) {
        self.worlds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.to_string(), world);
    }

    pub fn forget(&self, session: &str) {
        self.worlds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session);
    }
}

/// How stealth attach routes `method` with `params`.
pub(super) fn route(method: &str, params: Option<&Value>) -> Route {
    let names = |key: &str| {
        params
            .and_then(|p| p.get(key))
            .is_some_and(|v| !v.is_null())
    };
    match method {
        "Runtime.enable" => Route::Suppress,
        "Runtime.evaluate" if !names("contextId") && !names("uniqueContextId") => {
            Route::Isolate("contextId")
        }
        "DOM.resolveNode" if !names("executionContextId") => Route::Isolate("executionContextId"),
        _ => Route::Forward,
    }
}

/// The main frame's id and loader id from a `Page.getFrameTree` result.
pub(super) fn main_frame(tree: &Value) -> Option<(String, String)> {
    let frame = tree.get("frameTree")?.get("frame")?;
    Some((
        frame.get("id")?.as_str()?.to_string(),
        frame.get("loaderId")?.as_str()?.to_string(),
    ))
}

/// `params` with `field` set to `context_id`.
pub(super) fn with_context(params: Option<Value>, field: &str, context_id: i64) -> Value {
    let mut params = match params {
        Some(Value::Object(map)) => Value::Object(map),
        _ => json!({}),
    };
    params[field] = json!(context_id);
    params
}

/// Params for `Page.createIsolatedWorld` on `frame_id`.
pub(super) fn create_world_params(frame_id: &str) -> Value {
    json!({
        "frameId": frame_id,
        "worldName": WORLD_NAME,
        "grantUniveralAccess": false,
    })
}

/// Whether a command failed because the target has no such method, as a
/// worker answers `Page.getFrameTree`.
pub(super) fn is_missing_method_error(error: &str) -> bool {
    error.contains("wasn't found")
}

/// Whether a command failed because the context it named is gone.
pub(super) fn is_stale_context_error(error: &str) -> bool {
    error.contains("Cannot find context with specified id")
        || error.contains("Execution context was destroyed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_enable_is_suppressed() {
        assert_eq!(route("Runtime.enable", None), Route::Suppress);
    }

    #[test]
    fn evaluate_without_context_is_isolated() {
        let params = json!({ "expression": "1 + 1", "returnByValue": true });
        assert_eq!(
            route("Runtime.evaluate", Some(&params)),
            Route::Isolate("contextId")
        );
        assert_eq!(route("Runtime.evaluate", None), Route::Isolate("contextId"));
        let null_context = json!({ "expression": "1", "contextId": null });
        assert_eq!(
            route("Runtime.evaluate", Some(&null_context)),
            Route::Isolate("contextId")
        );
    }

    #[test]
    fn evaluate_with_explicit_context_is_forwarded() {
        let by_id = json!({ "expression": "1", "contextId": 7 });
        let by_unique = json!({ "expression": "1", "uniqueContextId": "abc" });
        assert_eq!(route("Runtime.evaluate", Some(&by_id)), Route::Forward);
        assert_eq!(route("Runtime.evaluate", Some(&by_unique)), Route::Forward);
    }

    #[test]
    fn resolve_node_without_context_is_isolated() {
        let params = json!({ "backendNodeId": 12 });
        assert_eq!(
            route("DOM.resolveNode", Some(&params)),
            Route::Isolate("executionContextId")
        );
        let explicit = json!({ "backendNodeId": 12, "executionContextId": 3 });
        assert_eq!(route("DOM.resolveNode", Some(&explicit)), Route::Forward);
    }

    #[test]
    fn other_methods_are_forwarded() {
        for method in [
            "Runtime.callFunctionOn",
            "Runtime.disable",
            "Runtime.runIfWaitingForDebugger",
            "Page.enable",
            "Network.enable",
            "DOM.getDocument",
        ] {
            assert_eq!(route(method, None), Route::Forward, "{method}");
        }
    }

    #[test]
    fn main_frame_reads_id_and_loader() {
        let tree = json!({
            "frameTree": {
                "frame": { "id": "F1", "loaderId": "L1", "url": "https://example.com/" },
                "childFrames": [{ "frame": { "id": "F2", "loaderId": "L2" } }]
            }
        });
        assert_eq!(
            main_frame(&tree),
            Some(("F1".to_string(), "L1".to_string()))
        );
        assert_eq!(main_frame(&json!({})), None);
    }

    #[test]
    fn with_context_keeps_params_and_sets_field() {
        let params = json!({ "expression": "document.title", "returnByValue": true });
        let routed = with_context(Some(params), "contextId", 42);
        assert_eq!(routed["expression"], "document.title");
        assert_eq!(routed["returnByValue"], true);
        assert_eq!(routed["contextId"], 42);
        assert_eq!(
            with_context(None, "executionContextId", 5),
            json!({ "executionContextId": 5 })
        );
    }

    #[test]
    fn worlds_are_scoped_to_session_and_document() {
        let stealth = StealthAttach::default();
        stealth.remember(
            "S1",
            World {
                frame_id: "F1".to_string(),
                loader_id: "L1".to_string(),
                context_id: 9,
            },
        );
        assert_eq!(stealth.world_for("S1", "F1", "L1"), Some(9));
        assert_eq!(stealth.world_for("S1", "F1", "L2"), None, "new document");
        assert_eq!(stealth.world_for("S2", "F1", "L1"), None, "other session");
        stealth.forget("S1");
        assert_eq!(stealth.world_for("S1", "F1", "L1"), None);
    }

    #[test]
    fn disabling_drops_cached_worlds() {
        let stealth = StealthAttach::default();
        stealth.set_enabled(true);
        stealth.remember(
            "S1",
            World {
                frame_id: "F1".to_string(),
                loader_id: "L1".to_string(),
                context_id: 9,
            },
        );
        stealth.set_enabled(false);
        assert!(!stealth.is_enabled());
        assert_eq!(stealth.world_for("S1", "F1", "L1"), None);
    }

    #[test]
    fn missing_method_errors_are_recognized() {
        assert!(is_missing_method_error(
            "CDP error (Page.getFrameTree): 'Page.getFrameTree' wasn't found"
        ));
        assert!(!is_missing_method_error(
            "CDP error (Page.getFrameTree): Target closed"
        ));
    }

    #[test]
    fn stale_context_errors_are_recognized() {
        assert!(is_stale_context_error(
            "CDP error (Runtime.evaluate): Cannot find context with specified id"
        ));
        assert!(!is_stale_context_error(
            "CDP error (Runtime.evaluate): Object reference chain is too long"
        ));
    }
}
