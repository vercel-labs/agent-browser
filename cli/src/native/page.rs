//! One page handle over CDP, WebDriver BiDi and WebDriver Classic, used by the shared page commands.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::{sleep_until, timeout_at, Instant};

use super::actions::{is_transient_frame_nav_error, route_url_matches, DaemonState};
use super::bidi::client::SANDBOX;
use super::bidi::daemon::session;
use super::bidi::network;
use super::bidi::target::resolve_target;
use super::browser::{load_state_timeout_error, BrowserManager, WaitUntil};
use super::cdp::types::{CallArgument, CallFunctionOnParams, EvaluateResult};
use super::element::{self, RefMap};
use super::webdriver::actions as classic;
use super::webdriver::backend::WebDriverSession;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The active page of whichever protocol the daemon is driving.
pub(crate) enum Page<'a> {
    Cdp {
        mgr: &'a BrowserManager,
        session: String,
        refs: &'a RefMap,
        iframes: &'a HashMap<String, String>,
        frame: Option<&'a str>,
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
    /// A JavaScript expression, awaited, that turns truthy once the wait is over.
    Expr(&'s str),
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
        let DaemonState {
            browser,
            webdriver,
            ref_map,
            iframe_sessions,
            active_frame_id,
            ..
        } = state;
        if let Some(wb) = webdriver.as_mut() {
            return Ok(Self::Classic { wb, refs: ref_map });
        }
        let mgr = browser.as_ref().ok_or("Browser not launched")?;
        Ok(Self::Cdp {
            session: mgr.active_session_id()?.to_string(),
            mgr,
            refs: ref_map,
            iframes: iframe_sessions,
            frame: active_frame_id.as_deref(),
        })
    }

    /// Evaluates `expr`, awaiting a returned promise; a thrown exception is an error.
    pub(crate) async fn eval(&mut self, expr: &str, scope: Scope) -> Result<Value, String> {
        match self {
            Self::Cdp {
                mgr,
                session,
                iframes,
                frame,
                ..
            } => {
                let (host, context_id) = match (scope, *frame) {
                    (Scope::Frame, Some(frame_id)) => {
                        let host = element::find_frame_host_session(
                            &mgr.client,
                            session,
                            frame_id,
                            iframes,
                        )
                        .await?;
                        if iframes.get(frame_id) == Some(&host) {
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
            Self::Cdp {
                mgr,
                session,
                refs,
                iframes,
                ..
            } => {
                let (object_id, host) =
                    element::resolve_element_object_id(&mgr.client, session, refs, target, iframes)
                        .await?;
                let arguments = (!args.is_empty()).then(|| {
                    args.into_iter()
                        .map(|value| CallArgument {
                            value: Some(value),
                            object_id: None,
                        })
                        .collect()
                });
                let result: EvaluateResult = mgr
                    .client
                    .send_command_typed(
                        "Runtime.callFunctionOn",
                        &CallFunctionOnParams {
                            function_declaration: function.to_string(),
                            object_id: Some(object_id),
                            arguments,
                            return_by_value: Some(true),
                            await_promise: Some(false),
                        },
                        Some(&host),
                    )
                    .await?;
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
            Self::Cdp { mgr, .. } => mgr.get_url().await,
            Self::Bidi(state) => session(state)?.url().await,
            Self::Classic { wb, .. } => wb.get_url().await,
        }
    }

    /// The title of the top-level document.
    pub(crate) async fn title(&mut self) -> Result<String, String> {
        match self {
            Self::Cdp { mgr, .. } => mgr.get_title().await,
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
            (Self::Cdp { mgr, session, .. }, _) => {
                return mgr
                    .wait_for_lifecycle_external(wait_until, session, timeout_ms)
                    .await
            }
            (_, WaitUntil::None) => return Ok(()),
            (Self::Bidi(daemon), WaitUntil::NetworkIdle) => {
                return network::wait_idle(daemon, timeout_ms)
                    .await
                    .map_err(|()| timed_out)
            }
            (Self::Classic { .. }, WaitUntil::NetworkIdle) => {
                return Err(
                    "wait --load networkidle is not supported over WebDriver Classic".to_string(),
                )
            }
            (_, WaitUntil::DomContentLoaded) => "document.readyState !== 'loading'",
            (_, WaitUntil::Load) => "document.readyState === 'complete'",
        };
        self.poll(Probe::Expr(ready), timeout_ms, &timed_out)
            .await
            .map(drop)
    }

    /// Whether the ref or selector `target` is in `state`. A gone element is both hidden and detached.
    pub(crate) async fn check_element_state(
        &mut self,
        target: &str,
        state: &str,
    ) -> Result<bool, String> {
        match self
            .call_on(target, element_state_js(state), Vec::new(), Call::Read)
            .await
        {
            Ok(value) => Ok(value.and_then(|value| value.as_bool()) == Some(true)),
            Err(error) if matches!(state, "hidden" | "detached") && self.is_gone(&error) => {
                Ok(true)
            }
            Err(error) => Err(error),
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
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            match timeout_at(deadline, self.check(&probe)).await {
                Ok(Ok(Some(value))) => return Ok(value),
                Ok(Ok(None)) => {}
                Ok(Err(error))
                    if matches!(self, Self::Cdp { .. }) && is_transient_frame_nav_error(&error) => {
                }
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
            Probe::Expr(expression) => {
                let reply = self.eval(&probe_js(expression), Scope::Frame).await?;
                Ok((reply["matched"] == true).then(|| reply["value"].clone()))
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

    /// Whether `error` says the element left the page.
    fn is_gone(&self, error: &str) -> bool {
        match self {
            Self::Cdp { .. } => element::document_gone(error),
            Self::Bidi(_) => {
                error.starts_with("Stale ref for") || error.starts_with("Could not locate element")
            }
            Self::Classic { .. } => classic::element_is_gone(error),
        }
    }
}

/// Wraps `expression` so a poll reads `{matched, value}`; a throw counts as not matched yet.
fn probe_js(expression: &str) -> String {
    format!(
        "(async () => {{ try {{ const value = await (\n{expression}\n); return {{ matched: !!value, value }}; }} catch (e) {{ return {{ matched: false }}; }} }})()"
    )
}

/// The element function that tells whether `this` is in the wait `state`.
fn element_state_js(state: &str) -> &'static str {
    match state {
        "attached" => element::IS_CONNECTED_JS,
        "detached" => "function() { return !this.isConnected; }",
        "hidden" => {
            "function() { if (!this.isConnected) return true; const s = window.getComputedStyle(this); const r = this.getBoundingClientRect(); return !(r.width > 0 && r.height > 0 && s.display !== 'none' && s.visibility !== 'hidden' && parseFloat(s.opacity) !== 0); }"
        }
        _ => {
            "function() { if (!this.isConnected) return false; const s = window.getComputedStyle(this); const r = this.getBoundingClientRect(); return r.width > 0 && r.height > 0 && s.display !== 'none' && s.visibility !== 'hidden' && parseFloat(s.opacity) !== 0; }"
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::native::actions::tests::mock_cdp;
    use crate::native::browser::PageInfo;
    use crate::native::cdp::client::CdpClient;

    /// A frame tree whose top document owns the same-process frame `child`.
    fn frame_tree() -> Value {
        json!({"frameTree": {
            "frame": {"id": "page"},
            "childFrames": [{"frame": {"id": "child", "parentId": "page"}}],
        }})
    }

    /// A manager whose only page is the mock `session`.
    fn manager(client: CdpClient) -> BrowserManager {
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
        mgr
    }

    #[tokio::test]
    async fn poll_retries_a_transient_frame_error_and_fails_fast_on_syntax_errors() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let (client, _) = mock_cdp(move |request| match request["method"].as_str() {
            Some("Page.getFrameTree") => Ok(frame_tree()),
            Some("Page.createIsolatedWorld") => {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err("Cannot find context with specified id".to_string())
                } else {
                    Ok(json!({"executionContextId": 7}))
                }
            }
            Some("Runtime.evaluate") => {
                Ok(json!({"result": {"value": {"matched": true, "value": true}}}))
            }
            _ => Ok(json!({})),
        })
        .await;
        let mgr = manager(client);
        let refs = RefMap::new();
        let iframes = HashMap::new();
        let mut page = Page::Cdp {
            mgr: &mgr,
            session: "session".into(),
            refs: &refs,
            iframes: &iframes,
            frame: Some("child"),
        };
        let value = page
            .poll(Probe::Expr("true"), 1_000, "timed out")
            .await
            .unwrap();
        assert_eq!(value, json!(true));
        assert!(attempts.load(Ordering::SeqCst) >= 2);

        let (client, _) = mock_cdp(|request| match request["method"].as_str() {
            Some("Page.getFrameTree") => Ok(frame_tree()),
            Some("Page.createIsolatedWorld") => Ok(json!({"executionContextId": 7})),
            Some("Runtime.evaluate") => Ok(json!({"exceptionDetails": {"text": "SyntaxError"}})),
            _ => Ok(json!({})),
        })
        .await;
        let mgr = manager(client);
        let refs = RefMap::new();
        let iframes = HashMap::new();
        let mut page = Page::Cdp {
            mgr: &mgr,
            session: "session".into(),
            refs: &refs,
            iframes: &iframes,
            frame: Some("child"),
        };
        let error = page
            .poll(Probe::Expr("true"), 1_000, "timed out")
            .await
            .unwrap_err();
        assert!(error.contains("Evaluation error"), "{error}");
    }
}
