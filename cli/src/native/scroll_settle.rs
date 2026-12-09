//! Waits out scrolling caused by an input command before its response is built.
//! Scrollers inside shadow roots are not tracked, because `scroll` events are
//! not composed.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::actions::DaemonState;
use super::bidi::client::SANDBOX;
use super::bidi::session::BidiSession;
use super::cdp::client::CdpClient;
use super::command_spec::Protocol;

const SETTLED: &[&str] = &[
    "click",
    "dblclick",
    "tap",
    "swipe",
    "drag",
    "focus",
    "fill",
    "type",
    "press",
    "keyboard",
    "inserttext",
    "clear",
    "selectall",
    "setvalue",
    "select",
    "multiselect",
    "check",
    "uncheck",
    "upload",
    "dispatch",
    "wheel",
    "scroll",
    "scrollintoview",
];

const CAP: Duration = Duration::from_secs(3);
const QUIET: Duration = Duration::from_millis(150);
const DEADLINE: Duration = CAP.saturating_add(Duration::from_millis(500));
const WORLD: &str = "agent-browser-scroll";
const SETTLE_JS: &str = include_str!("scroll-settle.js");
const STILL_SCROLLING: &str = "The page was still scrolling 3s after this command, so positions, refs and screenshots may change. Run `snapshot` again before acting on them.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settle {
    Done,
    Moving,
}

/// The CDP connection and frame list a settle run needs, taken from the daemon
/// state up front so the wait does not borrow the state it reports into.
struct SettleTarget {
    client: Arc<CdpClient>,
    top_session: String,
    iframe_sessions: HashMap<String, String>,
}

/// Waits after an input command until scrolling in the active tab has settled.
pub(crate) async fn after_input(
    state: &mut DaemonState,
    action: &str,
    result: &Result<Value, String>,
) {
    if !should_settle(state, action, result) {
        return;
    }
    let settled: Option<Result<Settle, tokio::time::error::Elapsed>> = match state.protocol() {
        Some(Protocol::Cdp) => match settle_target(state) {
            Some(target) => Some(tokio::time::timeout(DEADLINE, settle_chrome(&target)).await),
            None => None,
        },
        Some(Protocol::Bidi) => match state.bidi.as_ref() {
            Some(session) => {
                let tab = session.contexts.active_tab().to_string();
                if tab.is_empty() {
                    None
                } else {
                    Some(tokio::time::timeout(DEADLINE, settle_bidi(session, &tab)).await)
                }
            }
            None => None,
        },
        Some(Protocol::WebDriver) | None => None,
    };
    match settled {
        Some(Ok(Settle::Done)) | None => {}
        Some(Ok(Settle::Moving)) => state.push_action_warning(STILL_SCROLLING),
        Some(Err(_)) => {
            let _ = state.drain_cdp_events_background().await;
            if state.pending_dialog.is_none() {
                state.push_action_warning(STILL_SCROLLING);
            }
        }
    }
}

