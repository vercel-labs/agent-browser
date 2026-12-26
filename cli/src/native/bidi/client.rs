use super::network::AbortOnDrop;
use super::types::{LocalValue, RemoteValue};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ERROR_MESSAGE_CHARS: usize = 512;
const MAX_ERROR_CODE_CHARS: usize = 64;
const PROTOCOL_ERROR_CODE: &str = "protocol error";

const BUFFERED_EVENT_CAPACITY: usize = 65_536;
const BUFFERED_EVENT_BYTES: [usize; 2] = [64 << 20, 8 << 20];

/// The sandbox every script that must not see page patches runs in.
pub(crate) const SANDBOX: &str = "agent-browser";

#[derive(Debug)]
pub(crate) struct BidiError {
    pub code: Option<String>,
    pub message: String,
}

impl From<String> for BidiError {
    fn from(message: String) -> Self {
        Self {
            code: None,
            message,
        }
    }
}

impl BidiError {
    /// Renders the error without any server-supplied text: the validated protocol code, or the
    /// daemon's own transport message.
    pub(crate) fn redacted(&self) -> String {
        match &self.code {
            Some(code) => code.clone(),
            None => self.message.clone(),
        }
    }
}

impl fmt::Display for BidiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.code {
            Some(code) if self.message.is_empty() => f.write_str(code),
            Some(code) => write!(f, "{code}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

/// Normalizes an untrusted W3C BiDi error code to a short lowercase ASCII token, or
/// `"protocol error"` when it is missing or malformed.
pub(crate) fn safe_error_code(raw: Option<&str>) -> String {
    let code = raw.unwrap_or_default().trim().to_ascii_lowercase();
    let well_formed = !code.is_empty()
        && code.len() <= MAX_ERROR_CODE_CHARS
        && code
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == ' ' || c == '-');
    if well_formed {
        code
    } else {
        PROTOCOL_ERROR_CODE.to_string()
    }
}

/// Removes secrets a browser may echo in a protocol error: URL credentials and query strings, and
/// authorization tokens. The text is capped so a noisy endpoint cannot flood the daemon's output.
fn sanitize_error_message(message: &str) -> String {
    let mut words = Vec::new();
    let mut redact_next = false;
    for token in message.split_whitespace() {
        let token = scrub_token(token);
        if redact_next {
            words.push("[redacted]".to_string());
            redact_next = is_auth_scheme(&token);
            continue;
        }
        redact_next = is_auth_scheme(&token)
            || token.eq_ignore_ascii_case("authorization:")
            || token.eq_ignore_ascii_case("authorization");
        words.push(token);
    }
    let joined = words.join(" ");
    if joined.chars().count() > MAX_ERROR_MESSAGE_CHARS {
        let mut capped: String = joined.chars().take(MAX_ERROR_MESSAGE_CHARS - 3).collect();
        capped.push_str("...");
        return capped;
    }
    joined
}

fn is_auth_scheme(token: &str) -> bool {
    let token = token.trim_end_matches(':');
    token.eq_ignore_ascii_case("bearer") || token.eq_ignore_ascii_case("basic")
}

/// Drops userinfo, query and fragment from a URL token, and any query from a path token.
fn scrub_token(token: &str) -> String {
    match token.split_once("://") {
        Some((scheme, tail)) => {
            let end = tail.find(['/', '?', '#']).unwrap_or(tail.len());
            let (authority, path) = tail.split_at(end);
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            let path = path.split(['?', '#']).next().unwrap_or_default();
            format!("{scheme}://{host}{path}")
        }
        None if token.contains('/') => token
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .to_string(),
        None => token.to_string(),
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, BidiError>>>>>;

struct PendingCommand<'a> {
    pending: &'a Pending,
    id: u64,
}

impl Drop for PendingCommand<'_> {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.id);
    }
}

type EventPredicate = fn(&Value) -> bool;

#[derive(Clone, Copy)]
enum EventBuffer {
    Bounded,
    Lossless,
}

/// A subscriber's sending half: bounded by capacity and bytes, or lossless.
enum EventSender {
    Bounded(mpsc::Sender<(Value, usize)>),
    Lossless(mpsc::UnboundedSender<Value>),
}

impl EventSender {
    fn is_closed(&self) -> bool {
        match self {
            Self::Bounded(tx) => tx.is_closed(),
            Self::Lossless(tx) => tx.is_closed(),
        }
    }
}

