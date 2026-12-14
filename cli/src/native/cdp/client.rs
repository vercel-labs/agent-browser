use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::net::Shutdown;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::BoxStream;
use futures_util::{SinkExt, StreamExt};
use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{
    broadcast, mpsc, oneshot, watch, Mutex, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock,
};
use tokio::task::JoinHandle;
#[cfg(test)]
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::Connector;

use super::types::{CdpCommand, CdpError, CdpEvent, CdpMessage};

pub(crate) const DEFAULT_CDP_COMMAND_TIMEOUT_SECS: u64 = 30;

/// Returns the timeout for a single CDP command, honoring the test-only
/// `AGENT_BROWSER_TEST_CDP_TIMEOUT_MS` override when running tests.
pub(crate) fn cdp_command_timeout() -> Duration {
    #[cfg(test)]
    if let Ok(raw) = std::env::var("AGENT_BROWSER_TEST_CDP_TIMEOUT_MS") {
        if let Ok(ms) = raw.trim().parse::<u64>() {
            if ms > 0 {
                return Duration::from_millis(ms);
            }
        }
    }
    Duration::from_secs(DEFAULT_CDP_COMMAND_TIMEOUT_SECS)
}

struct CommandRoute {
    session_id: Option<String>,
    needs_renderer: bool,
}

struct PendingCommand<T> {
    route: CommandRoute,
    tx: oneshot::Sender<T>,
}

type PendingMap = Arc<Mutex<HashMap<u64, PendingCommand<CdpMessage>>>>;

/// Responses whose caller wants the raw JSON text rather than a parsed
/// `serde_json::Value`. The accessibility tree of a large page is several
/// megabytes of JSON, and building a `Value` from it only to deserialize it
/// again costs more than the command itself, so those callers parse once.
type RawPendingMap = Arc<Mutex<HashMap<u64, PendingCommand<String>>>>;

/// Detached sessions remembered so a later command to one fails at once.
/// A page that keeps replacing a cross-site iframe detaches thousands of
/// sessions, so the oldest are forgotten past this count.
const DETACHED_SESSION_LIMIT: usize = 1024;

/// Sessions Chrome reported with `Target.detachedFromTarget`. Chrome does
/// not answer a command sent to a detached session, so without this a
/// command sent after the detach waits out the whole command timeout.
#[derive(Default)]
struct DetachedSessions {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

impl DetachedSessions {
    fn insert(&mut self, session_id: &str) {
        if !self.ids.insert(session_id.to_string()) {
            return;
        }
        self.order.push_back(session_id.to_string());
        if self.order.len() > DETACHED_SESSION_LIMIT {
            if let Some(oldest) = self.order.pop_front() {
                self.ids.remove(&oldest);
            }
        }
    }

    fn remove(&mut self, session_id: &str) {
        if self.ids.remove(session_id) {
            self.order.retain(|known| known != session_id);
        }
    }

    fn contains(&self, session_id: &str) -> bool {
        self.ids.contains(session_id)
    }
}

type DetachedSessionSet = Arc<std::sync::Mutex<DetachedSessions>>;

const SESSION_PARENT_LIMIT: usize = 1024;

struct ParentEntry {
    parent: String,
    target_id: Option<String>,
}

#[derive(Default)]
struct SessionParents {
    entries: HashMap<String, ParentEntry>,
    order: VecDeque<String>,
}

impl SessionParents {
    fn insert(&mut self, session_id: &str, parent: &str, target_id: Option<&str>) {
        let entry = ParentEntry {
            parent: parent.to_string(),
            target_id: target_id.map(str::to_string),
        };
        if self.entries.insert(session_id.to_string(), entry).is_some() {
            return;
        }
        self.order.push_back(session_id.to_string());
        while self.entries.len() > SESSION_PARENT_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    fn take_subtree(&mut self, root: &str) -> Vec<String> {
        let mut tree = vec![root.to_string()];
        let mut next = 0;
        let mut removed_any = false;
        while next < tree.len() {
            if self.entries.remove(&tree[next]).is_some() {
                removed_any = true;
            }
            let children: Vec<String> = self
                .entries
                .iter()
                .filter(|(_, entry)| entry.parent == tree[next])
                .map(|(child, _)| child.clone())
                .collect();
            tree.extend(children);
            next += 1;
        }
        if removed_any {
            self.order.retain(|sid| self.entries.contains_key(sid));
        }
        tree
    }

    fn take_target(&mut self, target_id: &str) -> Vec<String> {
        let sessions: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.target_id.as_deref() == Some(target_id))
            .map(|(sid, _)| sid.clone())
            .collect();
        let mut gone = Vec::new();
        for sid in sessions {
            if self.entries.contains_key(&sid) {
                gone.extend(self.take_subtree(&sid));
            }
        }
        gone
    }
}

type CrashedSessionSet = Arc<std::sync::Mutex<HashSet<Option<String>>>>;

const TARGET_CRASHED_MESSAGE: &str = "Target crashed: reload the page or navigate to bring it back";

pub fn is_target_crashed_error(error: &str) -> bool {
    command_error_reason(error) == Some(TARGET_CRASHED_MESSAGE)
}

fn needs_renderer(method: &str) -> bool {
    let Some((domain, command)) = method.split_once('.') else {
        return true;
    };
    match domain {
        "Browser" | "Fetch" | "IO" | "Security" | "Storage" | "Target" | "Tracing" => false,
        "Page" => !matches!(
            command,
            "bringToFront"
                | "getNavigationHistory"
                | "handleJavaScriptDialog"
                | "navigate"
                | "navigateToHistoryEntry"
                | "reload"
                | "screencastFrameAck"
                | "setWebLifecycleState"
                | "startScreencast"
                | "stopScreencast"
        ),
        "Network" => !matches!(
            command,
            "clearBrowserCookies" | "getAllCookies" | "getCookies" | "setCookies"
        ),
        "Emulation" => !matches!(
            command,
            "setDeviceMetricsOverride" | "setGeolocationOverride"
        ),
        _ => true,
    }
}

const SESSION_DETACHED_PREFIX: &str = "Target closed: CDP session";

fn session_detached_message(session_id: &str) -> String {
    format!("{} {} detached", SESSION_DETACHED_PREFIX, session_id)
}

/// Chrome's protocol error for a command sent to a session it no longer has.
const SESSION_NOT_FOUND_MESSAGE: &str = "Session with given id not found";

fn command_error_reason(error: &str) -> Option<&str> {
    let (method, reason) = error.strip_prefix("CDP error (")?.split_once("): ")?;
    let is_method = !method.is_empty()
        && method
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
    is_method.then_some(reason)
}

/// Whether a command failed because its CDP session no longer exists: the
/// session detached before or while the command was pending, or Chrome no
/// longer knows the session id.
///
/// Only the whole error that `send_command` returns for such a command
/// matches. Other errors can carry page-controlled text (for example the
/// description of an exception thrown while a script was injected), and
/// that text must not pass as a detach.
pub fn is_session_detached_error(error: &str) -> bool {
    let Some(reason) = command_error_reason(error) else {
        return false;
    };
    if let Some(session_id) = reason
        .strip_prefix(SESSION_DETACHED_PREFIX)
        .and_then(|rest| rest.strip_prefix(' '))
        .and_then(|rest| rest.strip_suffix(" detached"))
    {
        return !session_id.is_empty() && !session_id.contains(char::is_whitespace);
    }
    reason
        .strip_prefix(SESSION_NOT_FOUND_MESSAGE)
        .is_some_and(|rest| rest.is_empty() || rest == ".")
}

type WsSink = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    Message,
>;
type WsTx = Arc<Mutex<TransportSink>>;

enum PipeWrite {
    Frame(Vec<u8>, oneshot::Sender<Result<(), String>>),
    Close(oneshot::Sender<()>),
}

enum TransportSink {
    WebSocket(WsSink),
    #[cfg(unix)]
    Pipe {
        writer: mpsc::Sender<PipeWrite>,
        stop: watch::Sender<bool>,
        closed: Arc<AtomicBool>,
    },
}

impl TransportSink {
    async fn send_text(&mut self, text: String) -> Result<(), String> {
        match self {
            Self::WebSocket(sink) => sink
                .send(Message::Text(text))
                .await
                .map_err(|error| format!("Failed to send CDP command: {error}")),
            #[cfg(unix)]
            Self::Pipe {
                writer,
                stop,
                closed,
            } => {
                let mut frame = text.into_bytes();
                frame.push(0);
                let (ack, result) = oneshot::channel();
                let deadline = tokio::time::Instant::now() + cdp_command_timeout();
                let fail_closed = |message: String| {
                    closed.store(true, Ordering::SeqCst);
                    let _ = stop.send(true);
                    message
                };
                if let Err(error) =
                    tokio::time::timeout_at(deadline, writer.send(PipeWrite::Frame(frame, ack)))
                        .await
                {
                    return Err(fail_closed(format!("CDP pipe write timed out: {error}")));
                }
                if closed.load(Ordering::SeqCst) {
                    return Err(CONNECTION_CLOSED_ERROR.to_string());
                }
                match tokio::time::timeout_at(deadline, result).await {
                    Ok(Ok(Ok(()))) => Ok(()),
                    Ok(Ok(Err(error))) => Err(fail_closed(error)),
                    Ok(Err(_)) => Err(fail_closed(CONNECTION_CLOSED_ERROR.to_string())),
                    Err(error) => Err(fail_closed(format!("CDP pipe write timed out: {error}"))),
                }
            }
        }
    }

    async fn close(&mut self) {
        match self {
            Self::WebSocket(sink) => {
                let _ = sink.close().await;
            }
            #[cfg(unix)]
            Self::Pipe { writer, .. } => {
                let (ack, result) = oneshot::channel();
                if writer.send(PipeWrite::Close(ack)).await.is_ok() {
                    let _ = result.await;
                }
            }
        }
    }

    async fn ping(&mut self, payload: Vec<u8>) -> Result<(), String> {
        match self {
            Self::WebSocket(sink) => sink
                .send(Message::Ping(payload))
                .await
                .map_err(|error| error.to_string()),
            #[cfg(unix)]
            Self::Pipe { .. } => {
                Err("CDP Pipe transport does not support WebSocket ping".to_string())
            }
        }
    }
}

#[cfg(unix)]
const MAX_PIPE_FRAME_SIZE: usize = 64 * 1024 * 1024;

#[cfg(unix)]
async fn next_pipe_message(
    reader: &mut tokio::net::unix::OwnedReadHalf,
    buffered: &mut Vec<u8>,
) -> Option<Result<Message, String>> {
    use tokio::io::AsyncReadExt;

    let mut chunk = [0_u8; 16 * 1024];
    let mut scan_from = 0;
    loop {
        if let Some(end) = buffered[scan_from..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|offset| scan_from + offset)
        {
            if end > MAX_PIPE_FRAME_SIZE {
                return Some(Err(format!(
                    "CDP pipe frame exceeded the {} byte limit",
                    MAX_PIPE_FRAME_SIZE
                )));
            }
            let bytes: Vec<u8> = buffered.drain(..=end).collect();
            if end == 0 {
                return Some(Err("CDP pipe received an empty frame".to_string()));
            }
            let text = match String::from_utf8(bytes[..end].to_vec()) {
                Ok(text) => text,
                Err(error) => return Some(Err(format!("CDP pipe frame is not UTF-8: {error}"))),
            };
            return Some(Ok(Message::Text(text)));
        }
        if buffered.len() > MAX_PIPE_FRAME_SIZE {
            return Some(Err(format!(
                "CDP pipe frame exceeded the {} byte limit",
                MAX_PIPE_FRAME_SIZE
            )));
        }
        scan_from = buffered.len();
        match reader.read(&mut chunk).await {
            Ok(0) if buffered.is_empty() => return None,
            Ok(0) => return Some(Err("CDP pipe closed with an incomplete frame".to_string())),
            Ok(read) => buffered.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Some(Err(format!("CDP pipe read failed: {error}"))),
        }
    }
}

/// Sessions whose events go to one private receiver instead of the broadcast.
type PrivateSessions = Arc<std::sync::Mutex<HashMap<String, mpsc::Sender<CdpEvent>>>>;

/// Events buffered for a private session receiver that has fallen behind.
/// Newer events are dropped once it is full; a screencast consumer that
/// cannot keep up should lose frames, not stall the reader.
const PRIVATE_SESSION_BUFFER: usize = 16;

enum MethodTapSender {
    Unbounded(mpsc::UnboundedSender<CdpEvent>),
    /// A bounded tap, and the flag a consumer checks to learn that it missed an
    /// event. A caller that must not conclude the stream was complete asks for
    /// the flag through `subscribe_methods_bounded_with_loss`.
    Bounded(mpsc::Sender<CdpEvent>, Option<Arc<AtomicBool>>),
}

impl MethodTapSender {
    fn is_closed(&self) -> bool {
        match self {
            Self::Unbounded(tx) => tx.is_closed(),
            Self::Bounded(tx, _) => tx.is_closed(),
        }
    }

    fn deliver(&self, event: CdpEvent) -> bool {
        match self {
            Self::Unbounded(tx) => tx.send(event).is_ok(),
            Self::Bounded(tx, dropped) => match tx.try_send(event) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // The tap lost an event, so its consumer can never claim the
                    // stream was complete. Keep the tap registered: later events
                    // are still useful.
                    if let Some(dropped) = dropped {
                        dropped.store(true, Ordering::Release);
                    }
                    true
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            },
        }
    }
}

/// Lossless or bounded taps for events matching a fixed set of CDP methods.
type MethodTaps = Arc<std::sync::Mutex<Vec<(&'static [&'static str], MethodTapSender)>>>;

/// Interval between WebSocket ping frames sent to keep the connection alive
/// through intermediate proxies (reverse proxies, load balancers, service meshes).
const WS_KEEPALIVE_INTERVAL_SECS: u64 = 30;
const TRANSPORT_CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
const CONNECTION_CLOSED_ERROR: &str = "CDP connection closed";

/// Whether a `send_command` error reports the transport going away (closed
/// socket, failed write, or a reader that stopped answering) rather than the
/// browser answering with a protocol error.
pub fn is_transport_failure_error(error: &str) -> bool {
    error == CONNECTION_CLOSED_ERROR
        || error == "CDP response channel closed"
        || error.starts_with("Failed to send CDP command: ")
        || error.starts_with("CDP pipe ")
}

fn normalize_websocket_root_path(url: &str) -> String {
    let Some(scheme_end) = url.find("://").map(|index| index + 3) else {
        return url.to_string();
    };
    let authority = &url[scheme_end..];
    let Some(query_offset) = authority.find('?') else {
        return url.to_string();
    };
    if authority[..query_offset].contains('/') {
        return url.to_string();
    }
    let query_index = scheme_end + query_offset;
    format!("{}/{}", &url[..query_index], &url[query_index..])
}

/// Raw incoming CDP message (text) broadcast to all subscribers.
/// Used by the inspect proxy to forward responses and events to DevTools.
#[derive(Debug, Clone)]
pub struct RawCdpMessage {
    pub text: String,
    pub session_id: Option<String>,
}

#[derive(Deserialize)]
struct CdpIdEnvelope {
    id: Option<u64>,
    #[serde(rename = "result")]
    _result: Option<IgnoredAny>,
    #[serde(rename = "error")]
    _error: Option<IgnoredAny>,
    #[serde(rename = "method")]
    _method: Option<IgnoredAny>,
    #[serde(rename = "params")]
    _params: Option<IgnoredAny>,
    #[serde(rename = "sessionId")]
    _session_id: Option<IgnoredAny>,
}

fn sanitize_lone_surrogates(msg: &str) -> Option<String> {
    const ESCAPE_LEN: usize = 6;
    const HIGH_START: u32 = 0xD800;
    const LOW_START: u32 = 0xDC00;
    const SURROGATE_END: u32 = 0xE000;

    let read_escape = |bytes: &[u8], at: usize| -> Option<u32> {
        let end = at.checked_add(ESCAPE_LEN)?;
        if end > bytes.len() || bytes[at] != b'\\' || bytes[at + 1] != b'u' {
            return None;
        }
        let hex = &bytes[at + 2..end];
        if !hex.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    };

    let bytes = msg.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] != b'u' {
            i += 2;
            continue;
        }

        let Some(unit) = read_escape(bytes, i) else {
            i += 1;
            continue;
        };

        let is_high = (HIGH_START..LOW_START).contains(&unit);
        let is_low = (LOW_START..SURROGATE_END).contains(&unit);
        let paired = is_high
            && read_escape(bytes, i + ESCAPE_LEN)
                .is_some_and(|next| (LOW_START..SURROGATE_END).contains(&next));

        if paired {
            i += ESCAPE_LEN * 2;
            continue;
        }

        if is_high || is_low {
            let buf = out.get_or_insert_with(String::new);
            buf.push_str(&msg[copied..i]);
            buf.push(char::REPLACEMENT_CHARACTER);
            copied = i + ESCAPE_LEN;
        }
        i += ESCAPE_LEN;
    }

    if let Some(buf) = out.as_mut() {
        buf.push_str(&msg[copied..]);
    }

    out
}

fn extract_command_id(msg: &str) -> Option<u64> {
    serde_json::from_str::<CdpIdEnvelope>(msg)
        .ok()
        .and_then(|envelope| envelope.id.filter(|id| *id > 0))
        .or_else(|| leading_response_id(msg))
}

/// Response envelope for [`CdpClient::send_command_typed_raw`]. Unknown fields,
/// `sessionId` among them, are ignored.
#[derive(Deserialize)]
struct RawCommandResponse<T> {
    result: Option<T>,
    error: Option<CdpError>,
}

/// Read the command id from a CDP response without parsing the message.
///
/// Responses start with `{"id":<number>,`, so the id is available from the
/// first bytes even when the payload is megabytes of JSON. Returns `None` for
/// anything that is not shaped like a response envelope, which sends the
/// message down the normal parsed path.
fn leading_response_id(msg: &str) -> Option<u64> {
    let rest = msg.strip_prefix("{\"id\":")?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 || end > 20 {
        return None;
    }
    if !matches!(rest.as_bytes().get(end), None | Some(b',') | Some(b'}')) {
        return None;
    }
    rest[..end].parse::<u64>().ok().filter(|id| *id > 0)
}

