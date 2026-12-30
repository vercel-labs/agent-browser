use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use tempfile::NamedTempFile;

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
    let stream_handle: Option<String>;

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
            // The tap ends when the CDP reader exits before Tracing.tracingComplete.
            Ok(None) => {
                return Err(
                    "Tracing stop failed: browser connection closed before Tracing.tracingComplete"
                        .to_string(),
                );
            }
            Err(_) => {
                return Err("Tracing stop timed out after 30s".to_string());
            }
        }
    }

    // If ReturnAsStream mode was used, stream trace data directly to a temp file
    // next to the target and atomically rename it into place.
    if let Some(handle) = stream_handle {
        let stream_result = if trace_events.is_empty() {
            match resolve_trace_save_path(path) {
                Ok(save_path) => stream_io_to_file(client, session_id, &handle, &save_path)
                    .await
                    .map(|event_count| Some((save_path, event_count))),
                Err(e) => Err(e),
            }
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
        if let Some((save_path, event_count)) = stream_result? {
            return Ok(json!({
                "path": save_path.to_string_lossy(),
                "eventCount": event_count,
            }));
        }
    }

    let save_path = resolve_trace_save_path(path)?;
    let event_count = trace_events.len();
    write_trace_events_atomically(&save_path, &trace_events)?;

    Ok(json!({
        "path": save_path.to_string_lossy(),
        "eventCount": event_count,
    }))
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

fn resolve_trace_save_path(path: Option<&str>) -> Result<PathBuf, String> {
    match path {
        Some(p) => Ok(PathBuf::from(p)),
        None => {
            let dir = get_traces_dir();
            std::fs::create_dir_all(&dir).map_err(|e| {
                format!(
                    "Failed to create traces directory {}: {}",
                    dir.display(),
                    e
                )
            })?;
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            Ok(dir.join(format!("trace-{}.json", timestamp)))
        }
    }
}

fn parent_dir_for_temp(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

fn create_temp_trace_file(save_path: &Path) -> Result<NamedTempFile, String> {
    let parent = parent_dir_for_temp(save_path);
    NamedTempFile::new_in(parent).map_err(|e| {
        format!(
            "Failed to create temporary trace file for {}: {}",
            save_path.display(),
            e
        )
    })
}

fn write_trace_events_atomically(save_path: &Path, trace_events: &[Value]) -> Result<(), String> {
    let temp_file = create_temp_trace_file(save_path)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, temp_file);
    serde_json::to_writer(&mut writer, &json!({ "traceEvents": trace_events }))
        .map_err(|e| format!("Failed to write trace to {}: {}", save_path.display(), e))?;
    writer
        .flush()
        .map_err(|e| format!("Failed to flush trace to {}: {}", save_path.display(), e))?;
    let temp_file = writer
        .into_inner()
        .map_err(|e| format!("Failed to finalize trace for {}: {}", save_path.display(), e.error()))?;
    temp_file
        .persist(save_path)
        .map_err(|e| format!("Failed to write trace to {}: {}", save_path.display(), e.error))?;
    Ok(())
}

/// Stream all data from a CDP IO stream handle straight to a temporary file
/// next to `save_path` (mode 0600 on Unix), counting `traceEvents` in O(1)
/// memory, then atomically rename it into place.
async fn stream_io_to_file(
    client: &CdpClient,
    session_id: &str,
    handle: &str,
    save_path: &Path,
) -> Result<usize, String> {
    let temp_file = create_temp_trace_file(save_path)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, temp_file);
    let mut counter = TraceEventCounter::new();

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

        let chunk = decode_io_chunk(&result)?;
        counter.feed(&chunk);
        writer
            .write_all(&chunk)
            .map_err(|e| format!("Failed to write trace to {}: {}", save_path.display(), e))?;

        let eof = result
            .get("eof")
            .and_then(|v| v.as_bool())
            .ok_or_else(|| "Trace IO.read response missing eof flag".to_string())?;
        if eof {
            break;
        }
    }

    let event_count = counter.finish()?;

    writer
        .flush()
        .map_err(|e| format!("Failed to flush trace to {}: {}", save_path.display(), e))?;
    let temp_file = writer
        .into_inner()
        .map_err(|e| format!("Failed to finalize trace for {}: {}", save_path.display(), e.error()))?;
    temp_file
        .persist(save_path)
        .map_err(|e| format!("Failed to write trace to {}: {}", save_path.display(), e.error))?;

    Ok(event_count)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CounterPhase {
    Start,
    RootExpectKeyOrEnd,
    RootInKey,
    RootExpectColon,
    RootExpectValue,
    RootSkipValue,
    RootExpectCommaOrEnd,
    CountingArray,
    TrailingWhitespace,
    Invalid,
}

