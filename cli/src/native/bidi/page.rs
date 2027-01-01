//! Page-level Firefox commands: navigation, history, reading page state, and evaluate.

use std::time::Duration;

use serde_json::{json, Value};

use super::daemon::session;
use super::navigation::{self, Load, Wait};
use super::network;
use super::session::BidiSession;
use crate::native::actions::{eval_data, DaemonState};

const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Navigates the active tab and returns `{url, title, targetId}` like `BrowserManager::navigate`.
/// `waitUntil` maps to the load wait.
pub async fn navigate(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url = cmd
        .get("url")
        .and_then(Value::as_str)
        .ok_or("Missing 'url' parameter")?;
    let timeout_ms = cmd
        .get("timeout")
        .and_then(Value::as_u64)
        .unwrap_or(state.default_timeout_ms);
    let wait = Wait::from_wait_until(cmd.get("waitUntil").and_then(Value::as_str), timeout_ms);
    network::set_origin_headers(cmd, url, state).await?;
    let landing = navigation::load(state, Load::Url { url, wait }).await?;
    if landing.prompt {
        return Ok(json!({
            "url": landing.url,
            "targetId": landing.context,
            "dialogOpened": true,
        }));
    }
    if let Some(message) = navigation::neterror_message(&landing.url) {
        return Err(format!("Navigation failed: {message}"));
    }
    let title = session(state)?
        .eval("document.title")
        .await
        .unwrap_or(Value::Null);
    Ok(json!({
        "url": landing.url,
        "title": title,
        "targetId": landing.context,
    }))
}

/// The `{url}` answer a load reports, flagging a prompt that stopped it the way `navigate` does.
fn landing_json(landing: navigation::Landing) -> Value {
    let mut result = json!({ "url": landing.url });
    if landing.prompt {
        result["dialogOpened"] = json!(true);
    }
    result
}

/// Moves `delta` entries through the active tab's history and returns `{url}` like `BrowserManager`.
async fn traverse_history(delta: i64, state: &mut DaemonState) -> Result<Value, String> {
    let landing = navigation::load(state, Load::History { delta }).await?;
    let mut result = landing_json(landing);
    result["refsValid"] = json!(false);
    Ok(result)
}

/// History back. Must return what Chrome's `handle_history` returns.
pub async fn back(_cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    traverse_history(-1, state).await
}

/// History forward. Must return what Chrome's `handle_history` returns.
pub async fn forward(_cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    traverse_history(1, state).await
}

/// Reload. Must return what Chrome's `handle_reload` returns.
pub async fn reload(_cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let landing = navigation::load(state, Load::Reload).await?;
    Ok(landing_json(landing))
}

/// Page HTML. Must return `{html, origin}` like Chrome's `handle_content`.
pub async fn content(state: &mut DaemonState) -> Result<Value, String> {
    let ff = session(state)?;
    let html = ff.eval("document.documentElement.outerHTML").await?;
    let origin = ff.url().await.unwrap_or_default();
    Ok(json!({ "html": html.as_str().unwrap_or(""), "origin": origin }))
}

/// Evaluates `script` and returns `{result, origin}` like Chrome's `handle_evaluate`.
pub async fn evaluate(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let script = cmd
        .get("script")
        .and_then(Value::as_str)
        .ok_or("Missing 'script' parameter")?;
    let ff = session(state)?;
    let (result, unserializable) = ff.eval_result(script, false).await?;
    let origin = ff.url().await.unwrap_or_default();
    Ok(eval_data(result, origin, unserializable))
}