/// Whether this command can move the page and nothing has already claimed the
/// response, so waiting for scrolls to stop is worth the time.
fn should_settle(state: &DaemonState, action: &str, result: &Result<Value, String>) -> bool {
    if result.is_err() {
        return false;
    }
    if result
        .as_ref()
        .ok()
        .and_then(|value| value.get("dialogOpened"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return false;
    }
    if !SETTLED.contains(&action) {
        return false;
    }
    if state.pending_dialog.is_some() {
        return false;
    }
    matches!(state.protocol(), Some(Protocol::Cdp | Protocol::Bidi))
}

/// Collects what a Chrome settle run needs, or `None` when there is no active
/// page to wait on.
fn settle_target(state: &DaemonState) -> Option<SettleTarget> {
    let manager = state.browser.as_ref()?;
    let top_session = manager.active_session_id().ok()?.to_string();
    Some(SettleTarget {
        client: Arc::clone(&manager.client),
        top_session,
        iframe_sessions: state.iframe_sessions.clone(),
    })
}

/// Runs the settle check in every context of `tab`, ending early when a prompt opens there.
async fn settle_bidi(session: &BidiSession, tab: &str) -> Settle {
    let contexts = session.contexts.in_tab(tab);
    let args = vec![
        json!(CAP.as_millis() as u64),
        json!(QUIET.as_millis() as u64),
    ];
    let pending = async {
        let calls = futures_util::future::join_all(contexts.iter().map(|context| {
            session
                .bidi
                .call_function_in_sandbox(context, SANDBOX, SETTLE_JS, args.clone())
        }))
        .await;
        Ok(verdict(
            calls
                .into_iter()
                .map(|call| match call {
                    Ok(Value::String(verdict)) if verdict == "moving" => Settle::Moving,
                    _ => Settle::Done,
                })
                .collect(),
        ))
    };
    match session.race_prompt(tab, pending).await {
        Ok(Some(settle)) => settle,
        Ok(None) | Err(_) => Settle::Done,
    }
}
/// Waits on every frame of the active tab, returning early if a dialog opens
/// because a modal stops the page from reaching a quiet state.
async fn settle_chrome(target: &SettleTarget) -> Settle {
    let client = target.client.as_ref();
    let mut dialog_rx = client.subscribe_methods(&["Page.javascriptDialogOpening"]);
    let frames = match super::a11y::active_frame_sessions(
        client,
        &target.top_session,
        &target.iframe_sessions,
    )
    .await
    {
        Ok(frames) if !frames.is_empty() => frames,
        _ => return Settle::Done,
    };
    let mut sessions: HashSet<String> = HashSet::from([target.top_session.clone()]);
    sessions.extend(frames.values().cloned());
    let pending = futures_util::future::join_all(frames.into_iter().map(
        |(frame_id, session_id)| async move { settle_frame(client, &frame_id, &session_id).await },
    ));
    tokio::pin!(pending);
    loop {
        tokio::select! {
            event = dialog_rx.recv() => match event {
                Some(event) => {
                    let relevant = event
                        .session_id
                        .as_deref()
                        .is_none_or(|session_id| sessions.contains(session_id));
                    if relevant {
                        return Settle::Done;
                    }
                }
                None => break,
            },
            results = &mut pending => return verdict(results),
        }
    }
    verdict(pending.await)
}

async fn settle_frame(client: &CdpClient, frame_id: &str, session_id: &str) -> Settle {
    let context_id = client
        .send_command(
            "Page.createIsolatedWorld",
            Some(json!({
                "frameId": frame_id,
                "worldName": WORLD,
                "grantUniveralAccess": false,
            })),
            Some(session_id),
        )
        .await
        .ok()
        .and_then(|world| world.get("executionContextId").and_then(Value::as_i64));
    let Some(context_id) = context_id else {
        return Settle::Done;
    };
    let called = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(json!({
                "functionDeclaration": SETTLE_JS,
                "executionContextId": context_id,
                "arguments": [
                    { "value": CAP.as_millis() as u64 },
                    { "value": QUIET.as_millis() as u64 },
                ],
                "awaitPromise": true,
                "returnByValue": true,
            })),
            Some(session_id),
        )
        .await;
    let Ok(called) = called else {
        return Settle::Done;
    };
    if called.get("exceptionDetails").is_some() {
        return Settle::Done;
    }
    match called
        .get("result")
        .and_then(|result| result.get("value"))
        .and_then(Value::as_str)
    {
        Some("moving") => Settle::Moving,
        _ => Settle::Done,
    }
}

