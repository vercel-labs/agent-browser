//! One page handle over CDP, WebDriver BiDi and WebDriver Classic, used by the shared page commands.

use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::{sleep_until, timeout_at, Instant};

use super::actions::{
    is_transient_page_wait_error, poll_scope_once, ref_is_gone, ref_state_function,
    route_url_matches, DaemonState, Poll, WaitScope, INVALID_SELECTOR_KEY,
};
use super::bidi::client::SANDBOX;
use super::bidi::daemon::session;
use super::bidi::network;
use super::bidi::target::resolve_target;
use super::browser::{load_state_timeout_error, WaitUntil};
use super::cdp::types::{CallArgument, CallFunctionOnParams, EvaluateResult};
use super::element::{self, RefMap};
use super::webdriver::actions as classic;
use super::webdriver::backend::WebDriverSession;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The active page of whichever protocol the daemon is driving.
pub(crate) enum Page<'a> {
    Cdp {
        state: &'a mut DaemonState,
        session: String,
    },
    Bidi(&'a mut DaemonState),
    Classic {
        wb: &'a mut WebDriverSession,
        refs: &'a RefMap,
    },
}

/// Where an expression runs: the top-level document or the selected frame.
pub(crate) enum Scope {
    Top,
    Frame,
}

/// How an element function runs: a read that cannot be swayed by page scripts, or an action the page sees.
pub(crate) enum Call {
    Read,
    Act,
}

