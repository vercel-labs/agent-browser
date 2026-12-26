//! Waits out scrolling caused by an input command before its response is built.
//! Scrollers inside shadow roots are not tracked, because `scroll` events are
//! not composed.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ObserveFloor {
    min_ticks: u64,
    min_ms: u64,
}

const DEFAULT_FLOOR: ObserveFloor = ObserveFloor {
    min_ticks: 2,
    min_ms: 32,
};
/// `--disable-smooth-scrolling` makes a native scroll land in one jump, so no
/// wall-clock floor is needed, but a page can still start its own scroll in the
/// next animation frame: that frame's scroll event is dispatched before the
/// frame after it, so two observations are still the minimum that cannot report
/// an animating overflow container as idle.
const NO_SMOOTH_FLOOR: ObserveFloor = ObserveFloor {
    min_ticks: 2,
    min_ms: 0,
};
/// A frame already elapsed for this command in `settle_after_input`, and that
/// frame's scroll events are dispatched before the next frame's animation frame
/// callbacks, so its scrolls are in the map before this observation.
const ALREADY_SETTLED_FLOOR: ObserveFloor = ObserveFloor {
    min_ticks: 1,
    min_ms: 0,
};

#[derive(Default)]
pub(crate) struct ScrollSettleCache {
    top_world: Option<CachedWorld>,
    unique_context_unsupported: Option<Weak<CdpClient>>,
}

struct CachedWorld {
    client: Weak<CdpClient>,
    session_id: String,
    unique_context_id: String,
}

enum CacheUpdate {
    Set(String),
    Clear,
    DisableUniqueContext,
}

fn weak_matches_client(weak: &Weak<CdpClient>, client: &Arc<CdpClient>) -> bool {
    weak.strong_count() > 0 && std::ptr::eq(weak.as_ptr(), Arc::as_ptr(client))
}

impl ScrollSettleCache {
    fn supports_unique_context(&self, client: &Arc<CdpClient>) -> bool {
        !self
            .unique_context_unsupported
            .as_ref()
            .is_some_and(|weak| weak_matches_client(weak, client))
    }

    fn get(&self, client: &Arc<CdpClient>, session_id: &str) -> Option<String> {
        if !self.supports_unique_context(client) {
            return None;
        }
        let entry = self.top_world.as_ref()?;
        if weak_matches_client(&entry.client, client) && entry.session_id == session_id {
            Some(entry.unique_context_id.clone())
        } else {
            None
        }
    }

    fn set(&mut self, client: &Arc<CdpClient>, session_id: String, unique_context_id: String) {
        if !self.supports_unique_context(client) {
            return;
        }
        self.top_world = Some(CachedWorld {
            client: Arc::downgrade(client),
            session_id,
            unique_context_id,
        });
    }

    fn mark_unique_context_unsupported(&mut self, client: &Arc<CdpClient>) {
        self.top_world = None;
        self.unique_context_unsupported = Some(Arc::downgrade(client));
    }

    fn clear(&mut self) {
        self.top_world = None;
    }
}

/// The CDP connection and frame list a settle run needs, taken from the daemon
/// state up front so the wait does not borrow the state it reports into.
struct SettleTarget {
    client: Arc<CdpClient>,
    top_session: String,
    iframe_sessions: HashMap<String, String>,
    top_observe: ObserveFloor,
    child_observe: ObserveFloor,
    cached_top: Option<String>,
    allow_unique_context: bool,
}

