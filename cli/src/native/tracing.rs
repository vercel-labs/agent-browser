use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use super::cdp::client::CdpClient;
use super::cdp::types::session_matches;

const MAX_PROFILE_EVENTS: usize = 5_000_000;

/// The only CDP methods a stop waits for. Both stops tap exactly these, so a
/// busy page's unrelated traffic cannot crowd tracing chunks, nor the
/// `Tracing.tracingComplete` that ends the wait, out of the queue.
const TRACING_STOP_METHODS: &[&str] = &["Tracing.dataCollected", "Tracing.tracingComplete"];

/// Depth of the profiler stop tap. The receiver drains it continuously, so it
/// only overflows when the profiler itself outruns the collector; the loss flag
/// then warns instead of saving a silently truncated profile.
const TRACING_TAP_BUFFER: usize = 4096;

/// How often the profiler stop wakes to read the tap's loss flag, since a lost
/// event (possibly the completion itself) never arrives to wake the wait.
const TAP_LOSS_POLL: tokio::time::Duration = tokio::time::Duration::from_millis(100);

const DEFAULT_PROFILER_CATEGORIES: &[&str] = &[
    "devtools.timeline",
    "disabled-by-default-devtools.timeline",
    "disabled-by-default-devtools.timeline.frame",
    "disabled-by-default-devtools.timeline.stack",
    "v8.execute",
    "disabled-by-default-v8.cpu_profiler",
    "disabled-by-default-v8.cpu_profiler.hires",
    "v8",
    "disabled-by-default-v8.runtime_stats",
    "blink",
    "blink.user_timing",
    "latencyInfo",
    "renderer.scheduler",
    "sequence_manager",
    "toplevel",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorder {
    Trace,
    Profiler,
}

impl Recorder {
    fn label(self) -> &'static str {
        match self {
            Recorder::Trace => "trace",
            Recorder::Profiler => "profiler",
        }
    }

    fn stop_command(self) -> &'static str {
        match self {
            Recorder::Trace => "trace stop",
            Recorder::Profiler => "profiler stop",
        }
    }

    fn progress_noun(self) -> &'static str {
        match self {
            Recorder::Trace => "tracing",
            Recorder::Profiler => "profiling",
        }
    }

    fn active_noun(self) -> &'static str {
        match self {
            Recorder::Trace => "Tracing",
            Recorder::Profiler => "Profiling",
        }
    }
}

fn ensure_startable(active: Option<Recorder>, want: Recorder) -> Result<(), String> {
    match active {
        None => Ok(()),
        Some(a) if a == want => Err(format!("{} already active", want.active_noun())),
        Some(other) => Err(format!(
            "A {} recording is already active; stop it with '{}' before starting the {}",
            other.label(),
            other.stop_command(),
            want.label()
        )),
    }
}

fn ensure_stoppable(active: Option<Recorder>, want: Recorder) -> Result<(), String> {
    match active {
        Some(a) if a == want => Ok(()),
        Some(other) => Err(format!(
            "No {} recording in progress (a {} recording is active; use '{}')",
            want.label(),
            other.label(),
            other.stop_command()
        )),
        None => Err(format!("No {} in progress", want.progress_noun())),
    }
}

pub struct TracingState {
    pub active: Option<Recorder>,
    pub events: Vec<Value>,
    pub events_dropped: bool,
}

impl TracingState {
    pub fn new() -> Self {
        Self {
            active: None,
            events: Vec::new(),
            events_dropped: false,
        }
    }
}

pub async fn trace_start(
    client: &CdpClient,
    session_id: &str,
    tracing_state: &mut TracingState,
) -> Result<Value, String> {
    ensure_startable(tracing_state.active, Recorder::Trace)?;

    client
        .send_command(
            "Tracing.start",
            Some(json!({
                "traceConfig": {
                    "recordMode": "recordContinuously",
                },
                "transferMode": "ReturnAsStream",
            })),
            Some(session_id),
        )
        .await?;

    tracing_state.active = Some(Recorder::Trace);
    tracing_state.events.clear();
    tracing_state.events_dropped = false;

    Ok(json!({ "started": true }))
}