/// What a wait polls for.
pub(crate) enum Probe<'s> {
    /// A JavaScript predicate, awaited; only its truthiness is serialized.
    Bool(&'s str),
    /// A JavaScript expression, awaited, returning its JSON-serializable truthy value.
    Expr(&'s str),
    /// A selector probe expression returning `{ matched: bool }` or `{ __invalidSelector: string }`.
    Selector {
        selector: &'s str,
        expression: &'s str,
    },
    /// A URL glob matched against the current URL.
    Url(&'s str),
    /// A ref reaching `attached`, `detached`, `hidden` or `visible`.
    Element { target: &'s str, state: &'s str },
}

impl<'a> Page<'a> {
    /// The page of the session in `state`, or `Browser not launched`.
    pub(crate) fn of(state: &'a mut DaemonState) -> Result<Self, String> {
        if state.bidi.is_some() {
            return Ok(Self::Bidi(state));
        }
        if state.webdriver.is_some() {
            let DaemonState {
                webdriver, ref_map, ..
            } = state;
            return Ok(Self::Classic {
                wb: webdriver.as_mut().expect("checked is_some"),
                refs: ref_map,
            });
        }
        let session = state
            .browser
            .as_ref()
            .ok_or("Browser not launched")?
            .active_session_id()?
            .to_string();
        Ok(Self::Cdp { state, session })
    }

    /// Evaluates `expr`, awaiting a returned promise; a thrown exception is an error.
    pub(crate) async fn eval(&mut self, expr: &str, scope: Scope) -> Result<Value, String> {
        match self {
            Self::Cdp { state, session } => {
                let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                let (host, context_id) = match (scope, state.active_frame_id.as_deref()) {
                    (Scope::Frame, Some(frame_id)) => {
                        let host = element::find_frame_host_session(
                            &mgr.client,
                            session,
                            frame_id,
                            &state.iframe_sessions,
                        )
                        .await?;
                        if state.iframe_sessions.get(frame_id) == Some(&host) {
                            (host, None)
                        } else {
                            let context =
                                element::create_frame_isolated_world(&mgr.client, &host, frame_id)
                                    .await?;
                            (host, Some(context))
                        }
                    }
                    _ => (session.clone(), None),
                };
                let mut params = json!({
                    "expression": expr,
                    "returnByValue": true,
                    "awaitPromise": true,
                });
                if let Some(context_id) = context_id {
                    params["contextId"] = json!(context_id);
                }
                let result = mgr
                    .client
                    .send_command("Runtime.evaluate", Some(params), Some(&host))
                    .await?;
                if let Some(details) = result.get("exceptionDetails") {
                    let message = details
                        .pointer("/exception/description")
                        .or_else(|| details.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("script exception");
                    return Err(format!("Evaluation error: {message}"));
                }
                Ok(result.pointer("/result/value").cloned().unwrap_or_default())
            }
            Self::Bidi(state) => {
                let ff = session(state)?;
                match scope {
                    Scope::Top => ff.eval_top(expr).await,
                    Scope::Frame => ff.eval(expr).await,
                }
            }
            Self::Classic { wb, .. } => match scope {
                Scope::Top => classic::eval_top(wb, expr).await,
                Scope::Frame => wb.evaluate(expr).await,
            },
        }
    }

    /// Calls the `function() {}` source `function` with the element `target` as `this`.
    /// `None` means a dialog opened while an action ran.
    pub(crate) async fn call_on(
        &mut self,
        target: &str,
        function: &str,
        args: Vec<Value>,
        call: Call,
    ) -> Result<Option<Value>, String> {
        match self {
            Self::Cdp { state, session } => {
                let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                let (object_id, host) = element::resolve_element_object_id(
                    &mgr.client,
                    session,
                    &state.ref_map,
                    target,
                    &state.iframe_sessions,
                )
                .await?;
                let arguments = (!args.is_empty()).then(|| {
                    args.into_iter()
                        .map(|value| CallArgument {
                            value: Some(value),
                            object_id: None,
                        })
                        .collect()
                });
                let evaluated: Result<EvaluateResult, String> = mgr
                    .client
                    .send_command_typed(
                        "Runtime.callFunctionOn",
                        &CallFunctionOnParams {
                            function_declaration: function.to_string(),
                            object_id: Some(object_id.clone()),
                            arguments,
                            return_by_value: Some(true),
                            await_promise: Some(false),
                        },
                        Some(&host),
                    )
                    .await;
                let _ = mgr
                    .client
                    .send_command(
                        "Runtime.releaseObject",
                        Some(json!({ "objectId": object_id })),
                        Some(&host),
                    )
                    .await;
                let result = evaluated?;
                if let Some(ref details) = result.exception_details {
                    let message = details
                        .exception
                        .as_ref()
                        .and_then(|e| e.description.as_deref())
                        .unwrap_or(&details.text);
                    return Err(format!("Evaluation error: {message}"));
                }
                Ok(Some(result.result.value.unwrap_or_default()))
            }
            Self::Bidi(state) => {
                let node = resolve_target(state, target).await?;
                let ff = session(state)?;
                match call {
                    Call::Read => ff
                        .bidi
                        .call_function_in_sandbox_with_this(
                            &node.context,
                            SANDBOX,
                            function,
                            Some(node.node_ref()),
                            args,
                        )
                        .await
                        .map(Some),
                    Call::Act => {
                        let run = ff.bidi.call_function(
                            &node.context,
                            function,
                            Some(node.node_ref()),
                            args,
                        );
                        ff.race_prompt(&node.context, run).await
                    }
                }
            }
            Self::Classic { wb, refs } => classic::call_on(wb, refs, target, function, args)
                .await
                .map(Some),
        }
    }

    /// The URL of the active tab.
    pub(crate) async fn url(&mut self) -> Result<String, String> {
        match self {
            Self::Cdp { state, .. } => {
                state
                    .browser
                    .as_ref()
                    .ok_or("Browser not launched")?
                    .get_url()
                    .await
            }
            Self::Bidi(state) => session(state)?.url().await,
            Self::Classic { wb, .. } => wb.get_url().await,
        }
    }

    /// The title of the top-level document.
    pub(crate) async fn title(&mut self) -> Result<String, String> {
        match self {
            Self::Cdp { state, .. } => {
                state
                    .browser
                    .as_ref()
                    .ok_or("Browser not launched")?
                    .get_title()
                    .await
            }
            Self::Bidi(state) => {
                let title = session(state)?.eval_top("document.title").await?;
                Ok(title.as_str().unwrap_or_default().to_string())
            }
            Self::Classic { wb, .. } => wb.get_title().await,
        }
    }

    /// Waits for the `load`, `domcontentloaded`, `networkidle` or `none` load state.
    pub(crate) async fn wait_load(&mut self, state: &str, timeout_ms: u64) -> Result<(), String> {
        let wait_until = WaitUntil::from_str(state);
        let timed_out = load_state_timeout_error(wait_until, Duration::from_millis(timeout_ms));
        let ready = match (&mut *self, wait_until) {
            (Self::Cdp { state, session }, _) => {
                let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
                return mgr
                    .wait_for_lifecycle_external(wait_until, session, timeout_ms)
                    .await;
            }
            (_, WaitUntil::None) => return Ok(()),
            (Self::Bidi(daemon), WaitUntil::NetworkIdle) => {
                session(daemon)?.require_event_group(
                    super::bidi::session::EventGroup::NetworkIdle,
                    "networkidle waits cannot observe requests",
                )?;
                return network::wait_idle(daemon, timeout_ms)
                    .await
                    .map_err(|()| timed_out);
            }
            (Self::Classic { .. }, WaitUntil::NetworkIdle) => {
                return Err(
                    "wait --load networkidle is not supported over WebDriver Classic".to_string(),
                )
            }
            (_, WaitUntil::DomContentLoaded) => "document.readyState !== 'loading'",
            (_, WaitUntil::Load) => "document.readyState === 'complete'",
        };
        self.poll(Probe::Bool(ready), timeout_ms, &timed_out)
            .await
            .map(drop)
    }

    /// Whether the ref or selector `target` is in `state`. A gone element is both hidden and detached.
    pub(crate) async fn check_element_state(
        &mut self,
        target: &str,
        state: &str,
    ) -> Result<bool, String> {
        let function = element_state_js(state);
        match self
            .call_on(target, &function, Vec::new(), Call::Read)
            .await
        {
            Ok(value) => Ok(value.and_then(|value| value.as_bool()) == Some(true)),
            Err(error) if self.is_gone(&error) => Ok(matches!(state, "hidden" | "detached")),
            Err(error) => Err(error),
        }
    }

    /// Fails fast when `target` is a snapshot ref missing from the active ref map.
    fn ensure_known_ref(&self, target: &str) -> Result<(), String> {
        let Some(ref_id) = element::parse_ref(target) else {
            return Ok(());
        };
        match self {
            Self::Cdp { state, session } => {
                state.ref_map.resolve_entry(session, &ref_id)?;
                Ok(())
            }
            Self::Bidi(state) => {
                if state.ref_map.get(&ref_id).is_none() {
                    return Err(format!("Unknown ref: {ref_id}"));
                }
                Ok(())
            }
            Self::Classic { refs, .. } => {
                if refs.get(&ref_id).is_none() {
                    return Err(format!("Unknown ref: {ref_id}"));
                }
                Ok(())
            }
        }
    }

    /// Polls `probe` until it holds and returns the value it matched with, failing with
    /// `timeout_error` once `timeout_ms` passes.
    pub(crate) async fn poll(
        &mut self,
        probe: Probe<'_>,
        timeout_ms: u64,
        timeout_error: &str,
    ) -> Result<Value, String> {
        if let Probe::Element { target, .. } = probe {
            self.ensure_known_ref(target)?;
        }
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        if let Self::Cdp { state, session } = self {
            match probe {
                Probe::Bool(expression) => {
                    let frame_id = state.active_frame_id.clone();
                    let mut scope = WaitScope::resolve(state, session, frame_id.as_deref()).await?;
                    let script = probe_bool_js(expression);
                    loop {
                        match poll_scope_once(state, &mut scope, &script, Some(deadline)).await? {
                            Poll::TimedOut => return Err(timeout_error.to_string()),
                            Poll::Value(reply) if reply["matched"] == true => {
                                if Instant::now() >= deadline {
                                    return Err(timeout_error.to_string());
                                }
                                return Ok(Value::Null);
                            }
                            Poll::Value(_) | Poll::Gone => {}
                        }
                        if Instant::now() >= deadline {
                            return Err(timeout_error.to_string());
                        }
                        sleep_until((Instant::now() + POLL_INTERVAL).min(deadline)).await;
                    }
                }
                Probe::Expr(expression) => {
                    let frame_id = state.active_frame_id.clone();
                    let mut scope = WaitScope::resolve(state, session, frame_id.as_deref()).await?;
                    let script = probe_js(expression);
                    loop {
                        match poll_scope_once(state, &mut scope, &script, Some(deadline)).await? {
                            Poll::TimedOut => return Err(timeout_error.to_string()),
                            Poll::Value(reply) if reply["matched"] == true => {
                                if Instant::now() >= deadline {
                                    return Err(timeout_error.to_string());
                                }
                                return Ok(reply["value"].clone());
                            }
                            Poll::Value(_) | Poll::Gone => {}
                        }
                        if Instant::now() >= deadline {
                            return Err(timeout_error.to_string());
                        }
                        sleep_until((Instant::now() + POLL_INTERVAL).min(deadline)).await;
                    }
                }
                Probe::Selector {
                    selector,
                    expression,
                } => {
                    let frame_id = state.active_frame_id.clone();
                    let mut scope = WaitScope::resolve(state, session, frame_id.as_deref()).await?;
                    loop {
                        match poll_scope_once(state, &mut scope, expression, Some(deadline)).await?
                        {
                            Poll::TimedOut => return Err(timeout_error.to_string()),
                            Poll::Value(reply) => {
                                if let Some(error) =
                                    reply.get(INVALID_SELECTOR_KEY).and_then(Value::as_str)
                                {
                                    return Err(format!("Invalid selector '{selector}': {error}"));
                                }
                                if reply["matched"] == true {
                                    if Instant::now() >= deadline {
                                        return Err(timeout_error.to_string());
                                    }
                                    return Ok(Value::Null);
                                }
                            }
                            Poll::Gone => {}
                        }
                        if Instant::now() >= deadline {
                            return Err(timeout_error.to_string());
                        }
                        sleep_until((Instant::now() + POLL_INTERVAL).min(deadline)).await;
                    }
                }
                Probe::Url(_) | Probe::Element { .. } => {}
            }
        }
        loop {
            match timeout_at(deadline, self.check(&probe)).await {
                Ok(Ok(Some(value))) => return Ok(value),
                Ok(Ok(None)) => {}
                Ok(Err(error)) if self.should_retry_wait_error(&error) => {}
                Ok(Err(error)) => return Err(error),
                Err(_) => return Err(timeout_error.to_string()),
            }
            if Instant::now() >= deadline {
                return Err(timeout_error.to_string());
            }
            sleep_until((Instant::now() + POLL_INTERVAL).min(deadline)).await;
        }
    }

    /// One poll of `probe`: the matched value, or `None` while it does not hold yet.
    async fn check(&mut self, probe: &Probe<'_>) -> Result<Option<Value>, String> {
        match *probe {
            Probe::Bool(expression) => {
                let reply = self.eval(&probe_bool_js(expression), Scope::Frame).await?;
                Ok((reply["matched"] == true).then_some(Value::Null))
            }
            Probe::Expr(expression) => {
                let reply = self.eval(&probe_js(expression), Scope::Frame).await?;
                Ok((reply["matched"] == true).then(|| reply["value"].clone()))
            }
            Probe::Selector {
                selector,
                expression,
            } => {
                let reply = self.eval(expression, Scope::Frame).await?;
                if let Some(error) = reply.get(INVALID_SELECTOR_KEY).and_then(Value::as_str) {
                    return Err(format!("Invalid selector '{selector}': {error}"));
                }
                Ok((reply["matched"] == true).then_some(Value::Null))
            }
            Probe::Url(pattern) => {
                let url = self.url().await?;
                Ok(route_url_matches(pattern, &url).then(|| json!(url)))
            }
            Probe::Element { target, state } => Ok(self
                .check_element_state(target, state)
                .await?
                .then_some(Value::Null)),
        }
    }

    /// Whether a poll error should be retried until the wait deadline rather than failing at once.
    fn should_retry_wait_error(&self, error: &str) -> bool {
        match self {
            // The probes that reach here (URL, element state) read the page's
            // own session with no frame host to rebind, so a detached session
            // means the page is gone and the wait must stop.
            Self::Cdp { .. } => is_transient_page_wait_error(error),
            Self::Classic { .. } => !is_permanent_classic_wait_error(error),
            Self::Bidi(_) => false,
        }
    }

    /// Whether `error` says the element left the page.
    fn is_gone(&self, error: &str) -> bool {
        match self {
            Self::Cdp { .. } => ref_is_gone(error),
            Self::Bidi(_) => is_bidi_ref_gone(error),
            Self::Classic { .. } => classic::element_is_gone(error),
        }
    }
}

/// Whether a BiDi error means the target element left the page.
pub(crate) fn is_bidi_ref_gone(error: &str) -> bool {
    super::error_code::declared_code(error) == Some("stale_ref")
        || error.contains("Could not locate element")
        || error.contains("Element not found")
        || error.contains("no such node")
}

/// Wraps `expression` so a poll reads only `{matched: boolean}` without serializing cyclic values.
fn probe_bool_js(expression: &str) -> String {
    format!(
        "(async () => {{ try {{ return {{ matched: !!(await (\n{expression}\n)) }}; }} catch (e) {{ return {{ matched: false }}; }} }})()"
    )
}

/// Wraps `expression` so a poll reads `{matched, value}`, falling back to `null` when a truthy
/// value is cyclic or otherwise unserializable; a throw counts as not matched yet.
fn probe_js(expression: &str) -> String {
    format!(
        "(async () => {{ try {{ const value = await (\n{expression}\n); if (!value) return {{ matched: false }}; if (typeof value !== 'boolean' && typeof value !== 'number' && typeof value !== 'string') {{ try {{ const cloned = JSON.parse(JSON.stringify(value)); return {{ matched: true, value: cloned }}; }} catch (_) {{ return {{ matched: true, value: null }}; }} }} return {{ matched: true, value }}; }} catch (e) {{ return {{ matched: false }}; }} }})()"
    )
}

/// Classic WebDriver errors that cannot recover on retry during `wait` or `waitforurl`.
fn is_permanent_classic_wait_error(error: &str) -> bool {
    error.starts_with("Invalid selector ")
        || error.starts_with("Unknown ref:")
        || error.starts_with("invalid selector")
        || error.starts_with("invalid argument")
        || error.starts_with("invalid session id")
        || error.starts_with("no such window")
        || (error.starts_with("javascript error") && error.contains("SyntaxError"))
}

/// The element function that tells whether `this` is in the wait `state`, sharing
/// Chrome's exact `visible`/`hidden` predicate with selector waits so `wait @e1` and
/// `wait <css>` never disagree.
fn element_state_js(state: &str) -> String {
    match state {
        "attached" => element::IS_CONNECTED_JS.to_string(),
        "detached" => "function() { return !this || !this.isConnected; }".to_string(),
        "hidden" => format!(
            "function() {{ if (!this || !this.isConnected) return true; return ({}).call(this); }}",
            ref_state_function("hidden")
        ),
        _ => format!(
            "function() {{ if (!this || !this.isConnected) return false; return ({}).call(this); }}",
            ref_state_function(state)
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::native::actions::tests::mock_cdp;
    use crate::native::browser::{BrowserManager, PageInfo};
    use crate::native::cdp::client::CdpClient;

    /// A frame tree whose top document owns the same-process frame `child`.
    fn frame_tree() -> Value {
        json!({"frameTree": {
            "frame": {"id": "page"},
            "childFrames": [{"frame": {"id": "child", "parentId": "page"}}],
        }})
    }

    /// A daemon state with one active CDP mock page and `child` frame selected.
    fn cdp_state(client: CdpClient) -> DaemonState {
        let mut mgr = BrowserManager::for_test(client, "ws://mock".to_string());
        mgr.add_page(PageInfo {
            tab_id: 1,
            label: None,
            target_id: "page".to_string(),
            session_id: "session".to_string(),
            url: "https://example.com/".to_string(),
            title: String::new(),
            target_type: "page".to_string(),
        });
        let mut state = DaemonState::new();
        state.browser = Some(mgr);
        state.active_frame_id = Some("child".to_string());
        state
            .frame_contexts
            .insert(("session".to_string(), "child".to_string()), 7);
        state
    }

    /// A transient frame-navigation error during a CDP frame poll retries until it succeeds,
    /// while a syntax error fails without waiting for the deadline.
    #[tokio::test]
    async fn poll_retries_a_transient_frame_error_and_fails_fast_on_syntax_errors() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let (client, _) = mock_cdp(move |request| match request["method"].as_str() {
            Some("Page.getFrameTree") => Ok(frame_tree()),
            Some("Runtime.evaluate") => {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err("Cannot find context with specified id".to_string())
                } else {
                    Ok(json!({"result": {"type": "object", "value": {"matched": true, "value": true}}}))
                }
            }
            _ => Ok(json!({})),
        })
        .await;
        let mut state = cdp_state(client);
        let mut page = Page::Cdp {
            state: &mut state,
            session: "session".into(),
        };
        let value = page
            .poll(Probe::Expr("true"), 1_000, "timed out")
            .await
            .unwrap();
        assert_eq!(value, json!(true));
        assert!(attempts.load(Ordering::SeqCst) >= 2);

        let (client, _) = mock_cdp(|request| match request["method"].as_str() {
            Some("Page.getFrameTree") => Ok(frame_tree()),
            Some("Runtime.evaluate") => Ok(json!({
                "result": {"type": "undefined"},
                "exceptionDetails": {"text": "SyntaxError"}
            })),
            _ => Ok(json!({})),
        })
        .await;
        let mut state = cdp_state(client);
        let mut page = Page::Cdp {
            state: &mut state,
            session: "session".into(),
        };
        let error = page
            .poll(Probe::Expr("true"), 1_000, "timed out")
            .await
            .unwrap_err();
        assert!(error.contains("Evaluation error"), "{error}");

        let url_attempts = Arc::new(AtomicUsize::new(0));
        let url_counter = url_attempts.clone();
        let (client, _) = mock_cdp(move |request| match request["method"].as_str() {
            Some("Runtime.evaluate") => {
                if url_counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err("Execution context was destroyed".to_string())
                } else {
                    Ok(json!({"result": {"type": "string", "value": "https://example.com/done"}}))
                }
            }
            _ => Ok(json!({})),
        })
        .await;
        let mut state = cdp_state(client);
        let mut page = Page::Cdp {
            state: &mut state,
            session: "session".into(),
        };
        let matched = page
            .poll(Probe::Url("**/done"), 1_000, "timed out")
            .await
            .unwrap();
        assert_eq!(matched, json!("https://example.com/done"));
        assert!(url_attempts.load(Ordering::SeqCst) >= 2);

        let (client, _) = mock_cdp(|request| match request["method"].as_str() {
            Some("Page.getFrameTree") => Ok(frame_tree()),
            Some("Runtime.evaluate") => {
                std::thread::sleep(Duration::from_millis(200));
                Ok(json!({"result": {"type": "object", "value": {"matched": true, "value": true}}}))
            }
            _ => Ok(json!({})),
        })
        .await;
        let mut state = cdp_state(client);
        let mut page = Page::Cdp {
            state: &mut state,
            session: "session".into(),
        };
        let err = page
            .poll(Probe::Expr("new Promise(() => {})"), 50, "timed out")
            .await
            .unwrap_err();
        assert_eq!(err, "timed out");
    }

    /// A page whose own CDP session detached cannot be rebound, so its wait must
    /// fail at once with the detached error rather than polling to the deadline
    /// (#2993).
    #[tokio::test]
    async fn page_wait_fails_fast_when_its_own_session_detached() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let (client, _) = mock_cdp(move |request| match request["method"].as_str() {
            Some("Runtime.evaluate") => {
                counter.fetch_add(1, Ordering::SeqCst);
                Err("Target closed: CDP session session detached".to_string())
            }
            _ => Ok(json!({})),
        })
        .await;
        let mut state = cdp_state(client);
        state.active_frame_id = None;
        let mut page = Page::Cdp {
            state: &mut state,
            session: "session".into(),
        };
        let started = Instant::now();
        let error = page
            .poll(Probe::Expr("true"), 5_000, "timed out")
            .await
            .unwrap_err();

        assert!(
            error.contains("detached"),
            "the detached error must surface: {error}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a detached page must not poll to the deadline, took {:?}",
            started.elapsed()
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "the wait must stop after the first poll"
        );
    }

    /// A frame that moved to another session still retries: the detached
    /// session belongs to the frame, not to the page the wait is anchored on.
    #[tokio::test]
    async fn frame_wait_still_retries_a_detached_host_session() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let (client, _) = mock_cdp(move |request| match request["method"].as_str() {
            Some("Page.getFrameTree") => Ok(frame_tree()),
            Some("Runtime.evaluate") => {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err("Target closed: CDP session session detached".to_string())
                } else {
                    Ok(json!({"result": {"type": "object", "value": {"matched": true, "value": true}}}))
                }
            }
            _ => Ok(json!({})),
        })
        .await;
        let mut state = cdp_state(client);
        let mut page = Page::Cdp {
            state: &mut state,
            session: "session".into(),
        };
        page.poll(Probe::Expr("true"), 2_000, "timed out")
            .await
            .unwrap();

        assert!(
            attempts.load(Ordering::SeqCst) >= 2,
            "the frame scope must retry the detached host session"
        );
    }

    /// Ref wait state predicates must share Chrome's exact `visible`/`hidden` rules with
    /// selector waits so `wait @e1` and `wait <css>` agree on `opacity: 0` and zero-size boxes.
    #[test]
    fn element_state_js_matches_selector_wait_predicates() {
        let visible = super::element_state_js("visible");
        assert!(
            !visible.contains("opacity"),
            "visible ref wait must match selector wait and not reject opacity:0: {visible}"
        );
        assert!(visible.contains("r.width > 0 && r.height > 0"));

        let hidden = super::element_state_js("hidden");
        assert!(
            !hidden.contains("getBoundingClientRect"),
            "hidden ref wait must match selector wait and not treat zero-size as hidden: {hidden}"
        );
        assert!(hidden.contains("parseFloat(s.opacity) === 0"));
        assert!(hidden.contains("!this.isConnected"));
    }

    /// Classic `wait` / `waitforurl` must retry transient driver errors while failing fast on
    /// permanent ones (invalid selector, syntax error, or dead session).
    #[test]
    fn classic_wait_retries_transient_and_fails_fast_on_permanent_errors() {
        assert!(!super::is_permanent_classic_wait_error(
            "unknown error: page navigating"
        ));
        assert!(!super::is_permanent_classic_wait_error(
            "javascript error: Cannot read properties of undefined"
        ));
        assert!(super::is_permanent_classic_wait_error(
            "Invalid selector '[bad': syntax"
        ));
        assert!(super::is_permanent_classic_wait_error(
            "javascript error: SyntaxError: Unexpected token"
        ));
        assert!(super::is_permanent_classic_wait_error(
            "invalid session id: closed"
        ));
    }
}