fn take_commands<T>(
    pending: &mut HashMap<u64, PendingCommand<T>>,
    matches: &impl Fn(&CommandRoute) -> bool,
) -> Vec<(u64, PendingCommand<T>)> {
    let ids: Vec<u64> = pending
        .iter()
        .filter(|(_, command)| matches(&command.route))
        .map(|(id, _)| *id)
        .collect();
    ids.into_iter()
        .filter_map(|id| pending.remove(&id).map(|command| (id, command)))
        .collect()
}

fn fail_commands(
    pending: &mut HashMap<u64, PendingCommand<CdpMessage>>,
    raw_pending: &mut HashMap<u64, PendingCommand<String>>,
    message: &str,
    matches: impl Fn(&CommandRoute) -> bool,
) {
    for (id, command) in take_commands(pending, &matches) {
        let _ = command.tx.send(CdpMessage {
            id: Some(id),
            result: None,
            error: Some(CdpError {
                code: None,
                message: message.to_string(),
                data: None,
            }),
            method: None,
            params: None,
            session_id: command.route.session_id,
        });
    }
    for (id, command) in take_commands(raw_pending, &matches) {
        let _ = command
            .tx
            .send(serde_json::json!({ "id": id, "error": { "message": message } }).to_string());
    }
}

async fn release_detached_sessions(
    pending: &PendingMap,
    raw_pending: &RawPendingMap,
    detached: &DetachedSessionSet,
    crashed: &CrashedSessionSet,
    sessions: &[String],
) {
    let mut pending = pending.lock().await;
    let mut raw_pending = raw_pending.lock().await;
    for session_id in sessions {
        detached
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id);
        crashed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&Some(session_id.clone()));
        fail_commands(
            &mut pending,
            &mut raw_pending,
            &session_detached_message(session_id),
            |route| route.session_id.as_deref() == Some(session_id.as_str()),
        );
    }
}

async fn release_crashed_session(
    pending: &PendingMap,
    raw_pending: &RawPendingMap,
    crashed: &CrashedSessionSet,
    session_id: Option<&str>,
) {
    let mut pending = pending.lock().await;
    let mut raw_pending = raw_pending.lock().await;
    crashed
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id.map(str::to_string));
    fail_commands(
        &mut pending,
        &mut raw_pending,
        TARGET_CRASHED_MESSAGE,
        |route| route.needs_renderer && route.session_id.as_deref() == session_id,
    );
}

pub struct CdpClient {
    ws_tx: WsTx,
    socket: Option<socket2::Socket>,
    closed: Arc<AtomicBool>,
    close_complete: AtomicBool,
    close_lock: Mutex<()>,
    cancel_tx: watch::Sender<bool>,
    next_id: AtomicU64,
    pending: PendingMap,
    raw_pending: RawPendingMap,
    event_tx: broadcast::Sender<CdpEvent>,
    raw_tx: broadcast::Sender<RawCdpMessage>,
    /// Payloads of the Pong frames the reader observed, so a caller can prove
    /// the socket still round-trips while a command reply is slow.
    pong_tx: broadcast::Sender<Vec<u8>>,
    reader_handle: Mutex<Option<JoinHandle<()>>>,
    keepalive_handle: Mutex<Option<JoinHandle<()>>>,
    pipe_writer_handle: Mutex<Option<JoinHandle<()>>>,
    private_sessions: PrivateSessions,
    method_taps: MethodTaps,
    detached_sessions: DetachedSessionSet,
    crashed_sessions: CrashedSessionSet,
    /// Gate serializing `Page.captureScreenshot` against other screenshots,
    /// input dispatch, and device-metrics updates while screenshot-mode
    /// recording is active. `None` when no screenshot-mode recording is running.
    screenshot_gate: ScreenshotGateSlot,
}

struct ScreenshotGateState {
    gate: Option<Arc<RwLock<()>>>,
    leases: usize,
}

type ScreenshotGateSlot = Arc<std::sync::Mutex<ScreenshotGateState>>;

/// RAII lease that keeps the client's screenshot gate active for the lifetime
/// of a screenshot-mode recording take.
pub struct ScreenshotGateLease {
    slot: ScreenshotGateSlot,
    gate: Arc<RwLock<()>>,
}

impl Drop for ScreenshotGateLease {
    fn drop(&mut self) {
        let mut state = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        state.leases = state.leases.saturating_sub(1);
        if state.leases > 0 {
            return;
        }
        if !state
            .gate
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.gate))
        {
            return;
        }
        if self.gate.try_write().is_ok() {
            state.gate = None;
            return;
        }
        drop(state);
        let slot = self.slot.clone();
        let gate = self.gate.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _write = gate.clone().write_owned().await;
                let mut state = slot.lock().unwrap_or_else(|e| e.into_inner());
                if state.leases == 0
                    && state
                        .gate
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &gate))
                {
                    state.gate = None;
                }
            });
        }
    }
}

enum ScreenshotGateGuard {
    None,
    Read(#[allow(dead_code)] OwnedRwLockReadGuard<()>),
    Write(InFlightScreenshot),
}

struct InFlightScreenshot {
    guard: Option<OwnedRwLockWriteGuard<()>>,
    pending: PendingMap,
    id: u64,
    rx: Option<oneshot::Receiver<CdpMessage>>,
    settled: bool,
    deadline: tokio::time::Instant,
}

impl Drop for InFlightScreenshot {
    fn drop(&mut self) {
        if self.settled || self.rx.is_none() {
            return;
        }
        let Some(guard) = self.guard.take() else {
            return;
        };
        let Some(rx) = self.rx.take() else {
            return;
        };
        let pending = self.pending.clone();
        let id = self.id;
        let deadline = self.deadline;
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            let _guard = guard;
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if tokio::time::timeout(remaining, rx).await.is_err() {
                pending.lock().await.remove(&id);
            }
        });
    }
}

/// Removes a pending entry if `send_command` is cancelled mid-await (e.g. an
/// outer timeout on the liveness probe), so a command whose response never
/// comes can't leak until the connection closes (#1528). Normal exits disarm
/// it via `done`.
struct PendingGuard {
    pending: PendingMap,
    raw_pending: RawPendingMap,
    id: u64,
    done: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let pending = self.pending.clone();
        let raw_pending = self.raw_pending.clone();
        let id = self.id;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                pending.lock().await.remove(&id);
                raw_pending.lock().await.remove(&id);
            });
        }
    }
}

fn cdp_websocket_connect_error(error: tokio_tungstenite::tungstenite::Error) -> String {
    if let tokio_tungstenite::tungstenite::Error::Http(response) = &error {
        if matches!(response.status().as_u16(), 401 | 403) {
            return format!(
                "CDP authentication failed (HTTP {})",
                response.status().as_u16()
            );
        }
    }
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(current) = cause {
        if let Some(tls) = current.downcast_ref::<rustls::Error>() {
            return format!("CDP TLS error: {tls}");
        }
        if current.is::<tokio_tungstenite::tungstenite::error::TlsError>() {
            return format!("CDP TLS error: {error}");
        }
        cause = current.source();
    }
    format!("CDP WebSocket connect failed: {error}")
}

impl CdpClient {
    pub async fn connect(url: &str) -> Result<Self, String> {
        Self::connect_with_headers(url, None).await
    }

    pub async fn connect_with_headers(
        url: &str,
        headers: Option<Vec<(String, String)>>,
    ) -> Result<Self, String> {
        Self::connect_with_headers_and_tls(url, headers, &crate::tls::TrustOptions::default()).await
    }

    pub async fn connect_with_headers_and_tls(
        url: &str,
        headers: Option<Vec<(String, String)>>,
        trust: &crate::tls::TrustOptions,
    ) -> Result<Self, String> {
        let normalized_url = normalize_websocket_root_path(url);
        let request = crate::native::connect::Endpoint::websocket_request(
            &normalized_url,
            headers.as_deref().unwrap_or_default(),
        )?;

        let ws_config = crate::native::connect::websocket_config();

        let connector = if url::Url::parse(&normalized_url)
            .is_ok_and(|parsed| parsed.scheme().eq_ignore_ascii_case("wss"))
        {
            crate::tls::tungstenite_connector(trust)?
        } else {
            None
        };

        Self::connect_request(request, ws_config, connector).await
    }

    async fn connect_request(
        request: Request<()>,
        ws_config: WebSocketConfig,
        connector: Option<Connector>,
    ) -> Result<Self, String> {
        let ws_stream = super::proxy::connect(request, Some(ws_config), connector)
            .await
            .map_err(|error| match error {
                super::proxy::ConnectError::Routing(message) => {
                    format!("CDP WebSocket connect failed: {message}")
                }
                super::proxy::ConnectError::Handshake(error) => cdp_websocket_connect_error(*error),
            })?;

        Self::from_stream(ws_stream)
    }

    /// Creates a client from an already connected WebSocket.
    pub fn from_stream(
        ws_stream: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) -> Result<Self, String> {
        enable_tcp_keepalive(ws_stream.get_ref());
        let tcp_stream = underlying_tcp_stream(ws_stream.get_ref())
            .ok_or_else(|| "Unsupported CDP stream type".to_string())?;
        let socket = socket2::SockRef::from(tcp_stream)
            .try_clone()
            .map_err(|error| format!("Failed to duplicate CDP socket: {}", error))?;

        let (ws_tx, ws_rx) = ws_stream.split();
        let reader = ws_rx
            .map(|message| message.map_err(|error| error.to_string()))
            .boxed();
        Self::from_reader(
            reader,
            TransportSink::WebSocket(ws_tx),
            Some(socket),
            true,
            None,
        )
    }

    /// Creates a CDP client for the inherited Chromium debugging pipes.
    /// Writes run in a dedicated task so cancelling a caller cannot interrupt
    /// a partially written NUL-delimited frame.
    #[cfg(unix)]
    pub fn from_pipe(stream: tokio::net::UnixStream) -> Result<Self, String> {
        let (reader, writer) = stream.into_split();
        use tokio::io::AsyncWriteExt;

        let (write_tx, mut write_rx) = mpsc::channel::<PipeWrite>(64);
        let (stop_tx, _) = watch::channel(false);
        let mut writer_stop_rx = stop_tx.subscribe();
        let closed = Arc::new(AtomicBool::new(false));
        let writer_closed = closed.clone();
        let writer_stop_tx = stop_tx.clone();
        let writer_handle = tokio::spawn(async move {
            let mut writer = Some(writer);
            loop {
                let message = tokio::select! {
                    changed = writer_stop_rx.changed() => {
                        if changed.is_err() || *writer_stop_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                    message = write_rx.recv() => message,
                };
                let Some(message) = message else {
                    break;
                };
                match message {
                    PipeWrite::Frame(frame, ack) => {
                        let result = match writer.as_mut() {
                            Some(writer) => tokio::select! {
                                changed = writer_stop_rx.changed() => {
                                    let _ = changed;
                                    Err(CONNECTION_CLOSED_ERROR.to_string())
                                }
                                result = writer.write_all(&frame) => {
                                    result.map_err(|error| format!("CDP pipe write failed: {error}"))
                                }
                            },
                            None => Err(CONNECTION_CLOSED_ERROR.to_string()),
                        };
                        let failed = result.is_err();
                        let _ = ack.send(result);
                        if failed {
                            writer_closed.store(true, Ordering::SeqCst);
                            let _ = writer_stop_tx.send(true);
                            break;
                        }
                    }
                    PipeWrite::Close(ack) => {
                        drop(writer.take());
                        let _ = ack.send(());
                        break;
                    }
                }
            }
        });

        let reader_stop_rx = stop_tx.subscribe();
        let reader = futures_util::stream::unfold(
            (reader, Vec::<u8>::with_capacity(64 * 1024), reader_stop_rx),
            |(mut reader, mut buffered, mut reader_stop_rx)| async move {
                tokio::select! {
                    biased;
                    _ = reader_stop_rx.changed() => Some((
                        Err(CONNECTION_CLOSED_ERROR.to_string()),
                        (reader, buffered, reader_stop_rx),
                    )),
                    message = next_pipe_message(&mut reader, &mut buffered) => {
                        message.map(|message| (message, (reader, buffered, reader_stop_rx)))
                    }
                }
            },
        )
        .boxed();

        Self::from_reader(
            reader,
            TransportSink::Pipe {
                writer: write_tx,
                stop: stop_tx,
                closed,
            },
            None,
            false,
            Some(writer_handle),
        )
    }

    fn from_reader(
        mut ws_rx: BoxStream<'static, Result<Message, String>>,
        sink: TransportSink,
        socket: Option<socket2::Socket>,
        websocket: bool,
        pipe_writer_handle: Option<JoinHandle<()>>,
    ) -> Result<Self, String> {
        let closed = match &sink {
            #[cfg(unix)]
            TransportSink::Pipe { closed, .. } => closed.clone(),
            _ => Arc::new(AtomicBool::new(false)),
        };
        let ws_tx = Arc::new(Mutex::new(sink));

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let raw_pending: RawPendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (event_tx, _) = broadcast::channel(4096);
        let (raw_tx, _) = broadcast::channel(4096);
        let (pong_tx, _) = broadcast::channel(16);
        let private_sessions: PrivateSessions = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let method_taps: MethodTaps = Arc::new(std::sync::Mutex::new(Vec::new()));
        let detached_sessions: DetachedSessionSet = Arc::default();
        let crashed_sessions: CrashedSessionSet = Arc::default();
        let screenshot_gate: ScreenshotGateSlot =
            Arc::new(std::sync::Mutex::new(ScreenshotGateState {
                gate: None,
                leases: 0,
            }));

        let pending_clone = pending.clone();
        let raw_pending_clone = raw_pending.clone();
        let event_tx_clone = event_tx.clone();
        let raw_tx_clone = raw_tx.clone();
        let pong_tx_clone = pong_tx.clone();
        let closed_reader = closed.clone();
        let private_clone = private_sessions.clone();
        let taps_clone = method_taps.clone();
        let detached_clone = detached_sessions.clone();
        let crashed_clone = crashed_sessions.clone();

        // Notify used to stop the keepalive task when the reader loop exits.
        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        let reader_cancel_tx = cancel_tx.clone();

        let reader_handle = tokio::spawn(async move {
            let mut parents = SessionParents::default();
            while let Some(msg) = ws_rx.next().await {
                // Accept both Text and Binary frames — remote CDP proxies
                // (e.g. Browserless) may send responses as Binary frames.
                let msg = match msg {
                    Ok(Message::Text(text)) => text,
                    Ok(Message::Binary(data)) => match String::from_utf8(data) {
                        Ok(text) => text,
                        Err(_) => continue,
                    },
                    Ok(Message::Close(frame)) => {
                        if std::env::var("AGENT_BROWSER_DEBUG").is_ok() {
                            let reason = frame
                                .as_ref()
                                .map(|f| format!("code={}, reason={}", f.code, f.reason))
                                .unwrap_or_else(|| "no frame".to_string());
                            let _ =
                                writeln!(std::io::stderr(), "[cdp] WebSocket Close: {}", reason);
                        }
                        break;
                    }
                    Ok(Message::Pong(payload)) => {
                        let _ = pong_tx_clone.send(payload);
                        continue;
                    }
                    Ok(_) => continue,
                    Err(e) => {
                        if std::env::var("AGENT_BROWSER_DEBUG").is_ok() {
                            let _ =
                                writeln!(std::io::stderr(), "[cdp] transport read error: {}", e);
                        }
                        break;
                    }
                };

                // Broadcast raw message for inspect proxy subscribers before typed parse,
                // so messages with negative IDs (used by the inspect proxy) are still delivered.
                if raw_tx_clone.receiver_count() > 0 {
                    let session_id = serde_json::from_str::<serde_json::Value>(&msg)
                        .ok()
                        .and_then(|v| v.get("sessionId")?.as_str().map(String::from));
                    let _ = raw_tx_clone.send(RawCdpMessage {
                        text: msg.clone(),
                        session_id,
                    });
                }

                // Responses registered for raw delivery skip the `Value` parse
                // entirely: the caller deserializes the payload once, straight
                // from this text (large accessibility trees).
                if let Some(id) = leading_response_id(&msg) {
                    let waiter = raw_pending_clone.lock().await.remove(&id);
                    if let Some(waiter) = waiter {
                        let _ = waiter.tx.send(msg);
                        continue;
                    }
                }

                let parsed: CdpMessage = match serde_json::from_str(&msg) {
                    Ok(parsed) => parsed,
                    Err(_) => {
                        let repaired = sanitize_lone_surrogates(&msg);
                        let candidate = repaired.as_deref().unwrap_or(&msg);
                        match serde_json::from_str(candidate) {
                            Ok(parsed) => parsed,
                            Err(error) => {
                                if let Some(id) = extract_command_id(candidate) {
                                    // Hand the unparsable text to a raw waiter
                                    // so it fails fast instead of timing out.
                                    let raw_waiter = raw_pending_clone.lock().await.remove(&id);
                                    if let Some(waiter) = raw_waiter {
                                        let _ = waiter.tx.send(candidate.to_string());
                                        continue;
                                    }
                                    let waiter = pending_clone.lock().await.remove(&id);
                                    if let Some(waiter) = waiter {
                                        let _ = waiter.tx.send(CdpMessage {
                                            id: Some(id),
                                            result: None,
                                            error: Some(CdpError {
                                                code: None,
                                                message: format!(
                                                    "Malformed CDP response: {}",
                                                    error
                                                ),
                                                data: None,
                                            }),
                                            method: None,
                                            params: None,
                                            session_id: None,
                                        });
                                    }
                                }
                                continue;
                            }
                        }
                    }
                };

                if let Some(id) = parsed.id {
                    // Responses from servers that do not lead with the id still
                    // reach a raw waiter, at the cost of the parse above.
                    let raw_waiter = raw_pending_clone.lock().await.remove(&id);
                    if let Some(waiter) = raw_waiter {
                        let _ = waiter.tx.send(msg);
                        continue;
                    }
                    // Response to a command
                    let mut pending = pending_clone.lock().await;
                    if let Some(waiter) = pending.remove(&id) {
                        let _ = waiter.tx.send(parsed);
                    }
                } else if let Some(ref method) = parsed.method {
                    // Event
                    let event = CdpEvent {
                        method: method.clone(),
                        params: parsed.params.clone().unwrap_or(Value::Null),
                        session_id: parsed.session_id.clone(),
                    };
                    // Chrome never answers a command to a detached session.
                    // Settle the session before subscribers see the event, so
                    // a handler reacting to it cannot send into the gap.
                    let target_session = event.params.get("sessionId").and_then(Value::as_str);
                    match (event.method.as_str(), target_session) {
                        ("Target.detachedFromTarget", Some(sid)) => {
                            let gone = parents.take_subtree(sid);
                            release_detached_sessions(
                                &pending_clone,
                                &raw_pending_clone,
                                &detached_clone,
                                &crashed_clone,
                                &gone,
                            )
                            .await;
                        }
                        ("Target.attachedToTarget", Some(sid)) => {
                            if let Some(parent) = &event.session_id {
                                let target_id = event
                                    .params
                                    .get("targetInfo")
                                    .and_then(|info| info.get("targetId"))
                                    .and_then(Value::as_str);
                                parents.insert(sid, parent, target_id);
                            }
                            detached_clone
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(sid);
                            crashed_clone
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&Some(sid.to_string()));
                        }
                        ("Target.targetDestroyed", _) => {
                            if let Some(tid) = event.params.get("targetId").and_then(Value::as_str)
                            {
                                let gone = parents.take_target(tid);
                                if !gone.is_empty() {
                                    release_detached_sessions(
                                        &pending_clone,
                                        &raw_pending_clone,
                                        &detached_clone,
                                        &crashed_clone,
                                        &gone,
                                    )
                                    .await;
                                }
                            }
                        }
                        ("Inspector.targetCrashed", _) => {
                            release_crashed_session(
                                &pending_clone,
                                &raw_pending_clone,
                                &crashed_clone,
                                event.session_id.as_deref(),
                            )
                            .await;
                        }
                        ("Inspector.targetReloadedAfterCrash", _) => {
                            crashed_clone
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&event.session_id);
                        }
                        ("Page.frameNavigated", _) => {
                            let is_main_frame = event
                                .params
                                .get("frame")
                                .and_then(Value::as_object)
                                .is_some_and(|frame| {
                                    frame
                                        .get("parentId")
                                        .and_then(Value::as_str)
                                        .is_none_or(str::is_empty)
                                });
                            if is_main_frame {
                                crashed_clone
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&event.session_id);
                            }
                        }
                        _ => {}
                    }
                    let routed = event.session_id.as_deref().is_some_and(|sid| {
                        let mut routes = private_clone.lock().unwrap_or_else(|e| e.into_inner());
                        match routes.get(sid) {
                            Some(tx) => match tx.try_send(event.clone()) {
                                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => true,
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    routes.remove(sid);
                                    false
                                }
                            },
                            None => false,
                        }
                    });
                    if !routed {
                        let mut taps = taps_clone.lock().unwrap_or_else(|e| e.into_inner());
                        taps.retain(|(methods, tx)| {
                            !tx.is_closed()
                                && (!methods.contains(&event.method.as_str())
                                    || tx.deliver(event.clone()))
                        });
                        drop(taps);
                        let _ = event_tx_clone.send(event);
                    }
                }
            }