pub async fn trace_stop(
    client: &CdpClient,
    session_id: &str,
    tracing_state: &mut TracingState,
    path: Option<&str>,
) -> Result<Value, String> {
    ensure_stoppable(tracing_state.active, Recorder::Trace)?;

    // Subscribe before stopping. A tap on the two tracing methods is fed before
    // the lossy broadcast, so unrelated events on a busy page neither drop
    // `Tracing.dataCollected` chunks nor lose the `Tracing.tracingComplete` that
    // ends the wait.
    let mut rx = client.subscribe_methods(TRACING_STOP_METHODS);

    client
        .send_command_no_params("Tracing.end", Some(session_id))
        .await?;
    tracing_state.active = None;

    // Collect trace data with timeout
    let mut trace_events: Vec<Value> = Vec::new();
    let mut stream_handle: Option<String> = None;

    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(30);

    loop {
        let result = tokio::time::timeout_at(deadline, rx.recv()).await;

        match result {
            Ok(Some(event)) => {
                if !session_matches(Some(session_id), event.session_id.as_deref()) {
                    continue;
                }
                match event.method.as_str() {
                    "Tracing.dataCollected" => {
                        if let Some(arr) = event.params.get("value").and_then(|v| v.as_array()) {
                            trace_events.extend(arr.iter().cloned());
                        }
                    }
                    "Tracing.tracingComplete" => {
                        stream_handle = event
                            .params
                            .get("stream")
                            .and_then(|v| v.as_str())
                            .map(String::from);
                        break;
                    }
                    _ => {}
                }
            }
            // The tap ends when the CDP reader exits, so the wait ends instead of
            // running out the deadline.
            Ok(None) => break,
            Err(_) => {
                return Err("Tracing stop timed out after 30s".to_string());
            }
        }
    }

    // If ReturnAsStream mode was used, read trace data from the IO stream
    if let Some(handle) = stream_handle {
        let stream_data = if trace_events.is_empty() {
            read_io_stream(client, session_id, &handle).await.map(Some)
        } else {
            Ok(None)
        };
        let _ = client
            .send_command(
                "IO.close",
                Some(json!({ "handle": handle })),
                Some(session_id),
            )
            .await;
        if let Some(stream_data) = stream_data? {
            if let Ok(parsed) = serde_json::from_str::<Value>(&stream_data) {
                if let Some(events) = parsed.get("traceEvents").and_then(|v| v.as_array()) {
                    trace_events.extend(events.iter().cloned());
                }
            } else {
                // Try parsing as newline-delimited JSON
                for line in stream_data.lines() {
                    if let Ok(val) = serde_json::from_str::<Value>(line) {
                        if let Some(events) = val.get("traceEvents").and_then(|v| v.as_array()) {
                            trace_events.extend(events.iter().cloned());
                        } else {
                            trace_events.push(val);
                        }
                    }
                }
            }
        }
    }

    let save_path = match path {
        Some(p) => p.to_string(),
        None => {
            let dir = get_traces_dir();
            let _ = std::fs::create_dir_all(&dir);
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            dir.join(format!("trace-{}.json", timestamp))
                .to_string_lossy()
                .to_string()
        }
    };

    let trace_json = json!({ "traceEvents": trace_events });
    let json_str = serde_json::to_string(&trace_json)
        .map_err(|e| format!("Failed to serialize trace: {}", e))?;
    std::fs::write(&save_path, json_str)
        .map_err(|e| format!("Failed to write trace to {}: {}", save_path, e))?;

    Ok(json!({ "path": save_path, "eventCount": trace_events.len() }))
}

pub async fn profiler_start(
    client: &CdpClient,
    session_id: &str,
    tracing_state: &mut TracingState,
    categories: Option<Vec<String>>,
) -> Result<Value, String> {
    ensure_startable(tracing_state.active, Recorder::Profiler)?;

    let cats: Vec<String> = categories.unwrap_or_else(|| {
        DEFAULT_PROFILER_CATEGORIES
            .iter()
            .map(|s| s.to_string())
            .collect()
    });

    client
        .send_command(
            "Tracing.start",
            Some(json!({
                "traceConfig": {
                    "includedCategories": cats,
                    "enableSampling": true,
                },
                "transferMode": "ReportEvents",
            })),
            Some(session_id),
        )
        .await?;

    tracing_state.active = Some(Recorder::Profiler);
    tracing_state.events.clear();
    tracing_state.events_dropped = false;

    Ok(json!({ "started": true }))
}