enum EventReceiver {
    Bounded(mpsc::Receiver<(Value, usize)>),
    Lossless(mpsc::UnboundedReceiver<Value>),
}

struct Subscriber {
    tx: EventSender,
    queued_bytes: Arc<[AtomicUsize; 2]>,
    lost: Arc<AtomicBool>,
    predicate: Option<EventPredicate>,
}

/// A subscriber's event queue. Reading an event frees its share of the queue's byte budget.
pub struct Events {
    rx: EventReceiver,
    queued_bytes: Arc<[AtomicUsize; 2]>,
    lost: Arc<AtomicBool>,
}

impl Events {
    pub(crate) async fn recv(&mut self) -> Option<Value> {
        let queued = match &mut self.rx {
            EventReceiver::Bounded(rx) => rx.recv().await,
            EventReceiver::Lossless(rx) => return rx.recv().await,
        }?;
        Some(self.release(queued))
    }

    pub(crate) fn try_recv(&mut self) -> Result<Value, mpsc::error::TryRecvError> {
        let queued = match &mut self.rx {
            EventReceiver::Bounded(rx) => rx.try_recv(),
            EventReceiver::Lossless(rx) => return rx.try_recv(),
        }?;
        Ok(self.release(queued))
    }

    pub(crate) fn has_lost_events(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    fn release(&self, (event, size): (Value, usize)) -> Value {
        self.queued_bytes[event_class(&event)].fetch_sub(size, Ordering::Relaxed);
        event
    }
}

fn event_class(event: &Value) -> usize {
    usize::from(event["method"] == "log.entryAdded")
}
type WsSink = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    Message,
>;

/// A connected BiDi session socket; the reader task stops when the client is dropped.
pub struct BidiClient {
    sink: tokio::sync::Mutex<WsSink>,
    pending: Pending,
    buffered_events: Arc<Mutex<Vec<Subscriber>>>,
    pub(crate) lost_events: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    next_id: AtomicU64,
    reader: AbortOnDrop,
}

impl BidiClient {
    /// Connects to a BiDi WebSocket URL and starts the reader task.
    pub async fn connect(url: &str) -> Result<Self, String> {
        Self::connect_with_options(url, &[], &crate::tls::TrustOptions::default()).await
    }

    /// Connects with the supplied headers and TLS trust settings, waiting at most ten seconds for
    /// the handshake so a stalled endpoint cannot hang the daemon.
    pub async fn connect_with_options(
        url: &str,
        headers: &[(String, String)],
        trust: &crate::tls::TrustOptions,
    ) -> Result<Self, String> {
        let config = crate::native::connect::websocket_config();
        let request = crate::native::connect::Endpoint::websocket_request(url, headers)?;
        let connector = if url::Url::parse(url).is_ok_and(|url| url.scheme() == "wss") {
            crate::tls::tungstenite_connector(trust)?
        } else {
            None
        };
        let ws = tokio::time::timeout(
            CONNECT_TIMEOUT,
            crate::native::cdp::proxy::connect(request, Some(config), connector),
        )
        .await
        .map_err(|_| {
            format!(
                "BiDi connect timed out after {} seconds",
                CONNECT_TIMEOUT.as_secs()
            )
        })?
        .map_err(|error| format!("BiDi connect failed: {error}"))?;
        Ok(Self::from_stream(ws, 1))
    }