/// Streaming O(1)-memory counter for elements of the top-level `"traceEvents"`
/// JSON array (or a top-level JSON array) across arbitrary chunk boundaries,
/// also verifying that the root JSON container closes cleanly before EOF.
struct TraceEventCounter {
    phase: CounterPhase,
    is_root_object: bool,
    in_string: bool,
    escape: bool,
    key_buf: [u8; 16],
    key_len: usize,
    key_overflow: bool,
    matched_key: bool,
    skip_depth: usize,
    nested_depth: usize,
    in_element: bool,
    count: usize,
}

impl TraceEventCounter {
    fn new() -> Self {
        Self {
            phase: CounterPhase::Start,
            is_root_object: false,
            in_string: false,
            escape: false,
            key_buf: [0; 16],
            key_len: 0,
            key_overflow: false,
            matched_key: false,
            skip_depth: 0,
            nested_depth: 0,
            in_element: false,
            count: 0,
        }
    }

    fn finish(&self) -> Result<usize, String> {
        if self.phase == CounterPhase::TrailingWhitespace && !self.in_string {
            Ok(self.count)
        } else {
            Err("Trace stream ended with incomplete or invalid JSON".to_string())
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.phase == CounterPhase::Invalid {
                return;
            }
            if self.in_string {
                if self.escape {
                    self.escape = false;
                } else if b == b'\\' {
                    self.escape = true;
                } else if b == b'"' {
                    self.in_string = false;
                    if self.phase == CounterPhase::RootInKey {
                        self.matched_key = !self.key_overflow
                            && &self.key_buf[..self.key_len] == b"traceEvents";
                        self.phase = CounterPhase::RootExpectColon;
                    } else if self.phase == CounterPhase::RootSkipValue && self.skip_depth == 0 {
                        self.phase = CounterPhase::RootExpectCommaOrEnd;
                    }
                } else if self.phase == CounterPhase::RootInKey {
                    if self.key_len < self.key_buf.len() {
                        self.key_buf[self.key_len] = b;
                        self.key_len += 1;
                    } else {
                        self.key_overflow = true;
                    }
                }
                continue;
            }

            match self.phase {
                CounterPhase::Start => match b {
                    b' ' | b'\t' | b'\r' | b'\n' => {}
                    b'{' => {
                        self.is_root_object = true;
                        self.phase = CounterPhase::RootExpectKeyOrEnd;
                    }
                    b'[' => {
                        self.is_root_object = false;
                        self.phase = CounterPhase::CountingArray;
                    }
                    _ => self.phase = CounterPhase::Invalid,
                },
                CounterPhase::RootExpectKeyOrEnd => match b {
                    b' ' | b'\t' | b'\r' | b'\n' => {}
                    b'"' => {
                        self.in_string = true;
                        self.key_len = 0;
                        self.key_overflow = false;
                        self.matched_key = false;
                        self.phase = CounterPhase::RootInKey;
                    }
                    b'}' => self.phase = CounterPhase::TrailingWhitespace,
                    _ => self.phase = CounterPhase::Invalid,
                },
                CounterPhase::RootInKey => unreachable!(),
                CounterPhase::RootExpectColon => match b {
                    b' ' | b'\t' | b'\r' | b'\n' => {}
                    b':' => self.phase = CounterPhase::RootExpectValue,
                    _ => self.phase = CounterPhase::Invalid,
                },
                CounterPhase::RootExpectValue => match b {
                    b' ' | b'\t' | b'\r' | b'\n' => {}
                    b'[' if self.matched_key => {
                        self.phase = CounterPhase::CountingArray;
                    }
                    b'{' | b'[' => {
                        self.skip_depth = 1;
                        self.phase = CounterPhase::RootSkipValue;
                    }
                    b'"' => {
                        self.in_string = true;
                        self.skip_depth = 0;
                        self.phase = CounterPhase::RootSkipValue;
                    }
                    _ => {
                        self.skip_depth = 0;
                        self.phase = CounterPhase::RootSkipValue;
                    }
                },
                CounterPhase::RootSkipValue => {
                    if self.skip_depth > 0 {
                        match b {
                            b'"' => self.in_string = true,
                            b'{' | b'[' => self.skip_depth += 1,
                            b'}' | b']' => {
                                self.skip_depth -= 1;
                                if self.skip_depth == 0 {
                                    self.phase = CounterPhase::RootExpectCommaOrEnd;
                                }
                            }
                            _ => {}
                        }
                    } else {
                        match b {
                            b',' => self.phase = CounterPhase::RootExpectKeyOrEnd,
                            b'}' => self.phase = CounterPhase::TrailingWhitespace,
                            _ => {}
                        }
                    }
                }
                CounterPhase::RootExpectCommaOrEnd => match b {
                    b' ' | b'\t' | b'\r' | b'\n' => {}
                    b',' => self.phase = CounterPhase::RootExpectKeyOrEnd,
                    b'}' => self.phase = CounterPhase::TrailingWhitespace,
                    _ => self.phase = CounterPhase::Invalid,
                },
                CounterPhase::CountingArray => {
                    if self.nested_depth > 0 {
                        match b {
                            b'"' => self.in_string = true,
                            b'{' | b'[' => self.nested_depth += 1,
                            b'}' | b']' => self.nested_depth -= 1,
                            _ => {}
                        }
                    } else {
                        match b {
                            b' ' | b'\t' | b'\r' | b'\n' => {}
                            b']' => {
                                if self.in_element {
                                    self.count += 1;
                                    self.in_element = false;
                                }
                                self.phase = if self.is_root_object {
                                    CounterPhase::RootExpectCommaOrEnd
                                } else {
                                    CounterPhase::TrailingWhitespace
                                };
                            }
                            b',' => {
                                if self.in_element {
                                    self.count += 1;
                                    self.in_element = false;
                                }
                            }
                            b'{' | b'[' => {
                                self.in_element = true;
                                self.nested_depth = 1;
                            }
                            b'"' => {
                                self.in_element = true;
                                self.in_string = true;
                            }
                            _ => {
                                self.in_element = true;
                            }
                        }
                    }
                }
                CounterPhase::TrailingWhitespace => match b {
                    b' ' | b'\t' | b'\r' | b'\n' => {}
                    _ => self.phase = CounterPhase::Invalid,
                },
                CounterPhase::Invalid => {}
            }
        }
    }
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

