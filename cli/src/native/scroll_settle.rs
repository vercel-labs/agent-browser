//! Waits out scrolling caused by an input command before its response is built.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::actions::DaemonState;
use super::cdp::client::CdpClient;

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
const DEADLINE: Duration = Duration::from_millis(3500);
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
    after_input_with_budget(state, action, result, CAP, QUIET, DEADLINE).await;
}

async fn after_input_with_budget(
    state: &mut DaemonState,
    action: &str,
    result: &Result<Value, String>,
    cap: Duration,
    quiet: Duration,
    deadline: Duration,
) {
    if !should_settle(state, action, result) {
        return;
    }
    let Some(target) = settle_target(state) else {
        return;
    };
    settle_and_warn(state, &target, cap, quiet, deadline).await;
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
    matches!(state.engine.as_str(), "chrome" | "firefox")
}

/// Collects what a Chrome settle run needs, or `None` when there is nothing to
/// wait on for this engine or connection.
fn settle_target(state: &DaemonState) -> Option<SettleTarget> {
    if state.engine != "chrome" {
        return None;
    }
    let manager = state.browser.as_ref()?;
    let top_session = manager.active_session_id().ok()?.to_string();
    Some(SettleTarget {
        client: Arc::clone(&manager.client),
        top_session,
        iframe_sessions: state.iframe_sessions.clone(),
    })
}

async fn settle_and_warn(
    state: &mut DaemonState,
    target: &SettleTarget,
    cap: Duration,
    quiet: Duration,
    deadline: Duration,
) {
    match tokio::time::timeout(deadline, settle_chrome(target, cap, quiet)).await {
        Ok(Settle::Done) => {}
        Ok(Settle::Moving) => state.push_action_warning(STILL_SCROLLING),
        Err(_) => {
            let _ = state.drain_cdp_events_background().await;
            if state.pending_dialog.is_none() {
                state.push_action_warning(STILL_SCROLLING);
            }
        }
    }
}

/// Waits on every frame of the active tab, returning early if a dialog opens
/// because a modal stops the page from reaching a quiet state.
async fn settle_chrome(target: &SettleTarget, cap: Duration, quiet: Duration) -> Settle {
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
        |(frame_id, session_id)| async move {
            settle_frame(client, &frame_id, &session_id, cap, quiet).await
        },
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

async fn settle_frame(
    client: &CdpClient,
    frame_id: &str,
    session_id: &str,
    cap: Duration,
    quiet: Duration,
) -> Settle {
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
                    { "value": cap.as_millis() as u64 },
                    { "value": quiet.as_millis() as u64 },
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

    async fn target(mock: &MockCdp) -> SettleTarget {
        SettleTarget {
            client: Arc::new(CdpClient::connect(&mock.url).await.unwrap()),
            top_session: "S1".to_string(),
            iframe_sessions: HashMap::new(),
        }
    }

    fn ok_result() -> Result<Value, String> {
        Ok(json!({}))
    }

    #[tokio::test]
    async fn dialog_event_during_settle_returns_promptly_without_warning() {
        let mock = spawn_mock(Call::HangAfterDialog, "S1").await;
        let target = target(&mock).await;
        let mut state = DaemonState::new();
        state.engine = "chrome".to_string();

        let started = std::time::Instant::now();
        settle_and_warn(&mut state, &target, CAP, QUIET, Duration::from_secs(5)).await;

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
        let target = target(&mock).await;
        let mut state = DaemonState::new();
        state.engine = "chrome".to_string();

        let started = std::time::Instant::now();
        settle_and_warn(&mut state, &target, CAP, QUIET, Duration::from_millis(200)).await;
        let elapsed = started.elapsed();

        assert!(elapsed >= Duration::from_millis(200), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        assert_eq!(state.pending_action_warning(), Some(STILL_SCROLLING));
        assert!(state.pending_dialog.is_none());
        assert!(state.browser.is_none());
    }

    #[tokio::test]
    async fn destroyed_context_error_returns_silently_without_warning() {
        let mock = spawn_mock(Call::Error("Cannot find context with specified id"), "S1").await;
        let target = target(&mock).await;
        let mut state = DaemonState::new();
        state.engine = "chrome".to_string();

        let started = std::time::Instant::now();
        settle_and_warn(&mut state, &target, CAP, QUIET, Duration::from_secs(2)).await;

        assert!(mock.saw("Runtime.callFunctionOn"));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn moving_verdict_pushes_warning_and_settled_stays_quiet() {
        let moving = spawn_mock(Call::Value("moving"), "S1").await;
        let mut state = DaemonState::new();
        state.engine = "chrome".to_string();
        settle_and_warn(
            &mut state,
            &target(&moving).await,
            CAP,
            QUIET,
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(state.pending_action_warning(), Some(STILL_SCROLLING));

        let settled = spawn_mock(Call::Value("settled"), "S1").await;
        let mut state = DaemonState::new();
        state.engine = "chrome".to_string();
        settle_and_warn(
            &mut state,
            &target(&settled).await,
            CAP,
            QUIET,
            Duration::from_secs(2),
        )
        .await;
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn non_settled_and_non_chrome_engines_exit_early() {
        let mut state = DaemonState::new();
        state.engine = "chrome".to_string();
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
        state.pending_dialog = None;
        state.engine = "safari".to_string();
        assert!(!should_settle(&state, "click", &ok));

        for engine in ["chrome", "firefox", "safari"] {
            state.engine = engine.to_string();
            let started = std::time::Instant::now();
            after_input(&mut state, "click", &ok).await;
            assert!(started.elapsed() < Duration::from_millis(500), "{engine}");
            assert!(state.pending_action_warning().is_none(), "{engine}");
        }
    }
}