    /// Starts a client on an existing socket with the specified first command ID.
    pub fn from_stream(
        ws: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        first_id: u64,
    ) -> Self {
        let (sink, mut stream) = ws.split();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let buffered_events = Arc::new(Mutex::new(Vec::<Subscriber>::new()));
        let lost_events = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let (p, subscribers, lost, reader_closed) = (
            pending.clone(),
            buffered_events.clone(),
            lost_events.clone(),
            closed.clone(),
        );
        let reader = tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                match v["type"].as_str() {
                    Some("event") => {
                        let size = text.len();
                        let class = event_class(&v);
                        subscribers.lock().unwrap().retain(|subscriber| {
                            if subscriber.tx.is_closed() {
                                return false;
                            }
                            if subscriber.predicate.is_some_and(|matches| !matches(&v)) {
                                return true;
                            }
                            match &subscriber.tx {
                                EventSender::Lossless(tx) => tx.send(v.clone()).is_ok(),
                                EventSender::Bounded(tx) => {
                                    let queued = &subscriber.queued_bytes[class];
                                    let fits = queued.fetch_add(size, Ordering::Relaxed) + size
                                        <= BUFFERED_EVENT_BYTES[class];
                                    if fits && tx.try_send((v.clone(), size)).is_ok() {
                                        return true;
                                    }
                                    queued.fetch_sub(size, Ordering::Relaxed);
                                    if tx.is_closed() {
                                        return false;
                                    }
                                    if class == 0 {
                                        lost.store(true, Ordering::Release);
                                        subscriber.lost.store(true, Ordering::Release);
                                    }
                                    class != 0 || subscriber.predicate.is_none()
                                }
                            }
                        });
                    }
                    Some(kind @ ("success" | "error")) => {
                        let Some(tx) = v["id"]
                            .as_u64()
                            .and_then(|id| p.lock().unwrap().remove(&id))
                        else {
                            continue;
                        };
                        let _ = tx.send(if kind == "success" {
                            Ok(v["result"].clone())
                        } else {
                            Err(BidiError {
                                code: Some(safe_error_code(v["error"].as_str())),
                                message: sanitize_error_message(
                                    v["message"].as_str().unwrap_or(""),
                                ),
                            })
                        });
                    }
                    _ => {}
                }
            }
            reader_closed.store(true, Ordering::Release);
            p.lock().unwrap().clear();
            subscribers.lock().unwrap().clear();
        });
        Self {
            sink: tokio::sync::Mutex::new(sink),
            pending,
            buffered_events,
            lost_events,
            closed,
            next_id: AtomicU64::new(first_id),
            reader: AbortOnDrop(reader),
        }
    }

    pub fn take_event_loss(&self) -> bool {
        self.lost_events.swap(false, Ordering::AcqRel)
    }

    #[allow(dead_code)]
    pub(crate) fn subscribe_buffered(&self) -> Events {
        self.subscribe_events(None, EventBuffer::Bounded)
    }

    /// Subscribes to matching events. A non-log overflow closes the subscription.
    pub(crate) fn subscribe_matching(&self, predicate: fn(&Value) -> bool) -> Events {
        self.subscribe_events(Some(predicate), EventBuffer::Bounded)
    }

    /// Subscribes to matching events that are never dropped and never evict the subscriber.
    pub(crate) fn subscribe_matching_lossless(&self, predicate: EventPredicate) -> Events {
        self.subscribe_events(Some(predicate), EventBuffer::Lossless)
    }

    fn subscribe_events(&self, predicate: Option<EventPredicate>, buffer: EventBuffer) -> Events {
        let queued_bytes = Arc::<[AtomicUsize; 2]>::default();
        let lost = Arc::new(AtomicBool::new(false));
        let (tx, rx) = match buffer {
            EventBuffer::Bounded => {
                let (tx, rx) = mpsc::channel(BUFFERED_EVENT_CAPACITY);
                (EventSender::Bounded(tx), EventReceiver::Bounded(rx))
            }
            EventBuffer::Lossless => {
                let (tx, rx) = mpsc::unbounded_channel();
                (EventSender::Lossless(tx), EventReceiver::Lossless(rx))
            }
        };
        let mut subscribers = self.buffered_events.lock().unwrap();
        if !self.closed.load(Ordering::Acquire) {
            subscribers.push(Subscriber {
                tx,
                queued_bytes: queued_bytes.clone(),
                lost: lost.clone(),
                predicate,
            });
        }
        Events {
            rx,
            queued_bytes,
            lost,
        }
    }

    /// Stops the reader, as a closed socket does.
    #[cfg(test)]
    pub(crate) fn stop_reader(&self) {
        self.reader.0.abort();
    }

    /// Closes the WebSocket and wakes pending commands even if handles remain.
    pub async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.reader.0.abort();
        self.pending.lock().unwrap().clear();
        self.buffered_events.lock().unwrap().clear();
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            let _ = self.sink.lock().await.close().await;
        })
        .await;
    }

    /// Returns whether the BiDi WebSocket reader has stopped.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.reader.0.is_finished()
    }

    /// Sends a command with the default 30s timeout and returns its `result`.
    pub async fn send(&self, method: &str, params: Value) -> Result<Value, String> {
        self.send_raw(method, params)
            .await
            .map_err(|e| e.to_string())
    }

    pub(crate) async fn send_raw(&self, method: &str, params: Value) -> Result<Value, BidiError> {
        self.send_with_deadline(method, params, Some(DEFAULT_TIMEOUT))
            .await
    }

    /// Sends a command and fails with a timeout error if no reply arrives in time.
    pub async fn send_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.send_with_deadline(method, params, Some(timeout))
            .await
            .map_err(|e| e.to_string())
    }

    /// Sends a command and waits for its reply, leaving the deadline to the caller.
    /// Use it when an enclosing timeout already bounds the command, so the client's
    /// own default cannot cut the wait short.
    pub async fn send_without_deadline(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        self.send_without_deadline_raw(method, params)
            .await
            .map_err(|e| e.to_string())
    }

    pub(crate) async fn send_without_deadline_raw(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, BidiError> {
        self.send_with_deadline(method, params, None).await
    }

    async fn send_with_deadline(
        &self,
        method: &str,
        params: Value,
        deadline: Option<Duration>,
    ) -> Result<Value, BidiError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let _command = PendingCommand {
            pending: &self.pending,
            id,
        };
        if self.is_closed() {
            return Err("BiDi connection closed".to_string().into());
        }
        let body = json!({"id": id, "method": method, "params": params}).to_string();
        self.sink
            .lock()
            .await
            .send(Message::Text(body))
            .await
            .map_err(|e| format!("BiDi send failed: {e}"))?;
        let reply = async {
            rx.await
                .map_err(|_| BidiError::from("BiDi connection closed".to_string()))?
        };
        match deadline {
            Some(deadline) => tokio::time::timeout(deadline, reply)
                .await
                .map_err(|_| format!("BiDi command {method} timed out"))?,
            None => reply.await,
        }
    }

    /// Sends a command without registering a response waiter.
    pub async fn send_no_wait(&self, method: &str, params: Value) -> Result<(), String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if self.is_closed() {
            return Err("BiDi connection closed".to_string());
        }
        let body = json!({"id": id, "method": method, "params": params}).to_string();
        self.sink
            .lock()
            .await
            .send(Message::Text(body))
            .await
            .map_err(|e| format!("BiDi send failed: {e}"))
    }

    /// Runs `script.callFunction` in a browsing context and returns the decoded result.
    pub async fn call_function(
        &self,
        context: &str,
        js: &str,
        this: Option<Value>,
        args: Vec<Value>,
    ) -> Result<Value, String> {
        self.call_function_target(json!({"context": context}), js, this, args, DEFAULT_TIMEOUT)
            .await
    }

    /// Runs a function with a bounded timeout, including cleanup of a timed-out request.
    pub(crate) async fn call_function_timeout(
        &self,
        context: &str,
        js: &str,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.call_function_target(json!({"context": context}), js, None, vec![], timeout)
            .await
    }

    /// Runs a function in a named sandbox with a bounded timeout.
    pub(crate) async fn call_function_in_sandbox_timeout(
        &self,
        context: &str,
        sandbox: &str,
        js: &str,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.call_function_target(
            json!({"context": context, "sandbox": sandbox}),
            js,
            None,
            vec![],
            timeout,
        )
        .await
    }

    /// Runs a function in a named sandbox, isolated from the page's JavaScript globals.
    pub(crate) async fn call_function_in_sandbox(
        &self,
        context: &str,
        sandbox: &str,
        js: &str,
        args: Vec<Value>,
    ) -> Result<Value, String> {
        self.call_function_target(
            json!({"context": context, "sandbox": sandbox}),
            js,
            None,
            args,
            DEFAULT_TIMEOUT,
        )
        .await
    }

    /// Runs a function in a named sandbox with an optional `this` remote reference and arguments.
    pub(crate) async fn call_function_in_sandbox_with_this(
        &self,
        context: &str,
        sandbox: &str,
        js: &str,
        this: Option<Value>,
        args: Vec<Value>,
    ) -> Result<Value, String> {
        self.call_function_target(
            json!({"context": context, "sandbox": sandbox}),
            js,
            this,
            args,
            DEFAULT_TIMEOUT,
        )
        .await
    }

    /// Runs a function in a named sandbox and requests serialized walker output.
    pub(crate) async fn call_function_in_sandbox_serialized(
        &self,
        context: &str,
        sandbox: &str,
        js: &str,
        args: Vec<Value>,
        serialization_options: Value,
    ) -> Result<Value, String> {
        self.call_function_target_serialized(
            json!({"context": context, "sandbox": sandbox}),
            js,
            None,
            args,
            serialization_options,
            DEFAULT_TIMEOUT,
        )
        .await
    }

    /// Runs a function in a named sandbox with `this` set to a remote object reference.
    pub(crate) async fn call_function_on_in_sandbox(
        &self,
        context: &str,
        sandbox: &str,
        js: &str,
        this: Value,
    ) -> Result<Value, String> {
        self.call_function_in_sandbox_with_this(context, sandbox, js, Some(this), Vec::new())
            .await
    }

    /// Runs a function in `context` with no `this`, telling a script that threw
    /// apart from a failed command.
    pub(crate) async fn run_function_in_context(
        &self,
        context: &str,
        js: &str,
        args: Vec<Value>,
    ) -> Result<Script, BidiError> {
        self.script_call(
            json!({"context": context}),
            js,
            None,
            args,
            None,
            DEFAULT_TIMEOUT,
        )
        .await
    }

    /// Runs a function in `context` with `this` set to a remote object
    /// reference, telling a script that threw apart from a failed command.
    pub(crate) async fn run_function(
        &self,
        context: &str,
        js: &str,
        this: Value,
        args: Vec<Value>,
    ) -> Result<Script, BidiError> {
        self.script_call(
            json!({"context": context}),
            js,
            Some(this),
            args,
            None,
            DEFAULT_TIMEOUT,
        )
        .await
    }

    async fn call_function_target(
        &self,
        target: Value,
        js: &str,
        this: Option<Value>,
        args: Vec<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        match self
            .script_call(target, js, this, args, None, timeout)
            .await
            .map_err(|e| e.to_string())?
        {
            Script::Returned(value) => Ok(value),
            Script::Threw(text) => Err(text),
        }
    }

    async fn call_function_target_serialized(
        &self,
        target: Value,
        js: &str,
        this: Option<Value>,
        args: Vec<Value>,
        serialization_options: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        match self
            .script_call(target, js, this, args, Some(serialization_options), timeout)
            .await
            .map_err(|e| e.to_string())?
        {
            Script::Returned(value) => Ok(value),
            Script::Threw(text) => Err(text),
        }
    }

    async fn script_call(
        &self,
        target: Value,
        js: &str,
        this: Option<Value>,
        args: Vec<Value>,
        serialization_options: Option<Value>,
        timeout: Duration,
    ) -> Result<Script, BidiError> {
        let mut params = json!({
            "functionDeclaration": js,
            "target": target,
            "arguments": args.iter().map(LocalValue::from).collect::<Vec<_>>(),
            "awaitPromise": true,
            "resultOwnership": "none",
        });
        if let Some(options) = serialization_options {
            params["serializationOptions"] = options;
        }
        if let Some(t) = this {
            params["this"] = t;
        }
        let r = self
            .send_with_deadline("script.callFunction", params, Some(timeout))
            .await?;
        if r["type"] == "exception" {
            return Ok(Script::Threw(
                r["exceptionDetails"]["text"]
                    .as_str()
                    .unwrap_or("script exception")
                    .to_string(),
            ));
        }
        Ok(Script::Returned(remote_to_json(&r["result"])))
    }
}