            // Reader loop exited (connection closed or error). Drop all pending
            // command senders so callers get an immediate channel-closed error
            // instead of waiting for the 30-second timeout.
            closed_reader.store(true, Ordering::SeqCst);
            // Every tap ends with the reader, so a consumer waiting on one sees
            // the end now instead of waiting out its own deadline.
            taps_clone.lock().unwrap_or_else(|e| e.into_inner()).clear();
            pending_clone.lock().await.clear();
            raw_pending_clone.lock().await.clear();

            // Stop the keepalive task because the connection is gone.
            let _ = reader_cancel_tx.send(true);
        });

        // Spawn a keepalive task that sends WebSocket Ping frames at a regular
        // interval. This prevents intermediate proxies (Envoy, nginx, OpenResty,
        // cloud load balancers) from closing idle WebSocket connections. A failed
        // send means the socket is gone, so it is marked closed here instead of
        // waiting for the reader, which may never see the drop.
        let keepalive_handle = websocket.then(|| {
            let keepalive_tx = ws_tx.clone();
            let closed_keepalive = closed.clone();
            tokio::spawn(async move {
                let interval = std::time::Duration::from_secs(WS_KEEPALIVE_INTERVAL_SECS);
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(interval) => {}
                        _ = cancel_rx.changed() => break,
                    }
                    let mut tx = keepalive_tx.lock().await;
                    if closed_keepalive.load(Ordering::SeqCst) {
                        break;
                    }
                    if tx.ping(Vec::new()).await.is_err() {
                        closed_keepalive.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            })
        });

        Ok(Self {
            ws_tx,
            socket,
            closed,
            close_complete: AtomicBool::new(false),
            close_lock: Mutex::new(()),
            cancel_tx,
            next_id: AtomicU64::new(1),
            pending,
            raw_pending,
            event_tx,
            raw_tx,
            pong_tx,
            reader_handle: Mutex::new(Some(reader_handle)),
            keepalive_handle: Mutex::new(keepalive_handle),
            pipe_writer_handle: Mutex::new(pipe_writer_handle),
            private_sessions,
            method_taps,
            detached_sessions,
            crashed_sessions,
            screenshot_gate,
        })
    }

    /// Enable the screenshot gate for the duration of a screenshot-mode
    /// recording take. Dropping the returned lease disables the gate once no
    /// lease or retained capture remains.
    pub fn enable_screenshot_gate(&self) -> ScreenshotGateLease {
        let mut state = self
            .screenshot_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let gate = state
            .gate
            .get_or_insert_with(|| Arc::new(RwLock::new(())))
            .clone();
        state.leases += 1;
        ScreenshotGateLease {
            slot: self.screenshot_gate.clone(),
            gate,
        }
    }

    async fn acquire_screenshot_gate(&self, method: &str) -> ScreenshotGateGuard {
        let is_write = method == "Page.captureScreenshot";
        let is_read = !is_write
            && (method.starts_with("Input.")
                || method == "Emulation.setDeviceMetricsOverride"
                || method == "Emulation.clearDeviceMetricsOverride");
        if !is_write && !is_read {
            return ScreenshotGateGuard::None;
        }
        let gate = self
            .screenshot_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gate
            .clone();
        let Some(gate) = gate else {
            return ScreenshotGateGuard::None;
        };
        if is_write {
            ScreenshotGateGuard::Write(InFlightScreenshot {
                guard: Some(gate.write_owned().await),
                pending: self.pending.clone(),
                id: 0,
                rx: None,
                settled: false,
                deadline: tokio::time::Instant::now(),
            })
        } else {
            ScreenshotGateGuard::Read(gate.read_owned().await)
        }
    }

    fn ensure_answerable(&self, method: &str, route: &CommandRoute) -> Result<(), String> {
        if let Some(session_id) = route.session_id.as_deref() {
            let detached = self
                .detached_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(session_id);
            if detached {
                return Err(format!(
                    "CDP error ({}): {}",
                    method,
                    session_detached_message(session_id)
                ));
            }
        }
        let crashed = route.needs_renderer
            && self
                .crashed_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&route.session_id);
        if crashed {
            return Err(format!(
                "CDP error ({}): {}",
                method, TARGET_CRASHED_MESSAGE
            ));
        }
        Ok(())
    }

    fn ensure_open(&self) -> Result<(), String> {
        if self.closed.load(Ordering::SeqCst) {
            Err(CONNECTION_CLOSED_ERROR.to_string())
        } else {
            Ok(())
        }
    }

    /// Whether the CDP transport is still open. A slow command reply or a
    /// protocol error does not close it: only an observed EOF/close, a failed
    /// keepalive Ping, or a failed probe Ping does.
    pub fn is_transport_open(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
    }

    /// Proves a WebSocket still round-trips by sending a Ping with a unique
    /// payload and waiting for the matching Pong. A pipe has no heartbeat, so
    /// its observed open state is the available liveness signal.
    ///
    /// A command reply can stall on a wedged renderer while the socket is fine,
    /// and a silently dropped socket leaves `closed` false until the reader
    /// notices. Only a Pong within `timeout` says the transport is alive; a
    /// failed send marks the socket closed. The whole exchange is bounded, so a
    /// socket that stops draining its write buffer cannot hang the caller.
    pub async fn probe_transport_ping(&self, timeout: Duration) -> bool {
        if !self.is_transport_open() {
            return false;
        }
        if self.socket.is_none() {
            // Pipes have no protocol-level heartbeat. An observed EOF marks
            // them closed, so an open pipe is the strongest available probe.
            return true;
        }
        matches!(
            tokio::time::timeout(timeout, self.ping_round_trip()).await,
            Ok(true)
        )
    }

    async fn ping_round_trip(&self) -> bool {
        let payload = self
            .next_id
            .fetch_add(1, Ordering::SeqCst)
            .to_be_bytes()
            .to_vec();
        let mut pongs = self.pong_tx.subscribe();
        {
            let mut ws_tx = self.ws_tx.lock().await;
            if self.closed.load(Ordering::SeqCst) {
                return false;
            }
            if ws_tx.ping(payload.clone()).await.is_err() {
                self.closed.store(true, Ordering::SeqCst);
                return false;
            }
        }
        loop {
            match pongs.recv().await {
                Ok(seen) if seen == payload => return true,
                // Keepalive pongs carry an empty payload and say nothing about
                // this probe.
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return false,
            }
        }
    }

    async fn abort_task(handle: &Mutex<Option<JoinHandle<()>>>) {
        let Some(task) = handle.lock().await.take() else {
            return;
        };
        task.abort();
        let _ = tokio::time::timeout(TRANSPORT_CLOSE_TIMEOUT, task).await;
    }

    pub async fn close(&self) {
        let _close_guard = self.close_lock.lock().await;
        if self.close_complete.load(Ordering::SeqCst) {
            return;
        }
        self.closed.store(true, Ordering::SeqCst);

        let _ = self.cancel_tx.send(true);
        Self::abort_task(&self.keepalive_handle).await;

        let _ = tokio::time::timeout(TRANSPORT_CLOSE_TIMEOUT, async {
            self.ws_tx.lock().await.close().await;
        })
        .await;

        Self::abort_task(&self.pipe_writer_handle).await;

        if let Some(socket) = &self.socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
        Self::abort_task(&self.reader_handle).await;
        // An aborted reader cannot run its own cleanup, so closing ends every tap
        // here too: a consumer waiting on one sees the end, not a full deadline.
        self.method_taps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pending.lock().await.clear();
        self.raw_pending.lock().await.clear();
        self.close_complete.store(true, Ordering::SeqCst);
    }

    pub async fn send_command(
        &self,
        method: &str,
        params: Option<Value>,
        session_id: Option<&str>,
    ) -> Result<Value, String> {
        let route = CommandRoute {
            session_id: session_id.filter(|s| !s.is_empty()).map(|s| s.to_string()),
            needs_renderer: needs_renderer(method),
        };
        self.ensure_answerable(method, &route)?;
        let mut screenshot_guard = self.acquire_screenshot_gate(method).await;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);

        let cmd = CdpCommand {
            id,
            method: method.to_string(),
            params,
            session_id: route.session_id.clone(),
        };

        let json = serde_json::to_string(&cmd)
            .map_err(|e| format!("Failed to serialize CDP command: {}", e))?;

        let (tx, rx) = oneshot::channel();
        let mut command_rx = Some(rx);

        // Cleans up the pending entry if this future is cancelled mid-await (#1528).
        let mut guard = PendingGuard {
            pending: self.pending.clone(),
            raw_pending: self.raw_pending.clone(),
            id,
            done: false,
        };

        {
            let mut ws_tx = self.ws_tx.lock().await;
            self.ensure_open()?;
            let mut pending = self.pending.lock().await;
            if let Err(error) = self.ensure_answerable(method, &route) {
                guard.done = true;
                return Err(error);
            }
            pending.insert(id, PendingCommand { route, tx });
            drop(pending);
            if let ScreenshotGateGuard::Write(flight) = &mut screenshot_guard {
                guard.done = true;
                flight.id = id;
                flight.deadline = tokio::time::Instant::now() + cdp_command_timeout();
                flight.rx = command_rx.take();
                let sent = match &mut *ws_tx {
                    TransportSink::WebSocket(sink) => {
                        if let Err(error) =
                            std::future::poll_fn(|cx| sink.poll_ready_unpin(cx)).await
                        {
                            Err(error.to_string())
                        } else if let Err(error) = sink.start_send_unpin(Message::Text(json)) {
                            Err(error.to_string())
                        } else {
                            std::future::poll_fn(|cx| sink.poll_flush_unpin(cx))
                                .await
                                .map_err(|error| error.to_string())
                        }
                    }
                    #[cfg(unix)]
                    TransportSink::Pipe { .. } => ws_tx.send_text(json).await,
                };
                if let Err(error) = sent {
                    self.pending.lock().await.remove(&id);
                    flight.settled = true;
                    return Err(format!("Failed to send CDP command: {error}"));
                }
            } else if let Err(error) = ws_tx.send_text(json).await {
                self.pending.lock().await.remove(&id);
                guard.done = true;
                return Err(format!("Failed to send CDP command: {error}"));
            }
        }

        let response = if let ScreenshotGateGuard::Write(flight) = &mut screenshot_guard {
            let remaining = flight
                .deadline
                .saturating_duration_since(tokio::time::Instant::now());
            let timed = {
                let waiter = flight.rx.as_mut().expect("screenshot response waiter");
                tokio::time::timeout(remaining, waiter).await
            };
            match timed {
                Ok(Ok(resp)) => {
                    flight.settled = true;
                    resp
                }
                Ok(Err(_)) => {
                    flight.settled = true;
                    return Err("CDP response channel closed".to_string());
                }
                Err(_) => {
                    self.pending.lock().await.remove(&id);
                    flight.settled = true;
                    return Err(format!("CDP command timed out: {method}"));
                }
            }
        } else {
            let rx = command_rx.take().expect("command response waiter");
            match tokio::time::timeout(cdp_command_timeout(), rx).await {
                Ok(Ok(resp)) => {
                    guard.done = true;
                    resp
                }
                Ok(Err(_)) => {
                    guard.done = true;
                    return Err("CDP response channel closed".to_string());
                }
                Err(_) => {
                    guard.done = true;
                    self.pending.lock().await.remove(&id);
                    return Err(format!("CDP command timed out: {}", method));
                }
            }
        };

        if let Some(error) = response.error {
            return Err(format!("CDP error ({}): {}", method, error));
        }

        Ok(response.result.unwrap_or(Value::Null))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.event_tx.subscribe()
    }

    /// Deliver every event whose method is in `methods` to the returned
    /// receiver without loss. The events still reach the broadcast. Dropping
    /// the receiver ends the tap; closed taps are pruned on subsequent events
    /// and subscriptions.
    pub fn subscribe_methods(
        &self,
        methods: &'static [&'static str],
    ) -> mpsc::UnboundedReceiver<CdpEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut taps = self.method_taps.lock().unwrap_or_else(|e| e.into_inner());
        taps.retain(|(_, existing)| !existing.is_closed());
        taps.push((methods, MethodTapSender::Unbounded(tx)));
        rx
    }

    /// Deliver events whose method is in `methods` into a bounded queue.
    /// Once full, newer matching events are dropped instead of growing memory.
    pub fn subscribe_methods_bounded(
        &self,
        methods: &'static [&'static str],
        capacity: usize,
    ) -> mpsc::Receiver<CdpEvent> {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        let mut taps = self.method_taps.lock().unwrap_or_else(|e| e.into_inner());
        taps.retain(|(_, existing)| !existing.is_closed());
        taps.push((methods, MethodTapSender::Bounded(tx, None)));
        rx
    }

    /// [`subscribe_methods_bounded`](Self::subscribe_methods_bounded) plus the
    /// flag that turns `true` when a matching event is dropped because the queue
    /// was full. A consumer that must never claim the stream was complete reads
    /// it; the receiver also ends when the CDP reader exits.
    pub fn subscribe_methods_bounded_with_loss(
        &self,
        methods: &'static [&'static str],
        capacity: usize,
    ) -> (mpsc::Receiver<CdpEvent>, Arc<AtomicBool>) {
        let dropped = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(capacity.max(1));
        let mut taps = self.method_taps.lock().unwrap_or_else(|e| e.into_inner());
        // Check `closed` under the tap mutex so shutdown (`closed.store(true)`
        // followed by `method_taps.lock().clear()`) cannot interleave and leave
        // a sender registered after the reader has exited.
        if self.closed.load(Ordering::SeqCst) {
            return (rx, dropped);
        }
        taps.retain(|(_, existing)| !existing.is_closed());
        taps.push((
            methods,
            MethodTapSender::Bounded(tx, Some(Arc::clone(&dropped))),
        ));
        (rx, dropped)
    }

    /// Deliver every event carrying `session_id` to the returned receiver
    /// instead of the broadcast, so a high-volume session (a screencast) is
    /// neither cloned to every subscriber nor able to overflow their buffers.
    /// Events without a session id are unaffected. Call
    /// [`unsubscribe_session`](Self::unsubscribe_session) when done; a dropped
    /// receiver also ends the route on the next event for that session.
    pub fn subscribe_session(&self, session_id: &str) -> mpsc::Receiver<CdpEvent> {
        let (tx, rx) = mpsc::channel(PRIVATE_SESSION_BUFFER);
        self.private_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string(), tx);
        rx
    }

    pub fn unsubscribe_session(&self, session_id: &str) {
        self.private_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    /// Subscribe to all raw incoming CDP messages (responses + events).
    /// Used by the inspect proxy to forward traffic to the DevTools frontend.
    pub fn subscribe_raw(&self) -> broadcast::Receiver<RawCdpMessage> {
        self.raw_tx.subscribe()
    }

    /// Create a lightweight handle for the inspect WebSocket proxy.
    /// Contains only what's needed to forward messages bidirectionally.
    pub fn inspect_handle(&self) -> InspectProxyHandle {
        InspectProxyHandle {
            ws_tx: self.ws_tx.clone(),
            raw_tx: self.raw_tx.clone(),
            closed: self.closed.clone(),
        }
    }

    pub async fn send_command_typed<P: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        session_id: Option<&str>,
    ) -> Result<R, String> {
        let params_value = serde_json::to_value(params)
            .map_err(|e| format!("Failed to serialize params: {}", e))?;
        let result = self
            .send_command(method, Some(params_value), session_id)
            .await?;
        serde_json::from_value(result)
            .map_err(|e| format!("Failed to deserialize CDP response for {}: {}", method, e))
    }

    pub async fn send_command_no_params(
        &self,
        method: &str,
        session_id: Option<&str>,
    ) -> Result<Value, String> {
        self.send_command(method, None, session_id).await
    }

    /// Send a command and deserialize its `result` straight from the response
    /// text, skipping the intermediate `serde_json::Value`.
    ///
    /// The reader hands the response over unparsed, so the payload is
    /// traversed once instead of twice. Use this for commands whose responses
    /// can be megabytes (the full accessibility tree of a large page).
    pub async fn send_command_typed_raw<P: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        session_id: Option<&str>,
    ) -> Result<R, String> {
        let route = CommandRoute {
            session_id: session_id.filter(|s| !s.is_empty()).map(|s| s.to_string()),
            needs_renderer: needs_renderer(method),
        };
        self.ensure_answerable(method, &route)?;
        let _screenshot_guard = self.acquire_screenshot_gate(method).await;
        let params_value = serde_json::to_value(params)
            .map_err(|e| format!("Failed to serialize params: {}", e))?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let cmd = CdpCommand {
            id,
            method: method.to_string(),
            params: Some(params_value),
            session_id: route.session_id.clone(),
        };
        let json = serde_json::to_string(&cmd)
            .map_err(|e| format!("Failed to serialize CDP command: {}", e))?;

        let (tx, rx) = oneshot::channel();

        // Cleans up the pending entry if this future is cancelled mid-await (#1528).
        let mut guard = PendingGuard {
            pending: self.pending.clone(),
            raw_pending: self.raw_pending.clone(),
            id,
            done: false,
        };

        {
            let mut ws_tx = self.ws_tx.lock().await;
            self.ensure_open()?;
            let mut raw_pending = self.raw_pending.lock().await;
            if let Err(error) = self.ensure_answerable(method, &route) {
                guard.done = true;
                return Err(error);
            }
            raw_pending.insert(id, PendingCommand { route, tx });
            drop(raw_pending);
            if let Err(error) = ws_tx.send_text(json).await {
                self.raw_pending.lock().await.remove(&id);
                guard.done = true;
                return Err(format!("Failed to send CDP command: {}", error));
            }
        }

        let text = match tokio::time::timeout(cdp_command_timeout(), rx).await {
            Ok(Ok(text)) => {
                guard.done = true;
                text
            }
            Ok(Err(_)) => {
                guard.done = true;
                return Err("CDP response channel closed".to_string());
            }
            Err(_) => {
                guard.done = true;
                self.raw_pending.lock().await.remove(&id);
                return Err(format!("CDP command timed out: {}", method));
            }
        };

        let parse = |text: &str| -> Result<RawCommandResponse<R>, String> {
            serde_json::from_str(text)
                .map_err(|e| format!("Failed to deserialize CDP response for {}: {}", method, e))
        };
        // Chrome can emit lone surrogate escapes; repair them the same way the
        // shared reader does and retry once.
        let response = parse(&text).or_else(|error| match sanitize_lone_surrogates(&text) {
            Some(repaired) => parse(&repaired),
            None => Err(error),
        })?;

        if let Some(error) = response.error {
            return Err(format!("CDP error ({}): {}", method, error));
        }
        response.result.ok_or_else(|| {
            format!(
                "Failed to deserialize CDP response for {}: missing result",
                method
            )
        })
    }

    /// Send a CDP command without waiting for its response.
    ///
    /// This is useful for best-effort commands where Chrome may not emit a
    /// response for every target session, but the command still needs to be
    /// written before the caller can continue processing events.
    pub async fn send_command_no_wait(
        &self,
        method: &str,
        params: Option<Value>,
        session_id: Option<&str>,
    ) -> Result<(), String> {
        let _screenshot_guard = self.acquire_screenshot_gate(method).await;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let cmd = CdpCommand {
            id,
            method: method.to_string(),
            params,
            session_id: session_id.filter(|s| !s.is_empty()).map(|s| s.to_string()),
        };

        let json = serde_json::to_string(&cmd)
            .map_err(|e| format!("Failed to serialize CDP command: {}", e))?;

        let mut ws_tx = self.ws_tx.lock().await;
        self.ensure_open()?;
        ws_tx.send_text(json).await
    }

    /// Send raw JSON through the WebSocket without tracking a response.
    /// Used by the inspect proxy to forward DevTools frontend messages.
    pub async fn send_raw(&self, json: String) -> Result<(), String> {
        let mut ws_tx = self.ws_tx.lock().await;
        self.ensure_open()?;
        ws_tx
            .send_text(json)
            .await
            .map_err(|error| format!("Failed to send raw CDP message: {error}"))
    }

    /// Test-only: count of in-flight commands still awaiting a response, so a
    /// test can assert a cancelled command left no orphaned entry (#1528).
    #[cfg(test)]
    pub(crate) async fn pending_len(&self) -> usize {
        self.pending.lock().await.len()
    }

    /// Test-only: count of in-flight raw commands still awaiting a response,
    /// so a test can assert close, reader EOF and cancellation released them.
    #[cfg(test)]
    pub(crate) async fn raw_pending_len(&self) -> usize {
        self.raw_pending.lock().await.len()
    }

    #[cfg(test)]
    pub(crate) fn is_screenshot_gate_active(&self) -> bool {
        self.screenshot_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gate
            .is_some()
    }
}

