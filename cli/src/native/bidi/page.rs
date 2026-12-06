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
    use crate::native::bidi::session::tests::{
        fake_session, fake_session_with, fake_session_with_replies, FakeReply,
    };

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
}