fn observe_floors(
    manager: &super::browser::BrowserManager,
    top_settled_frame: bool,
) -> (ObserveFloor, ObserveFloor) {
    let smooth_disabled = manager.launches_chrome()
        && manager
            .launched_chrome_args()
            .iter()
            .any(|arg| arg == "--disable-smooth-scrolling");
    if !smooth_disabled {
        return (DEFAULT_FLOOR, DEFAULT_FLOOR);
    }
    let top = if top_settled_frame {
        ALREADY_SETTLED_FLOOR
    } else {
        NO_SMOOTH_FLOOR
    };
    (top, NO_SMOOTH_FLOOR)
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
            Some(target) => {
                let client = Arc::clone(&target.client);
                let top_session = target.top_session.clone();
                match tokio::time::timeout(DEADLINE, settle_chrome(&target)).await {
                    Ok((settle, cache_update)) => {
                        match cache_update {
                            CacheUpdate::Set(unique_context_id) => {
                                state.scroll_settle_cache.set(
                                    &client,
                                    top_session,
                                    unique_context_id,
                                );
                            }
                            CacheUpdate::Clear => state.scroll_settle_cache.clear(),
                            CacheUpdate::DisableUniqueContext => {
                                state
                                    .scroll_settle_cache
                                    .mark_unique_context_unsupported(&client);
                            }
                        }
                        Some(Ok(settle))
                    }
                    Err(elapsed) => {
                        state.scroll_settle_cache.clear();
                        Some(Err(elapsed))
                    }
                }
            }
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
    let top_settled_frame = state.last_input_settled_frame.load(Ordering::Relaxed);
    let (top_observe, child_observe) = observe_floors(manager, top_settled_frame);
    let allow_unique_context = state
        .scroll_settle_cache
        .supports_unique_context(&manager.client);
    let cached_top = state.scroll_settle_cache.get(&manager.client, &top_session);
    Some(SettleTarget {
        client: Arc::clone(&manager.client),
        top_session,
        iframe_sessions: state.iframe_sessions.clone(),
        top_observe,
        child_observe,
        cached_top,
        allow_unique_context,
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

enum ContextId<'a> {
    Numeric(i64),
    Unique(&'a str),
}

enum ContextOutcome {
    Settled(Settle),
    HasFrames,
    StaleContext,
    OtherError,
}

async fn call_settle_context(
    client: &CdpClient,
    session_id: &str,
    context: ContextId<'_>,
    observe: ObserveFloor,
    abort_if_frames: bool,
) -> ContextOutcome {
    let mut params = json!({
        "functionDeclaration": SETTLE_JS,
        "arguments": [
            { "value": CAP.as_millis() as u64 },
            { "value": QUIET.as_millis() as u64 },
            { "value": observe.min_ticks },
            { "value": observe.min_ms },
            { "value": abort_if_frames },
        ],
        "awaitPromise": true,
        "returnByValue": true,
    });
    match context {
        ContextId::Numeric(id) => params["executionContextId"] = json!(id),
        ContextId::Unique(id) => params["uniqueContextId"] = json!(id),
    }
    let called = match client
        .send_command("Runtime.callFunctionOn", Some(params), Some(session_id))
        .await
    {
        Ok(called) => called,
        Err(error) => {
            if error.contains("Cannot find context")
                || error.contains("Execution context was destroyed")
            {
                return ContextOutcome::StaleContext;
            }
            return ContextOutcome::OtherError;
        }
    };
    if called.get("exceptionDetails").is_some() {
        return ContextOutcome::Settled(Settle::Done);
    }
    match called
        .get("result")
        .and_then(|result| result.get("value"))
        .and_then(Value::as_str)
    {
        Some("has_frames") => ContextOutcome::HasFrames,
        Some("moving") => ContextOutcome::Settled(Settle::Moving),
        _ => ContextOutcome::Settled(Settle::Done),
    }
}

async fn race_dialog<F, T>(
    dialog_rx: &mut tokio::sync::mpsc::UnboundedReceiver<super::cdp::types::CdpEvent>,
    sessions: &HashSet<String>,
    future: F,
) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(future);
    loop {
        tokio::select! {
            event = dialog_rx.recv() => match event {
                Some(event) => {
                    let relevant = event
                        .session_id
                        .as_deref()
                        .is_none_or(|session_id| sessions.contains(session_id));
                    if relevant {
                        return None;
                    }
                }
                None => break,
            },
            output = &mut future => return Some(output),
        }
    }
    Some(future.await)
}

/// Waits on every frame of the active tab, returning early if a dialog opens
/// because a modal stops the page from reaching a quiet state.
async fn settle_chrome(target: &SettleTarget) -> (Settle, CacheUpdate) {
    let client = target.client.as_ref();
    let mut dialog_rx = client.subscribe_methods(&["Page.javascriptDialogOpening"]);

    let mut allow_cache = target.allow_unique_context;
    let mut disabled_unique = false;
    if allow_cache && target.iframe_sessions.is_empty() {
        if let Some(ref unique_id) = target.cached_top {
            let sessions = HashSet::from([target.top_session.clone()]);
            let call = call_settle_context(
                client,
                &target.top_session,
                ContextId::Unique(unique_id),
                target.top_observe,
                true,
            );
            match race_dialog(&mut dialog_rx, &sessions, call).await {
                None => return (Settle::Done, CacheUpdate::Set(unique_id.clone())),
                Some(ContextOutcome::Settled(settle)) => {
                    return (settle, CacheUpdate::Set(unique_id.clone()));
                }
                Some(ContextOutcome::HasFrames | ContextOutcome::StaleContext) => {}
                Some(ContextOutcome::OtherError) => {
                    // Backend may not support `uniqueContextId`; retry through
                    // numeric isolated-world settling and disable caching for
                    // this client.
                    allow_cache = false;
                    disabled_unique = true;
                }
            }
        }
    }

    let fallback_update = if disabled_unique {
        CacheUpdate::DisableUniqueContext
    } else {
        CacheUpdate::Clear
    };
    let frames = match super::a11y::active_frame_sessions(
        client,
        &target.top_session,
        &target.iframe_sessions,
    )
    .await
    {
        Ok(frames) if !frames.is_empty() => frames,
        _ => return (Settle::Done, fallback_update),
    };
    let single_top_frame = frames.len() == 1
        && frames
            .values()
            .next()
            .is_some_and(|sid| sid == &target.top_session);
    let capture_unique_id = single_top_frame && allow_cache;
    let mut sessions: HashSet<String> = HashSet::from([target.top_session.clone()]);
    sessions.extend(frames.values().cloned());
    let pending =
        futures_util::future::join_all(
            frames.into_iter().map(|(frame_id, session_id)| {
                let observe = if single_top_frame {
                    target.top_observe
                } else {
                    target.child_observe
                };
                async move {
                    settle_frame(client, &frame_id, &session_id, observe, capture_unique_id).await
                }
            }),
        );
    let Some(results) = race_dialog(&mut dialog_rx, &sessions, pending).await else {
        return (Settle::Done, fallback_update);
    };
    let cache_update = if disabled_unique {
        CacheUpdate::DisableUniqueContext
    } else if capture_unique_id {
        match results.first().and_then(|(_, uid)| uid.clone()) {
            Some(uid) => CacheUpdate::Set(uid),
            None => CacheUpdate::Clear,
        }
    } else {
        CacheUpdate::Clear
    };
    let overall = verdict(results.into_iter().map(|(settle, _)| settle).collect());
    (overall, cache_update)
}

fn find_unique_context_id(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<super::cdp::types::CdpEvent>,
    session_id: &str,
    context_id: i64,
) -> Option<String> {
    let mut found = None;
    while let Ok(event) = rx.try_recv() {
        if event.session_id.as_deref() != Some(session_id) {
            continue;
        }
        let context = &event.params["context"];
        if context.get("id").and_then(Value::as_i64) == Some(context_id) {
            if let Some(unique_id) = context
                .get("uniqueId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                found = Some(unique_id.to_string());
            }
        }
    }
    found
}

async fn settle_frame(
    client: &CdpClient,
    frame_id: &str,
    session_id: &str,
    observe: ObserveFloor,
    capture_unique_id: bool,
) -> (Settle, Option<String>) {
    let mut ctx_rx =
        capture_unique_id.then(|| client.subscribe_methods(&["Runtime.executionContextCreated"]));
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
        return (Settle::Done, None);
    };
    let unique_id = ctx_rx
        .as_mut()
        .and_then(|rx| find_unique_context_id(rx, session_id, context_id));
    drop(ctx_rx);
    match call_settle_context(
        client,
        session_id,
        ContextId::Numeric(context_id),
        observe,
        false,
    )
    .await
    {
        ContextOutcome::Settled(settle) => (settle, unique_id),
        _ => (Settle::Done, None),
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

    #[tokio::test]
    async fn numeric_only_world_without_unique_id_is_not_cached() {
        let mock = spawn_mock(Call::Value("idle"), "S1").await;
        let mut state = chrome_state(&mock).await;

        after_input(&mut state, "click", &ok_result()).await;
        mock.seen.lock().unwrap().clear();
        after_input(&mut state, "click", &ok_result()).await;
        assert_eq!(
            *mock.seen.lock().unwrap(),
            vec![
                "Page.getFrameTree",
                "Page.createIsolatedWorld",
                "Runtime.callFunctionOn",
            ]
        );
    }

    #[tokio::test]
    async fn unique_context_id_caches_top_world_and_handles_stale_or_has_frames_fallback() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&seen);
        let used_unique = Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
        let unique_log = Arc::clone(&used_unique);
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let (mut tx, mut rx) = ws.split();
            let mut next_ctx = 7i64;
            let mut call_num = 0usize;
            while let Some(Ok(Message::Text(text))) = rx.next().await {
                let Ok(command) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let method = command["method"].as_str().unwrap_or_default().to_string();
                recorded.lock().unwrap().push(method.clone());
                let id = command["id"].clone();
                let reply = match method.as_str() {
                    "Page.getFrameTree" => json!({
                        "id": id,
                        "result": { "frameTree": { "frame": { "id": "FTOP", "url": "about:blank" } } },
                    }),
                    "Page.createIsolatedWorld" => {
                        let ctx = next_ctx;
                        next_ctx += 1;
                        let event = json!({
                            "method": "Runtime.executionContextCreated",
                            "sessionId": "S1",
                            "params": {
                                "context": {
                                    "id": ctx,
                                    "uniqueId": format!("u-{ctx}"),
                                    "name": WORLD,
                                }
                            }
                        });
                        if tx.send(Message::Text(event.to_string())).await.is_err() {
                            break;
                        }
                        json!({ "id": id, "result": { "executionContextId": ctx } })
                    }
                    "Runtime.callFunctionOn" => {
                        unique_log.lock().unwrap().push(
                            command["params"]["uniqueContextId"]
                                .as_str()
                                .map(str::to_string),
                        );
                        call_num += 1;
                        if call_num == 3 {
                            json!({
                                "id": id,
                                "error": { "code": -32000, "message": "Cannot find context with specified id" },
                            })
                        } else if call_num == 5 {
                            json!({ "id": id, "result": { "result": { "type": "string", "value": "has_frames" } } })
                        } else {
                            json!({ "id": id, "result": { "result": { "type": "string", "value": "idle" } } })
                        }
                    }
                    _ => json!({ "id": id, "result": {} }),
                };
                if tx.send(Message::Text(reply.to_string())).await.is_err() {
                    break;
                }
            }
        });
        let mock = MockCdp {
            url: format!("ws://127.0.0.1:{}/devtools/page/mock", port),
            seen,
        };
        let mut state = chrome_state(&mock).await;

        after_input(&mut state, "click", &ok_result()).await;
        mock.seen.lock().unwrap().clear();

        // Call 2 hits cache with uniqueContextId ("u-7") in one CDP round-trip.
        after_input(&mut state, "click", &ok_result()).await;
        assert_eq!(*mock.seen.lock().unwrap(), vec!["Runtime.callFunctionOn"]);
        assert_eq!(used_unique.lock().unwrap()[1].as_deref(), Some("u-7"));

        // Call 3 sees stale uniqueContextId and falls back cleanly to a fresh
        // numeric world while caching its new uniqueContextId ("u-8").
        mock.seen.lock().unwrap().clear();
        after_input(&mut state, "click", &ok_result()).await;
        assert_eq!(
            *mock.seen.lock().unwrap(),
            vec![
                "Runtime.callFunctionOn",
                "Page.getFrameTree",
                "Page.createIsolatedWorld",
                "Runtime.callFunctionOn",
            ]
        );
        assert_eq!(used_unique.lock().unwrap()[3].as_deref(), None);

        // Call 4 uses the refreshed cache ("u-8"), receives "has_frames", and
        // falls back to full frame discovery.
        mock.seen.lock().unwrap().clear();
        after_input(&mut state, "click", &ok_result()).await;
        assert_eq!(used_unique.lock().unwrap()[4].as_deref(), Some("u-8"));
        assert_eq!(
            *mock.seen.lock().unwrap(),
            vec![
                "Runtime.callFunctionOn",
                "Page.getFrameTree",
                "Page.createIsolatedWorld",
                "Runtime.callFunctionOn",
            ]
        );
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn unique_context_id_rejection_falls_back_to_numeric_and_clears_cache() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&seen);
        let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&call_count);
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let (mut tx, mut rx) = ws.split();
            while let Some(Ok(Message::Text(text))) = rx.next().await {
                let Ok(command) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let method = command["method"].as_str().unwrap_or_default().to_string();
                recorded.lock().unwrap().push(method.clone());
                let id = command["id"].clone();
                let reply = match method.as_str() {
                    "Page.getFrameTree" => json!({
                        "id": id,
                        "result": { "frameTree": { "frame": { "id": "FTOP", "url": "about:blank" } } },
                    }),
                    "Page.createIsolatedWorld" => {
                        let event = json!({
                            "method": "Runtime.executionContextCreated",
                            "sessionId": "S1",
                            "params": {
                                "context": {
                                    "id": 9,
                                    "uniqueId": "u-9",
                                    "name": WORLD,
                                }
                            }
                        });
                        if tx.send(Message::Text(event.to_string())).await.is_err() {
                            break;
                        }
                        json!({ "id": id, "result": { "executionContextId": 9 } })
                    }
                    "Runtime.callFunctionOn" => {
                        if command["params"].get("uniqueContextId").is_some() {
                            json!({
                                "id": id,
                                "error": { "code": -32602, "message": "Invalid parameters: uniqueContextId" },
                            })
                        } else {
                            let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let verdict = if n == 1 { "moving" } else { "idle" };
                            json!({ "id": id, "result": { "result": { "type": "string", "value": verdict } } })
                        }
                    }
                    _ => json!({ "id": id, "result": {} }),
                };
                if tx.send(Message::Text(reply.to_string())).await.is_err() {
                    break;
                }
            }
        });
        let mock = MockCdp {
            url: format!("ws://127.0.0.1:{}/devtools/page/mock", port),
            seen,
        };
        let mut state = chrome_state(&mock).await;

        // Cold call succeeds using numeric executionContextId and caches "u-9".
        after_input(&mut state, "click", &ok_result()).await;
        assert!(state.pending_action_warning().is_none());
        mock.seen.lock().unwrap().clear();

        // Warm call has uniqueContextId rejected (-32602), falls back to
        // numeric settle (observing "moving"), and clears the cache.
        after_input(&mut state, "click", &ok_result()).await;
        assert_eq!(state.pending_action_warning(), Some(STILL_SCROLLING));
        assert_eq!(
            *mock.seen.lock().unwrap(),
            vec![
                "Runtime.callFunctionOn",
                "Page.getFrameTree",
                "Page.createIsolatedWorld",
                "Runtime.callFunctionOn",
            ]
        );

        // Calls 3 and 4 stay on numeric isolated worlds and never retry
        // uniqueContextId on this client.
        for _ in 0..2 {
            mock.seen.lock().unwrap().clear();
            after_input(&mut state, "click", &ok_result()).await;
            assert_eq!(
                *mock.seen.lock().unwrap(),
                vec![
                    "Page.getFrameTree",
                    "Page.createIsolatedWorld",
                    "Runtime.callFunctionOn",
                ]
            );
        }
    }

    #[tokio::test]
    async fn observe_floors_keep_default_for_external_and_never_zero_tick_children() {
        let mock = spawn_mock(Call::Value("idle"), "S1").await;
        let state = chrome_state(&mock).await;
        let mgr = state.browser.as_ref().unwrap();
        assert_eq!(observe_floors(mgr, true), (DEFAULT_FLOOR, DEFAULT_FLOOR));
        assert_eq!(observe_floors(mgr, false), (DEFAULT_FLOOR, DEFAULT_FLOOR));
    }

    #[test]
    fn observation_floors_never_read_a_page_before_its_next_frame_can_scroll() {
        // A page that starts its own scroll in the animation frame after input
        // dispatches that frame's scroll event in the frame after it, so a
        // single observation of an untouched page cannot report idle.
        assert_eq!(NO_SMOOTH_FLOOR.min_ticks, 2);
        assert_eq!(DEFAULT_FLOOR.min_ticks, 2);
        // `settle_after_input` already waited a frame for the same command, and
        // that frame's scroll events are dispatched before this observation.
        assert_eq!(ALREADY_SETTLED_FLOOR.min_ticks, 1);
        for floor in [DEFAULT_FLOOR, NO_SMOOTH_FLOOR, ALREADY_SETTLED_FLOOR] {
            assert!(floor.min_ticks > 0, "a floor cannot observe nothing");
        }
    }
}