/// Lightweight handle for the inspect WebSocket proxy, holding only
/// the cloneable parts of CdpClient needed for bidirectional message forwarding.
pub struct InspectProxyHandle {
    ws_tx: WsTx,
    raw_tx: broadcast::Sender<RawCdpMessage>,
    closed: Arc<AtomicBool>,
}

impl InspectProxyHandle {
    pub async fn send_raw(&self, json: String) -> Result<(), String> {
        let mut ws_tx = self.ws_tx.lock().await;
        if self.closed.load(Ordering::SeqCst) {
            return Err(CONNECTION_CLOSED_ERROR.to_string());
        }
        ws_tx
            .send_text(json)
            .await
            .map_err(|error| format!("Failed to send raw CDP message: {error}"))
    }

    pub fn subscribe_raw(&self) -> broadcast::Receiver<RawCdpMessage> {
        self.raw_tx.subscribe()
    }
}

/// Enable TCP SO_KEEPALIVE on the underlying socket of a WebSocket connection.
/// This is best-effort: failures are silently ignored since the WebSocket-level
/// Ping keepalive provides the primary connection liveness mechanism.
fn enable_tcp_keepalive(stream: &tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>) {
    let Some(tcp_stream) = underlying_tcp_stream(stream) else {
        return;
    };

    // SockRef borrows the fd without taking ownership.
    let sock = socket2::SockRef::from(tcp_stream);
    let keepalive = socket2::TcpKeepalive::new().with_time(std::time::Duration::from_secs(30));

    // with_interval sets TCP_KEEPINTVL — the time between probes after the
    // first keepalive probe goes unanswered. Available on most platforms
    // (Linux, macOS, Windows, FreeBSD, etc.) but not OpenBSD or Haiku.
    #[cfg(not(any(target_os = "openbsd", target_os = "haiku")))]
    let keepalive = keepalive.with_interval(std::time::Duration::from_secs(10));

    let _ = sock.set_tcp_keepalive(&keepalive);
}