    #[test]
    fn trace_event_counter_handles_chunks_nesting_and_metadata() {
        let cases: &[(&str, usize)] = &[
            (r#"{"traceEvents":[]}"#, 0),
            (r#"{"traceEvents":[{"name":"a"}]}"#, 1),
            (
                r#"{"metadata":{"traceEvents":[1,2,3],"s":"\"[}],"},"traceEvents":[{"a":"\"[}],","b":[1,{"c":2}]},{"d":"中文"}],"extra":{"ok":true}}"#,
                2,
            ),
            (r#"[{"name":"bare-1"},{"name":"bare-2"}]"#, 2),
        ];

        for &(doc, expected) in cases {
            let mut whole = TraceEventCounter::new();
            whole.feed(doc.as_bytes());
            assert_eq!(whole.finish().unwrap(), expected, "whole doc: {doc}");

            let mut byte_by_byte = TraceEventCounter::new();
            for byte in doc.as_bytes() {
                byte_by_byte.feed(std::slice::from_ref(byte));
            }
            assert_eq!(
                byte_by_byte.finish().unwrap(),
                expected,
                "1-byte chunks: {doc}"
            );
        }

        let bad_cases = [
            "",
            "   ",
            r#"{"traceEvents":[{"name":"a""#,
            r#"{"traceEvents":[]"#,
            r#"{"traceEvents":[],"metadata":{"a":1"#,
            r#"{"traceEvents":[]} trailing"#,
            r#"[{"name":"a"}"#,
        ];
        for doc in bad_cases {
            let mut c = TraceEventCounter::new();
            c.feed(doc.as_bytes());
            assert!(c.finish().is_err(), "expected error for: {doc}");
        }
    }

    #[tokio::test]
    async fn trace_stop_errors_and_preserves_existing_file_when_browser_disconnects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                let tokio_tungstenite::tungstenite::Message::Text(text) = message else {
                    break;
                };
                let command: Value = serde_json::from_str(&text).unwrap();
                let method = command["method"].as_str().unwrap();
                let response = json!({
                    "id": command["id"],
                    "sessionId": "test",
                    "result": {},
                });
                socket.send(response.to_string().into()).await.unwrap();
                if method == "Tracing.end" {
                    // Drop the WebSocket without sending Tracing.tracingComplete.
                    break;
                }
            }
        });

        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.json");
        std::fs::write(&path, r#"{"traceEvents":[{"name":"keep-me"}]}"#).unwrap();
        let mut state = TracingState::new();

        trace_start(&client, "test", &mut state).await.unwrap();
        let err = trace_stop(&client, "test", &mut state, path.to_str())
            .await
            .unwrap_err();
        assert!(
            err.contains("Tracing.tracingComplete"),
            "expected disconnect error, got: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"traceEvents":[{"name":"keep-me"}]}"#
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        client.close().await;
        task.abort();
    }

    #[tokio::test]
    async fn trace_stop_errors_and_preserves_existing_file_on_truncated_stream_or_missing_eof() {
        // Case 1: truncated JSON with eof: true
        let truncated_chunks = vec![json!({
            "data": r#"{"traceEvents":[{"name":"cut-off""#,
            "eof": true
        })];
        let server = mock_tracing_client(truncated_chunks, false, Vec::new()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.json");
        std::fs::write(&path, r#"{"traceEvents":[{"name":"keep-me"}]}"#).unwrap();
        let mut state = TracingState::new();

        trace_start(&server.client, "test", &mut state)
            .await
            .unwrap();
        let err = trace_stop(&server.client, "test", &mut state, path.to_str())
            .await
            .unwrap_err();
        assert!(err.contains("incomplete or invalid JSON"), "got: {err}");
        assert!(server.closed.load(Ordering::SeqCst));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"traceEvents":[{"name":"keep-me"}]}"#
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        server.client.close().await;
        server.task.abort();

        // Case 2: IO.read response missing eof flag
        let no_eof_chunks = vec![json!({
            "data": r#"{"traceEvents":[]}"#
        })];
        let server2 = mock_tracing_client(no_eof_chunks, false, Vec::new()).await;
        let mut state2 = TracingState::new();

        trace_start(&server2.client, "test", &mut state2)
            .await
            .unwrap();
        let err = trace_stop(&server2.client, "test", &mut state2, path.to_str())
            .await
            .unwrap_err();
        assert!(err.contains("missing eof"), "got: {err}");
        assert!(server2.closed.load(Ordering::SeqCst));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"traceEvents":[{"name":"keep-me"}]}"#
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        server2.client.close().await;
        server2.task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn trace_stop_writes_mode_0600_and_leaves_no_partial_file_on_error() {
        use std::os::unix::fs::PermissionsExt;

        let text = json!({ "traceEvents": [{ "name": "ok" }] }).to_string();
        let chunks = vec![json!({ "data": text, "eof": true })];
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
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected 0600, got {:o}", mode);

        server.client.close().await;
        server.task.abort();

        // Now verify failed IO.read leaves neither target nor temp files behind.
        let fail_server = mock_tracing_client(Vec::new(), true, Vec::new()).await;
        let fail_dir = tempfile::tempdir().unwrap();
        let fail_path = fail_dir.path().join("failed.json");
        let mut fail_state = TracingState::new();

        trace_start(&fail_server.client, "test", &mut fail_state)
            .await
            .unwrap();
        let err = trace_stop(
            &fail_server.client,
            "test",
            &mut fail_state,
            fail_path.to_str(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("read failed"), "got: {err}");
        assert!(fail_server.closed.load(Ordering::SeqCst));
        assert!(!fail_path.exists());
        assert_eq!(
            std::fs::read_dir(fail_dir.path()).unwrap().count(),
            0,
            "expected no leftover temp files"
        );

        fail_server.client.close().await;
        fail_server.task.abort();

        // Also verify persist failure (target is an existing directory) closes stream and leaves no temp files.
        let dir_server = mock_tracing_client(
            vec![json!({ "data": text, "eof": true })],
            false,
            Vec::new(),
        )
        .await;
        let target_dir = tempfile::tempdir().unwrap();
        let existing_subdir = target_dir.path().join("existing-dir");
        std::fs::create_dir(&existing_subdir).unwrap();
        let mut dir_state = TracingState::new();

        trace_start(&dir_server.client, "test", &mut dir_state)
            .await
            .unwrap();
        let err = trace_stop(
            &dir_server.client,
            "test",
            &mut dir_state,
            existing_subdir.to_str(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("Failed to write trace"), "got: {err}");
        assert!(dir_server.closed.load(Ordering::SeqCst));
        assert_eq!(
            std::fs::read_dir(target_dir.path()).unwrap().count(),
            1,
            "expected only existing-dir, no leftover temp files"
        );

        dir_server.client.close().await;
        dir_server.task.abort();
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