/// Reads the profiling stream until `Tracing.tracingComplete`, the tap ends, or
/// the deadline passes. The tap is bounded, so an event it dropped can be the
/// completion itself: once it reports a loss the wait ends with the chunks that
/// did arrive, rather than running out the deadline and failing the whole stop
/// with no profile saved.
async fn collect_profiler_chunks(
    rx: &mut tokio::sync::mpsc::Receiver<super::cdp::types::CdpEvent>,
    session_id: &str,
    tapped_out: &std::sync::atomic::AtomicBool,
    deadline: tokio::time::Instant,
) -> Result<(Vec<Value>, bool), String> {
    let mut events: Vec<Value> = Vec::new();
    let mut dropped = false;
    loop {
        // A lost event can be the completion itself, and a loss is not an event
        // that arrives to wake this wait, so wake on the flag regularly too.
        let wake = deadline.min(tokio::time::Instant::now() + TAP_LOSS_POLL);
        let result = tokio::time::timeout_at(wake, rx.recv()).await;

        match result {
            Ok(Some(event)) => {
                if !session_matches(Some(session_id), event.session_id.as_deref()) {
                    continue;
                }
                match event.method.as_str() {
                    "Tracing.dataCollected" => {
                        if let Some(arr) = event.params.get("value").and_then(|v| v.as_array()) {
                            if events.len() + arr.len() > MAX_PROFILE_EVENTS {
                                dropped = true;
                            } else {
                                events.extend(arr.iter().cloned());
                            }
                        }
                    }
                    "Tracing.tracingComplete" => {
                        break;
                    }
                    _ => {}
                }
                if tapped_out.load(Ordering::Acquire) {
                    while let Ok(event) = rx.try_recv() {
                        if !session_matches(Some(session_id), event.session_id.as_deref()) {
                            continue;
                        }
                        if event.method != "Tracing.dataCollected" {
                            continue;
                        }
                        if let Some(arr) = event.params.get("value").and_then(|v| v.as_array()) {
                            if events.len() + arr.len() > MAX_PROFILE_EVENTS {
                                dropped = true;
                            } else {
                                events.extend(arr.iter().cloned());
                            }
                        }
                    }
                    break;
                }
            }
            // The tap ends when the CDP reader exits, so the wait ends instead of
            // running out the deadline.
            Ok(None) => break,
            Err(_) => {
                if tapped_out.load(Ordering::Acquire) {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err("Profiler stop timed out after 30s".to_string());
                }
            }
        }
    }
    Ok((events, dropped))
}

pub async fn profiler_stop(
    client: &CdpClient,
    session_id: &str,
    tracing_state: &mut TracingState,
    path: Option<&str>,
) -> Result<Value, String> {
    ensure_stoppable(tracing_state.active, Recorder::Profiler)?;

    // Same tap as `trace_stop`, bounded so a profiler that outruns the collector
    // is reported through the loss flag rather than growing memory without limit.
    let (mut rx, tapped_out) =
        client.subscribe_methods_bounded_with_loss(TRACING_STOP_METHODS, TRACING_TAP_BUFFER);

    client
        .send_command_no_params("Tracing.end", Some(session_id))
        .await?;
    tracing_state.active = None;

    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(30);
    let (events, dropped) =
        collect_profiler_chunks(&mut rx, session_id, &tapped_out, deadline).await?;

    let lagged = tapped_out.load(Ordering::Acquire);

    let save_path = match path {
        Some(p) => p.to_string(),
        None => {
            let dir = get_profiles_dir();
            let _ = std::fs::create_dir_all(&dir);
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            dir.join(format!("profile-{}.json", timestamp))
                .to_string_lossy()
                .to_string()
        }
    };

    let clock_domain = get_clock_domain();
    let mut profile = json!({ "traceEvents": events });
    if let Some(cd) = clock_domain {
        profile
            .as_object_mut()
            .unwrap()
            .insert("metadata".to_string(), json!({ "clock-domain": cd }));
    }

    let json_str = serde_json::to_string(&profile)
        .map_err(|e| format!("Failed to serialize profile: {}", e))?;
    std::fs::write(&save_path, json_str)
        .map_err(|e| format!("Failed to write profile to {}: {}", save_path, e))?;

    let event_count = events.len();
    let mut result = json!({ "path": save_path, "eventCount": event_count });
    if lagged {
        result.as_object_mut().unwrap().insert(
            "warning".to_string(),
            Value::String(
                "Tracing event buffer overflowed while stopping; some events dropped".to_string(),
            ),
        );
    } else if dropped {
        result.as_object_mut().unwrap().insert(
            "warning".to_string(),
            Value::String(format!(
                "Events exceeded {} limit; some dropped",
                MAX_PROFILE_EVENTS
            )),
        );
    }

    Ok(result)
}