/// What a function the browser ran ended with.
pub(crate) enum Script {
    Returned(Value),
    /// The script threw; the text is the page's.
    Threw(String),
}

/// Decodes a BiDi RemoteValue to plain JSON; undecodable values become null.
pub fn remote_to_json(v: &Value) -> Value {
    serde_json::from_value::<RemoteValue>(v.clone())
        .map(Value::from)
        .unwrap_or(Value::Null)
}

/// Returns the JavaScript token for a value JSON cannot carry, such as `undefined`, `NaN` or `10n`.
pub fn unserializable(v: &Value) -> Option<String> {
    let val = &v["value"];
    match v["type"].as_str() {
        Some("undefined") => Some("undefined".to_string()),
        Some("bigint") => val.as_str().map(|n| format!("{n}n")),
        Some("number") => val.as_str().map(str::to_string),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    async fn mock() -> (String, TcpListener) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        (format!("ws://{}", l.local_addr().unwrap()), l)
    }

    #[tokio::test]
    async fn matching_id_resolves_and_error_surfaces() {
        let (url, l) = mock().await;
        let server = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            for i in 0..2 {
                let m: Value =
                    serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                        .unwrap();
                let id = m["id"].clone();
                let reply = if i == 0 {
                    json!({"type":"success","id":id,"result":{"ok":true}})
                } else {
                    json!({"type":"error","id":id,"error":"no such frame","message":"gone"})
                };
                ws.send(Message::Text(reply.to_string())).await.unwrap();
            }
        });
        let c = BidiClient::connect(&url).await.unwrap();
        assert_eq!(c.send("a.b", json!({})).await.unwrap(), json!({"ok":true}));
        let e = c.send("a.c", json!({})).await.unwrap_err();
        assert_eq!(e, "no such frame: gone");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn redacted_errors_keep_only_the_validated_code() {
        let (url, listener) = mock().await;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let replies = [
                ("Bad Code!", "user=admin password=hunter2"),
                ("session not created", "user=admin password=hunter2"),
                ("session not created", ""),
            ];
            for (code, message) in replies {
                let request: Value = serde_json::from_str(
                    &websocket
                        .next()
                        .await
                        .unwrap()
                        .unwrap()
                        .into_text()
                        .unwrap(),
                )
                .unwrap();
                let reply =
                    json!({"type":"error","id":request["id"],"error":code,"message":message});
                websocket
                    .send(Message::Text(reply.to_string()))
                    .await
                    .unwrap();
            }
        });
        let client = BidiClient::connect(&url).await.unwrap();
        let invalid = client.send_raw("session.new", json!({})).await.unwrap_err();
        assert_eq!(invalid.code.as_deref(), Some("protocol error"));
        assert_eq!(invalid.redacted(), "protocol error");
        let valid = client.send_raw("session.new", json!({})).await.unwrap_err();
        assert_eq!(valid.redacted(), "session not created");
        let bare = client.send_raw("session.new", json!({})).await.unwrap_err();
        assert_eq!(bare.to_string(), "session not created");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn event_reaches_subscribers_and_does_not_resolve_command() {
        let (url, l) = mock().await;
        let server = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            let m: Value =
                serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                    .unwrap();
            let id = m["id"].clone();
            ws.send(Message::Text(
                json!({"type":"event","method":"x.y","params":{"id":id}}).to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type":"success","id":id,"result":{}}).to_string(),
            ))
            .await
            .unwrap();
        });
        let c = BidiClient::connect(&url).await.unwrap();
        let mut ev = c.subscribe_buffered();
        let r = c.send("a.b", json!({})).await.unwrap();
        assert_eq!(r, json!({}));
        assert_eq!(ev.recv().await.unwrap()["method"], "x.y");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_log_flood_is_dropped_without_losing_other_events() {
        let (url, l) = mock().await;
        let server = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            let text = "x".repeat(3 << 20);
            let log = json!({"type":"event","method":"log.entryAdded","params":{"text":text}});
            for _ in 0..2 {
                let m: Value =
                    serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                        .unwrap();
                for _ in 0..4 {
                    ws.send(Message::Text(log.to_string())).await.unwrap();
                }
                for reply in [
                    json!({"type":"event","method":"x.y","params":{}}),
                    json!({"type":"success","id":m["id"],"result":{}}),
                ] {
                    ws.send(Message::Text(reply.to_string())).await.unwrap();
                }
            }
        });
        let c = BidiClient::connect(&url).await.unwrap();
        let mut events = c.subscribe_buffered();
        for _ in 0..2 {
            c.send("a.b", json!({})).await.unwrap();
            let mut methods = Vec::new();
            while let Ok(event) = events.try_recv() {
                methods.push(event["method"].as_str().unwrap().to_string());
            }
            assert_eq!(methods, ["log.entryAdded", "log.entryAdded", "x.y"]);
        }
        assert!(!c.take_event_loss());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_lossless_subscription_keeps_every_matching_event_past_the_capacity() {
        let (url, l) = mock().await;
        let server = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            let m: Value =
                serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap())
                    .unwrap();
            for index in 0..=BUFFERED_EVENT_CAPACITY {
                let event =
                    json!({"type":"event","method":"blocked.request","params":{"index":index}});
                ws.send(Message::Text(event.to_string())).await.unwrap();
                if index % 1024 == 0 {
                    let log =
                        json!({"type":"event","method":"log.entryAdded","params":{"index":index}});
                    ws.send(Message::Text(log.to_string())).await.unwrap();
                }
            }
            let reply = json!({"type":"success","id":m["id"],"result":{}});
            ws.send(Message::Text(reply.to_string())).await.unwrap();
            let _ = ws.next().await;
        });
        let c = BidiClient::connect(&url).await.unwrap();
        let mut events =
            c.subscribe_matching_lossless(|event| event["method"] == "blocked.request");
        c.send("a.b", json!({})).await.unwrap();
        let mut indexes = Vec::new();
        while let Ok(event) = events.try_recv() {
            assert_eq!(event["method"], "blocked.request");
            indexes.push(event["params"]["index"].as_u64().unwrap());
        }
        assert_eq!(indexes.len(), BUFFERED_EVENT_CAPACITY + 1);
        assert_eq!(indexes.first(), Some(&0));
        assert_eq!(indexes.last(), Some(&(BUFFERED_EVENT_CAPACITY as u64)));
        assert!(!events.has_lost_events());
        server.abort();
    }

    #[tokio::test]
    async fn unanswered_command_times_out() {
        let (url, l) = mock().await;
        let server = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            let _ = ws.next().await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        });
        let c = BidiClient::connect(&url).await.unwrap();
        let e = c
            .send_timeout("a.b", json!({}), Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(e.contains("timed out"), "{e}");
        server.abort();
    }

    #[tokio::test]
    async fn oversized_incoming_message_closes_connection() {
        let (url, listener) = mock().await;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let limit = crate::native::connect::websocket_config()
                .max_message_size
                .unwrap() as u64;
            let mut frame = vec![0x81, 0x7f];
            frame.extend_from_slice(&(limit + 1).to_be_bytes());
            websocket.get_mut().write_all(&frame).await.unwrap();
            std::future::pending::<()>().await;
            drop(websocket);
        });
        let client = BidiClient::connect(&url).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while !client.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn cancelling_a_sent_command_releases_its_pending_reply() {
        let (url, listener) = mock().await;
        let (received, confirmed) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = socket.next().await.unwrap().unwrap();
            received.send(()).unwrap();
            let _ = socket.next().await;
        });
        let client = BidiClient::connect(&url).await.unwrap();
        let mut command = Box::pin(client.send_without_deadline_raw("test.pending", json!({})));
        tokio::select! {
            result = &mut command => panic!("unexpected reply: {result:?}"),
            got = confirmed => got.unwrap(),
        }
        assert_eq!(client.pending.lock().unwrap().len(), 1);
        drop(command);
        assert!(client.pending.lock().unwrap().is_empty());
        server.abort();
    }

    #[test]
    fn plain_json_becomes_local_values() {
        let to_local = |v: &Value| serde_json::to_value(LocalValue::from(v)).unwrap();
        assert_eq!(to_local(&json!(3)), json!({"type": "number", "value": 3}));
        assert_eq!(
            to_local(&json!(["a"])),
            json!({"type": "array", "value": [{"type": "string", "value": "a"}]})
        );
        let node = json!({"sharedId": "n"});
        assert_eq!(to_local(&node), node);
    }

    #[test]
    fn remote_values_decode() {
        let node = json!({"type":"node","sharedId":"n1","value":{"nodeType":1}});
        assert_eq!(remote_to_json(&node), json!({"sharedId":"n1"}));
        let win = json!({"type":"window","value":{"context":"ctx-9"}});
        assert_eq!(remote_to_json(&win), json!("ctx-9"));
        let nested = json!({"type":"array","value":[
            {"type":"number","value":1},
            {"type":"object","value":[["k",{"type":"string","value":"v"}],
                ["a",{"type":"array","value":[{"type":"null"}]}]]}
        ]});
        assert_eq!(remote_to_json(&nested), json!([1, {"k":"v","a":[null]}]));

        let non_json = json!({"type":"array","value":[
            {"type":"number","value":"NaN"},
            {"type":"number","value":"Infinity"},
            {"type":"number","value":"-Infinity"},
            {"type":"number","value":"-0"},
            {"type":"bigint","value":"10"},
            {"type":"object","value":[["nested",{"type":"bigint","value":"20"}]]}
        ]});
        assert_eq!(
            remote_to_json(&non_json),
            json!([null, null, null, null, null, {"nested": null}])
        );
    }

    #[tokio::test]
    async fn serialized_sandbox_call_sets_walker_limits_only_for_the_serialized_path() {
        let (url, listener) = mock().await;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let request: Value = serde_json::from_str(
                &websocket
                    .next()
                    .await
                    .unwrap()
                    .unwrap()
                    .into_text()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(request["method"], "script.callFunction");
            assert_eq!(
                request["params"]["serializationOptions"],
                json!({"maxDomDepth": 0, "maxObjectDepth": null})
            );
            websocket
                .send(Message::Text(
                    json!({"type":"success","id":request["id"],"result":{"type":"success","result":{"type":"object","value":[]}}})
                        .to_string(),
                ))
                .await
                .unwrap();
        });
        let client = BidiClient::connect(&url).await.unwrap();
        let result = client
            .call_function_in_sandbox_serialized(
                "ctx-1",
                "agent-browser",
                "() => 1",
                vec![],
                json!({"maxDomDepth": 0, "maxObjectDepth": null}),
            )
            .await
            .unwrap();
        assert_eq!(result, json!({}));
        server.await.unwrap();
    }

    #[test]
    fn server_errors_hide_url_credentials_queries_and_authorization_tokens() {
        let message = sanitize_error_message(
            "Failed to open wss://user:secret@example.com:9222/session/abc?token=xyz \
             with Bearer abc.def Authorization: Basic dXNlcjpwYXNz",
        );
        assert_eq!(
            message,
            "Failed to open wss://example.com:9222/session/abc with Bearer [redacted] Authorization: [redacted] [redacted]"
        );
        assert!(!message.contains("secret"));
        assert!(!message.contains("token=xyz"));
        assert!(!message.contains("abc.def"));
        assert!(!message.contains("dXNlcjpwYXNz"));
    }

    #[test]
    fn server_errors_are_capped() {
        let message = sanitize_error_message(&"x".repeat(4000));
        assert_eq!(message.chars().count(), MAX_ERROR_MESSAGE_CHARS);
        assert!(message.ends_with("..."));
    }

    #[test]
    fn untrusted_error_codes_become_short_ascii_tokens() {
        for code in [
            "no such frame",
            "invalid session id",
            "unknown command",
            "no such request",
            "session not created",
        ] {
            assert_eq!(safe_error_code(Some(code)), code);
        }
        assert_eq!(safe_error_code(Some("  No Such Frame ")), "no such frame");
        assert_eq!(safe_error_code(None), "protocol error");
        assert_eq!(safe_error_code(Some("")), "protocol error");
        let boundary = "a".repeat(MAX_ERROR_CODE_CHARS);
        assert_eq!(safe_error_code(Some(&boundary)), boundary);
        let oversized = "a".repeat(MAX_ERROR_CODE_CHARS + 1);
        for malformed in [
            oversized.as_str(),
            "token=abc",
            "<b>",
            "no\nsuch frame",
            "no such främe",
            "no_such_frame",
        ] {
            assert_eq!(safe_error_code(Some(malformed)), "protocol error");
        }
    }

    #[test]
    fn scrub_token_keeps_the_host_and_path() {
        assert_eq!(
            scrub_token("https://user:pw@host.test:81/a/b?q=1#frag"),
            "https://host.test:81/a/b"
        );
        assert_eq!(scrub_token("/session/abc?token=x"), "/session/abc");
        assert_eq!(scrub_token("plain"), "plain");
    }

    /// A CONNECT proxy in front of `upstream`, recording each request line so a
    /// client that dials the destination directly cannot reach the server.
    async fn tunnel_proxy(upstream: u16) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                        let Ok(read) = client.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        head.extend_from_slice(&chunk[..read]);
                    }
                    recorded.lock().unwrap().push(
                        String::from_utf8_lossy(&head)
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .to_string(),
                    );
                    let Ok(mut upstream) =
                        tokio::net::TcpStream::connect(("127.0.0.1", upstream)).await
                    else {
                        return;
                    };
                    if client
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });
        (port, seen)
    }

    #[tokio::test]
    async fn the_negotiated_websocket_upgrade_routes_through_the_environment_proxy() {
        let server = crate::native::test_wire::spawn_ws(|message: Value| {
            let id = message.get("id").cloned()?;
            Some(json!({"type": "success", "id": id, "result": {}}))
        })
        .await;
        let (proxy_port, seen) = tunnel_proxy(server.port).await;
        const VARS: [&str; 8] = [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
            "NO_PROXY",
            "no_proxy",
        ];
        let guard = crate::test_utils::EnvGuard::new(&VARS);
        for name in VARS {
            guard.remove(name);
        }
        // An empty uppercase variable falls through to the lowercase one.
        guard.set("HTTP_PROXY", "");
        guard.set("http_proxy", &format!("http://127.0.0.1:{proxy_port}"));

        let client = BidiClient::connect("ws://bidi.proxy.test:9222/session")
            .await
            .expect("the upgrade must tunnel through the proxy");
        client
            .send("session.status", json!({}))
            .await
            .expect("the tunneled session answers");
        drop(client);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(
            seen[0].starts_with("CONNECT bidi.proxy.test:9222 "),
            "{seen:?}"
        );
    }
}