/// Polls `expression` in the active context until it is true, failing with
/// `Wait timed out after {timeout_ms}ms` at the deadline.
pub(super) async fn poll_until_true(
    ff: &BidiSession,
    expression: &str,
    timeout_ms: u64,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if ff.eval_lenient(expression).await?.as_bool() == Some(true) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("Wait timed out after {timeout_ms}ms"));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::actions::INVALID_SELECTOR_KEY;
    use crate::native::bidi::session::tests::{
        fake_session, fake_session_with, fake_session_with_replies, fake_session_with_script,
        FakeReply,
    };
    use crate::native::page::is_bidi_ref_gone as bidi_ref_gone;

    async fn wait(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
        crate::native::page_commands::run(
            crate::native::command_spec::PageCommand::Wait,
            cmd,
            state,
        )
        .await
    }

    #[tokio::test]
    async fn navigate_allows_about_blank_under_an_allowlist() {
        let (ff, _tx, _) = fake_session_with(|cmd: &Value| {
            if cmd["method"] == "browsingContext.navigate" {
                json!({"navigation": "nav-1", "url": "about:blank"})
            } else {
                json!({})
            }
        })
        .await;
        let mut state = DaemonState::new();
        state.bidi = Some(ff);
        *state.domain_filter.write().await =
            Some(crate::native::network::DomainFilter::new("allowed.example"));
        let result = navigate(&json!({ "url": "about:blank" }), &mut state)
            .await
            .unwrap();
        assert_eq!(result["url"], "about:blank");
        let error = navigate(&json!({ "url": "https://evil.example/" }), &mut state)
            .await
            .unwrap_err();
        assert_eq!(
            error,
            "Domain 'evil.example' is not in the allowed domains list"
        );
    }

    #[tokio::test]
    async fn aborted_navigation_reports_chromes_net_error() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session_with(|cmd: &Value| {
            if cmd["method"] == "browsingContext.navigate" {
                json!({"navigation": null, "url": "about:neterror?d=Error%3A%20NS_ERROR_ABORT"})
            } else {
                json!({})
            }
        })
        .await;
        state.bidi = Some(ff);
        let error = navigate(&json!({"url": "http://blocked.test/"}), &mut state)
            .await
            .unwrap_err();
        assert_eq!(error, "Navigation failed: net::ERR_FAILED");
    }

    #[tokio::test]
    async fn aborted_navigation_bidi_error_reports_chromes_net_error() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session_with_replies(|cmd: &Value| {
            if cmd["method"] == "browsingContext.navigate" {
                FakeReply::Error {
                    error: "unknown error",
                    message: "Error: NS_ERROR_ABORT",
                }
            } else {
                FakeReply::Result(json!({}))
            }
        })
        .await;
        state.bidi = Some(ff);
        let error = navigate(
            &json!({"url": "http://blocked.test/blocked.html"}),
            &mut state,
        )
        .await
        .unwrap_err();
        assert_eq!(error, "Navigation failed: net::ERR_FAILED");
    }

    #[tokio::test]
    async fn history_and_reload_use_the_bidi_commands_and_return_the_url() {
        let mut state = DaemonState::new();
        let (ff, _tx, calls) =
            fake_session_with_replies(|request| match request["method"].as_str() {
                Some("browsingContext.traverseHistory") => FakeReply::Error {
                    error: "no such history entry",
                    message: "no other document",
                },
                Some("browsingContext.getTree") => FakeReply::Result(json!({
                    "contexts": [{"context": "ctx-active", "url": "https://example.com/current"}]
                })),
                Some("browsingContext.reload") => {
                    FakeReply::Result(json!({"url": "https://example.com/reloaded"}))
                }
                _ => FakeReply::Result(json!({})),
            })
            .await;
        state.bidi = Some(ff);

        assert_eq!(
            back(&json!({}), &mut state).await.unwrap(),
            json!({ "url": "https://example.com/current", "refsValid": false })
        );
        assert_eq!(
            forward(&json!({}), &mut state).await.unwrap(),
            json!({ "url": "https://example.com/current", "refsValid": false })
        );
        assert_eq!(
            reload(&json!({}), &mut state).await.unwrap(),
            json!({ "url": "https://example.com/reloaded" })
        );

        assert_eq!(
            *calls.lock().unwrap(),
            [
                "script.evaluate",
                "browsingContext.traverseHistory",
                "browsingContext.getTree",
                "script.evaluate",
                "browsingContext.traverseHistory",
                "browsingContext.getTree",
                "browsingContext.reload",
            ]
        );
    }

    #[tokio::test]
    async fn content_returns_html_and_origin() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session().await;
        state.bidi = Some(ff);
        assert_eq!(
            content(&mut state).await.unwrap(),
            json!({ "html": "", "origin": "" })
        );
    }

    /// A ref the page no longer holds is gone, so `detached` and `hidden`
    /// resolve; a typo or a transport failure still fails the wait.
    #[test]
    fn test_wait_bidi_ref_gone_classifies_a_ref_that_left_the_page() {
        assert!(bidi_ref_gone(
            "stale_ref: Stale ref for role=button name=OK: no node was recorded. Run snapshot again and use a fresh ref."
        ));
        assert!(bidi_ref_gone(
            "stale_ref: Could not locate element with role=button name=OK: the ref is stale. Run snapshot again and use a fresh ref."
        ));
        assert!(bidi_ref_gone(
            "no such node: Node is not present in the document"
        ));
        assert!(!bidi_ref_gone("Unknown ref: e9"));
        assert!(!bidi_ref_gone("connection closed"));
    }

    /// An invalid CSS or XPath selector fails the wait at once, the way Chrome's
    /// wait does, instead of polling the same syntax error to the timeout.
    #[tokio::test]
    async fn test_wait_fails_fast_on_an_invalid_selector() {
        let mut state = DaemonState::new();
        let (ff, _tx, calls) = fake_session_with(|cmd: &Value| {
            if cmd["method"] == "script.evaluate" {
                json!({"type": "success", "result": {"type": "object", "value": [
                    [INVALID_SELECTOR_KEY, {"type": "string", "value": "'x[' is not a valid selector."}]
                ]}})
            } else {
                json!({})
            }
        })
        .await;
        state.bidi = Some(ff);

        let started = std::time::Instant::now();
        let error = wait(
            &json!({"selector": "x[", "state": "visible", "timeout": 5000}),
            &mut state,
        )
        .await
        .unwrap_err();

        assert_eq!(
            error,
            "Invalid selector 'x[': 'x[' is not a valid selector."
        );
        assert!(
            started.elapsed().as_millis() < 1000,
            "an invalid selector must not poll to the timeout"
        );
        assert!(calls
            .lock()
            .unwrap()
            .contains(&"script.evaluate".to_string()));
    }

    /// A state predicate that throws while the document settles is a miss, so
    /// the wait keeps polling rather than reporting an invalid selector.
    #[tokio::test]
    async fn test_wait_keeps_polling_when_only_the_predicate_misses() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session_with(|cmd: &Value| {
            if cmd["method"] == "script.evaluate" {
                json!({"type": "success", "result": {"type": "object", "value": [
                    ["matched", {"type": "boolean", "value": false}]
                ]}})
            } else {
                json!({})
            }
        })
        .await;
        state.bidi = Some(ff);

        let error = wait(
            &json!({"selector": "#missing", "state": "visible", "timeout": 40}),
            &mut state,
        )
        .await
        .unwrap_err();

        assert_eq!(error, "Wait timed out after 40ms");
    }

    /// `wait <selector>` resolves snapshot refs through the ref map, so `@e1`
    /// and `ref=e1` wait on the element the ref names.
    #[tokio::test]
    async fn test_wait_resolves_snapshot_refs() {
        let mut state = DaemonState::new();
        let (mut ff, _tx, _calls) = fake_session_with_script(|params| {
            if params["functionDeclaration"] == "() => document" {
                json!({"type": "success", "result": {"type": "node", "sharedId": "doc"}})
            } else {
                json!({"type": "success", "result": {"type": "boolean", "value": true}})
            }
        })
        .await;
        ff.refs
            .insert(("ctx-active".into(), "sid".into(), "doc".into()), 7);
        state.bidi = Some(ff);
        state
            .ref_map
            .add_with_frame("e1".into(), Some(7), "button", "OK", None, None);

        assert_eq!(
            wait(
                &json!({"selector": "ref=e1", "state": "visible", "timeout": 2000}),
                &mut state
            )
            .await
            .unwrap(),
            json!({ "waited": "selector", "selector": "ref=e1" })
        );
    }

    /// An unknown ref is a typo, not a pending state: it fails before the page
    /// is asked anything.
    #[tokio::test]
    async fn test_wait_ref_fails_fast_on_an_unknown_ref() {
        let mut state = DaemonState::new();
        let (ff, _tx, calls) = fake_session().await;
        state.bidi = Some(ff);

        let error = wait(&json!({"selector": "@e9", "timeout": 5000}), &mut state)
            .await
            .unwrap_err();

        assert_eq!(error, "Unknown ref: e9");
        assert!(calls.lock().unwrap().is_empty());
    }

    /// A ref whose element left the page satisfies `--state detached` at once.
    #[tokio::test]
    async fn test_wait_ref_detached_resolves_when_the_element_is_gone() {
        let mut state = DaemonState::new();
        let (ff, _tx, _calls) = fake_session().await;
        state.bidi = Some(ff);
        state
            .ref_map
            .add_with_frame("e1".into(), Some(7), "button", "OK", None, None);

        assert_eq!(
            wait(
                &json!({"selector": "@e1", "state": "detached", "timeout": 5000}),
                &mut state
            )
            .await
            .unwrap(),
            json!({ "waited": "selector", "selector": "@e1" })
        );
    }

    /// Waiting for `visible` on a ref keeps polling when the element is temporarily
    /// absent during a rerender and succeeds once it reappears.
    #[tokio::test]
    async fn test_wait_ref_visible_polls_past_temporary_missing_element() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let mut state = DaemonState::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let (mut ff, _tx, _calls) = fake_session_with_script(move |params| {
            if params["functionDeclaration"] == "() => document" {
                json!({"type": "success", "result": {"type": "node", "sharedId": "doc"}})
            } else if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                json!({"type": "exception", "exceptionDetails": {"text": "no such node: Element not found"}})
            } else {
                json!({"type": "success", "result": {"type": "boolean", "value": true}})
            }
        })
        .await;
        ff.refs
            .insert(("ctx-active".into(), "sid".into(), "doc".into()), 7);
        state.bidi = Some(ff);
        state
            .ref_map
            .add_with_frame("e1".into(), Some(7), "button", "OK", None, None);

        assert_eq!(
            wait(
                &json!({"selector": "@e1", "state": "visible", "timeout": 2000}),
                &mut state
            )
            .await
            .unwrap(),
            json!({ "waited": "selector", "selector": "@e1" })
        );
        assert!(attempts.load(Ordering::SeqCst) >= 2);
    }
}
