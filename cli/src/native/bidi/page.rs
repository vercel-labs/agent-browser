//! Page-level Firefox commands: navigation, history, reading page state, evaluate and wait.

use std::time::Duration;

use serde_json::{json, Value};

use super::daemon::session;
use super::navigation::{self, Load, Wait};
use super::network;
use super::session::FirefoxSession;
use super::target::resolve_target;
use crate::native::actions::{
    eval_data, ref_state_function, route_url_matches, selector_probe_expression, DaemonState,
    INVALID_SELECTOR_KEY,
};
use crate::native::bidi::client::SANDBOX;
use crate::native::element::parse_ref;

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

/// Current URL as `{url}`.
pub async fn url(state: &mut DaemonState) -> Result<Value, String> {
    Ok(json!({ "url": session(state)?.url().await? }))
}

/// Document title as `{title}`.
pub async fn title(state: &mut DaemonState) -> Result<Value, String> {
    Ok(json!({ "title": session(state)?.eval_top("document.title").await? }))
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

/// The expression Chrome polls for a `--load` state, or `None` when the state is `none`.
fn load_state_check(load_state: &str) -> Option<&'static str> {
    match load_state {
        "none" => None,
        "domcontentloaded" => Some("document.readyState !== 'loading'"),
        _ => Some("document.readyState === 'complete'"),
    }
}