/// Read all data from a CDP IO stream handle.
async fn read_io_stream(
    client: &CdpClient,
    session_id: &str,
    handle: &str,
) -> Result<String, String> {
    let mut data = Vec::new();
    loop {
        let result = client
            .send_command(
                "IO.read",
                Some(json!({
                    "handle": handle,
                    "size": 1024 * 1024,
                })),
                Some(session_id),
            )
            .await?;

        data.extend(decode_io_chunk(&result)?);

        let eof = result.get("eof").and_then(|v| v.as_bool()).unwrap_or(true);
        if eof {
            break;
        }
    }
    String::from_utf8(data).map_err(|e| format!("Trace stream is not valid UTF-8: {}", e))
}

fn decode_io_chunk(result: &Value) -> Result<Vec<u8>, String> {
    let chunk = result
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "Trace IO.read response has no data".to_string())?;
    if result.get("base64Encoded").and_then(Value::as_bool) == Some(true) {
        STANDARD
            .decode(chunk)
            .map_err(|e| format!("Invalid base64 trace chunk: {}", e))
    } else {
        Ok(chunk.as_bytes().to_vec())
    }
}

fn get_clock_domain() -> Option<&'static str> {
    if cfg!(target_os = "linux") {
        Some("LINUX_CLOCK_MONOTONIC")
    } else if cfg!(target_os = "macos") {
        Some("MAC_MACH_ABSOLUTE_TIME")
    } else {
        None
    }
}

fn get_traces_dir() -> PathBuf {
    if let Some(home) = std::env::home_dir() {
        home.join(".agent-browser").join("tmp").join("traces")
    } else {
        std::env::temp_dir().join("agent-browser").join("traces")
    }
}