fn verdict(results: Vec<Settle>) -> Settle {
    if results.contains(&Settle::Moving) {
        Settle::Moving
    } else {
        Settle::Done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::bidi::session::tests::{fake_session_with_replies, FakeReply};
    use crate::native::webdriver::backend::WebDriverSession;
    use serde_json::json;

    enum Call {
        Value(&'static str),
        Error(&'static str),
        Hang,
        HangAfterDialog,
    }

    struct MockCdp {
        url: String,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl MockCdp {
        fn saw(&self, method: &str) -> bool {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .any(|seen| seen.as_str() == method)
        }
    }

    async fn spawn_mock(call: Call, session: &'static str) -> MockCdp {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                    continue;
                };
                let (mut tx, mut rx) = ws.split();
                while let Some(Ok(message)) = rx.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let Ok(command) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    let method = command["method"].as_str().unwrap_or_default().to_string();
                    recorded.lock().unwrap().push(method.clone());
                    let id = command["id"].clone();
                    let reply = match method.as_str() {
                        "Page.getFrameTree" => Some(json!({
                            "id": id,
                            "result": { "frameTree": { "frame": { "id": "FTOP", "url": "about:blank" } } },
                        })),
                        "Page.createIsolatedWorld" => Some(json!({
                            "id": id,
                            "result": { "executionContextId": 7 },
                        })),
                        "Runtime.callFunctionOn" => match call {
                            Call::Value(value) => Some(json!({
                                "id": id,
                                "result": { "result": { "type": "string", "value": value } },
                            })),
                            Call::Error(message) => Some(json!({
                                "id": id,
                                "error": { "code": -32000, "message": message },
                            })),
                            Call::Hang => None,
                            Call::HangAfterDialog => {
                                let event = json!({
                                    "method": "Page.javascriptDialogOpening",
                                    "params": { "message": "hi" },
                                    "sessionId": session,
                                });
                                if tx.send(Message::Text(event.to_string())).await.is_err() {
                                    break;
                                }
                                None
                            }
                        },
                        _ => Some(json!({ "id": id, "result": {} })),
                    };
                    let Some(reply) = reply else {
                        continue;
                    };
                    if tx.send(Message::Text(reply.to_string())).await.is_err() {
                        break;
                    }
                }
                return;
            }
        });
        MockCdp {
            url: format!("ws://127.0.0.1:{}/devtools/page/mock", port),
            seen,
        }
    }

    /// A daemon state whose Chrome connection answers from the mock and reports
    /// one active page, so `after_input` takes the settle path.
    async fn chrome_state(mock: &MockCdp) -> DaemonState {
        let client = CdpClient::connect(&mock.url).await.unwrap();
        let mut manager = super::super::browser::BrowserManager::for_test(client, mock.url.clone());
        manager.seed_page("S1");
        let mut state = DaemonState::new();
        state.engine = "chrome".to_string();
        state.browser = Some(manager);
        state
    }

    fn ok_result() -> Result<Value, String> {
        Ok(json!({}))
    }

    #[tokio::test]
    async fn dialog_event_during_settle_returns_promptly_without_warning() {
        let mock = spawn_mock(Call::HangAfterDialog, "S1").await;
        let mut state = chrome_state(&mock).await;

        let started = std::time::Instant::now();
        after_input(&mut state, "click", &ok_result()).await;

        assert!(mock.saw("Runtime.callFunctionOn"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a dialog must end the wait instead of running to the deadline"
        );
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn stalled_evaluate_warns_at_deadline_without_error_or_wedge() {
        let mock = spawn_mock(Call::Hang, "S1").await;
        let mut state = chrome_state(&mock).await;

        tokio::time::pause();
        let started = tokio::time::Instant::now();
        after_input(&mut state, "click", &ok_result()).await;
        let elapsed = started.elapsed();
        tokio::time::resume();

        assert!(elapsed >= DEADLINE, "{elapsed:?}");
        assert_eq!(state.pending_action_warning(), Some(STILL_SCROLLING));
        assert!(state.pending_dialog.is_none());
        assert!(state.browser.is_some());
    }

    #[tokio::test]
    async fn destroyed_context_error_returns_silently_without_warning() {
        let mock = spawn_mock(Call::Error("Cannot find context with specified id"), "S1").await;
        let mut state = chrome_state(&mock).await;

        let started = std::time::Instant::now();
        after_input(&mut state, "click", &ok_result()).await;

        assert!(mock.saw("Runtime.callFunctionOn"));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn moving_verdict_pushes_warning_and_settled_stays_quiet() {
        let moving = spawn_mock(Call::Value("moving"), "S1").await;
        let mut state = chrome_state(&moving).await;
        after_input(&mut state, "click", &ok_result()).await;
        assert_eq!(state.pending_action_warning(), Some(STILL_SCROLLING));

        let settled = spawn_mock(Call::Value("settled"), "S1").await;
        let mut state = chrome_state(&settled).await;
        after_input(&mut state, "click", &ok_result()).await;
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn non_settled_actions_and_claimed_responses_skip_the_wait() {
        let mock = spawn_mock(Call::Value("settled"), "S1").await;
        let mut state = chrome_state(&mock).await;
        let ok = ok_result();

        assert!(should_settle(&state, "click", &ok));
        assert!(should_settle(&state, "scrollintoview", &ok));
        assert!(!should_settle(&state, "eval", &ok));
        assert!(!should_settle(&state, "click", &Err("boom".to_string())));
        assert!(!should_settle(
            &state,
            "click",
            &Ok(json!({ "dialogOpened": true }))
        ));
        state.pending_dialog = Some(crate::native::actions::PendingDialog::default());
        assert!(!should_settle(&state, "click", &ok));
    }

    #[tokio::test]
    async fn sessions_without_a_scroll_protocol_exit_early() {
        let mut detached = DaemonState::new();
        detached.engine = "chrome".to_string();
        let mut webdriver = DaemonState::new();
        webdriver.engine = "chrome".to_string();
        webdriver.webdriver = Some(WebDriverSession::stub());

        for mut state in [detached, webdriver] {
            assert!(!should_settle(&state, "click", &ok_result()));
            let started = std::time::Instant::now();
            after_input(&mut state, "click", &ok_result()).await;
            assert!(started.elapsed() < Duration::from_millis(500));
            assert!(state.pending_action_warning().is_none());
        }
    }

    fn bidi_state(session: BidiSession) -> DaemonState {
        let mut state = DaemonState::new();
        state.engine = "firefox".to_string();
        state.bidi = Some(session);
        state
    }

    #[tokio::test]
    async fn settle_follows_the_session_protocol_not_the_engine_name() {
        let (session, _tx, _) = fake_session_with_replies(|message| {
            if message["method"] == "script.callFunction" {
                FakeReply::Result(json!({ "result": { "type": "string", "value": "moving" } }))
            } else {
                FakeReply::Result(json!({}))
            }
        })
        .await;
        let mut state = bidi_state(session);
        state.engine = "zen".to_string();

        assert!(should_settle(&state, "click", &ok_result()));

        after_input(&mut state, "click", &ok_result()).await;
        assert_eq!(state.pending_action_warning(), Some(STILL_SCROLLING));

        let mut webdriver = DaemonState::new();
        webdriver.engine = "zen".to_string();
        webdriver.webdriver = Some(WebDriverSession::stub());
        assert!(!should_settle(&webdriver, "click", &ok_result()));

        let mut detached = DaemonState::new();
        detached.engine = "firefox".to_string();
        assert!(!should_settle(&detached, "click", &ok_result()));
    }

    #[tokio::test]
    async fn bidi_tab_and_frame_contexts_decide_the_warning() {
        let called = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = Arc::clone(&called);
        let proper = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let checked = Arc::clone(&proper);
        let (firefox, _tx, _) = fake_session_with_replies(move |message| {
            if message["method"] != "script.callFunction" {
                return FakeReply::Result(json!({}));
            }
            if message["params"]["awaitPromise"] != json!(true)
                || message["params"]["target"]["sandbox"] != json!(SANDBOX)
            {
                checked.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            let context = message["params"]["target"]["context"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            log.lock().unwrap().push(context.clone());
            let next = if context == "ctx-frame" {
                "moving"
            } else {
                "settled"
            };
            FakeReply::Result(json!({ "result": { "type": "string", "value": next } }))
        })
        .await;
        let mut state = bidi_state(firefox);
        {
            let ff = state.bidi.as_mut().unwrap();
            ff.contexts
                .record(&json!({"context": "ctx-frame", "parent": "ctx-active"}));
            ff.contexts.record(&json!({"context": "ctx-other"}));
            ff.contexts
                .record(&json!({"context": "ctx-other-frame", "parent": "ctx-other"}));
        }

        after_input(&mut state, "click", &ok_result()).await;

        assert_eq!(state.pending_action_warning(), Some(STILL_SCROLLING));
        let mut seen = called.lock().unwrap().clone();
        seen.sort();
        assert_eq!(seen, ["ctx-active", "ctx-frame"]);
        assert!(
            proper.load(std::sync::atomic::Ordering::SeqCst),
            "the settle check must await the promise in the session sandbox"
        );

        let (firefox, _tx, _) = fake_session_with_replies(|message| {
            if message["method"] == "script.callFunction" {
                FakeReply::Result(json!({ "result": { "type": "string", "value": "idle" } }))
            } else {
                FakeReply::Result(json!({}))
            }
        })
        .await;
        let mut state = bidi_state(firefox);
        after_input(&mut state, "click", &ok_result()).await;
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn prompt_during_bidi_settle_returns_promptly_without_warning() {
        let (firefox, tx, _) = fake_session_with_replies(|message| {
            if message["method"] == "script.callFunction" {
                FakeReply::Silent
            } else {
                FakeReply::Result(json!({}))
            }
        })
        .await;
        let mut state = bidi_state(firefox);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tx.send(json!({
                "type": "event",
                "method": "browsingContext.userPromptOpened",
                "params": {
                    "context": "ctx-active",
                    "type": "confirm",
                    "message": "sure?",
                    "handler": "ignore",
                },
            }));
        });

        let started = std::time::Instant::now();
        after_input(&mut state, "click", &ok_result()).await;

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a prompt must end the wait instead of running to the deadline"
        );
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn stalled_bidi_settle_warns_at_deadline_without_error() {
        let (firefox, _tx, _) = fake_session_with_replies(|_| FakeReply::Silent).await;
        let mut state = bidi_state(firefox);

        tokio::time::pause();
        let started = tokio::time::Instant::now();
        after_input(&mut state, "click", &ok_result()).await;
        let elapsed = started.elapsed();
        tokio::time::resume();

        assert!(elapsed >= DEADLINE, "{elapsed:?}");
        assert_eq!(state.pending_action_warning(), Some(STILL_SCROLLING));
        assert!(state.pending_dialog.is_none());
        assert!(state.bidi.is_some());
    }
}