/// Polls `check` until it is true, failing with `timeout_error` when the deadline passes.
async fn poll_until<F, Fut>(
    timeout_ms: u64,
    timeout_error: &str,
    mut check: F,
) -> Result<(), String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool, String>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if check().await? {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(timeout_error.to_string());
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Polls `expression` until truthy, failing with `timeout_error` when the deadline passes.
async fn poll_expression(
    ff: &FirefoxSession,
    expression: &str,
    timeout_ms: u64,
    timeout_error: &str,
) -> Result<(), String> {
    poll_until(timeout_ms, timeout_error, || async {
        Ok(ff.eval_lenient(expression).await?.as_bool() == Some(true))
    })
    .await
}

/// Polls `expression` in the active context until it is truthy or the timeout expires.
pub(super) async fn poll_until_true(
    ff: &FirefoxSession,
    expression: &str,
    timeout_ms: u64,
) -> Result<(), String> {
    let error = format!("Wait timed out after {timeout_ms}ms");
    poll_expression(ff, expression, timeout_ms, &error).await
}

/// Polls the active URL until it matches a glob, with Chrome's `route_url_matches` semantics.
async fn poll_url(ff: &FirefoxSession, pattern: &str, timeout_ms: u64) -> Result<(), String> {
    let error = format!("Wait timed out after {timeout_ms}ms");
    poll_until(timeout_ms, &error, || async {
        Ok(route_url_matches(pattern, &ff.url().await?))
    })
    .await
}

/// Whether a failed ref resolution means the element left the page, which is the
/// state `detached` and `hidden` wait for. An unknown ref, a shadow-root ref, or
/// a transport error still fails the wait instead of passing as detached.
fn bidi_ref_gone(error: &str) -> bool {
    error.starts_with("Stale ref for")
        || error.contains("Could not locate element")
        || error.contains("Element not found")
        || error.contains("no such node")
}

/// Polls a CSS or XPath selector state. The lookup runs apart from the state
/// predicate, so only a selector the browser rejects as invalid syntax fails at
/// once. A predicate that throws while the document settles is a miss, matching
/// Chrome.
async fn wait_selector_state(
    state: &mut DaemonState,
    selector: &str,
    state_str: &str,
    timeout_ms: u64,
) -> Result<(), String> {
    let expression = selector_probe_expression(selector, state_str);
    let timeout_error = format!("Wait timed out after {timeout_ms}ms");
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let value = session(state)?.eval_lenient(&expression).await?;
        if let Some(error) = value.get(INVALID_SELECTOR_KEY).and_then(Value::as_str) {
            return Err(format!("Invalid selector '{selector}': {error}"));
        }
        if value.get("matched").and_then(Value::as_bool) == Some(true) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(timeout_error);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Polls the state of a snapshot ref. The ref map, not the page, resolves
/// `@e1`, `ref=e1` and `e1`, so the wait sees the same element the other element
/// commands do.
async fn wait_ref_state(
    state: &mut DaemonState,
    selector: &str,
    state_str: &str,
    timeout_ms: u64,
) -> Result<(), String> {
    let ref_id = parse_ref(selector).ok_or_else(|| format!("Unknown ref: {selector}"))?;
    // An unknown ref fails at once instead of burning the timeout on a typo.
    state
        .ref_map
        .get(&ref_id)
        .ok_or_else(|| format!("Unknown ref: {ref_id}"))?;
    let timeout_error = format!("Wait timed out after {timeout_ms}ms");
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let function = ref_state_function(state_str);
    loop {
        match resolve_target(state, selector).await {
            Ok(target) => {
                let checked = session(state)?
                    .bidi
                    .call_function_on_in_sandbox(
                        &target.context,
                        SANDBOX,
                        &function,
                        target.node_ref(),
                    )
                    .await;
                match checked {
                    Ok(Value::Bool(true)) => return Ok(()),
                    Ok(_) => {}
                    Err(error) if bidi_ref_gone(&error) => {
                        if matches!(state_str, "detached" | "hidden") {
                            return Ok(());
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) if bidi_ref_gone(&error) => {
                if matches!(state_str, "detached" | "hidden") {
                    return Ok(());
                }
            }
            Err(error) => return Err(error),
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(timeout_error);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Waits for ms, selector, text, load state, function or URL. Must return the same
/// `{waited: ...}` shapes as Chrome's `handle_wait`, honouring `state.timeout_ms(cmd)`.
pub async fn wait(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let timeout_ms = state.timeout_ms(cmd);
    let ff = session(state)?;

    if let Some(text) = cmd.get("text").and_then(Value::as_str) {
        let check = format!(
            "(document.body.innerText || '').includes({})",
            serde_json::to_string(text).unwrap_or_default()
        );
        poll_until_true(ff, &check, timeout_ms).await?;
        return Ok(json!({ "waited": "text", "text": text }));
    }

    if let Some(selector) = cmd.get("selector").and_then(Value::as_str) {
        let state_str = cmd
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("visible");
        // Snapshot refs resolve through the ref map, the same way Chrome's wait
        // does, so `@e1` and `ref=e1` work on Firefox too.
        if parse_ref(selector).is_some() {
            wait_ref_state(state, selector, state_str, timeout_ms).await?;
        } else {
            wait_selector_state(state, selector, state_str, timeout_ms).await?;
        }
        return Ok(json!({ "waited": "selector", "selector": selector }));
    }

    if let Some(url_pattern) = cmd.get("url").and_then(Value::as_str) {
        poll_url(ff, url_pattern, timeout_ms).await?;
        return Ok(json!({ "waited": "url", "url": url_pattern }));
    }

    if let Some(fn_str) = cmd.get("function").and_then(Value::as_str) {
        poll_until_true(ff, &format!("!!({fn_str})"), timeout_ms).await?;
        return Ok(json!({ "waited": "function" }));
    }

    if let Some(load_state) = cmd.get("loadState").and_then(Value::as_str) {
        if load_state == "networkidle" {
            network::wait_idle(state, timeout_ms)
                .await
                .map_err(|_| format!("Wait timed out after {timeout_ms}ms"))?;
        } else if let Some(check) = load_state_check(load_state) {
            poll_until_true(ff, check, timeout_ms).await?;
        }
        return Ok(json!({ "waited": "load", "state": load_state }));
    }

    tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
    Ok(json!({ "waited": "timeout", "ms": timeout_ms }))
}

/// Waits for the active URL to match `url` and returns `{url}` like Chrome's
/// `handle_waitforurl`.
pub async fn waitforurl(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url_pattern = cmd
        .get("url")
        .and_then(Value::as_str)
        .ok_or("Missing 'url' parameter")?;
    let timeout_ms = state.timeout_ms(cmd);
    let ff = session(state)?;
    poll_url(ff, url_pattern, timeout_ms).await?;
    let url = ff.url().await.unwrap_or_default();
    Ok(json!({ "url": url }))
}

/// Waits for a load state and returns `{state}` like Chrome's
/// `handle_waitforloadstate`.
pub async fn waitforloadstate(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let load_state = cmd.get("state").and_then(Value::as_str).unwrap_or("load");
    let timeout_ms = state.timeout_ms(cmd);
    if load_state == "networkidle" {
        network::wait_idle(state, timeout_ms)
            .await
            .map_err(|_| "Timeout waiting for networkidle".to_string())?;
    } else if let Some(check) = load_state_check(load_state) {
        let ff = session(state)?;
        poll_expression(
            ff,
            check,
            timeout_ms,
            &format!("Timeout waiting for load state: {load_state}"),
        )
        .await?;
    }
    Ok(json!({ "state": load_state }))
}

/// Waits for `expression` to be truthy and returns `{result}` like Chrome's
/// `handle_waitforfunction`.
pub async fn waitforfunction(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let expression = cmd
        .get("expression")
        .and_then(Value::as_str)
        .ok_or("Missing 'expression' parameter")?;
    let timeout_ms = state.timeout_ms(cmd);
    let ff = session(state)?;
    poll_until_true(ff, &format!("!!({expression})"), timeout_ms).await?;
    let result = ff.eval(&format!("({expression})")).await?;
    Ok(json!({ "result": result }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::bidi::session::tests::{
        fake_session, fake_session_with, fake_session_with_replies, fake_session_with_script,
        FakeReply,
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
        state.firefox = Some(ff);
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
        state.firefox = Some(ff);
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
        state.firefox = Some(ff);
        let error = navigate(
            &json!({"url": "http://blocked.test/blocked.html"}),
            &mut state,
        )
        .await
        .unwrap_err();
        assert_eq!(error, "Navigation failed: net::ERR_FAILED");
    }

    #[tokio::test]
    async fn bare_wait_sleeps_and_returns_the_timeout_shape() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session().await;
        state.firefox = Some(ff);
        let result = wait(&json!({"timeout": 5}), &mut state).await.unwrap();
        assert_eq!(result, json!({ "waited": "timeout", "ms": 5 }));
    }

    #[tokio::test]
    async fn title_uses_the_top_context_when_a_frame_is_active() {
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let (mut ff, _tx, _) = fake_session_with(move |request| {
            seen.lock().unwrap().push(request.clone());
            json!({"type": "success", "result": {"type": "string", "value": "Page title"}})
        })
        .await;
        ff.contexts
            .record(&json!({"context": "ctx-frame", "parent": "ctx-active"}));
        ff.contexts.activate("ctx-frame");
        let mut state = DaemonState::new();
        state.firefox = Some(ff);

        assert_eq!(
            title(&mut state).await.unwrap(),
            json!({"title": "Page title"})
        );
        assert_eq!(
            requests.lock().unwrap()[0]["params"]["target"]["context"],
            "ctx-active"
        );
    }

    #[tokio::test]
    async fn wait_variants_poll_then_report_the_timeout() {
        let mut state = DaemonState::new();
        let (ff, _tx, calls) = fake_session().await;
        state.firefox = Some(ff);
        let err = wait(&json!({"text": "Missing", "timeout": 50}), &mut state)
            .await
            .unwrap_err();
        assert_eq!(err, "Wait timed out after 50ms");
        let err = wait(
            &json!({"selector": "#missing", "state": "hidden", "timeout": 50}),
            &mut state,
        )
        .await
        .unwrap_err();
        assert_eq!(err, "Wait timed out after 50ms");
        let call_count = calls.lock().unwrap().len();
        let err = waitforfunction(&json!({"expression": "true", "timeout": 30}), &mut state)
            .await
            .unwrap_err();
        assert_eq!(err, "Wait timed out after 30ms");
        assert!(calls.lock().unwrap()[call_count..]
            .iter()
            .any(|call| call == "script.evaluate"));
    }

    #[tokio::test]
    async fn url_wait_resolves_when_the_current_url_already_matches() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session().await;
        state.firefox = Some(ff);
        let result = wait(&json!({"url": "*", "timeout": 50}), &mut state)
            .await
            .unwrap();
        assert_eq!(result, json!({ "waited": "url", "url": "*" }));
    }

    #[tokio::test]
    async fn load_state_none_returns_without_polling() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session().await;
        state.firefox = Some(ff);
        let result = wait(&json!({"loadState": "none", "timeout": 50}), &mut state)
            .await
            .unwrap();
        assert_eq!(result, json!({ "waited": "load", "state": "none" }));
    }

    #[tokio::test]
    async fn waitforurl_resolves_when_the_current_url_already_matches() {
        let mut state = DaemonState::new();
        let (ff, _tx, calls) = fake_session().await;
        state.firefox = Some(ff);
        let result = waitforurl(&json!({"url": "*", "timeout": 50}), &mut state)
            .await
            .unwrap();
        assert_eq!(result, json!({ "url": "" }));
        assert_eq!(
            calls.lock().unwrap().clone(),
            vec!["browsingContext.getTree", "browsingContext.getTree"]
        );
    }

    #[tokio::test]
    async fn waitforloadstate_none_returns_without_touching_the_page() {
        let mut state = DaemonState::new();
        let (ff, _tx, calls) = fake_session().await;
        state.firefox = Some(ff);
        let result = waitforloadstate(&json!({"state": "none", "timeout": 50}), &mut state)
            .await
            .unwrap();
        assert_eq!(result, json!({ "state": "none" }));
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn waitforloadstate_defaults_to_load_and_reports_chrome_timeout_wording() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session().await;
        state.firefox = Some(ff);
        let err = waitforloadstate(&json!({"timeout": 30}), &mut state)
            .await
            .unwrap_err();
        assert_eq!(err, "Timeout waiting for load state: load");
    }

    #[tokio::test]
    async fn waitforfunction_polls_then_reports_the_timeout() {
        let mut state = DaemonState::new();
        let (ff, _tx, calls) = fake_session().await;
        state.firefox = Some(ff);
        let err = waitforfunction(&json!({"expression": "true", "timeout": 30}), &mut state)
            .await
            .unwrap_err();
        assert_eq!(err, "Wait timed out after 30ms");
        assert!(calls.lock().unwrap().iter().any(|c| c == "script.evaluate"));
    }

    #[tokio::test]
    async fn waitforfunction_requires_an_expression() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session().await;
        state.firefox = Some(ff);
        let err = waitforfunction(&json!({}), &mut state).await.unwrap_err();
        assert_eq!(err, "Missing 'expression' parameter");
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
        state.firefox = Some(ff);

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
        state.firefox = Some(ff);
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
            "Stale ref for role=button name=OK: no node was recorded. Run snapshot again and use a fresh ref."
        ));
        assert!(bidi_ref_gone(
            "Could not locate element with role=button name=OK: the ref is stale. Run snapshot again and use a fresh ref."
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
        state.firefox = Some(ff);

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
        state.firefox = Some(ff);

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
        state.firefox = Some(ff);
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
        state.firefox = Some(ff);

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
        state.firefox = Some(ff);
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
}