fn get_profiles_dir() -> PathBuf {
    if let Some(home) = std::env::home_dir() {
        home.join(".agent-browser").join("tmp").join("profiles")
    } else {
        std::env::temp_dir().join("agent-browser").join("profiles")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };

    struct MockTracingServer {
        client: CdpClient,
        closed: Arc<AtomicBool>,
        end_count: Arc<AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    async fn mock_tracing_client(
        chunks: Vec<Value>,
        fail_read: bool,
        collected_events: Vec<Value>,
    ) -> MockTracingServer {
        mock_tracing_client_with_burst(chunks, fail_read, collected_events, 0).await
    }

    /// `burst` unrelated CDP events are emitted while `Tracing.end` is in flight,
    /// before its response is written, so the shared broadcast channel (capacity
    /// 4096) overflows. The stop taps are fed before the broadcast, so the tracing
    /// events at the end of the same stream still arrive whole.
    async fn mock_tracing_client_with_burst(
        chunks: Vec<Value>,
        fail_read: bool,
        collected_events: Vec<Value>,
        burst: usize,
    ) -> MockTracingServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let closed = Arc::new(AtomicBool::new(false));
        let seen_close = closed.clone();
        let end_count = Arc::new(AtomicUsize::new(0));
        let seen_end = end_count.clone();
        let use_stream = !chunks.is_empty() || fail_read;
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut chunks = chunks.into_iter();
            while let Some(Ok(message)) = socket.next().await {
                let tokio_tungstenite::tungstenite::Message::Text(text) = message else {
                    break;
                };
                let command: Value = serde_json::from_str(&text).unwrap();
                let method = command["method"].as_str().unwrap();
                let mut response = json!({ "id": command["id"], "sessionId": "test" });
                if method == "IO.read" && fail_read {
                    response["error"] = json!({ "code": -32000, "message": "read failed" });
                } else {
                    response["result"] = match method {
                        "IO.read" => chunks.next().expect("an expected IO.read"),
                        "IO.close" => {
                            seen_close.store(true, Ordering::SeqCst);
                            json!({})
                        }
                        _ => json!({}),
                    };
                }
                if method == "Tracing.end" && burst > 0 {
                    for _ in 0..burst {
                        socket
                            .send(
                                json!({
                                    "method": "Runtime.consoleAPICalled",
                                    "sessionId": "test",
                                    "params": { "type": "log", "args": [] },
                                })
                                .to_string()
                                .into(),
                            )
                            .await
                            .unwrap();
                    }
                }
                socket.send(response.to_string().into()).await.unwrap();
                if method == "Tracing.end" {
                    seen_end.fetch_add(1, Ordering::SeqCst);
                    if !collected_events.is_empty() {
                        socket
                            .send(
                                json!({
                                    "method": "Tracing.dataCollected",
                                    "sessionId": "test",
                                    "params": { "value": collected_events },
                                })
                                .to_string()
                                .into(),
                            )
                            .await
                            .unwrap();
                    }
                    let complete_params = if use_stream {
                        json!({ "stream": "trace-handle" })
                    } else {
                        json!({})
                    };
                    socket
                        .send(
                            json!({
                                "method": "Tracing.tracingComplete",
                                "sessionId": "test",
                                "params": complete_params,
                            })
                            .to_string()
                            .into(),
                        )
                        .await
                        .unwrap();
                }
            }
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        MockTracingServer {
            client,
            closed,
            end_count,
            task,
        }
    }

    #[tokio::test]
    async fn profiler_stop_does_not_stop_active_trace() {
        let text = json!({ "traceEvents": [{ "name": "trace-event" }] }).to_string();
        let chunks = vec![json!({ "data": text, "eof": true })];
        let server = mock_tracing_client(chunks, false, Vec::new()).await;
        let dir = tempfile::tempdir().unwrap();
        let wrong_path = dir.path().join("wrong-profiler.json");
        let trace_path = dir.path().join("trace.json");
        let mut state = TracingState::new();

        trace_start(&server.client, "test", &mut state)
            .await
            .unwrap();

        let err = profiler_stop(&server.client, "test", &mut state, wrong_path.to_str())
            .await
            .unwrap_err();
        assert!(
            err.contains("trace stop"),
            "expected guidance to use trace stop, got: {err}"
        );
        assert_eq!(state.active, Some(Recorder::Trace));
        assert_eq!(server.end_count.load(Ordering::SeqCst), 0);
        assert!(!wrong_path.exists());

        let result = trace_stop(&server.client, "test", &mut state, trace_path.to_str())
            .await
            .unwrap();
        assert_eq!(result["eventCount"], 1);
        assert!(state.active.is_none());
        assert_eq!(server.end_count.load(Ordering::SeqCst), 1);

        server.client.close().await;
        server.task.abort();
    }

    #[tokio::test]
    async fn trace_stop_does_not_stop_active_profiler() {
        let events = vec![json!({ "name": "profiler-event" })];
        let server = mock_tracing_client(Vec::new(), false, events).await;
        let dir = tempfile::tempdir().unwrap();
        let wrong_path = dir.path().join("wrong-trace.json");
        let profile_path = dir.path().join("profile.json");
        let mut state = TracingState::new();

        profiler_start(&server.client, "test", &mut state, None)
            .await
            .unwrap();

        let err = trace_stop(&server.client, "test", &mut state, wrong_path.to_str())
            .await
            .unwrap_err();
        assert!(
            err.contains("profiler stop"),
            "expected guidance to use profiler stop, got: {err}"
        );
        assert_eq!(state.active, Some(Recorder::Profiler));
        assert_eq!(server.end_count.load(Ordering::SeqCst), 0);
        assert!(!wrong_path.exists());

        let result = profiler_stop(&server.client, "test", &mut state, profile_path.to_str())
            .await
            .unwrap();
        assert_eq!(result["eventCount"], 1);
        assert!(state.active.is_none());
        assert_eq!(server.end_count.load(Ordering::SeqCst), 1);

        server.client.close().await;
        server.task.abort();
    }

    #[tokio::test]
    async fn trace_stop_decodes_stream_bytes_and_closes_the_handle() {
        let text = json!({ "traceEvents": [{ "name": "中文" }] }).to_string();
        let split = text.find('中').unwrap() + 1;
        let chunks = vec![
            json!({ "data": STANDARD.encode(&text.as_bytes()[..split]), "base64Encoded": true, "eof": false }),
            json!({ "data": STANDARD.encode(&text.as_bytes()[split..]), "base64Encoded": true, "eof": true }),
        ];
        let server = mock_tracing_client(chunks, false, Vec::new()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.json");
        let mut state = TracingState::new();

        trace_start(&server.client, "test", &mut state)
            .await
            .unwrap();
        let result = trace_stop(&server.client, "test", &mut state, path.to_str())
            .await
            .unwrap();
        assert_eq!(result["eventCount"], 1);
        let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved["traceEvents"][0]["name"], "中文");
        assert!(server.closed.load(Ordering::SeqCst));
        assert!(state.active.is_none());

        server.client.close().await;
        server.task.abort();
    }

    #[tokio::test]
    async fn trace_stop_releases_a_failed_stream_and_allows_a_new_recording() {
        let server = mock_tracing_client(Vec::new(), true, Vec::new()).await;
        let mut state = TracingState::new();

        trace_start(&server.client, "test", &mut state)
            .await
            .unwrap();
        let error = trace_stop(&server.client, "test", &mut state, None)
            .await
            .unwrap_err();
        assert!(error.contains("read failed"));
        assert!(server.closed.load(Ordering::SeqCst));
        assert!(state.active.is_none());
        assert_eq!(
            trace_start(&server.client, "test", &mut state)
                .await
                .unwrap()["started"],
            true
        );
        assert_eq!(state.active, Some(Recorder::Trace));

        server.client.close().await;
        server.task.abort();
    }

    #[tokio::test]
    async fn trace_stop_ignores_unrelated_bursts_and_reads_the_stream() {
        let text = json!({ "traceEvents": [{ "name": "stream-event" }] }).to_string();
        let chunks = vec![json!({ "data": text, "eof": true })];
        let server = mock_tracing_client_with_burst(chunks, false, Vec::new(), 8_192).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.json");
        let mut state = TracingState::new();

        trace_start(&server.client, "test", &mut state)
            .await
            .unwrap();
        let result = trace_stop(&server.client, "test", &mut state, path.to_str())
            .await
            .unwrap();

        // The unrelated overflow must not end the wait before Tracing.tracingComplete,
        // so the IO stream is still read and the saved trace is not empty.
        assert_eq!(result["eventCount"], 1, "{result}");
        assert!(server.closed.load(Ordering::SeqCst), "{result}");
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["traceEvents"][0]["name"], "stream-event");

        server.client.close().await;
        server.task.abort();
    }

    #[tokio::test]
    async fn profiler_stop_keeps_every_event_during_an_unrelated_burst() {
        let events = vec![
            json!({ "name": "profiler-event-1" }),
            json!({ "name": "profiler-event-2" }),
            json!({ "name": "profiler-event-3" }),
        ];
        let server = mock_tracing_client_with_burst(Vec::new(), false, events, 8_192).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        let mut state = TracingState::new();

        profiler_start(&server.client, "test", &mut state, None)
            .await
            .unwrap();
        let result = profiler_stop(&server.client, "test", &mut state, path.to_str())
            .await
            .unwrap();

        // The stop taps only the two tracing methods, so a burst of unrelated CDP
        // traffic that overflows the shared broadcast neither truncates the profile
        // nor raises a warning about dropped events.
        assert_eq!(result["eventCount"], 3, "{result}");
        assert!(
            result.get("warning").is_none(),
            "unrelated traffic must not warn: {result}"
        );
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["traceEvents"].as_array().unwrap().len(), 3, "{saved}");

        server.client.close().await;
        server.task.abort();
    }

    #[test]
    fn stop_refuses_the_other_recorder() {
        assert_eq!(
            ensure_stoppable(Some(Recorder::Trace), Recorder::Profiler).unwrap_err(),
            "No profiler recording in progress (a trace recording is active; use 'trace stop')"
        );
        assert_eq!(
            ensure_stoppable(Some(Recorder::Profiler), Recorder::Trace).unwrap_err(),
            "No trace recording in progress (a profiler recording is active; use 'profiler stop')"
        );
    }

    #[test]
    fn stop_allows_matching_and_preserves_idle_errors() {
        assert!(ensure_stoppable(Some(Recorder::Trace), Recorder::Trace).is_ok());
        assert!(ensure_stoppable(Some(Recorder::Profiler), Recorder::Profiler).is_ok());
        assert_eq!(
            ensure_stoppable(None, Recorder::Trace).unwrap_err(),
            "No tracing in progress"
        );
        assert_eq!(
            ensure_stoppable(None, Recorder::Profiler).unwrap_err(),
            "No profiling in progress"
        );
    }

    #[test]
    fn start_guards_active_and_idle_states() {
        assert!(ensure_startable(None, Recorder::Trace).is_ok());
        assert!(ensure_startable(None, Recorder::Profiler).is_ok());
        assert_eq!(
            ensure_startable(Some(Recorder::Trace), Recorder::Trace).unwrap_err(),
            "Tracing already active"
        );
        assert_eq!(
            ensure_startable(Some(Recorder::Profiler), Recorder::Profiler).unwrap_err(),
            "Profiling already active"
        );
        assert_eq!(
            ensure_startable(Some(Recorder::Profiler), Recorder::Trace).unwrap_err(),
            "A profiler recording is already active; stop it with 'profiler stop' before starting the trace"
        );
        assert_eq!(
            ensure_startable(Some(Recorder::Trace), Recorder::Profiler).unwrap_err(),
            "A trace recording is already active; stop it with 'trace stop' before starting the profiler"
        );
    }

    #[test]
    fn trace_chunks_decode_plain_base64_and_split_utf8() {
        let plain = json!({ "data": "{\"traceEvents\":[" });
        let encoded = json!({ "data": STANDARD.encode(b"]}"), "base64Encoded": true });
        let bytes = [
            decode_io_chunk(&plain).unwrap(),
            decode_io_chunk(&encoded).unwrap(),
        ]
        .concat();
        assert_eq!(String::from_utf8(bytes).unwrap(), "{\"traceEvents\":[]}");

        let utf8 = "中".as_bytes();
        let first = json!({ "data": STANDARD.encode(&utf8[..1]), "base64Encoded": true });
        let second = json!({ "data": STANDARD.encode(&utf8[1..]), "base64Encoded": true });
        let joined = [
            decode_io_chunk(&first).unwrap(),
            decode_io_chunk(&second).unwrap(),
        ]
        .concat();
        assert_eq!(String::from_utf8(joined).unwrap(), "中");
    }

    #[test]
    fn trace_chunks_reject_malformed_data() {
        assert!(decode_io_chunk(&json!({ "data": "%%%", "base64Encoded": true })).is_err());
        assert!(decode_io_chunk(&json!({ "eof": true })).is_err());
    }

    fn data_collected(name: &str) -> super::super::cdp::types::CdpEvent {
        super::super::cdp::types::CdpEvent {
            method: "Tracing.dataCollected".to_string(),
            params: json!({ "value": [{ "name": name }] }),
            session_id: Some("test".to_string()),
        }
    }

    #[tokio::test]
    async fn a_lost_profiler_chunk_ends_the_wait_with_the_chunks_collected() {
        // The tap dropped a chunk, and the dropped chunk was the completion: the
        // wait must end with what arrived instead of running out the deadline.
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let tapped_out = std::sync::atomic::AtomicBool::new(false);
        tx.send(data_collected("first")).await.unwrap();
        tx.send(data_collected("second")).await.unwrap();
        tapped_out.store(true, Ordering::Release);
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(30);

        let (events, dropped) = collect_profiler_chunks(&mut rx, "test", &tapped_out, deadline)
            .await
            .unwrap();
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0]["name"], "first");
        assert_eq!(events[1]["name"], "second");
        assert!(!dropped);
        drop(tx);
    }

    #[tokio::test]
    async fn a_profiler_wait_without_loss_still_times_out() {
        let (_tx, mut rx) = tokio::sync::mpsc::channel(8);
        let tapped_out = std::sync::atomic::AtomicBool::new(false);
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(10);

        let error = collect_profiler_chunks(&mut rx, "test", &tapped_out, deadline)
            .await
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
    }

    #[tokio::test]
    async fn a_profiler_wait_ends_on_loss_even_when_no_event_arrives() {
        // The dropped event was the completion itself: nothing more arrives, so
        // the wait ends on the loss flag instead of running out the deadline.
        let (_tx, mut rx) = tokio::sync::mpsc::channel(8);
        let tapped_out = std::sync::atomic::AtomicBool::new(true);
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(30);

        let (events, dropped) = collect_profiler_chunks(&mut rx, "test", &tapped_out, deadline)
            .await
            .unwrap();
        assert!(events.is_empty());
        assert!(!dropped);
    }
}