fn underlying_tcp_stream(
    stream: &tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
) -> Option<&tokio::net::TcpStream> {
    match stream {
        tokio_tungstenite::MaybeTlsStream::Plain(stream) => Some(stream),
        tokio_tungstenite::MaybeTlsStream::Rustls(stream) => Some(stream.get_ref().0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use serde_json::json;
    use std::io::Read;
    use std::net::TcpListener as StdTcpListener;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    const TEST_CERT_DER: &str = "MIIBPDCB46ADAgECAgkA9xwXmIhbzQIwCgYIKoZIzj0EAwIwFDESMBAGA1UEAwwJbG9jYWxob3N0MB4XDTI2MDgzMDA1NTU0NFoXDTM2MDgyNzA1NTU0NFowFDESMBAGA1UEAwwJbG9jYWxob3N0MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEQdmPO0sXXFRmVn7+8MViXGom2rYy8aV3Oc0pNZhUmFGaPl4MRFzc1G0yaV/WRBPF/BUh2LGsXCvUsn7NqaYkFaMeMBwwGgYDVR0RBBMwEYIJbG9jYWxob3N0hwR/AAABMAoGCCqGSM49BAMCA0gAMEUCIQC32oureGNAupABEmonQPAQBD7OdJjXmUxoVQNr0UB+6AIgb23GMwxTjwHyLG4tZcJST7r3cCW8K/Y+1h618j2f+Uw=";
    const TEST_KEY_DER: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgIVZST8Vhc5f3OW+4kF78f8o1nQCRwjW/Yo8CXQ35Y9uhRANCAARB2Y87SxdcVGZWfv7wxWJcaibatjLxpXc5zSk1mFSYUZo+XgxEXNzUbTJpX9ZEE8X8FSHYsaxcK9Syfs2ppiQV";

    #[test]
    fn repairs_only_unpaired_surrogate_escapes() {
        let msg = r#"{"id":1,"result":{"high":"\ud800","low":"\udfff","pair":"\ud83d\ude00","escaped":"\\ud800","text":"café 中文"}}"#;
        let repaired = sanitize_lone_surrogates(msg).expect("lone surrogates should be repaired");
        let parsed: CdpMessage = serde_json::from_str(&repaired).expect("repaired message");
        let result = parsed.result.expect("result");

        assert_eq!(result["high"], "\u{fffd}");
        assert_eq!(result["low"], "\u{fffd}");
        assert_eq!(result["pair"], "😀");
        assert_eq!(result["escaped"], r"\ud800");
        assert_eq!(result["text"], "café 中文");
    }

    #[test]
    fn extracts_only_positive_top_level_command_ids() {
        assert_eq!(
            extract_command_id(r#"{"id":7,"result":{"value":"\ud800"}}"#),
            Some(7)
        );
        assert_eq!(
            extract_command_id(r#"{"result":{"id":42,"value":"\ud800"}}"#),
            None
        );
        assert_eq!(
            extract_command_id(r#"{"id":-1,"result":{"value":"\ud800"}}"#),
            None
        );
        assert_eq!(
            extract_command_id(r#"{"method":"Fetch.requestPaused","params":{"value":"\ud800"}}"#),
            None
        );
        assert_eq!(extract_command_id(r#"{"id":0,"result":{}}"#), None);
    }

    #[test]
    fn reads_response_ids_without_parsing_the_payload() {
        assert_eq!(
            leading_response_id(r#"{"id":42,"result":{"nodes":[]}}"#),
            Some(42)
        );
        assert_eq!(
            leading_response_id(r#"{"id":42,"result":{"nodes":[]},"sessionId":"s1"}"#),
            Some(42)
        );
        assert_eq!(leading_response_id(r#"{"id":42}"#), Some(42));
        assert_eq!(leading_response_id(r#"{"result":{"id":42}}"#), None);
        assert_eq!(
            leading_response_id(r#"{"method":"Page.loadEventFired","params":{}}"#),
            None
        );
        assert_eq!(leading_response_id(r#"{"id":0,"result":{}}"#), None);
        assert_eq!(leading_response_id(r#"{"id":-1,"result":{}}"#), None);
        assert_eq!(leading_response_id(r#"{"id":"42","result":{}}"#), None);
        assert_eq!(leading_response_id(""), None);
        assert_eq!(
            leading_response_id(r#"{"id":12345678901234567890123,"result":{}}"#),
            None
        );
    }

    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct RawNodes {
        nodes: Vec<u32>,
    }

    #[tokio::test]
    async fn raw_command_parses_leading_id_responses_and_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = ws.next().await {
                let Ok(text) = message.to_text() else {
                    continue;
                };
                let request: Value = serde_json::from_str(text).unwrap();
                let id = request["id"].as_u64().unwrap();
                let reply = match request["method"].as_str().unwrap() {
                    "Raw.Ok" => format!(r#"{{"id":{id},"result":{{"nodes":[1,2,3]}}}}"#),
                    "Raw.Error" => {
                        format!(r#"{{"id":{id},"error":{{"code":-32000,"message":"boom"}}}}"#)
                    }
                    // A proxy that puts sessionId first still reaches the waiter.
                    "Raw.LateId" => {
                        format!(r#"{{"sessionId":"s1","id":{id},"result":{{"nodes":[4]}}}}"#)
                    }
                    "Raw.Repaired" => {
                        format!(r#"{{"id":{id},"result":{{"nodes":[5],"name":"\ud800"}}}}"#)
                    }
                    _ => format!(r#"{{"id":{id},"result":{{}}}}"#),
                };
                ws.send(Message::Text(reply)).await.unwrap();
            }
        });

        let client = CdpClient::connect(&url).await.unwrap();

        let ok: RawNodes = client
            .send_command_typed_raw("Raw.Ok", &json!({}), None)
            .await
            .unwrap();
        assert_eq!(
            ok,
            RawNodes {
                nodes: vec![1, 2, 3]
            }
        );

        let error = client
            .send_command_typed_raw::<_, RawNodes>("Raw.Error", &json!({}), None)
            .await
            .unwrap_err();
        assert!(error.contains("boom"), "unexpected error: {error}");

        let late: RawNodes = client
            .send_command_typed_raw("Raw.LateId", &json!({}), None)
            .await
            .unwrap();
        assert_eq!(late, RawNodes { nodes: vec![4] });

        // A raw waiter whose payload needs surrogate repair still deserializes.
        let repaired: RawNodes = client
            .send_command_typed_raw("Raw.Repaired", &json!({}), None)
            .await
            .unwrap();
        assert_eq!(repaired, RawNodes { nodes: vec![5] });

        client.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn repairs_response_and_event_then_processes_next_command() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

            let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let first_id = serde_json::from_str::<Value>(&first).unwrap()["id"]
                .as_u64()
                .unwrap();
            ws.send(Message::Text(format!(
                r#"{{"id":{first_id},"result":{{"value":"\ud800"}}}}"#
            )))
            .await
            .unwrap();
            ws.send(Message::Text(
                r#"{"method":"Fetch.requestPaused","params":{"requestId":"r1","request":{"url":"https://example.test/\udfff"}},"sessionId":"s1"}"#.to_string(),
            ))
            .await
            .unwrap();

            let second = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let second_id = serde_json::from_str::<Value>(&second).unwrap()["id"]
                .as_u64()
                .unwrap();
            ws.send(Message::Text(
                json!({"id": second_id, "result": {"value": "ok"}}).to_string(),
            ))
            .await
            .unwrap();
        });

        let client = CdpClient::connect(&url).await.unwrap();
        let mut events = client.subscribe();

        let first = tokio::time::timeout(
            Duration::from_secs(1),
            client.send_command_no_params("Accessibility.getFullAXTree", None),
        )
        .await
        .expect("surrogate response should complete")
        .unwrap();
        assert_eq!(first["value"], "\u{fffd}");

        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("surrogate event should arrive")
            .unwrap();
        assert_eq!(event.method, "Fetch.requestPaused");
        assert_eq!(
            event.params["request"]["url"],
            "https://example.test/\u{fffd}"
        );

        let second = client
            .send_command_no_params("Browser.getVersion", None)
            .await
            .unwrap();
        assert_eq!(second["value"], "ok");

        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn malformed_response_fails_only_its_top_level_pending_command() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

            let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let first_id = serde_json::from_str::<Value>(&first).unwrap()["id"]
                .as_u64()
                .unwrap();
            ws.send(Message::Text(format!(
                r#"{{"id":{first_id},"result":{{"value":"\ud800"}},"method":42}}"#
            )))
            .await
            .unwrap();

            let second = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let second_id = serde_json::from_str::<Value>(&second).unwrap()["id"]
                .as_u64()
                .unwrap();
            ws.send(Message::Text(format!(
                r#"{{"result":{{"id":{second_id},"value":"\ud800"}},"method":42}}"#
            )))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"id": second_id, "result": {"value": "still-open"}}).to_string(),
            ))
            .await
            .unwrap();
        });

        let client = CdpClient::connect(&url).await.unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(1),
            client.send_command_no_params("Broken.response", None),
        )
        .await
        .expect("malformed response should not time out")
        .unwrap_err();
        assert!(error.contains("Malformed CDP response"), "{error}");

        let result = client
            .send_command_no_params("Browser.getVersion", None)
            .await
            .unwrap();
        assert_eq!(result["value"], "still-open");

        client.close().await;
        server.await.unwrap();
    }

    /// A command pending on a session that detaches fails at once (#1991),
    /// for both response paths, while another session's command still gets
    /// its answer.
    #[tokio::test]
    async fn detach_fails_only_that_sessions_pending_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut commands = Vec::new();
            for _ in 0..3 {
                let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
                commands.push(serde_json::from_str::<Value>(&text).unwrap());
            }
            // Chrome detaches the frame session and never answers its
            // commands.
            ws.send(Message::Text(
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": { "sessionId": "S-FRAME", "targetId": "F" },
                    "sessionId": "S-PAGE"
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let page = commands
                .iter()
                .find(|command| command["sessionId"] == "S-PAGE")
                .unwrap();
            ws.send(Message::Text(
                json!({"id": page["id"], "result": {"value": "page"}}).to_string(),
            ))
            .await
            .unwrap();
            while ws.next().await.is_some() {}
        });

        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let frame = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .send_command_no_params("Page.enable", Some("S-FRAME"))
                    .await
            })
        };
        let frame_raw = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .send_command_typed_raw::<_, RawNodes>(
                        "Accessibility.getFullAXTree",
                        &json!({}),
                        Some("S-FRAME"),
                    )
                    .await
            })
        };
        let page = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .send_command_no_params("Runtime.evaluate", Some("S-PAGE"))
                    .await
            })
        };

        let wait = Duration::from_secs(2);
        let error = tokio::time::timeout(wait, frame)
            .await
            .expect("a detached session's command should fail at once")
            .unwrap()
            .unwrap_err();
        assert_eq!(
            error,
            "CDP error (Page.enable): Target closed: CDP session S-FRAME detached"
        );
        assert!(is_session_detached_error(&error));
        let raw_error = tokio::time::timeout(wait, frame_raw)
            .await
            .expect("a detached session's raw command should fail at once")
            .unwrap()
            .unwrap_err();
        assert!(is_session_detached_error(&raw_error), "{raw_error}");
        let result = tokio::time::timeout(wait, page)
            .await
            .expect("the page session's command should still be answered")
            .unwrap()
            .unwrap();
        assert_eq!(result["value"], "page");
        assert_eq!(client.pending_len().await, 0);
        assert_eq!(client.raw_pending_len().await, 0);

        client.close().await;
        server.await.unwrap();
    }

    /// A command to a session whose detach was already read fails without
    /// being sent, since Chrome would never answer it. A session id that is
    /// attached again accepts commands again.
    #[tokio::test]
    async fn command_to_an_already_detached_session_fails_at_send_time() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (reattach_tx, reattach_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Text(
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": { "sessionId": "S-GONE", "targetId": "F" }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            reattach_rx.await.unwrap();
            ws.send(Message::Text(
                json!({
                    "method": "Target.attachedToTarget",
                    "params": {
                        "sessionId": "S-GONE",
                        "targetInfo": { "targetId": "F", "type": "iframe" },
                        "waitingForDebugger": true
                    }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            // The first command to reach the socket must be the one sent
            // after the reattach.
            let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let command: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(command["method"], "Runtime.enable");
            assert_eq!(command["sessionId"], "S-GONE");
            ws.send(Message::Text(
                json!({"id": command["id"], "result": {}}).to_string(),
            ))
            .await
            .unwrap();
            while ws.next().await.is_some() {}
        });

        let client = CdpClient::connect(&url).await.unwrap();
        let mut events = client.subscribe();
        let detach = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(detach.method, "Target.detachedFromTarget");

        let error = tokio::time::timeout(
            Duration::from_secs(1),
            client.send_command_no_params("Page.enable", Some("S-GONE")),
        )
        .await
        .expect("a command to a detached session should not wait")
        .unwrap_err();
        assert_eq!(
            error,
            "CDP error (Page.enable): Target closed: CDP session S-GONE detached"
        );
        let raw_error = tokio::time::timeout(
            Duration::from_secs(1),
            client.send_command_typed_raw::<_, RawNodes>(
                "Accessibility.getFullAXTree",
                &json!({}),
                Some("S-GONE"),
            ),
        )
        .await
        .expect("a raw command to a detached session should not wait")
        .unwrap_err();
        assert!(is_session_detached_error(&raw_error), "{raw_error}");
        assert_eq!(client.pending_len().await, 0);
        assert_eq!(client.raw_pending_len().await, 0);

        reattach_tx.send(()).unwrap();
        let attach = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(attach.method, "Target.attachedToTarget");
        tokio::time::timeout(
            Duration::from_secs(2),
            client.send_command_no_params("Runtime.enable", Some("S-GONE")),
        )
        .await
        .expect("a reattached session should be answered")
        .unwrap();

        client.close().await;
        server.await.unwrap();
    }

    fn attached_event(session_id: &str, parent: &str, target_id: &str) -> Message {
        Message::Text(
            json!({
                "method": "Target.attachedToTarget",
                "params": {
                    "sessionId": session_id,
                    "targetInfo": { "targetId": target_id, "type": "iframe" },
                    "waitingForDebugger": false
                },
                "sessionId": parent
            })
            .to_string(),
        )
    }

    #[tokio::test]
    async fn detach_fails_pending_commands_of_the_sessions_under_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for (session_id, parent, target_id) in [
                ("S-FRAME", "S-PAGE", "T-FRAME"),
                ("S-NESTED", "S-FRAME", "T-NESTED"),
                ("S-DEEP", "S-NESTED", "T-DEEP"),
                ("S-SIBLING", "S-PAGE", "T-SIBLING"),
            ] {
                ws.send(attached_event(session_id, parent, target_id))
                    .await
                    .unwrap();
            }
            let mut commands = Vec::new();
            for _ in 0..3 {
                let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
                commands.push(serde_json::from_str::<Value>(&text).unwrap());
            }
            ws.send(Message::Text(
                json!({
                    "method": "Target.detachedFromTarget",
                    "params": { "sessionId": "S-FRAME", "targetId": "T-FRAME" },
                    "sessionId": "S-PAGE"
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let sibling = commands
                .iter()
                .find(|command| command["sessionId"] == "S-SIBLING")
                .unwrap();
            ws.send(Message::Text(
                json!({"id": sibling["id"], "result": {"value": "sibling"}}).to_string(),
            ))
            .await
            .unwrap();
            while ws.next().await.is_some() {}
        });

        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let send = |session_id: &'static str| {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .send_command_no_params("Runtime.evaluate", Some(session_id))
                    .await
            })
        };
        let (nested, deep, sibling) = (send("S-NESTED"), send("S-DEEP"), send("S-SIBLING"));

        let wait = Duration::from_secs(2);
        for (session_id, command) in [("S-NESTED", nested), ("S-DEEP", deep)] {
            let error = tokio::time::timeout(wait, command)
                .await
                .expect("a command under a detached session should fail at once")
                .unwrap()
                .unwrap_err();
            assert_eq!(
                error,
                format!(
                    "CDP error (Runtime.evaluate): Target closed: CDP session {session_id} detached"
                )
            );
            assert!(is_session_detached_error(&error));
        }
        let result = tokio::time::timeout(wait, sibling)
            .await
            .expect("a session beside the detached one should still be answered")
            .unwrap()
            .unwrap();
        assert_eq!(result["value"], "sibling");

        let error = tokio::time::timeout(
            wait,
            client.send_command_no_params("Page.enable", Some("S-NESTED")),
        )
        .await
        .expect("a later command under a detached session should not wait")
        .unwrap_err();
        assert!(is_session_detached_error(&error), "{error}");
        assert_eq!(client.pending_len().await, 0);

        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn crash_fails_renderer_commands_until_the_page_is_loaded_again() {
        for session_id in [Some("S-PAGE"), None] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());

            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let event = |method: &str| {
                    let mut event = json!({ "method": method, "params": {} });
                    if let Some(session_id) = session_id {
                        event["sessionId"] = json!(session_id);
                    }
                    Message::Text(event.to_string())
                };
                let mut reload = None;
                for _ in 0..4 {
                    let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
                    let command = serde_json::from_str::<Value>(&text).unwrap();
                    if command["method"] == "Page.reload" {
                        reload = Some(command["id"].clone());
                    }
                }
                ws.send(event("Inspector.targetCrashed")).await.unwrap();
                ws.send(Message::Text(
                    json!({"id": reload.unwrap(), "result": {}}).to_string(),
                ))
                .await
                .unwrap();
                let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
                let command = serde_json::from_str::<Value>(&text).unwrap();
                assert_eq!(command["method"], "Page.navigate");
                ws.send(event("Inspector.targetReloadedAfterCrash"))
                    .await
                    .unwrap();
                ws.send(Message::Text(
                    json!({"id": command["id"], "result": {"frameId": "F"}}).to_string(),
                ))
                .await
                .unwrap();
                let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
                let command = serde_json::from_str::<Value>(&text).unwrap();
                assert_eq!(command["method"], "Runtime.evaluate");
                ws.send(Message::Text(
                    json!({"id": command["id"], "result": {"value": "back"}}).to_string(),
                ))
                .await
                .unwrap();
                while ws.next().await.is_some() {}
            });

            let client = Arc::new(CdpClient::connect(&url).await.unwrap());
            let send = |method: &'static str, session_id: Option<&'static str>| {
                let client = client.clone();
                tokio::spawn(async move { client.send_command_no_params(method, session_id).await })
            };
            let evaluate = send("Runtime.evaluate", session_id);
            let reload = send("Page.reload", session_id);
            let other = send("Runtime.evaluate", Some("S-OTHER"));
            let raw = {
                let client = client.clone();
                tokio::spawn(async move {
                    client
                        .send_command_typed_raw::<_, RawNodes>(
                            "Accessibility.getFullAXTree",
                            &json!({}),
                            session_id,
                        )
                        .await
                })
            };

            let wait = Duration::from_secs(2);
            let error = tokio::time::timeout(wait, evaluate)
                .await
                .expect("a crashed page's command should fail at once")
                .unwrap()
                .unwrap_err();
            assert_eq!(
                error,
                format!("CDP error (Runtime.evaluate): {TARGET_CRASHED_MESSAGE}")
            );
            assert!(is_target_crashed_error(&error));
            assert!(!is_session_detached_error(&error));
            let raw_error = tokio::time::timeout(wait, raw)
                .await
                .expect("a crashed page's raw command should fail at once")
                .unwrap()
                .unwrap_err();
            assert!(is_target_crashed_error(&raw_error), "{raw_error}");
            tokio::time::timeout(wait, reload)
                .await
                .expect("the reload of a crashed page should be answered")
                .unwrap()
                .unwrap();
            assert!(!other.is_finished(), "another page's command still waits");

            let later = tokio::time::timeout(
                wait,
                client.send_command_no_params("Page.getFrameTree", session_id),
            )
            .await
            .expect("a later command to a crashed page should not wait")
            .unwrap_err();
            assert!(is_target_crashed_error(&later), "{later}");
            let later_raw = tokio::time::timeout(
                wait,
                client.send_command_typed_raw::<_, RawNodes>(
                    "Accessibility.getFullAXTree",
                    &json!({}),
                    session_id,
                ),
            )
            .await
            .expect("a later raw command to a crashed page should not wait")
            .unwrap_err();
            assert!(is_target_crashed_error(&later_raw), "{later_raw}");

            let navigated = tokio::time::timeout(
                wait,
                client.send_command_no_params("Page.navigate", session_id),
            )
            .await
            .expect("a navigation of a crashed page should be answered")
            .unwrap();
            assert_eq!(navigated["frameId"], "F");
            let back = tokio::time::timeout(
                wait,
                client.send_command_no_params("Runtime.evaluate", session_id),
            )
            .await
            .expect("a page loaded again should answer")
            .unwrap();
            assert_eq!(back["value"], "back");

            other.abort();
            client.close().await;
            server.await.unwrap();
        }
    }

    #[test]
    fn session_parents_subtree_and_cleanup_on_detach_and_destroy() {
        let mut parents = SessionParents::default();
        parents.insert("frame", "page", Some("T-FRAME"));
        parents.insert("nested", "frame", Some("T-NESTED"));
        parents.insert("deep", "nested", Some("T-DEEP"));
        parents.insert("worker", "page", Some("T-WORKER"));
        parents.insert("worker-child", "worker", Some("T-WORKER-CHILD"));

        assert_eq!(parents.take_subtree("frame"), ["frame", "nested", "deep"]);
        assert_eq!(parents.entries.len(), 2);
        assert_eq!(parents.order.len(), 2);
        assert_eq!(parents.take_subtree("unknown"), ["unknown"]);

        assert_eq!(parents.take_target("T-WORKER"), ["worker", "worker-child"]);
        assert!(parents.entries.is_empty());
        assert!(parents.order.is_empty());
    }

    #[test]
    fn session_parents_evicts_oldest_past_the_limit() {
        let mut parents = SessionParents::default();
        for index in 0..=SESSION_PARENT_LIMIT {
            parents.insert(&format!("S-{index}"), "S-PAGE", Some(&format!("T-{index}")));
        }
        parents.insert("S-1", "S-PAGE", Some("T-1"));
        assert!(!parents.entries.contains_key("S-0"));
        assert!(parents.entries.contains_key("S-1"));
        assert!(parents
            .entries
            .contains_key(&format!("S-{SESSION_PARENT_LIMIT}")));
        assert_eq!(parents.entries.len(), SESSION_PARENT_LIMIT);
        assert_eq!(parents.order.len(), SESSION_PARENT_LIMIT);

        assert_eq!(parents.take_subtree("S-1"), ["S-1"]);
        assert_eq!(parents.entries.len(), SESSION_PARENT_LIMIT - 1);
        assert_eq!(parents.order.len(), SESSION_PARENT_LIMIT - 1);
    }

    #[test]
    fn needs_renderer_allowlist() {
        for method in [
            "Browser.close",
            "Browser.getVersion",
            "Fetch.enable",
            "Fetch.disable",
            "IO.read",
            "IO.close",
            "Security.setIgnoreCertificateErrors",
            "Storage.getCookies",
            "Target.closeTarget",
            "Target.activateTarget",
            "Tracing.start",
            "Tracing.end",
            "Page.bringToFront",
            "Page.getNavigationHistory",
            "Page.handleJavaScriptDialog",
            "Page.navigate",
            "Page.navigateToHistoryEntry",
            "Page.reload",
            "Page.screencastFrameAck",
            "Page.setWebLifecycleState",
            "Page.startScreencast",
            "Page.stopScreencast",
            "Network.clearBrowserCookies",
            "Network.getAllCookies",
            "Network.getCookies",
            "Network.setCookies",
            "Emulation.setDeviceMetricsOverride",
            "Emulation.setGeolocationOverride",
        ] {
            assert!(!needs_renderer(method), "{method}");
        }
        for method in [
            "Runtime.evaluate",
            "Page.captureScreenshot",
            "Page.getFrameTree",
            "Accessibility.getFullAXTree",
            "DOM.getDocument",
            "Input.dispatchMouseEvent",
            "Network.enable",
            "Emulation.setTimezoneOverride",
            "malformed",
        ] {
            assert!(needs_renderer(method), "{method}");
        }
    }

    #[test]
    fn page_controlled_text_is_not_a_crash() {
        for error in [
            TARGET_CRASHED_MESSAGE.to_string(),
            format!("Evaluation error: {TARGET_CRASHED_MESSAGE}"),
            format!("CDP error (Runtime.evaluate): Error: {TARGET_CRASHED_MESSAGE}"),
            format!("CDP error (Runtime.evaluate): {TARGET_CRASHED_MESSAGE}: x"),
            format!("CDP error (Error: x): {TARGET_CRASHED_MESSAGE}"),
        ] {
            assert!(!is_target_crashed_error(&error), "{error}");
        }
    }

    #[tokio::test]
    async fn target_destroyed_fails_subtree_commands_and_clears_crash_entries() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for (session_id, parent, target_id) in [
                ("S-FRAME", "S-PAGE", "T-FRAME"),
                ("S-NESTED", "S-FRAME", "T-NESTED"),
                ("S-SIBLING", "S-PAGE", "T-SIBLING"),
            ] {
                ws.send(attached_event(session_id, parent, target_id))
                    .await
                    .unwrap();
            }
            ws.send(Message::Text(
                json!({
                    "method": "Inspector.targetCrashed",
                    "params": {},
                    "sessionId": "S-FRAME"
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let mut commands = Vec::new();
            for _ in 0..2 {
                let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
                commands.push(serde_json::from_str::<Value>(&text).unwrap());
            }
            ws.send(Message::Text(
                json!({
                    "method": "Target.targetDestroyed",
                    "params": { "targetId": "T-FRAME" }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let sibling = commands
                .iter()
                .find(|command| command["sessionId"] == "S-SIBLING")
                .unwrap();
            ws.send(Message::Text(
                json!({"id": sibling["id"], "result": {"value": "sibling"}}).to_string(),
            ))
            .await
            .unwrap();
            while ws.next().await.is_some() {}
        });

        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let mut events = client.subscribe();
        let wait = Duration::from_secs(2);
        loop {
            let ev = tokio::time::timeout(wait, events.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.method == "Inspector.targetCrashed" {
                break;
            }
        }
        assert!(client
            .crashed_sessions
            .lock()
            .unwrap()
            .contains(&Some("S-FRAME".to_string())));

        let send = |session_id: &'static str| {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .send_command_no_params("Runtime.evaluate", Some(session_id))
                    .await
            })
        };
        let (nested, sibling) = (send("S-NESTED"), send("S-SIBLING"));

        let error = tokio::time::timeout(wait, nested)
            .await
            .expect("a command under a destroyed target should fail at once")
            .unwrap()
            .unwrap_err();
        assert_eq!(
            error,
            "CDP error (Runtime.evaluate): Target closed: CDP session S-NESTED detached"
        );
        assert!(is_session_detached_error(&error));

        let result = tokio::time::timeout(wait, sibling)
            .await
            .expect("a sibling session should still be answered")
            .unwrap()
            .unwrap();
        assert_eq!(result["value"], "sibling");

        assert!(
            !client
                .crashed_sessions
                .lock()
                .unwrap()
                .contains(&Some("S-FRAME".to_string())),
            "crash entry for destroyed target must be cleared"
        );

        let later = tokio::time::timeout(
            wait,
            client.send_command_no_params("Page.enable", Some("S-NESTED")),
        )
        .await
        .expect("a later command under a destroyed target should not wait")
        .unwrap_err();
        assert!(is_session_detached_error(&later), "{later}");

        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn main_frame_navigation_clears_crash_state_but_subframe_does_not() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (send_main_tx, send_main_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Text(
                json!({
                    "method": "Inspector.targetCrashed",
                    "params": {},
                    "sessionId": "S-PAGE"
                })
                .to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "method": "Page.frameNavigated",
                    "params": {
                        "frame": {
                            "id": "F-CHILD",
                            "parentId": "F-MAIN",
                            "url": "https://sub.test/"
                        }
                    },
                    "sessionId": "S-PAGE"
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let _ = send_main_rx.await;
            ws.send(Message::Text(
                json!({
                    "method": "Page.frameNavigated",
                    "params": {
                        "frame": {
                            "id": "F-MAIN",
                            "url": "https://main.test/"
                        }
                    },
                    "sessionId": "S-PAGE"
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let text = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let command = serde_json::from_str::<Value>(&text).unwrap();
            assert_eq!(command["method"], "Runtime.evaluate");
            ws.send(Message::Text(
                json!({"id": command["id"], "result": {"value": "recovered"}}).to_string(),
            ))
            .await
            .unwrap();
            while ws.next().await.is_some() {}
        });

        let client = CdpClient::connect(&url).await.unwrap();
        let mut events = client.subscribe();
        let wait = Duration::from_secs(2);
        loop {
            let ev = tokio::time::timeout(wait, events.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.method == "Page.frameNavigated" {
                break;
            }
        }

        let after_subframe = tokio::time::timeout(
            wait,
            client.send_command_no_params("Runtime.evaluate", Some("S-PAGE")),
        )
        .await
        .expect("subframe navigation must not clear crash state")
        .unwrap_err();
        assert!(is_target_crashed_error(&after_subframe), "{after_subframe}");

        send_main_tx.send(()).unwrap();
        loop {
            let ev = tokio::time::timeout(wait, events.recv())
                .await
                .unwrap()
                .unwrap();
            if ev.method == "Page.frameNavigated" {
                break;
            }
        }

        let recovered = tokio::time::timeout(
            wait,
            client.send_command_no_params("Runtime.evaluate", Some("S-PAGE")),
        )
        .await
        .expect("main-frame navigation should allow commands again")
        .expect("main-frame navigation should clear crash state");
        assert_eq!(recovered["value"], "recovered");

        client.close().await;
        server.await.unwrap();
    }

    #[test]
    fn detached_sessions_forget_the_oldest_past_the_limit() {
        let mut detached = DetachedSessions::default();
        for index in 0..=DETACHED_SESSION_LIMIT {
            detached.insert(&format!("S-{index}"));
        }
        detached.insert("S-1");
        assert!(!detached.contains("S-0"));
        assert!(detached.contains("S-1"));
        assert!(detached.contains(&format!("S-{DETACHED_SESSION_LIMIT}")));
        assert_eq!(detached.ids.len(), DETACHED_SESSION_LIMIT);
        assert_eq!(detached.order.len(), DETACHED_SESSION_LIMIT);

        detached.remove("S-1");
        assert!(!detached.contains("S-1"));
        assert_eq!(detached.order.len(), DETACHED_SESSION_LIMIT - 1);
    }

    #[test]
    fn recognizes_errors_for_sessions_that_no_longer_exist() {
        assert!(is_session_detached_error(&format!(
            "CDP error (Page.enable): {}",
            session_detached_message("S")
        )));
        assert!(is_session_detached_error(
            "CDP error (Page.enable): Session with given id not found."
        ));
        assert!(!is_session_detached_error(
            "CDP command timed out: Page.enable"
        ));
    }

    #[test]
    fn page_controlled_text_is_not_a_detach() {
        // The description of an exception a page throws while the domain
        // filter is injected ends up in the error, so a live frame can put
        // any text there. It must still count as a failure, not a detach.
        for thrown in [
            "Error: Session with given id not found".to_string(),
            format!("Error: {}", session_detached_message("S")),
            format!(
                "Error: CDP error (Page.enable): {}",
                session_detached_message("S")
            ),
            "Error: CDP error (Page.enable): Session with given id not found.".to_string(),
        ] {
            let error = format!(
                "Failed to apply domain filter to the current execution context: {}",
                thrown
            );
            assert!(!is_session_detached_error(&error), "{error}");
        }

        // Extra text after the reason is not one of the client's or
        // Chrome's detach errors either.
        for error in [
            "CDP error (Runtime.evaluate): Session with given id not found. Error: x",
            "CDP error (Runtime.evaluate): Target closed: CDP session S detached: x",
            "CDP error (Runtime.evaluate): Target closed: CDP session  detached",
            "CDP error (): Session with given id not found.",
            "CDP error (Page.enable) x: Session with given id not found.",
        ] {
            assert!(!is_session_detached_error(error), "{error}");
        }
    }

    #[tokio::test]
    async fn close_releases_pending_and_rejects_all_write_paths() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (command_seen_tx, command_seen_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            let _ = command_seen_tx.send(());
            while ws.next().await.is_some() {}
        });

        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let inspect = client.inspect_handle();
        let command_client = client.clone();
        let command = tokio::spawn(async move {
            command_client
                .send_command_no_params("Never.responds", None)
                .await
        });

        command_seen_rx.await.unwrap();
        assert_eq!(client.pending_len().await, 1);
        client.close().await;

        let command_error = tokio::time::timeout(Duration::from_secs(1), command)
            .await
            .expect("pending command should be released")
            .unwrap()
            .unwrap_err();
        assert_eq!(command_error, "CDP response channel closed");
        assert_eq!(client.pending_len().await, 0);

        assert_eq!(
            client
                .send_command_no_params("Browser.getVersion", None)
                .await
                .unwrap_err(),
            CONNECTION_CLOSED_ERROR
        );
        assert_eq!(
            client
                .send_command_no_wait("Browser.getVersion", None, None)
                .await
                .unwrap_err(),
            CONNECTION_CLOSED_ERROR
        );
        assert_eq!(
            client.send_raw("{}".to_string()).await.unwrap_err(),
            CONNECTION_CLOSED_ERROR
        );
        assert_eq!(
            inspect.send_raw("{}".to_string()).await.unwrap_err(),
            CONNECTION_CLOSED_ERROR
        );

        server.await.unwrap();
    }

    #[tokio::test]
    async fn close_releases_raw_pending_and_rejects_later_raw_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (command_seen_tx, command_seen_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            let _ = command_seen_tx.send(());
            while ws.next().await.is_some() {}
        });

        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let command_client = client.clone();
        let command = tokio::spawn(async move {
            command_client
                .send_command_typed_raw::<_, RawNodes>("Never.responds", &json!({}), None)
                .await
        });

        command_seen_rx.await.unwrap();
        assert_eq!(client.raw_pending_len().await, 1);
        client.close().await;

        let command_error = tokio::time::timeout(Duration::from_secs(1), command)
            .await
            .expect("raw command should be released")
            .unwrap()
            .unwrap_err();
        assert_eq!(command_error, "CDP response channel closed");
        assert_eq!(client.raw_pending_len().await, 0);

        assert_eq!(
            client
                .send_command_typed_raw::<_, RawNodes>("Browser.getVersion", &json!({}), None)
                .await
                .unwrap_err(),
            CONNECTION_CLOSED_ERROR
        );
        assert_eq!(client.raw_pending_len().await, 0);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn reader_eof_releases_raw_pending_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            // Drop the connection without answering the command.
            drop(ws);
        });

        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let command_client = client.clone();
        let command = tokio::spawn(async move {
            command_client
                .send_command_typed_raw::<_, RawNodes>("Never.responds", &json!({}), None)
                .await
        });

        let command_error = tokio::time::timeout(Duration::from_secs(1), command)
            .await
            .expect("reader EOF should release the raw command")
            .unwrap()
            .unwrap_err();
        assert_eq!(command_error, "CDP response channel closed");
        assert_eq!(client.raw_pending_len().await, 0);

        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_raw_command_leaves_no_pending_entry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (command_seen_tx, command_seen_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            let _ = command_seen_tx.send(());
            while ws.next().await.is_some() {}
        });

        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let params = json!({});
        let mut command =
            Box::pin(client.send_command_typed_raw::<_, RawNodes>("Never.responds", &params, None));

        tokio::select! {
            _ = command_seen_rx => {}
            result = &mut command => panic!("raw command should not complete: {result:?}"),
        }
        assert_eq!(client.raw_pending_len().await, 1);

        // Drop the future mid-await, as an outer timeout would. The guard
        // clears the entry from a spawned task, so give it a moment to run.
        drop(command);
        tokio::time::timeout(Duration::from_secs(1), async {
            while client.raw_pending_len().await != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled raw command should leave no pending entry");
        assert_eq!(client.pending_len().await, 0);

        client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_close_sends_close_and_forces_tcp_eof_with_inspect_alive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let close = tokio::time::timeout(Duration::from_secs(1), ws.next())
                .await
                .expect("server should receive close")
                .expect("stream should yield close")
                .expect("close frame should parse");
            assert!(matches!(close, Message::Close(_)));

            let mut byte = [0u8; 1];
            let count = tokio::time::timeout(Duration::from_secs(1), ws.get_mut().read(&mut byte))
                .await
                .expect("server should observe TCP shutdown")
                .expect("server TCP read should succeed");
            assert_eq!(count, 0);
        });

        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let inspect = client.inspect_handle();
        let close_a = {
            let client = client.clone();
            tokio::spawn(async move { client.close().await })
        };
        let close_b = {
            let client = client.clone();
            tokio::spawn(async move { client.close().await })
        };

        tokio::time::timeout(Duration::from_secs(2), async {
            close_a.await.unwrap();
            close_b.await.unwrap();
            client.close().await;
        })
        .await
        .expect("concurrent close should be bounded");

        server.await.unwrap();
        drop(inspect);
    }

    #[tokio::test]
    async fn close_is_bounded_when_the_sink_is_busy() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (accepted_tx, accepted_rx) = oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = accepted_tx.send(());
            while ws.next().await.is_some() {}
        });

        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        accepted_rx.await.unwrap();
        let sink_guard = client.ws_tx.lock().await;
        let close_client = client.clone();
        tokio::time::timeout(Duration::from_secs(1), async move {
            close_client.close().await;
        })
        .await
        .expect("close should not wait indefinitely for the sink");
        drop(sink_guard);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rustls_close_forces_underlying_tcp_eof() {
        let certificate = CertificateDer::from(
            base64::engine::general_purpose::STANDARD
                .decode(TEST_CERT_DER)
                .unwrap(),
        );
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            base64::engine::general_purpose::STANDARD
                .decode(TEST_KEY_DER)
                .unwrap(),
        ));
        let server_config = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![certificate.clone()], key)
                .unwrap(),
        );

        let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let connection = rustls::ServerConnection::new(server_config).unwrap();
            let tls = rustls::StreamOwned::new(connection, stream);
            let mut ws = tokio_tungstenite::tungstenite::accept(tls).unwrap();
            assert!(matches!(ws.read().unwrap(), Message::Close(_)));

            let mut byte = [0u8; 1];
            let count = ws
                .get_mut()
                .get_mut()
                .read(&mut byte)
                .expect("server TCP read should succeed");
            assert_eq!(count, 0);
        });

        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate).unwrap();
        let client_config = Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let request = format!("wss://127.0.0.1:{port}")
            .into_client_request()
            .unwrap();
        let config = WebSocketConfig {
            max_message_size: None,
            max_frame_size: None,
            ..Default::default()
        };
        let client =
            CdpClient::connect_request(request, config, Some(Connector::Rustls(client_config)))
                .await
                .unwrap();

        client.close().await;
        server.join().unwrap();
    }

    #[tokio::test]
    async fn wss_connect_honors_custom_ca_and_rejects_untrusted_and_hostname_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let localhost_ca = crate::tls::test_support::write_pem(
            dir.path(),
            "localhost-ca.pem",
            crate::tls::test_support::LOCALHOST_CERT_DER,
        );
        let wrong_host_ca = crate::tls::test_support::write_pem(
            dir.path(),
            "wrong-host-ca.pem",
            crate::tls::test_support::WRONG_HOST_CERT_DER,
        );

        let server_config = crate::tls::test_support::server_config(
            crate::tls::test_support::LOCALHOST_CERT_DER,
            crate::tls::test_support::LOCALHOST_KEY_DER,
        );
        let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let connection = rustls::ServerConnection::new(server_config.clone()).unwrap();
                let tls = rustls::StreamOwned::new(connection, stream);
                if let Ok(mut ws) = tokio_tungstenite::tungstenite::accept(tls) {
                    let _ = ws.read();
                }
            }
        });

        let url = format!("wss://127.0.0.1:{port}");
        let untrusted = crate::tls::TrustOptions::default();
        assert!(
            CdpClient::connect_with_headers_and_tls(&url, None, &untrusted)
                .await
                .is_err(),
            "wss connect should fail without custom CA"
        );

        let trusted = crate::tls::TrustOptions {
            ca_cert: Some(localhost_ca.to_string_lossy().into_owned()),
            ..crate::tls::TrustOptions::default()
        };
        let client = CdpClient::connect_with_headers_and_tls(&url, None, &trusted)
            .await
            .expect("wss connect should succeed with custom CA");
        client.close().await;
        server.join().unwrap();

        let wrong_config = crate::tls::test_support::server_config(
            crate::tls::test_support::WRONG_HOST_CERT_DER,
            crate::tls::test_support::WRONG_HOST_KEY_DER,
        );
        let wrong_listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let wrong_port = wrong_listener.local_addr().unwrap().port();
        let wrong_server = std::thread::spawn(move || {
            if let Ok((stream, _)) = wrong_listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let connection = rustls::ServerConnection::new(wrong_config).unwrap();
                let tls = rustls::StreamOwned::new(connection, stream);
                let _ = tokio_tungstenite::tungstenite::accept(tls);
            }
        });

        let wrong_trust = crate::tls::TrustOptions {
            ca_cert: Some(wrong_host_ca.to_string_lossy().into_owned()),
            ..crate::tls::TrustOptions::default()
        };
        assert!(
            CdpClient::connect_with_headers_and_tls(
                &format!("wss://127.0.0.1:{wrong_port}"),
                None,
                &wrong_trust
            )
            .await
            .is_err(),
            "wss connect must reject hostname mismatch even with trusted CA"
        );
        wrong_server.join().unwrap();
    }

    #[test]
    fn normalizes_only_root_websocket_queries() {
        assert_eq!(
            normalize_websocket_root_path("wss://browser.example?token=a%2Fb"),
            "wss://browser.example/?token=a%2Fb"
        );
        assert_eq!(
            normalize_websocket_root_path("ws://[::1]:9222?token=test"),
            "ws://[::1]:9222/?token=test"
        );
        assert_eq!(
            normalize_websocket_root_path("wss://user:pass@browser.example?token=test"),
            "wss://user:pass@browser.example/?token=test"
        );
        assert_eq!(
            normalize_websocket_root_path("wss://browser.example?"),
            "wss://browser.example/?"
        );
        assert_eq!(
            normalize_websocket_root_path("wss://browser.example/?token=a%2Fb"),
            "wss://browser.example/?token=a%2Fb"
        );
        assert_eq!(
            normalize_websocket_root_path("wss://browser.example/cdp?token=a%2Fb"),
            "wss://browser.example/cdp?token=a%2Fb"
        );
    }

    #[tokio::test]
    async fn root_websocket_url_with_query_sends_slash_request_target() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (path_tx, path_rx) = oneshot::channel();

        #[allow(clippy::result_large_err)]
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut path_tx = Some(path_tx);
            let _ = tokio_tungstenite::accept_hdr_async(
                stream,
                move |
                    request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                    response: tokio_tungstenite::tungstenite::handshake::server::Response,
                | {
                    if let Some(tx) = path_tx.take() {
                        let path = request
                            .uri()
                            .path_and_query()
                            .map(|value| value.as_str().to_string())
                            .unwrap_or_default();
                        let _ = tx.send(path);
                    }
                    Ok(response)
                },
            )
            .await
            .unwrap();
        });

        let url = format!("ws://127.0.0.1:{}?token=a%2Fb&scope=browser%20test", port);
        let _client = CdpClient::connect(&url).await.unwrap();

        assert_eq!(path_rx.await.unwrap(), "/?token=a%2Fb&scope=browser%20test");
        server.await.unwrap();
    }
    /// Events on a privately subscribed session reach only that receiver;
    /// everything else still reaches broadcast subscribers.
    #[tokio::test]
    async fn private_session_events_bypass_the_broadcast() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (ready_tx, ready_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ready_rx.await.unwrap();
            for (method, session) in [
                ("Page.screencastFrame", Some("S-REC")),
                ("Page.screencastFrame", Some("S-PAGE")),
                ("Target.detachedFromTarget", None),
            ] {
                let mut msg = serde_json::json!({ "method": method, "params": {} });
                if let Some(sid) = session {
                    msg["sessionId"] = serde_json::json!(sid);
                }
                ws.send(Message::Text(msg.to_string())).await.unwrap();
            }
            // Keep the connection open until the client is done reading.
            let _ = ws.next().await;
        });

        let client = CdpClient::connect(&format!("ws://127.0.0.1:{}", port))
            .await
            .unwrap();
        let mut broadcast_rx = client.subscribe();
        let mut private_rx = client.subscribe_session("S-REC");
        ready_tx.send(()).unwrap();

        let wait = std::time::Duration::from_secs(2);
        let first = tokio::time::timeout(wait, broadcast_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.session_id.as_deref(), Some("S-PAGE"));
        let second = tokio::time::timeout(wait, broadcast_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.method, "Target.detachedFromTarget");

        let private = tokio::time::timeout(wait, private_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(private.session_id.as_deref(), Some("S-REC"));
        assert!(
            private_rx.try_recv().is_err(),
            "only S-REC events are routed privately"
        );

        client.unsubscribe_session("S-REC");
        drop(client);
        server.abort();
    }

    #[tokio::test]
    async fn method_tap_keeps_every_event_when_the_broadcast_lags() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ready_rx.await.unwrap();
            for i in 0..7000 {
                let method = if i % 7 == 0 {
                    "Fetch.requestPaused"
                } else {
                    "Network.dataReceived"
                };
                let msg = serde_json::json!({ "method": method, "params": { "n": i } });
                ws.send(Message::Text(msg.to_string())).await.unwrap();
            }
            let _ = ws.next().await;
        });

        let client = CdpClient::connect(&format!("ws://127.0.0.1:{}", port))
            .await
            .unwrap();
        let mut broadcast_rx = client.subscribe();
        let mut tap = client.subscribe_methods(&["Fetch.requestPaused"]);
        ready_tx.send(()).unwrap();

        let wait = std::time::Duration::from_secs(5);
        for expected in (0..7000).step_by(7) {
            let event = tokio::time::timeout(wait, tap.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(event.method, "Fetch.requestPaused");
            assert_eq!(event.params["n"], expected);
        }
        assert!(matches!(
            broadcast_rx.recv().await,
            Err(broadcast::error::RecvError::Lagged(_))
        ));

        drop(client);
        server.abort();
    }

    #[tokio::test]
    async fn dropped_method_taps_are_pruned_without_matching_events() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send_ev_tx, send_ev_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = send_ev_rx.await;
            let _ = ws
                .send(Message::Text(
                    json!({ "method": "Runtime.consoleAPICalled", "params": {} })
                        .to_string()
                        .into(),
                ))
                .await;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        });

        let client = CdpClient::connect(&format!("ws://127.0.0.1:{}", port))
            .await
            .unwrap();
        let mut broadcast_rx = client.subscribe();

        for _ in 0..50 {
            let rx = client.subscribe_methods(&["Page.javascriptDialogOpening"]);
            drop(rx);
        }
        assert_eq!(client.method_taps.lock().unwrap().len(), 1);

        let _ = send_ev_tx.send(());
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), broadcast_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.method, "Runtime.consoleAPICalled");
        assert_eq!(client.method_taps.lock().unwrap().len(), 0);

        drop(client);
        server.abort();
    }

    #[tokio::test]
    async fn capture_screenshot_does_not_gate_when_recording_inactive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (first_seen_tx, first_seen_rx) = oneshot::channel::<u64>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let (received_tx, mut received_rx) =
            tokio::sync::mpsc::unbounded_channel::<(String, Option<String>)>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut first_seen_tx = Some(first_seen_tx);
            let mut release_rx = Some(release_rx);
            let mut held_id: Option<u64> = None;

            loop {
                tokio::select! {
                    msg = ws.next() => {
                        let Some(Ok(Message::Text(text))) = msg else { break };
                        let parsed: Value = serde_json::from_str(&text).unwrap();
                        let id = parsed["id"].as_u64().unwrap();
                        let method = parsed["method"].as_str().unwrap().to_string();
                        let session_id = parsed["sessionId"].as_str().map(str::to_string);
                        let _ = received_tx.send((method.clone(), session_id.clone()));

                        if method == "Page.captureScreenshot" && first_seen_tx.is_some() {
                            held_id = Some(id);
                            let _ = first_seen_tx.take().unwrap().send(id);
                            continue;
                        }

                        let resp = serde_json::json!({ "id": id, "result": {} });
                        ws.send(Message::Text(resp.to_string())).await.unwrap();
                    }
                    _ = async {
                        if let Some(rx) = release_rx.as_mut() {
                            let _ = rx.await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        release_rx = None;
                        if let Some(id) = held_id.take() {
                            let resp = serde_json::json!({ "id": id, "result": { "data": "" } });
                            ws.send(Message::Text(resp.to_string())).await.unwrap();
                        }
                    }
                }
            }
        });

        let client = Arc::new(
            CdpClient::connect(&format!("ws://127.0.0.1:{port}"))
                .await
                .unwrap(),
        );
        assert!(!client.is_screenshot_gate_active());

        let c1 = client.clone();
        let shot1 = tokio::spawn(async move {
            c1.send_command("Page.captureScreenshot", None, Some("S-1"))
                .await
        });

        let _ = tokio::time::timeout(Duration::from_secs(2), first_seen_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some((
                "Page.captureScreenshot".to_string(),
                Some("S-1".to_string())
            ))
        );

        // Outside screenshot-mode recording, input and a second screenshot must not wait.
        tokio::time::timeout(
            Duration::from_secs(1),
            client.send_command("Input.dispatchMouseEvent", None, Some("S-1")),
        )
        .await
        .expect("input must not block when no recording is active")
        .unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some((
                "Input.dispatchMouseEvent".to_string(),
                Some("S-1".to_string())
            ))
        );

        tokio::time::timeout(
            Duration::from_secs(1),
            client.send_command("Page.captureScreenshot", None, Some("S-1")),
        )
        .await
        .expect("screenshots must not block when no recording is active")
        .unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some((
                "Page.captureScreenshot".to_string(),
                Some("S-1".to_string())
            ))
        );

        release_tx.send(()).unwrap();
        shot1.await.unwrap().unwrap();

        drop(client);
        server.abort();
    }

    #[tokio::test]
    async fn capture_screenshot_gates_all_sessions_while_recording_active() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (hold_tx, mut hold_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
        let (release_tx, mut release_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (received_tx, mut received_rx) =
            tokio::sync::mpsc::unbounded_channel::<(String, Option<String>)>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut hold_next = false;
            let mut held_id: Option<u64> = None;

            loop {
                tokio::select! {
                    Some(()) = hold_rx.recv() => {
                        hold_next = true;
                    }
                    msg = ws.next() => {
                        let Some(Ok(Message::Text(text))) = msg else { break };
                        let parsed: Value = serde_json::from_str(&text).unwrap();
                        let id = parsed["id"].as_u64().unwrap();
                        let method = parsed["method"].as_str().unwrap().to_string();
                        let session_id = parsed["sessionId"].as_str().map(str::to_string);
                        let _ = received_tx.send((method.clone(), session_id.clone()));

                        if method == "Page.captureScreenshot" && hold_next {
                            hold_next = false;
                            held_id = Some(id);
                            let _ = seen_tx.send(id);
                            continue;
                        }

                        let resp = serde_json::json!({ "id": id, "result": {} });
                        ws.send(Message::Text(resp.to_string())).await.unwrap();
                    }
                    Some(()) = release_rx.recv() => {
                        if let Some(id) = held_id.take() {
                            let resp = serde_json::json!({ "id": id, "result": { "data": "" } });
                            ws.send(Message::Text(resp.to_string())).await.unwrap();
                        }
                    }
                }
            }
        });

        let client = Arc::new(
            CdpClient::connect(&format!("ws://127.0.0.1:{port}"))
                .await
                .unwrap(),
        );

        let lease = client.enable_screenshot_gate();
        assert!(client.is_screenshot_gate_active());

        hold_tx.send(()).unwrap();
        let c1 = client.clone();
        let shot1 = tokio::spawn(async move {
            c1.send_command("Page.captureScreenshot", None, Some("S-1"))
                .await
        });

        let _ = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some((
                "Page.captureScreenshot".to_string(),
                Some("S-1".to_string())
            ))
        );

        // Non-conflicting commands still proceed.
        client
            .send_command("Runtime.evaluate", None, Some("S-1"))
            .await
            .unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some(("Runtime.evaluate".to_string(), Some("S-1".to_string())))
        );

        // Input on the main session, input on a second (iframe) session,
        // no-wait input, emulation metrics, and another screenshot must wait.
        let c2 = client.clone();
        let input_mouse = tokio::spawn(async move {
            c2.send_command("Input.dispatchMouseEvent", None, Some("S-1"))
                .await
        });
        let c_iframe = client.clone();
        let input_iframe = tokio::spawn(async move {
            c_iframe
                .send_command("Input.dispatchMouseEvent", None, Some("S-IFRAME"))
                .await
        });
        let c3 = client.clone();
        let input_no_wait = tokio::spawn(async move {
            c3.send_command_no_wait("Input.dispatchKeyEvent", None, Some("S-1"))
                .await
        });
        let c4 = client.clone();
        let emulation = tokio::spawn(async move {
            c4.send_command("Emulation.setDeviceMetricsOverride", None, Some("S-1"))
                .await
        });
        let c5 = client.clone();
        let shot2 = tokio::spawn(async move {
            c5.send_command("Page.captureScreenshot", None, Some("S-1"))
                .await
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(80), received_rx.recv())
                .await
                .is_err(),
            "input (including iframe sessions), emulation, and overlapping screenshots must wait while recording"
        );

        release_tx.send(()).unwrap();
        shot1.await.unwrap().unwrap();
        input_mouse.await.unwrap().unwrap();
        input_iframe.await.unwrap().unwrap();
        input_no_wait.await.unwrap().unwrap();
        emulation.await.unwrap().unwrap();
        shot2.await.unwrap().unwrap();

        let mut remaining = Vec::new();
        for _ in 0..5 {
            remaining.push(received_rx.recv().await.unwrap());
        }
        remaining.sort();
        assert_eq!(
            remaining,
            vec![
                (
                    "Emulation.setDeviceMetricsOverride".to_string(),
                    Some("S-1".to_string())
                ),
                (
                    "Input.dispatchKeyEvent".to_string(),
                    Some("S-1".to_string())
                ),
                (
                    "Input.dispatchMouseEvent".to_string(),
                    Some("S-1".to_string())
                ),
                (
                    "Input.dispatchMouseEvent".to_string(),
                    Some("S-IFRAME".to_string())
                ),
                (
                    "Page.captureScreenshot".to_string(),
                    Some("S-1".to_string())
                ),
            ]
        );

        // Dropping the lease disables the gate again.
        drop(lease);
        assert!(!client.is_screenshot_gate_active());

        hold_tx.send(()).unwrap();
        let c6 = client.clone();
        let shot3 = tokio::spawn(async move {
            c6.send_command("Page.captureScreenshot", None, Some("S-1"))
                .await
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), seen_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some((
                "Page.captureScreenshot".to_string(),
                Some("S-1".to_string())
            ))
        );

        tokio::time::timeout(
            Duration::from_secs(1),
            client.send_command("Input.dispatchMouseEvent", None, Some("S-1")),
        )
        .await
        .expect("input must not block after the recording gate lease is dropped")
        .unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some((
                "Input.dispatchMouseEvent".to_string(),
                Some("S-1".to_string())
            ))
        );

        release_tx.send(()).unwrap();
        shot3.await.unwrap().unwrap();

        drop(client);
        server.abort();
    }

    #[tokio::test]
    async fn timed_out_screenshot_holds_gate_until_chrome_responds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (first_seen_tx, first_seen_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let (received_tx, mut received_rx) =
            tokio::sync::mpsc::unbounded_channel::<(String, Option<String>)>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut first_seen_tx = Some(first_seen_tx);
            let mut release_rx = Some(release_rx);
            let mut held_id: Option<u64> = None;

            loop {
                tokio::select! {
                    msg = ws.next() => {
                        let Some(Ok(Message::Text(text))) = msg else { break };
                        let parsed: Value = serde_json::from_str(&text).unwrap();
                        let id = parsed["id"].as_u64().unwrap();
                        let method = parsed["method"].as_str().unwrap().to_string();
                        let session_id = parsed["sessionId"].as_str().map(str::to_string);
                        let _ = received_tx.send((method.clone(), session_id.clone()));

                        if method == "Page.captureScreenshot"
                            && session_id.as_deref() == Some("S-1")
                            && first_seen_tx.is_some()
                        {
                            held_id = Some(id);
                            let _ = first_seen_tx.take().unwrap().send(());
                            continue;
                        }

                        let resp = serde_json::json!({ "id": id, "result": {} });
                        ws.send(Message::Text(resp.to_string())).await.unwrap();
                    }
                    _ = async {
                        if let Some(rx) = release_rx.as_mut() {
                            let _ = rx.await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        release_rx = None;
                        if let Some(id) = held_id.take() {
                            let resp = serde_json::json!({ "id": id, "result": { "data": "" } });
                            ws.send(Message::Text(resp.to_string())).await.unwrap();
                        }
                    }
                }
            }
        });

        let client = Arc::new(
            CdpClient::connect(&format!("ws://127.0.0.1:{port}"))
                .await
                .unwrap(),
        );
        let _lease = client.enable_screenshot_gate();

        let c1 = client.clone();
        let shot = tokio::spawn(async move {
            tokio::time::timeout(
                Duration::from_millis(120),
                c1.send_command("Page.captureScreenshot", None, Some("S-1")),
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(2), first_seen_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some((
                "Page.captureScreenshot".to_string(),
                Some("S-1".to_string())
            ))
        );
        assert!(shot.await.unwrap().is_err());

        client
            .send_command("Runtime.evaluate", None, Some("S-1"))
            .await
            .unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some(("Runtime.evaluate".to_string(), Some("S-1".to_string())))
        );

        let c2 = client.clone();
        let input = tokio::spawn(async move {
            c2.send_command("Input.dispatchMouseEvent", None, Some("S-1"))
                .await
        });
        let c_iframe = client.clone();
        let input_iframe = tokio::spawn(async move {
            c_iframe
                .send_command("Input.dispatchMouseEvent", None, Some("S-IFRAME"))
                .await
        });
        let c3 = client.clone();
        let shot2 = tokio::spawn(async move {
            c3.send_command("Page.captureScreenshot", None, Some("S-1"))
                .await
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(120), received_rx.recv())
                .await
                .is_err(),
            "input and a later screenshot must wait for the timed-out capture to finish"
        );

        release_tx.send(()).unwrap();
        input.await.unwrap().unwrap();
        input_iframe.await.unwrap().unwrap();
        shot2.await.unwrap().unwrap();

        let mut remaining = vec![
            received_rx.recv().await.unwrap(),
            received_rx.recv().await.unwrap(),
            received_rx.recv().await.unwrap(),
        ];
        remaining.sort();
        assert_eq!(
            remaining,
            vec![
                (
                    "Input.dispatchMouseEvent".to_string(),
                    Some("S-1".to_string())
                ),
                (
                    "Input.dispatchMouseEvent".to_string(),
                    Some("S-IFRAME".to_string())
                ),
                (
                    "Page.captureScreenshot".to_string(),
                    Some("S-1".to_string())
                ),
            ]
        );
        assert_eq!(client.pending_len().await, 0);

        drop(client);
        server.abort();
    }

    #[tokio::test]
    async fn transport_close_releases_abandoned_screenshot_gate() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen_tx, seen_rx) = oneshot::channel::<()>();
        let (close_tx, close_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let Some(Ok(Message::Text(_))) = ws.next().await else {
                return;
            };
            let _ = seen_tx.send(());
            let _ = close_rx.await;
            let _ = ws.close(None).await;
        });

        let client = Arc::new(
            CdpClient::connect(&format!("ws://127.0.0.1:{port}"))
                .await
                .unwrap(),
        );
        let _lease = client.enable_screenshot_gate();

        let c1 = client.clone();
        let shot = tokio::spawn(async move {
            tokio::time::timeout(
                Duration::from_millis(120),
                c1.send_command("Page.captureScreenshot", None, Some("S-1")),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), seen_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(shot.await.unwrap().is_err());

        close_tx.send(()).unwrap();
        server.await.unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while client.pending_len().await != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("transport close should clear the abandoned capture");

        let input = tokio::time::timeout(Duration::from_secs(1), async {
            client
                .send_command("Input.dispatchMouseEvent", None, Some("S-1"))
                .await
        })
        .await
        .expect("closed transport should not leave the screenshot gate held");
        assert_eq!(input.unwrap_err(), CONNECTION_CLOSED_ERROR);
    }

    #[tokio::test]
    async fn dropped_lease_keeps_gate_until_timed_out_screenshot_settles() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (first_seen_tx, first_seen_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let (received_tx, mut received_rx) =
            tokio::sync::mpsc::unbounded_channel::<(String, Option<String>)>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut first_seen_tx = Some(first_seen_tx);
            let mut release_rx = Some(release_rx);
            let mut held_id: Option<u64> = None;

            loop {
                tokio::select! {
                    msg = ws.next() => {
                        let Some(Ok(Message::Text(text))) = msg else { break };
                        let parsed: Value = serde_json::from_str(&text).unwrap();
                        let id = parsed["id"].as_u64().unwrap();
                        let method = parsed["method"].as_str().unwrap().to_string();
                        let session_id = parsed["sessionId"].as_str().map(str::to_string);
                        let _ = received_tx.send((method.clone(), session_id.clone()));

                        if method == "Page.captureScreenshot" && first_seen_tx.is_some() {
                            held_id = Some(id);
                            let _ = first_seen_tx.take().unwrap().send(());
                            continue;
                        }

                        let resp = serde_json::json!({ "id": id, "result": {} });
                        ws.send(Message::Text(resp.to_string())).await.unwrap();
                    }
                    _ = async {
                        if let Some(rx) = release_rx.as_mut() {
                            let _ = rx.await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        release_rx = None;
                        if let Some(id) = held_id.take() {
                            let resp = serde_json::json!({ "id": id, "result": { "data": "" } });
                            ws.send(Message::Text(resp.to_string())).await.unwrap();
                        }
                    }
                }
            }
        });

        let client = Arc::new(
            CdpClient::connect(&format!("ws://127.0.0.1:{port}"))
                .await
                .unwrap(),
        );
        let lease = client.enable_screenshot_gate();

        let c1 = client.clone();
        let shot = tokio::spawn(async move {
            tokio::time::timeout(
                Duration::from_millis(120),
                c1.send_command("Page.captureScreenshot", None, Some("S-1")),
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(2), first_seen_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some((
                "Page.captureScreenshot".to_string(),
                Some("S-1".to_string())
            ))
        );
        assert!(shot.await.unwrap().is_err());

        // Recording stops and drops its lease while Chrome is still capturing.
        drop(lease);
        assert!(
            client.is_screenshot_gate_active(),
            "gate must stay installed while a timed-out screenshot is still in flight"
        );

        let c2 = client.clone();
        let input = tokio::spawn(async move {
            c2.send_command("Input.dispatchMouseEvent", None, Some("S-1"))
                .await
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(120), received_rx.recv())
                .await
                .is_err(),
            "input after lease drop must wait until Chrome answers the timed-out screenshot"
        );

        release_tx.send(()).unwrap();
        input.await.unwrap().unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some((
                "Input.dispatchMouseEvent".to_string(),
                Some("S-1".to_string())
            ))
        );

        tokio::time::timeout(Duration::from_secs(2), async {
            while client.is_screenshot_gate_active() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("gate should clear once the retained screenshot finishes");

        drop(client);
        server.abort();
    }

    #[tokio::test]
    async fn new_lease_reuses_gate_while_timed_out_screenshot_is_pending() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (first_seen_tx, first_seen_rx) = oneshot::channel::<()>();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let (received_tx, mut received_rx) =
            tokio::sync::mpsc::unbounded_channel::<(String, Option<String>)>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut first_seen_tx = Some(first_seen_tx);
            let mut release_rx = Some(release_rx);
            let mut held_id: Option<u64> = None;

            loop {
                tokio::select! {
                    msg = ws.next() => {
                        let Some(Ok(Message::Text(text))) = msg else { break };
                        let parsed: Value = serde_json::from_str(&text).unwrap();
                        let id = parsed["id"].as_u64().unwrap();
                        let method = parsed["method"].as_str().unwrap().to_string();
                        let session_id = parsed["sessionId"].as_str().map(str::to_string);
                        let _ = received_tx.send((method.clone(), session_id.clone()));

                        if method == "Page.captureScreenshot" && first_seen_tx.is_some() {
                            held_id = Some(id);
                            let _ = first_seen_tx.take().unwrap().send(());
                            continue;
                        }

                        let resp = serde_json::json!({ "id": id, "result": { "data": "" } });
                        ws.send(Message::Text(resp.to_string())).await.unwrap();
                    }
                    _ = async {
                        if let Some(rx) = release_rx.as_mut() {
                            let _ = rx.await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        release_rx = None;
                        if let Some(id) = held_id.take() {
                            let resp = serde_json::json!({ "id": id, "result": { "data": "" } });
                            ws.send(Message::Text(resp.to_string())).await.unwrap();
                        }
                    }
                }
            }
        });

        let client = Arc::new(
            CdpClient::connect(&format!("ws://127.0.0.1:{port}"))
                .await
                .unwrap(),
        );
        let lease1 = client.enable_screenshot_gate();

        let c1 = client.clone();
        let shot1 = tokio::spawn(async move {
            tokio::time::timeout(
                Duration::from_millis(120),
                c1.send_command("Page.captureScreenshot", None, Some("S-1")),
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(2), first_seen_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some((
                "Page.captureScreenshot".to_string(),
                Some("S-1".to_string())
            ))
        );
        assert!(shot1.await.unwrap().is_err());

        // First recording stops and a new recording starts before Chrome replies.
        drop(lease1);
        let lease2 = client.enable_screenshot_gate();

        let c2 = client.clone();
        let shot2 = tokio::spawn(async move {
            c2.send_command("Page.captureScreenshot", None, Some("S-1"))
                .await
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(120), received_rx.recv())
                .await
                .is_err(),
            "a new recording's screenshot must queue behind the pending screenshot"
        );

        release_tx.send(()).unwrap();
        shot2.await.unwrap().unwrap();
        assert_eq!(
            received_rx.recv().await,
            Some((
                "Page.captureScreenshot".to_string(),
                Some("S-1".to_string())
            ))
        );

        // Second recording is still active, so the gate must stay installed until lease2 drops.
        assert!(client.is_screenshot_gate_active());
        drop(lease2);
        assert!(!client.is_screenshot_gate_active());

        drop(client);
        server.abort();
    }

    fn tap_test_event(method: &str) -> CdpEvent {
        CdpEvent {
            method: method.to_string(),
            params: json!({}),
            session_id: None,
        }
    }

    fn settle_sessions(names: &[&str]) -> std::collections::HashSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// A bounded tap keeps the first event, drops the second, and reports the
    /// loss; the settle step must then never call the stream complete.
    #[tokio::test]
    async fn a_full_bounded_tap_flags_the_loss_and_settle_reports_unsettled() {
        let dropped = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(1);
        let tap = MethodTapSender::Bounded(tx, Some(dropped.clone()));
        assert!(tap.deliver(tap_test_event("A")));
        assert!(!dropped.load(Ordering::Acquire));
        assert!(
            tap.deliver(tap_test_event("B")),
            "a full tap stays registered for later events"
        );
        assert!(dropped.load(Ordering::Acquire));

        let settled = crate::native::observe::settle_tap_for_test(
            crate::native::observe::ObserveNetworkTap { rx, dropped },
            settle_sessions(&[""]),
        )
        .await;
        assert!(
            !settled,
            "a tap that lost an event must never read as settled"
        );
    }

    /// Subscribing to a client whose reader is already gone hands back a tap that
    /// has ended, so its consumer waits for nothing.
    #[tokio::test]
    async fn a_closed_client_hands_back_an_ended_tap() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        });

        let client = CdpClient::connect(&url).await.unwrap();
        client.close().await;
        let (mut rx, dropped) =
            client.subscribe_methods_bounded_with_loss(&["Network.requestWillBeSent"], 8);
        assert!(!dropped.load(Ordering::Acquire));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));

        server.abort();
    }

    /// The reader exiting drops every tap registered while the socket is still
    /// live, and subscribing after shutdown immediately returns a closed tap.
    #[tokio::test]
    async fn a_reader_exit_ends_a_live_tap() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            // Hold the WebSocket open until the client has subscribed live.
            let _ = close_rx.await;
            drop(ws);
        });

        let client = CdpClient::connect(&url).await.unwrap();
        let (mut rx, dropped) =
            client.subscribe_methods_bounded_with_loss(&["Network.requestWillBeSent"], 8);
        assert!(
            !rx.is_closed(),
            "tap must be registered while the reader is still live"
        );
        let _ = close_tx.send(());

        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if rx.recv().await.is_none() {
                    return;
                }
            }
        })
        .await;
        assert!(ended.is_ok(), "the reader exit must close every tap");
        assert!(!dropped.load(Ordering::Acquire));

        // A tap registered after shutdown observes closure immediately and never
        // reports `settled: true`.
        let (late_rx, late_dropped) =
            client.subscribe_methods_bounded_with_loss(&["Network.requestWillBeSent"], 8);
        assert!(late_rx.is_closed());
        assert!(
            !crate::native::observe::settle_tap_for_test(
                crate::native::observe::ObserveNetworkTap {
                    rx: late_rx,
                    dropped: late_dropped,
                },
                settle_sessions(&[""]),
            )
            .await
        );
        server.await.unwrap();
    }

    /// Closing the transport also ends a live tap, and the settle step returns
    /// at once instead of waiting for its cap.
    #[tokio::test]
    async fn closing_the_transport_ends_a_live_tap_without_waiting_the_cap() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        });

        let client = CdpClient::connect(&url).await.unwrap();
        let (rx, dropped) =
            client.subscribe_methods_bounded_with_loss(&["Network.requestWillBeSent"], 8);
        client.close().await;

        let started = std::time::Instant::now();
        let settled = crate::native::observe::settle_tap_for_test(
            crate::native::observe::ObserveNetworkTap { rx, dropped },
            settle_sessions(&[""]),
        )
        .await;
        assert!(!settled);
        assert!(
            started.elapsed() < Duration::from_millis(1_000),
            "a closed tap must not wait out the cap: {:?}",
            started.elapsed()
        );

        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipe_transport_handles_fragmented_and_coalesced_messages() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (stream, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let client = Arc::new(CdpClient::from_pipe(stream).unwrap());
        let mut events = client.subscribe();
        let command_client = client.clone();
        let command = tokio::spawn(async move {
            command_client
                .send_command_no_params("Browser.getVersion", None)
                .await
        });

        let mut outgoing = Vec::new();
        let mut chunk = [0_u8; 1024];
        loop {
            let read = peer.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0, "pipe closed before command was written");
            outgoing.extend_from_slice(&chunk[..read]);
            if outgoing.contains(&0) {
                break;
            }
        }
        assert_eq!(outgoing.last(), Some(&0));
        let request: Value = serde_json::from_slice(&outgoing[..outgoing.len() - 1]).unwrap();
        assert_eq!(request["method"], "Browser.getVersion");
        let id = request["id"].as_u64().unwrap();

        let response = format!("{{\"id\":{id},\"result\":{{\"product\":\"Chrome/Test\"}}}}");
        let event =
            r#"{"method":"Target.targetCreated","params":{"targetInfo":{"targetId":"T1"}}}"#;
        let both = format!("{response}\0{event}\0");
        peer.write_all(&both.as_bytes()[..5]).await.unwrap();
        peer.write_all(&both.as_bytes()[5..]).await.unwrap();

        let result = command.await.unwrap().unwrap();
        assert_eq!(result["product"], "Chrome/Test");
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.method, "Target.targetCreated");
        assert_eq!(event.params["targetInfo"]["targetId"], "T1");
        client.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipe_transport_matches_concurrent_out_of_order_responses_with_sessions() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (stream, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let client = Arc::new(CdpClient::from_pipe(stream).unwrap());
        let first_client = client.clone();
        let first = tokio::spawn(async move {
            first_client
                .send_command_no_params("Runtime.enable", Some("session-a"))
                .await
        });
        let second_client = client.clone();
        let second = tokio::spawn(async move {
            second_client
                .send_command_no_params("Page.enable", Some("session-b"))
                .await
        });

        let mut data = Vec::new();
        let mut chunk = [0_u8; 1024];
        while data.iter().filter(|byte| **byte == 0).count() < 2 {
            let read = peer.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0, "pipe closed before both commands were written");
            data.extend_from_slice(&chunk[..read]);
        }
        let mut commands = data
            .split(|byte| *byte == 0)
            .filter(|frame| !frame.is_empty())
            .map(|frame| serde_json::from_slice::<Value>(frame).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(commands.len(), 2);
        assert!(commands.iter().any(|command| {
            command["method"] == "Runtime.enable" && command["sessionId"] == "session-a"
        }));
        assert!(commands.iter().any(|command| {
            command["method"] == "Page.enable" && command["sessionId"] == "session-b"
        }));

        commands.sort_by_key(|command| command["method"].as_str().unwrap().to_string());
        let runtime_id = commands
            .iter()
            .find(|command| command["method"] == "Runtime.enable")
            .unwrap()["id"]
            .as_u64()
            .unwrap();
        let page_id = commands
            .iter()
            .find(|command| command["method"] == "Page.enable")
            .unwrap()["id"]
            .as_u64()
            .unwrap();
        let responses = format!(
            "{{\"id\":{page_id},\"result\":{{\"for\":\"page\"}}}}\0{{\"id\":{runtime_id},\"result\":{{\"for\":\"runtime\"}}}}\0"
        );
        peer.write_all(responses.as_bytes()).await.unwrap();
        assert_eq!(second.await.unwrap().unwrap()["for"], "page");
        assert_eq!(first.await.unwrap().unwrap()["for"], "runtime");
        client.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipe_eof_fails_pending_commands_and_closes_transport() {
        use tokio::io::AsyncReadExt;

        let (stream, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let client = Arc::new(CdpClient::from_pipe(stream).unwrap());
        let command_client = client.clone();
        let command = tokio::spawn(async move {
            command_client
                .send_command_no_params("Browser.getVersion", None)
                .await
        });
        let mut chunk = [0_u8; 256];
        let mut command_frame = Vec::new();
        while !command_frame.contains(&0) {
            let read = peer.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0);
            command_frame.extend_from_slice(&chunk[..read]);
        }
        drop(peer);

        let result = tokio::time::timeout(Duration::from_secs(1), command)
            .await
            .expect("pending command must fail promptly on EOF")
            .unwrap();
        assert!(result.is_err());
        assert!(!client.is_transport_open());
        client.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipe_reader_rejects_oversized_frames() {
        use tokio::io::AsyncWriteExt;

        let (mut peer, stream) = tokio::net::UnixStream::pair().unwrap();
        let (mut reader, _writer) = stream.into_split();
        let writer = tokio::spawn(async move {
            let mut remaining = MAX_PIPE_FRAME_SIZE + 1;
            let chunk = [b'x'; 16 * 1024];
            while remaining > 0 {
                let write = remaining.min(chunk.len());
                if peer.write_all(&chunk[..write]).await.is_err() {
                    break;
                }
                remaining -= write;
            }
        });
        let oversized = next_pipe_message(&mut reader, &mut Vec::new())
            .await
            .unwrap();
        assert!(oversized.unwrap_err().contains("exceeded"));
        writer.await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipe_malformed_response_fails_only_its_pending_command() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (stream, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let client = Arc::new(CdpClient::from_pipe(stream).unwrap());
        let command_client = client.clone();
        let command = tokio::spawn(async move {
            command_client
                .send_command_no_params("Browser.getVersion", None)
                .await
        });
        let mut chunk = [0_u8; 256];
        let mut command_frame = Vec::new();
        while !command_frame.contains(&0) {
            let read = peer.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0);
            command_frame.extend_from_slice(&chunk[..read]);
        }
        let request: Value = serde_json::from_slice(
            &command_frame[..command_frame.iter().position(|byte| *byte == 0).unwrap()],
        )
        .unwrap();
        peer.write_all(format!("{{\"id\":{},\"result\":oops}}\0", request["id"]).as_bytes())
            .await
            .unwrap();
        let error = tokio::time::timeout(Duration::from_secs(1), command)
            .await
            .expect("malformed response must fail promptly")
            .unwrap()
            .unwrap_err();
        assert!(error.contains("Malformed CDP response"));
        assert!(client.is_transport_open());
        client.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipe_stalled_writer_times_out_and_fails_closed() {
        use tokio::io::AsyncReadExt;

        let _env = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_TEST_CDP_TIMEOUT_MS"]);
        _env.set("AGENT_BROWSER_TEST_CDP_TIMEOUT_MS", "1000");

        let (stream, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let client = Arc::new(CdpClient::from_pipe(stream).unwrap());
        let command_client = client.clone();
        let command = tokio::spawn(async move {
            command_client
                .send_command_no_params("Browser.getVersion", None)
                .await
        });

        let mut chunk = [0_u8; 256];
        let mut command_frame = Vec::new();
        while !command_frame.contains(&0) {
            let read = peer.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0);
            command_frame.extend_from_slice(&chunk[..read]);
        }
        assert_eq!(client.pending_len().await, 1);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(client.pending_len().await, 1);
        _env.set("AGENT_BROWSER_TEST_CDP_TIMEOUT_MS", "50");

        let error = client
            .send_raw("x".repeat(4 * 1024 * 1024))
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(!client.is_transport_open());

        let pending_error = tokio::time::timeout(Duration::from_secs(1), command)
            .await
            .expect("a stalled pipe write must settle other pending commands")
            .unwrap()
            .unwrap_err();
        assert!(pending_error.contains("closed"), "{pending_error}");
        assert_eq!(client.pending_len().await, 0);

        let second_error = tokio::time::timeout(
            Duration::from_millis(100),
            client.send_raw("{}".to_string()),
        )
        .await
        .expect("a failed pipe must reject subsequent writes promptly")
        .unwrap_err();
        assert!(second_error.contains("closed"), "{second_error}");
        client.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipe_writer_finishes_a_frame_after_the_call_is_cancelled() {
        use tokio::io::AsyncReadExt;

        let (stream, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let client = Arc::new(CdpClient::from_pipe(stream).unwrap());
        let payload_len = 2 * 1024 * 1024;
        let large = format!("{{\"payload\":\"{}\"}}", "x".repeat(payload_len));
        let first_client = client.clone();
        let first = tokio::spawn(async move { first_client.send_raw(large).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        first.abort();
        let _ = first.await;

        let second_client = client.clone();
        let second = tokio::spawn(async move { second_client.send_raw("{}".to_string()).await });
        let mut data = Vec::new();
        let mut chunk = [0_u8; 64 * 1024];
        let mut frames = 0;
        while frames < 2 {
            let read = peer.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0, "pipe closed while draining queued frames");
            frames += chunk[..read].iter().filter(|byte| **byte == 0).count();
            data.extend_from_slice(&chunk[..read]);
        }
        second.await.unwrap().unwrap();

        let first_end = data.iter().position(|byte| *byte == 0).unwrap();
        let second_end = data[first_end + 1..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|offset| first_end + 1 + offset)
            .unwrap();
        let first_json: Value = serde_json::from_slice(&data[..first_end]).unwrap();
        let second_json: Value = serde_json::from_slice(&data[first_end + 1..second_end]).unwrap();
        assert_eq!(first_json["payload"].as_str().unwrap().len(), payload_len);
        assert_eq!(second_json, json!({}));
        client.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipe_reader_rejects_invalid_utf8_and_incomplete_frames() {
        use tokio::io::AsyncWriteExt;

        let (mut peer, stream) = tokio::net::UnixStream::pair().unwrap();
        let (mut reader, _writer) = stream.into_split();
        peer.write_all(&[0xff, 0]).await.unwrap();
        let mut buffered = Vec::new();
        let invalid = next_pipe_message(&mut reader, &mut buffered).await.unwrap();
        assert!(invalid.unwrap_err().contains("not UTF-8"));

        let (mut peer, stream) = tokio::net::UnixStream::pair().unwrap();
        let (mut reader, _writer) = stream.into_split();
        peer.write_all(b"{\"id\":1}").await.unwrap();
        drop(peer);
        let incomplete = next_pipe_message(&mut reader, &mut Vec::new())
            .await
            .unwrap();
        assert!(incomplete.unwrap_err().contains("incomplete frame"));
    }
}
