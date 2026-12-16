//! `--observe` / `AGENT_BROWSER_OBSERVE=1`: attach a delta snapshot of the page
//! to the reply of the command that changed it.
//!
//! The observation is a normal `snapshot --delta` run against the same session
//! baseline, so it continues the revision series an explicit `snapshot` uses and
//! costs one full tree per page change. It is bounded by a timeout, obeys the
//! active policy for `snapshot`, and never parks a confirmation of its own.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::Receiver;
use tokio::time::Instant;

use super::actions::DaemonState;
use super::cdp::types::CdpEvent;

/// Actions whose successful reply can carry a page observation.
pub(crate) const OBSERVED_ACTIONS: &[&str] = &[
    "click",
    "dblclick",
    "tap",
    "swipe",
    "drag",
    "hover",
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
    "navigate",
    "back",
    "forward",
    "reload",
    "wait",
    "waitforfunction",
    "waitforurl",
    "waitforloadstate",
];

/// Commands that dispatch a `find` subaction on their match.
const FIND_SUBACTION_COMMANDS: &[&str] = &[
    "getbyrole",
    "getbytext",
    "getbylabel",
    "getbyplaceholder",
    "getbyalttext",
    "getbytitle",
    "getbytestid",
    "nth",
];

/// `find` subactions that change the page. `text` and the rest only read it.
const OBSERVED_FIND_SUBACTIONS: &[&str] = &["click", "fill", "check", "hover"];

/// Whether a command changes the page, so an observation is worth attaching.
pub(crate) fn is_observable_command(cmd: &Value) -> bool {
    let Some(action) = cmd.get("action").and_then(Value::as_str) else {
        return false;
    };
    if OBSERVED_ACTIONS.contains(&action) {
        return true;
    }
    if FIND_SUBACTION_COMMANDS.contains(&action) {
        let subaction = cmd
            .get("subaction")
            .and_then(Value::as_str)
            .unwrap_or("click");
        return OBSERVED_FIND_SUBACTIONS.contains(&subaction);
    }
    false
}

/// How long the observation may add to a command before the reply gives up on it.
pub(crate) const OBSERVE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an observation waits for the requests its command started.
pub(crate) const NETWORK_SETTLE_CAP: Duration = Duration::from_millis(1500);

/// How long the page must stay quiet before the settle step stops waiting.
const NETWORK_SETTLE_GRACE: Duration = Duration::from_millis(100);

/// How long the settle step waits for the page URL it compares request origins
/// against. Losing it only makes cross-origin requests render with their host.
const NETWORK_PAGE_URL_TIMEOUT: Duration = Duration::from_millis(500);

/// CDP events the settle step watches between the action and its snapshot.
pub(crate) const OBSERVE_NET_METHODS: &[&str] = &[
    "Network.requestWillBeSent",
    "Network.responseReceived",
    "Network.loadingFinished",
    "Network.loadingFailed",
    "Runtime.exceptionThrown",
    "Page.javascriptDialogOpening",
];

/// Resource types whose requests can change what the page means. Images, fonts,
/// stylesheets, beacons, media, and prefetches never hold the snapshot back.
const OBSERVED_RESOURCE_TYPES: &[&str] = &["XHR", "Fetch", "Script", "Document"];

const MAX_SETTLE_PENDING: usize = 5;
const MAX_SETTLE_FAILED: usize = 5;
const MAX_SETTLE_PAGE_ERRORS: usize = 3;
const MAX_PAGE_ERROR_CHARS: usize = 200;
const MAX_SETTLE_ERROR_CHARS: usize = 120;
const MAX_SETTLE_URL_CHARS: usize = 120;
const MAX_SETTLE_METHOD_CHARS: usize = 16;
/// Events one bounded drain may pull before the step calls the stream saturated.
const MAX_DRAIN_EVENTS: usize = 2048;
/// Requests the settle step tracks at once. Past this a page cannot grow it.
const MAX_TRACKED_REQUESTS: usize = 256;

/// Lowercase URL prefixes a free-form token can start with.
const URL_PREFIXES: &[&str] = &[
    "https://", "http://", "wss://", "ws://", "ftp://", "file://", "data:", "blob:",
];

/// Opening punctuation a token may carry without belonging to its URL.
const LEADING_PUNCTUATION: &[char] = &['"', '\'', '`', '(', '[', '{', '<'];

/// Closing punctuation a token may carry without belonging to its URL.
const TRAILING_PUNCTUATION: &[char] = &['"', '\'', '`', ')', ']', '}', '>', ',', '.', ':', ';'];

/// Stands in for a URL the reply may not show at all.
const URL_REDACTION_PLACEHOLDER: &str = "[redacted-url]";

/// Host a root-relative URL token is parsed against, so the token renders as the
/// path it names rather than as a made-up absolute URL.
const RELATIVE_URL_HOST: &str = "local.invalid";

const OBSERVATION_TIMED_OUT: &str = "observation timed out";

type SnapshotRunner =
    for<'a> fn(
        &'a Value,
        &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

/// Adds `data.observation` to `resp` when the command asked for one. Every early
/// exit leaves `resp` untouched, and the observation never changes the primary
/// reply's `success`, `warning`, or `code`. `tap`, when the caller opened one
/// before running the command, is drained to report what the action started.
pub(crate) async fn attach(
    cmd: &Value,
    state: &mut DaemonState,
    resp: &mut Value,
    tap: Option<ObserveNetworkTap>,
) {
    attach_with(cmd, state, resp, tap, OBSERVE_TIMEOUT, snapshot_future).await;
}

async fn attach_with(
    cmd: &Value,
    state: &mut DaemonState,
    resp: &mut Value,
    tap: Option<ObserveNetworkTap>,
    timeout: Duration,
    run: SnapshotRunner,
) {
    if cmd.get("observe").and_then(Value::as_bool) != Some(true)
        || !is_observable_command(cmd)
        || resp.get("success").and_then(Value::as_bool) != Some(true)
    {
        return;
    }
    // A reply whose data is a scalar (a bare title or URL) is not an action result.
    match resp.get("data") {
        None | Some(Value::Null) | Some(Value::Object(_)) => {}
        Some(_) => return,
    }
    if resp
        .get("data")
        .and_then(|data| data.get("confirmation_required"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return;
    }
    let dialog_open = resp
        .get("data")
        .and_then(|data| data.get("dialogOpened"))
        .and_then(Value::as_bool)
        == Some(true)
        || state.pending_dialog.is_some();
    if dialog_open {
        data_slot(resp).insert("observation".to_string(), json!({ "skipped": "dialog" }));
        return;
    }

    // A snapshot the policy denies, or one that would need its own confirmation,
    // is skipped rather than run or parked.
    if let Some(reason) = super::actions::observation_skip_reason(state) {
        data_slot(resp).insert("observation".to_string(), json!({ "skipped": reason }));
        return;
    }

    // Classic WebDriver sessions hold a stateful driver-side frame cursor that
    // cannot be rolled back atomically if an observation times out mid-walk.
    if state.webdriver.is_some() {
        data_slot(resp).insert(
            "observation".to_string(),
            json!({ "skipped": "unsupported_engine" }),
        );
        return;
    }

    // Wait for the work the action started before reading the page, so a fetch
    // that renders after the click is part of the same observation. Policy can
    // deny the signals the observation reports; it never denies the snapshot.
    let track_requests = state.observation_allows_network();
    let track_errors = state.observation_allows_errors();
    let network = match tap {
        Some(mut tap) => {
            Some(settle_with_state(state, &mut tap, track_requests, track_errors).await)
        }
        None => None,
    };
    if network.as_ref().is_some_and(|network| network.dialog) {
        let _ = state.drain_cdp_events_background().await;
        data_slot(resp).insert("observation".to_string(), json!({ "skipped": "dialog" }));
        return;
    }

    // A frame-scoped observation renders another frame's tree, which must not
    // replace the tab's implicit `diff snapshot` baseline.
    let framed = state.active_frame_id.is_some();
    let snapshot = observation_command(state, framed);
    let checkpoint = state.checkpoint_observation();
    // The primary reply already carries its own warning and no staged failure
    // data, so anything the snapshot queues belongs to the observation.
    let queued = state.take_action_warning();
    let result = match tokio::time::timeout(timeout, run(&snapshot, state)).await {
        Ok(result) => result,
        Err(_) => Err(OBSERVATION_TIMED_OUT.to_string()),
    };
    if result.is_err() {
        // A snapshot that failed or ran out of time leaves no trace: refs and
        // the delta baseline must match what the successful action left behind.
        state.restore_observation(checkpoint);
    } else if framed {
        // The tab keeps the baseline its earlier full-tab snapshot set, so a
        // bare `diff snapshot` after `mainframe` still diffs against that tree.
        state.restore_snapshot_baseline(checkpoint);
    }
    let warning = state.take_action_warning();
    state.discard_error_data();
    if let Some(queued) = queued {
        state.push_action_warning(&queued);
    }

    let mut observation = match result {
        Ok(mut value) => {
            if let (Some(warning), Some(object)) = (warning, value.as_object_mut()) {
                object.insert("warning".to_string(), json!(warning));
            }
            value
        }
        Err(error) => json!({ "error": super::browser::to_ai_friendly_error(&error) }),
    };
    // The settle report rides on the observation, a failed one included: what the
    // page was still loading usually explains why the snapshot did not finish.
    // A policy that denies every signal leaves no `network` key at all.
    if let Some(payload) = network.as_ref().and_then(NetworkSettle::payload) {
        if let Some(object) = observation.as_object_mut() {
            object.insert("network".to_string(), payload);
        }
    }
    data_slot(resp).insert("observation".to_string(), observation);
}

/// The snapshot call is the largest future involved; boxing it keeps it out of
/// the state machine of every command that carries an observation.
fn snapshot_future<'a>(
    cmd: &'a Value,
    state: &'a mut DaemonState,
) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
    if state.protocol() == Some(super::command_spec::Protocol::Bidi) {
        Box::pin(super::bidi::snapshot::snapshot(cmd, state))
    } else {
        Box::pin(super::actions::handle_snapshot(cmd, state))
    }
}

/// The CDP events an observed command produced, plus the client's word that it
/// dropped none of them and a handle that ends when the reader does.
pub(crate) struct ObserveNetworkTap {
    pub(crate) rx: Receiver<CdpEvent>,
    pub(crate) dropped: Arc<AtomicBool>,
}

impl ObserveNetworkTap {
    /// Whether the client already told us this stream is incomplete.
    fn lost_events(&self) -> bool {
        self.dropped.load(Ordering::Acquire)
    }
}

/// Scheme, host, and port of the page an action left behind.
type OriginParts = (String, Option<String>, Option<u16>);

/// The origin a root-relative token is parsed against: with it as the page
/// origin, `sanitize_url` renders the token as the path it started with.
fn relative_url_origin() -> OriginParts {
    (
        "https".to_string(),
        Some(RELATIVE_URL_HOST.to_string()),
        Some(443),
    )
}

/// One request the settle step is waiting on, keyed by the session that made
/// it so an identical request id on another session cannot collide.
struct TrackedRequest {
    session: String,
    id: String,
    method: String,
    url: String,
    /// A document navigation, the only request Chromium can finish on a frame
    /// session other than the one that started it.
    document: bool,
}

/// What the settle step learned about the requests an action started.
struct NetworkSettle {
    track_requests: bool,
    waited_ms: u64,
    settled: bool,
    requests: usize,
    pending: Vec<Value>,
    pending_more: usize,
    failed: Vec<Value>,
    failed_more: usize,
    page_errors: Vec<String>,
    dialog: bool,
}

impl NetworkSettle {
    /// The `data.observation.network` object, or `None` when the policy leaves
    /// nothing to report. A denied `network` action must not leak a URL, a
    /// request count, or a wait time, so only `pageErrors` can survive it.
    fn payload(&self) -> Option<Value> {
        if !self.track_requests {
            return (!self.page_errors.is_empty())
                .then(|| json!({ "pageErrors": self.page_errors }));
        }
        let mut object = Map::new();
        object.insert("waitedMs".to_string(), json!(self.waited_ms));
        object.insert("settled".to_string(), json!(self.settled));
        object.insert("requests".to_string(), json!(self.requests));
        object.insert("pending".to_string(), Value::Array(self.pending.clone()));
        if self.pending_more > 0 {
            object.insert("pendingMore".to_string(), json!(self.pending_more));
        }
        object.insert("failed".to_string(), Value::Array(self.failed.clone()));
        if self.failed_more > 0 {
            object.insert("failedMore".to_string(), json!(self.failed_more));
        }
        object.insert("pageErrors".to_string(), json!(self.page_errors));
        Some(Value::Object(object))
    }
}

/// Whether an event belongs to the page the observation describes. Fail closed:
/// an empty set names no page, so it allows nothing. A direct page connection
/// addresses its target with no session id, which matches only the empty id
/// `active_observation_sessions` records for it.
fn session_allowed(session: Option<&str>, allowed_sessions: &HashSet<String>) -> bool {
    match session {
        Some(session) => allowed_sessions.contains(session),
        None => allowed_sessions.contains(""),
    }
}

/// What one CDP event means to the settle step.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ingested {
    /// Nothing the settle step tracks.
    Ignored,
    /// A tracked request started or finished, so the quiet window restarts.
    Activity,
    /// A dialog opened: the page cannot be snapshotted until it is resolved.
    Dialog,
}

/// How long a settle step may wait, and which signals the policy lets it keep.
#[derive(Clone, Copy)]
struct SettleRules {
    cap: Duration,
    grace: Duration,
    track_requests: bool,
    track_errors: bool,
    auto_dialog: bool,
}

/// The in-flight requests, failures, and page errors seen between the action
/// and the snapshot.
struct SettleTracker<'a> {
    rules: SettleRules,
    allowed_sessions: &'a HashSet<String>,
    /// Scheme, host, and port of the page the action left behind, when known.
    page_origin: Option<OriginParts>,
    in_flight: Vec<TrackedRequest>,
    requests: usize,
    /// Requests counted but not stored because the map was full.
    overflow: usize,
    /// Whether the event stream outran either bound, so `settled` can never be
    /// reported as `true` again.
    saturated: bool,
    failed: Vec<Value>,
    failed_more: usize,
    page_errors: Vec<String>,
}

impl SettleTracker<'_> {
    fn ingest(&mut self, event: &CdpEvent) -> Ingested {
        // Background tabs and frames outside the active page report under their
        // own sessions, and an unattributed event has no page to belong to.
        if !self.session_allowed(event.session_id.as_deref()) {
            return Ingested::Ignored;
        }
        let params = &event.params;
        let session = event.session_id.clone();
        match event.method.as_str() {
            // A dialog that needs the agent blocks the snapshot, so it is checked
            // even when policy denies every signal this step could report. Alerts
            // and beforeunload dialogs auto-dismissed by `auto_dialog` do not.
            "Page.javascriptDialogOpening" => {
                let dialog_type = params.get("type").and_then(Value::as_str).unwrap_or("");
                if super::interaction::dialog_needs_attention(dialog_type, self.rules.auto_dialog) {
                    Ingested::Dialog
                } else {
                    Ingested::Ignored
                }
            }
            "Network.requestWillBeSent" if self.rules.track_requests => {
                self.request_started(params, session)
            }
            "Network.responseReceived" if self.rules.track_requests => {
                self.response_received(params, session)
            }
            "Network.loadingFinished" if self.rules.track_requests => {
                self.request_finished(params, session)
            }
            "Network.loadingFailed" if self.rules.track_requests => {
                self.request_failed(params, session)
            }
            "Runtime.exceptionThrown" if self.rules.track_errors => {
                if self.page_errors.len() < MAX_SETTLE_PAGE_ERRORS {
                    let allow_url_host = self.rules.track_requests;
                    if let Some(message) =
                        page_error_message(params, self.page_origin.as_ref(), allow_url_host)
                    {
                        self.page_errors.push(message);
                    }
                }
                Ingested::Ignored
            }
            _ => Ingested::Ignored,
        }
    }

    fn session_allowed(&self, session: Option<&str>) -> bool {
        session_allowed(session, self.allowed_sessions)
    }

    fn request_index(&self, id: &str, session: Option<&str>) -> Option<usize> {
        let session = session.unwrap_or_default();
        self.in_flight
            .iter()
            .position(|tracked| tracked.id == id && tracked.session == session)
    }

    /// The request a finish or failure closes. Chromium starts an out-of-process
    /// frame's document on the parent's session but reports its end on the
    /// frame's own session, so when the event's session has no match, the one
    /// open document request with this id on another page session is the one
    /// that ended. Any other request, or an id two open documents share, only
    /// ends on its own session. Every entry in `in_flight` already passed the
    /// session gate in `ingest`.
    fn finished_request_index(&self, id: &str, session: Option<&str>) -> Option<usize> {
        if let Some(index) = self.request_index(id, session) {
            return Some(index);
        }
        let mut documents = self
            .in_flight
            .iter()
            .enumerate()
            .filter(|(_, tracked)| tracked.document && tracked.id == id)
            .map(|(index, _)| index);
        match (documents.next(), documents.next()) {
            (Some(index), None) => Some(index),
            _ => None,
        }
    }

    fn request_started(&mut self, params: &Value, session: Option<String>) -> Ingested {
        let Some(id) = params.get("requestId").and_then(Value::as_str) else {
            return Ingested::Ignored;
        };
        let Some(kind) = params.get("type").and_then(Value::as_str) else {
            return Ingested::Ignored;
        };
        if !OBSERVED_RESOURCE_TYPES.contains(&kind) {
            return Ingested::Ignored;
        }
        let request = params.get("request");
        let method = request
            .and_then(|request| request.get("method"))
            .and_then(Value::as_str)
            .unwrap_or("GET");
        let method = sanitize_method(method);
        let url = request
            .and_then(|request| request.get("url"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let url = sanitize_url(url, self.page_origin.as_ref());
        let session = session.unwrap_or_default();
        match self
            .in_flight
            .iter_mut()
            .find(|tracked| tracked.id == id && tracked.session == session)
        {
            // A redirect reuses the request id: it is one request going
            // somewhere else, not a second request to wait for.
            Some(tracked) => {
                tracked.method = method;
                tracked.url = url;
            }
            None => {
                self.requests += 1;
                if self.in_flight.len() >= MAX_TRACKED_REQUESTS {
                    // Keep counting, but stop storing: a page that never settles
                    // cannot grow this map, and the reply says it is incomplete.
                    self.overflow += 1;
                    self.saturated = true;
                } else {
                    self.in_flight.push(TrackedRequest {
                        session,
                        id: id.to_string(),
                        method,
                        url,
                        document: kind == "Document",
                    });
                }
            }
        }
        Ingested::Activity
    }

    fn response_received(&mut self, params: &Value, session: Option<String>) -> Ingested {
        let Some(id) = params.get("requestId").and_then(Value::as_str) else {
            return Ingested::Ignored;
        };
        // A request that started before the tap opened is not this action's work.
        let Some(index) = self.request_index(id, session.as_deref()) else {
            return Ingested::Ignored;
        };
        let status = params
            .get("response")
            .and_then(|response| response.get("status"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if status >= 400 {
            let tracked = &self.in_flight[index];
            let (method, url) = (tracked.method.clone(), tracked.url.clone());
            self.record_failure(&method, &url, Some(status), None);
        }
        Ingested::Activity
    }

    fn request_finished(&mut self, params: &Value, session: Option<String>) -> Ingested {
        let Some(id) = params.get("requestId").and_then(Value::as_str) else {
            return Ingested::Ignored;
        };
        let Some(index) = self.finished_request_index(id, session.as_deref()) else {
            return Ingested::Ignored;
        };
        self.in_flight.remove(index);
        Ingested::Activity
    }

    fn request_failed(&mut self, params: &Value, session: Option<String>) -> Ingested {
        let Some(id) = params.get("requestId").and_then(Value::as_str) else {
            return Ingested::Ignored;
        };
        let Some(index) = self.finished_request_index(id, session.as_deref()) else {
            return Ingested::Ignored;
        };
        // A canceled or aborted request is the page changing its mind, which is
        // not a failure worth reporting back to the agent.
        let benign = params.get("canceled").and_then(Value::as_bool) == Some(true)
            || params.get("errorText").and_then(Value::as_str) == Some("net::ERR_ABORTED");
        let tracked = self.in_flight.remove(index);
        if !benign {
            let error = params
                .get("errorText")
                .and_then(Value::as_str)
                .unwrap_or("request failed");
            // A transport error is part of the `network` signal, so the policy
            // that let this request be tracked also lets its URL host show.
            let error = cap_chars(
                &redact_urls_in_text(error, self.page_origin.as_ref(), self.rules.track_requests),
                MAX_SETTLE_ERROR_CHARS,
            );
            self.record_failure(&tracked.method, &tracked.url, None, Some(&error));
        }
        Ingested::Activity
    }

    fn record_failure(
        &mut self,
        method: &str,
        url: &str,
        status: Option<u64>,
        error: Option<&str>,
    ) {
        if self.failed.len() >= MAX_SETTLE_FAILED {
            self.failed_more += 1;
            return;
        }
        let mut entry = Map::new();
        entry.insert("method".to_string(), json!(method));
        entry.insert("url".to_string(), json!(url));
        if let Some(status) = status {
            entry.insert("status".to_string(), json!(status));
        }
        if let Some(error) = error {
            entry.insert("error".to_string(), json!(error));
        }
        self.failed.push(Value::Object(entry));
    }

    fn finish(self, dialog: bool, started: Instant) -> NetworkSettle {
        let pending_total = self.in_flight.len() + self.overflow;
        let pending: Vec<Value> = self
            .in_flight
            .iter()
            .take(MAX_SETTLE_PENDING)
            .map(|tracked| json!({ "method": tracked.method, "url": tracked.url }))
            .collect();
        NetworkSettle {
            track_requests: self.rules.track_requests,
            // A tap that never counted work costs no wait at all.
            waited_ms: if dialog || (self.requests == 0 && !self.saturated) {
                0
            } else {
                started.elapsed().as_millis() as u64
            },
            settled: self.in_flight.is_empty() && !self.saturated,
            requests: self.requests,
            pending_more: pending_total.saturating_sub(pending.len()),
            pending,
            failed_more: self.failed_more,
            failed: self.failed,
            page_errors: self.page_errors,
            dialog,
        }
    }
}

/// Waits for the requests the action started to finish, up to `rules.cap`, and
/// keeps the page quiet for `rules.grace` so a chained request is waited out too.
/// A tap that never opened a counted request returns at once: a static page pays
/// nothing.
async fn settle_network_events(
    tap: &mut ObserveNetworkTap,
    allowed_sessions: &HashSet<String>,
    page_url: Option<&str>,
    rules: SettleRules,
) -> NetworkSettle {
    let started = Instant::now();
    let deadline = started + rules.cap;
    let mut tracker = SettleTracker {
        rules,
        allowed_sessions,
        page_origin: page_origin_of(page_url),
        in_flight: Vec::new(),
        requests: 0,
        overflow: 0,
        saturated: false,
        failed: Vec::new(),
        failed_more: 0,
        page_errors: Vec::new(),
    };
    // Everything the action queued while it ran is already here: a click handler
    // starts its request during the input settle window, before this step.
    let mut dialog = false;
    let mut disconnected = false;
    let mut drained = 0;
    loop {
        // A queue this deep means the count below cannot be trusted as complete.
        if drained >= MAX_DRAIN_EVENTS || Instant::now() >= deadline {
            tracker.saturated = true;
            break;
        }
        match tap.rx.try_recv() {
            Ok(event) => {
                drained += 1;
                if tracker.ingest(&event) == Ingested::Dialog {
                    dialog = true;
                    break;
                }
            }
            Err(TryRecvError::Empty) => break,
            // The client is gone, so no further event can arrive.
            Err(TryRecvError::Disconnected) => {
                tracker.saturated = true;
                disconnected = true;
                break;
            }
        }
    }
    // A drop the client recorded while the action ran makes the reply incomplete,
    // but what it did deliver is still worth reading: a buffered 500 belongs in
    // `failed` whether or not a later event went missing.
    if tap.lost_events() {
        tracker.saturated = true;
    }
    // A saturated stream still settles what it tracked: the caps bound how much
    // this step remembers, not whether it waits for the quiet window.
    if !dialog && !disconnected && tracker.rules.track_requests && tracker.requests > 0 {
        let mut quiet_since = Instant::now();
        loop {
            // A drop recorded at any point makes this stream partial, so the quiet
            // window can never end in a settled reply. It does not end the wait.
            if tap.lost_events() {
                tracker.saturated = true;
            }
            if tracker.in_flight.is_empty() && quiet_since.elapsed() >= rules.grace {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            // With nothing in flight, wake when the quiet window closes; with
            // requests still open, only the cap ends the wait.
            let wait_until = if tracker.in_flight.is_empty() {
                (quiet_since + rules.grace).min(deadline)
            } else {
                deadline
            };
            tokio::select! {
                biased;
                event = tap.rx.recv() => match event {
                    Some(event) => match tracker.ingest(&event) {
                        Ingested::Dialog => {
                            dialog = true;
                            break;
                        }
                        Ingested::Activity => quiet_since = Instant::now(),
                        Ingested::Ignored => {}
                    },
                    None => {
                        tracker.saturated = true;
                        break;
                    }
                },
                _ = tokio::time::sleep_until(wait_until) => {}
            }
        }
    }
    // The reader clears the tap when it exits, so a drop or channel closure
    // observed before finishing makes this reply incomplete.
    if tap.lost_events() || tap.rx.is_closed() {
        tracker.saturated = true;
    }
    let mut settle = tracker.finish(dialog, started);
    // Timer jitter must not report a wait longer than the documented cap.
    settle.waited_ms = settle.waited_ms.min(rules.cap.as_millis() as u64);
    settle
}

/// Runs the settle step against the live session, with the sessions and page
/// origin the snapshot will see. `track_requests` and `track_errors` come from
/// the action policy: a denied signal is never collected or reported.
async fn settle_with_state(
    state: &mut DaemonState,
    tap: &mut ObserveNetworkTap,
    track_requests: bool,
    track_errors: bool,
) -> NetworkSettle {
    let allowed_sessions = state.active_observation_sessions();
    let rules = SettleRules {
        cap: NETWORK_SETTLE_CAP,
        grace: NETWORK_SETTLE_GRACE,
        track_requests,
        track_errors,
        auto_dialog: state.auto_dialog,
    };
    let page_url = if track_requests || track_errors {
        match state.browser.as_ref() {
            Some(manager) => tokio::time::timeout(NETWORK_PAGE_URL_TIMEOUT, manager.get_url())
                .await
                .ok()
                .and_then(Result::ok),
            None => None,
        }
    } else {
        None
    };
    settle_network_events(tap, &allowed_sessions, page_url.as_deref(), rules).await
}

/// Test hook: run the settle step on a tap the real CDP tap machinery built, so
/// the client's loss flag and the settle verdict are tested together.
#[cfg(test)]
pub(crate) async fn settle_tap_for_test(
    mut tap: ObserveNetworkTap,
    allowed_sessions: HashSet<String>,
) -> bool {
    settle_network_events(
        &mut tap,
        &allowed_sessions,
        None,
        SettleRules {
            cap: NETWORK_SETTLE_CAP,
            grace: NETWORK_SETTLE_GRACE,
            track_requests: true,
            track_errors: true,
            auto_dialog: true,
        },
    )
    .await
    .settled
}

/// Scheme, host, and port of a page URL, when it has one worth comparing.
fn page_origin_of(page_url: Option<&str>) -> Option<OriginParts> {
    let url = url::Url::parse(page_url?).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| origin_parts(&url))
}

fn origin_parts(url: &url::Url) -> OriginParts {
    (
        url.scheme().to_string(),
        url.host_str().map(str::to_string),
        url.port_or_known_default(),
    )
}

/// A request URL an agent can read: no query, no fragment, no credentials, and
/// only a path when the request stays on the page's own origin. Any other scheme
/// keeps just its scheme name, because its payload can carry a whole document.
fn sanitize_url(raw: &str, page_origin: Option<&OriginParts>) -> String {
    let Ok(url) = url::Url::parse(raw) else {
        return "(unparsed)".to_string();
    };
    if !matches!(url.scheme(), "http" | "https") {
        return cap_chars(&format!("{}:", url.scheme()), MAX_SETTLE_URL_CHARS);
    }
    let Some(host) = url.host_str() else {
        return cap_chars(&format!("{}:", url.scheme()), MAX_SETTLE_URL_CHARS);
    };
    // Matrix parameters carry data the same way a query does (`/p;a=1`), so the
    // path ends at the first semicolon.
    let path = url.path().split(';').next().unwrap_or_default();
    let same_origin = page_origin.is_some_and(|origin| *origin == origin_parts(&url));
    let rendered = if same_origin {
        path.to_string()
    } else {
        match url.port() {
            Some(port) => format!("{host}:{port}{path}"),
            None => format!("{host}{path}"),
        }
    };
    cap_chars(&rendered, MAX_SETTLE_URL_CHARS)
}

/// An HTTP method as a short, clean token: page code chooses the string, so a
/// bizarre method cannot carry text or grow the reply.
fn sanitize_method(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        .take(MAX_SETTLE_METHOD_CHARS)
        .collect();
    if cleaned.is_empty() {
        "?".to_string()
    } else {
        cleaned
    }
}

/// URLs an agent can read, even inside free-form text such as an exception
/// message or a transport error. Every whitespace-delimited token is inspected
/// case-insensitively, so an uppercase scheme, a matrix parameter (`/p;a=1`), a
/// query, or a fragment cannot slip through. A token with no scheme is inspected
/// too: a root-relative `/api/x?token=1`, a bare `api.example.com/x?token=1`, and
/// a `localhost:3000/api?token=1` all lose everything past their path.
/// `allow_url_host` is false when the policy denies `network`: the token then
/// collapses to a placeholder, because even a host and path would leak.
fn redact_urls_in_text(
    text: &str,
    page_origin: Option<&OriginParts>,
    allow_url_host: bool,
) -> String {
    let mut output = String::with_capacity(text.len());
    let mut token_start: Option<usize> = None;
    for (index, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(start) = token_start.take() {
                push_redacted_token(
                    &mut output,
                    &text[start..index],
                    page_origin,
                    allow_url_host,
                );
            }
            output.push(ch);
        } else if token_start.is_none() {
            token_start = Some(index);
        }
    }
    if let Some(start) = token_start {
        push_redacted_token(&mut output, &text[start..], page_origin, allow_url_host);
    }
    output
}

/// Rewrites one whitespace-delimited token when its core is a URL, keeping the
/// punctuation that wrapped it.
const MAX_KEY_VALUE_PREFIXES: usize = 4;

fn push_redacted_token(
    output: &mut String,
    token: &str,
    page_origin: Option<&OriginParts>,
    allow_url_host: bool,
) {
    let mut current = token;
    let mut trailing_stack: [&str; MAX_KEY_VALUE_PREFIXES] = [""; MAX_KEY_VALUE_PREFIXES];
    let mut depth = 0usize;

    // Iteratively peel a bounded number of `key=value` prefixes such as
    // `url=//host/path` or `src="https://host/path"` without recursing over
    // page-controlled text.
    loop {
        let (leading, core, trailing) = split_token_punctuation(current);
        if core.is_empty() {
            output.push_str(current);
            break;
        }
        if let Some((lhs, rhs)) = core.split_once('=') {
            if !lhs.is_empty()
                && lhs
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            {
                let (_, rhs_core, _) = split_token_punctuation(rhs);
                if !rhs_core.is_empty() && looks_like_url(rhs_core) {
                    if depth >= MAX_KEY_VALUE_PREFIXES {
                        output.push_str(leading);
                        output.push_str(URL_REDACTION_PLACEHOLDER);
                        output.push_str(trailing);
                        break;
                    }
                    output.push_str(leading);
                    output.push_str(lhs);
                    output.push('=');
                    trailing_stack[depth] = trailing;
                    depth += 1;
                    current = rhs;
                    continue;
                }
            }
        }
        if !looks_like_url(core) {
            output.push_str(current);
            break;
        }
        output.push_str(leading);
        if allow_url_host {
            let sanitized = if has_url_scheme(core) {
                sanitize_url(core, page_origin)
            } else if core.starts_with("//") {
                sanitize_url(&format!("https:{core}"), None)
            } else if core.starts_with('/') {
                // A root-relative path keeps its own path and drops the query,
                // fragment, or matrix parameters that follow it.
                let origin = relative_url_origin();
                sanitize_url(
                    &format!("https://{}{core}", RELATIVE_URL_HOST),
                    Some(&origin),
                )
            } else if looks_like_host_path(core) {
                let valid_authority = core
                    .split_once('/')
                    .is_some_and(|(authority, _)| valid_scheme_less_authority(authority));
                if valid_authority {
                    sanitize_url(&format!("https://{core}"), None)
                } else {
                    URL_REDACTION_PLACEHOLDER.to_string()
                }
            } else {
                sanitize_url(core, page_origin)
            };
            if sanitized == "(unparsed)" {
                output.push_str(URL_REDACTION_PLACEHOLDER);
            } else {
                output.push_str(&sanitized);
            }
        } else {
            output.push_str(URL_REDACTION_PLACEHOLDER);
        }
        output.push_str(trailing);
        break;
    }

    for trailing in trailing_stack[..depth].iter().rev() {
        output.push_str(trailing);
    }
}

/// Splits the punctuation a token carries around its core, such as the quotes of
/// `"https://x/y"` or the period that ends a sentence.
fn split_token_punctuation(token: &str) -> (&str, &str, &str) {
    let leading_end = token
        .char_indices()
        .find(|(_, ch)| !LEADING_PUNCTUATION.contains(ch))
        .map(|(index, _)| index)
        .unwrap_or(token.len());
    let rest = &token[leading_end..];
    let core_end = rest
        .char_indices()
        .rev()
        .find(|(_, ch)| !TRAILING_PUNCTUATION.contains(ch))
        .map(|(index, ch)| index + ch.len_utf8())
        .unwrap_or(0);
    (&token[..leading_end], &rest[..core_end], &rest[core_end..])
}

/// Whether a token's core names a URL or carries `user:pass@host` credentials.
fn looks_like_url(core: &str) -> bool {
    if core.contains("//") && core.len() > 2 {
        return true;
    }
    let lower = core.to_ascii_lowercase();
    if URL_PREFIXES.iter().any(|prefix| lower.starts_with(prefix)) {
        return true;
    }
    if lower.contains("://") {
        return true;
    }
    // `/api/x?token=...`: a root-relative path only carries something a URL
    // sanitizer must strip when it has a query, a fragment, or matrix parameters.
    // A bare `/usr/bin/foo` in an error message stays untouched.
    if core.starts_with('/') && core.len() > 1 && has_url_payload(core) {
        return true;
    }
    // `api.example.com/x?token=...` or `localhost:3000/api?token=...`: an
    // authority and a path, with no scheme.
    if looks_like_host_path(core) {
        return true;
    }
    // `user:pass@host`: a colon in the userinfo half and a host after it.
    match core.split_once('@') {
        Some((userinfo, host)) => {
            userinfo.contains(':') && !userinfo.contains('/') && !host.is_empty()
        }
        None => false,
    }
}

/// Whether a token is a scheme-less `host/path` URL such as
/// `api.example.com/x?token=1` or `localhost:3000/api?token=1`: an authority a
/// browser could dial and a path after it. A token with no `/`, such as
/// `foo.bar`, is not one.
fn looks_like_host_path(core: &str) -> bool {
    let Some((authority, _path)) = core.split_once('/') else {
        return false;
    };
    if valid_scheme_less_authority(authority) {
        return true;
    }
    // A recognizable host with a malformed port (such as `host:+8080/x?q=1` or
    // `host:99999/x?q=1`) or a host-like authority carrying a query/fragment
    // must still be redacted instead of passing through verbatim.
    if let Some((host, _port)) = authority.rsplit_once(':') {
        if valid_host(host, true) && has_url_payload(core) {
            return true;
        }
    }
    has_url_payload(core) && authority_is_hostish(authority)
}

/// Whether the part of a scheme-less URL before its first `/` is an authority a
/// browser could use: a dotted hostname, or a single-label hostname that came
/// with a port, plus an optional port within `1..=65535`.
fn valid_scheme_less_authority(authority: &str) -> bool {
    match authority.rsplit_once(':') {
        Some((host, port)) => valid_port(port) && valid_host(host, true),
        None => valid_host(authority, false),
    }
}

/// A port a browser accepts: one to five decimal digits within `1..=65535`.
fn valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port != 0)
}

/// A hostname whose labels are valid ASCII hostname labels. A single label only
/// counts when `allow_single` and an authority carried a port, so a bare
/// `word/path` in prose is not read as a URL; a dotted hostname also needs a
/// letter TLD.
fn valid_host(host: &str, allow_single: bool) -> bool {
    fn valid_label(label: &str) -> bool {
        !label.is_empty()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    }
    if !host.contains('.') {
        return allow_single && valid_label(host);
    }
    let mut labels = host.split('.');
    let Some(tld) = labels.next_back() else {
        return false;
    };
    if tld.len() < 2 || !tld.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return false;
    }
    labels.all(valid_label)
}

/// Whether an authority is built from hostname and port characters at all, so a
/// port the browser would reject still cannot let a query through.
fn authority_is_hostish(authority: &str) -> bool {
    !authority.is_empty()
        && (authority.contains('.') || authority.contains(':'))
        && authority.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'-' | b':' | b'_' | b'@' | b'[' | b']')
        })
}

/// Whether a token names its own scheme at the start, so `://` inside a query
/// string cannot make a relative or scheme-less URL look like an absolute one.
fn has_url_scheme(core: &str) -> bool {
    let lower = core.to_ascii_lowercase();
    if URL_PREFIXES.iter().any(|prefix| lower.starts_with(prefix)) {
        return true;
    }
    let Some((scheme, _)) = core.split_once("://") else {
        return false;
    };
    let mut bytes = scheme.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Whether a token carries a query, a fragment, or matrix parameters.
fn has_url_payload(core: &str) -> bool {
    core.contains('?') || core.contains('#') || core.contains(';')
}

/// Bounds `text` to `max` characters on a UTF-8 boundary.
fn cap_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut capped: String = text.chars().take(max.saturating_sub(3)).collect();
    capped.push_str("...");
    capped
}

/// The first line of an uncaught exception's description, falling back to its
/// text, with URLs redacted and bounded so a stack trace cannot fill the reply.
fn page_error_message(
    params: &Value,
    page_origin: Option<&OriginParts>,
    allow_url_host: bool,
) -> Option<String> {
    let details = params.get("exceptionDetails")?;
    let description = details
        .get("exception")
        .and_then(|exception| exception.get("description"))
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .or_else(|| details.get("text").and_then(Value::as_str))?;
    let redacted = redact_urls_in_text(description, page_origin, allow_url_host);
    let first = redacted
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(cap_chars(first, MAX_PAGE_ERROR_CHARS))
}

/// The snapshot command that continues the session's delta series.
fn observation_command(state: &DaemonState, framed: bool) -> Value {
    let baseline = active_session_key(state).and_then(|key| state.delta_baseline_options(&key));
    baseline_snapshot_command(baseline.as_deref(), framed)
}

/// The page session key `snapshot_response` records revisions under.
fn active_session_key(state: &DaemonState) -> Option<String> {
    #[cfg(test)]
    if let Some(key) = state.session_key_override.as_deref() {
        return Some(key.to_string());
    }
    if state.protocol() == Some(super::command_spec::Protocol::Bidi) {
        return state
            .bidi
            .as_ref()
            .map(|ff| ff.active_tab().to_string())
            .filter(|tab| !tab.is_empty());
    }
    if state.browser.is_none() {
        return state
            .webdriver
            .as_ref()
            .and_then(|webdriver| webdriver.session_key().ok());
    }
    state
        .browser
        .as_ref()
        .and_then(|manager| manager.active_session_id().ok())
        .map(str::to_string)
}

/// Rebuilds the snapshot command from the stored option set. A different set
/// would force a full snapshot instead of a delta against the same baseline.
/// A frame-scoped observation always asks for a full tree because the baseline
/// key does not record frames.
fn baseline_snapshot_command(baseline: Option<&str>, framed: bool) -> Value {
    let mut cmd = Map::new();
    let stored = baseline
        .and_then(|options| serde_json::from_str::<Value>(options).ok())
        .filter(Value::is_object);
    match stored {
        Some(stored) => {
            // A tab-level CSS selector belongs to the parent document and must
            // not be replayed inside a selected child frame.
            if !framed {
                if let Some(selector) = stored.get("selector").and_then(Value::as_str) {
                    cmd.insert("selector".to_string(), json!(selector));
                }
            }
            for flag in ["interactive", "compact", "cursor", "urls"] {
                if stored.get(flag).and_then(Value::as_bool) == Some(true) {
                    cmd.insert(flag.to_string(), json!(true));
                }
            }
            if let Some(depth) = stored.get("depth").and_then(Value::as_u64) {
                cmd.insert("maxDepth".to_string(), json!(depth));
            }
        }
        // A page the agent has not seen yet is most useful as interactive entries.
        None => {
            cmd.insert("interactive".to_string(), json!(true));
        }
    }
    cmd.insert("action".to_string(), json!("snapshot"));
    // A frame tree must not replace the tab's revision baseline, whose key
    // ignores frames (O8b), so a frame-scoped observation is one plain full
    // snapshot that moves no revision.
    cmd.insert("delta".to_string(), json!(!framed));
    Value::Object(cmd)
}

/// `resp["data"]` as an object, created when the reply carried none.
fn data_slot(resp: &mut Value) -> &mut Map<String, Value> {
    if !resp.get("data").is_some_and(Value::is_object) {
        resp["data"] = json!({});
    }
    resp["data"]
        .as_object_mut()
        .expect("data was just replaced with an object")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::actions::PendingDialog;

    fn commands(action: &str) -> Value {
        json!({ "id": "1", "action": action, "observe": true })
    }

    async fn unchanged(state: &mut DaemonState, cmd: &Value, resp: &mut Value) -> String {
        let before = serde_json::to_string(resp).unwrap();
        attach(cmd, state, resp, None).await;
        assert_eq!(serde_json::to_string(resp).unwrap(), before);
        before
    }

    #[test]
    fn every_observed_action_is_observable() {
        for action in OBSERVED_ACTIONS {
            assert!(
                is_observable_command(&json!({ "action": action })),
                "{action}"
            );
        }
    }

    #[test]
    fn find_commands_observe_only_page_changing_subactions() {
        for action in FIND_SUBACTION_COMMANDS {
            assert!(
                is_observable_command(&json!({ "action": action })),
                "{action}"
            );
            for subaction in ["click", "fill", "check", "hover"] {
                assert!(
                    is_observable_command(&json!({ "action": action, "subaction": subaction })),
                    "{action} {subaction}"
                );
            }
            for subaction in ["text", "press", "select"] {
                assert!(
                    !is_observable_command(&json!({ "action": action, "subaction": subaction })),
                    "{action} {subaction}"
                );
            }
        }
    }

    #[test]
    fn reads_and_session_commands_are_not_observable() {
        for action in [
            "snapshot",
            "gettext",
            "evaluate",
            "screenshot",
            "tab_new",
            "tab_switch",
            "dialog",
            "confirm",
            "deny",
            "launch",
            "close",
            "find",
        ] {
            assert!(
                !is_observable_command(&json!({ "action": action })),
                "{action}"
            );
        }
        assert!(!is_observable_command(&json!({})));
        assert!(!is_observable_command(&json!({ "action": 7 })));
        assert!(!is_observable_command(
            &json!({ "action": "waitfordownload" })
        ));
    }

    #[test]
    fn wait_commands_are_observable() {
        for action in ["wait", "waitforfunction", "waitforurl", "waitforloadstate"] {
            assert!(
                is_observable_command(&json!({ "action": action })),
                "{action}"
            );
        }
    }

    #[tokio::test]
    async fn missing_or_false_observe_leaves_the_reply_alone() {
        let mut state = DaemonState::new();
        let mut resp = json!({ "success": true, "data": { "clicked": "@e1" } });
        unchanged(&mut state, &json!({ "action": "click" }), &mut resp).await;
        unchanged(
            &mut state,
            &json!({ "action": "click", "observe": false }),
            &mut resp,
        )
        .await;
        unchanged(
            &mut state,
            &json!({ "action": "click", "observe": "yes" }),
            &mut resp,
        )
        .await;
    }

    #[tokio::test]
    async fn reads_are_skipped_even_with_observe() {
        let mut state = DaemonState::new();
        let mut resp = json!({ "success": true, "data": { "snapshot": "tree" } });
        unchanged(&mut state, &commands("snapshot"), &mut resp).await;
    }

    #[tokio::test]
    async fn failed_commands_get_no_observation() {
        let mut state = DaemonState::new();
        let mut resp = json!({ "success": false, "error": "no such ref" });
        unchanged(&mut state, &commands("click"), &mut resp).await;
    }

    #[tokio::test]
    async fn scalar_data_is_left_alone() {
        let mut state = DaemonState::new();
        let mut resp = json!({ "success": true, "data": "https://example.com" });
        unchanged(&mut state, &commands("navigate"), &mut resp).await;
        let mut null_data = json!({ "success": true, "data": null });
        let before = serde_json::to_string(&null_data).unwrap();
        attach(&commands("navigate"), &mut state, &mut null_data, None).await;
        assert_ne!(serde_json::to_string(&null_data).unwrap(), before);
        assert!(null_data["data"]["observation"].is_object());
    }

    #[tokio::test]
    async fn confirmation_required_is_left_alone() {
        let mut state = DaemonState::new();
        let mut resp = json!({
            "success": true,
            "data": { "confirmation_required": true, "action": "click" }
        });
        unchanged(&mut state, &commands("click"), &mut resp).await;
    }

    #[tokio::test]
    async fn dialog_opened_skips_the_snapshot() {
        let mut state = DaemonState::new();
        let mut resp = json!({
            "success": true,
            "data": { "clicked": "@e1", "dialogOpened": true }
        });
        attach(&commands("click"), &mut state, &mut resp, None).await;
        assert_eq!(resp["data"]["observation"]["skipped"], "dialog");
        assert!(resp["data"]["observation"].get("snapshot").is_none());
        assert_eq!(resp["success"], true);
        assert_eq!(resp["data"]["clicked"], "@e1");
    }

    #[tokio::test]
    async fn a_pending_dialog_skips_the_snapshot() {
        let mut state = DaemonState::new();
        state.pending_dialog = Some(PendingDialog {
            dialog_type: "confirm".to_string(),
            message: "leave?".to_string(),
            url: "https://example.com/".to_string(),
            default_prompt: None,
            session_id: None,
            owner_context: None,
        });
        let mut resp = json!({ "success": true, "data": null });
        attach(&commands("click"), &mut state, &mut resp, None).await;
        assert_eq!(resp["data"]["observation"]["skipped"], "dialog");
        assert!(resp["data"]["observation"].get("snapshot").is_none());
    }

    #[tokio::test]
    async fn a_browserless_snapshot_reports_only_the_observation() {
        let mut state = DaemonState::new();
        let mut resp = json!({ "success": true, "data": null, "warning": "STILL_SCROLLING" });
        attach(&commands("click"), &mut state, &mut resp, None).await;
        let observation = &resp["data"]["observation"];
        assert!(
            observation["error"].as_str().is_some_and(|e| !e.is_empty()),
            "{resp}"
        );
        assert_eq!(resp["success"], true);
        assert_eq!(resp["warning"], "STILL_SCROLLING");
        assert!(resp.get("code").is_none());
        assert!(state.pending_action_warning().is_none());
    }

    #[test]
    fn a_first_observation_asks_for_interactive_entries() {
        assert_eq!(
            baseline_snapshot_command(None, false),
            json!({ "action": "snapshot", "delta": true, "interactive": true })
        );
        assert_eq!(
            baseline_snapshot_command(Some("not json"), false),
            json!({ "action": "snapshot", "delta": true, "interactive": true })
        );
        assert_eq!(
            baseline_snapshot_command(Some("[1, 2]"), false),
            json!({ "action": "snapshot", "delta": true, "interactive": true })
        );
    }

    #[test]
    fn a_baseline_replays_its_own_option_set() {
        let stored = json!({
            "selector": "#main",
            "interactive": true,
            "compact": true,
            "depth": 4,
            "urls": true,
        })
        .to_string();
        assert_eq!(
            baseline_snapshot_command(Some(&stored), false),
            json!({
                "action": "snapshot",
                "delta": true,
                "selector": "#main",
                "interactive": true,
                "compact": true,
                "maxDepth": 4,
                "urls": true,
            })
        );
        let bare = json!({
            "selector": null,
            "interactive": false,
            "compact": false,
            "depth": null,
            "urls": false,
        })
        .to_string();
        assert_eq!(
            baseline_snapshot_command(Some(&bare), false),
            json!({ "action": "snapshot", "delta": true })
        );
    }

    #[test]
    fn a_frame_scoped_observation_asks_for_a_full_snapshot() {
        for baseline in [None, Some("not json")] {
            let cmd = baseline_snapshot_command(baseline, true);
            assert_eq!(cmd["delta"], false, "{cmd}");
            assert!(cmd.get("full").is_none(), "{cmd}");
        }
        assert_eq!(baseline_snapshot_command(None, false)["delta"], true);
    }

    #[test]
    fn a_frame_scoped_observation_drops_the_tab_baseline_selector() {
        let stored = json!({
            "selector": "#app",
            "interactive": true,
            "compact": true,
            "depth": 4,
            "urls": true,
        })
        .to_string();
        assert_eq!(
            baseline_snapshot_command(Some(&stored), true),
            json!({
                "action": "snapshot",
                "delta": false,
                "interactive": true,
                "compact": true,
                "maxDepth": 4,
                "urls": true,
            })
        );
        assert_eq!(
            baseline_snapshot_command(Some(&stored), false)["selector"],
            "#app"
        );
    }

    /// ctate's selector case: a tab baseline taken with `-s "#app"` continues on
    /// the main frame and must not be replayed inside a selected child frame.
    #[tokio::test]
    async fn a_frame_observation_does_not_replay_the_tab_baseline_selector() {
        use crate::native::actions::{snapshot_options, snapshot_response};
        use crate::native::snapshot::SnapshotOutput;

        let session = "tab-session".to_string();
        let mut state = DaemonState::new();
        let tab_command = json!({ "action": "snapshot", "delta": true, "selector": "#app" });
        snapshot_response(
            &tab_command,
            &mut state,
            session.clone(),
            &snapshot_options(&tab_command),
            Default::default(),
            SnapshotOutput {
                tree: "- main tab tree".to_string(),
                refs: Vec::new(),
            },
            "https://example.test/".to_string(),
        )
        .expect("tab snapshot");
        state.session_key_override = Some(session);

        let main = observation_command(&state, false);
        assert_eq!(main["selector"], "#app", "{main}");
        assert_eq!(main["delta"], true, "{main}");

        state.active_frame_id = Some("frame-1".to_string());
        let framed = observation_command(&state, true);
        assert!(framed.get("selector").is_none(), "{framed}");
        assert_eq!(framed["delta"], false, "{framed}");

        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            None,
            OBSERVE_TIMEOUT,
            selector_free_frame_runner,
        )
        .await;
        assert_eq!(
            resp["data"]["observation"]["snapshot"],
            json!("- frame tree"),
            "{resp}"
        );
    }

    fn selector_free_frame_runner<'a>(
        cmd: &'a Value,
        _state: &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        Box::pin(async move {
            assert!(cmd.get("selector").is_none(), "{cmd}");
            Ok(json!({ "snapshot": "- frame tree" }))
        })
    }

    fn frame_snapshot_runner<'a>(
        cmd: &'a Value,
        state: &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        Box::pin(async move {
            let options = crate::native::actions::snapshot_options(cmd);
            crate::native::actions::snapshot_response(
                cmd,
                state,
                "tab-session".to_string(),
                &options,
                Default::default(),
                crate::native::snapshot::SnapshotOutput {
                    tree: "- nested frame tree".to_string(),
                    refs: Vec::new(),
                },
                "https://example.test/".to_string(),
            )
        })
    }

    /// ctate's sequence: a full-tab snapshot, a frame-scoped observation, then a
    /// bare `diff snapshot` after returning to the main frame.
    #[tokio::test]
    async fn a_frame_scoped_observation_keeps_the_tab_diff_snapshot_baseline() {
        use crate::native::actions::{
            diff_snapshot_response, diff_snapshot_scope, snapshot_options, snapshot_response,
        };
        use crate::native::element::RefMap;
        use crate::native::snapshot::SnapshotOutput;

        let session = "tab-session".to_string();
        let mut state = DaemonState::new();

        // 1. A full-tab snapshot becomes the tab's implicit `diff snapshot` baseline.
        let tab_command = json!({ "action": "snapshot", "delta": true });
        let tab_options = snapshot_options(&tab_command);
        let tab_snapshot = snapshot_response(
            &tab_command,
            &mut state,
            session.clone(),
            &tab_options,
            Default::default(),
            SnapshotOutput {
                tree: "- main tab tree".to_string(),
                refs: Vec::new(),
            },
            "https://example.test/".to_string(),
        )
        .expect("tab snapshot");
        assert_eq!(tab_snapshot["snapshot"]["kind"], "full", "{tab_snapshot}");

        // 2. Entering a frame and observing there captures a full frame tree.
        state.active_frame_id = Some("frame-1".to_string());
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            None,
            OBSERVE_TIMEOUT,
            frame_snapshot_runner,
        )
        .await;
        assert_eq!(
            resp["data"]["observation"]["snapshot"],
            json!("- nested frame tree"),
            "{resp}"
        );

        // 3. Back on the main frame, a bare `diff snapshot` uses the tab baseline
        // instead of failing with `baseline_mismatch`.
        state.active_frame_id = None;
        let scope = diff_snapshot_scope(&json!({}), &state, &session).expect("tab baseline");
        assert_eq!(scope.options().interactive, tab_options.interactive);
        let diff = diff_snapshot_response(
            &json!({}),
            &mut state,
            session.clone(),
            scope,
            SnapshotOutput {
                tree: "- main tab tree".to_string(),
                refs: Vec::new(),
            },
            RefMap::new(),
        )
        .expect("bare diff snapshot");
        assert_eq!(diff["changed"], false, "{diff}");
        assert_eq!(diff["additions"], 0, "{diff}");
        assert_eq!(diff["removals"], 0, "{diff}");

        // 4. The baseline is state a request cannot name: an explicit `snapshot`
        // carrying `preserveBaseline` still becomes the tab's new baseline.
        snapshot_response(
            &json!({ "action": "snapshot", "delta": true, "preserveBaseline": true }),
            &mut state,
            session.clone(),
            &snapshot_options(&json!({})),
            Default::default(),
            SnapshotOutput {
                tree: "- tab after reload".to_string(),
                refs: Vec::new(),
            },
            "https://example.test/".to_string(),
        )
        .expect("explicit snapshot");
        let scope = diff_snapshot_scope(&json!({}), &state, &session).expect("explicit baseline");
        let moved = diff_snapshot_response(
            &json!({}),
            &mut state,
            session,
            scope,
            SnapshotOutput {
                tree: "- tab after reload".to_string(),
                refs: Vec::new(),
            },
            RefMap::new(),
        )
        .expect("diff after explicit snapshot");
        assert_eq!(moved["changed"], false, "{moved}");
    }

    fn policy(value: serde_json::Value) -> crate::native::policy::ActionPolicy {
        serde_json::from_value(value).expect("policy")
    }

    #[tokio::test]
    async fn a_denied_snapshot_policy_skips_the_observation() {
        let mut state = DaemonState::new();
        state.policy = Some(policy(json!({ "deny": ["snapshot"] })));
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach(&commands("click"), &mut state, &mut resp, None).await;
        assert_eq!(resp["data"]["observation"]["skipped"], "policy", "{resp}");
        assert!(
            resp["data"]["observation"].get("snapshot").is_none(),
            "{resp}"
        );
        assert_eq!(resp["data"]["clicked"], "#go");
        assert!(state.pending_confirmation.is_none());
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn a_confirmed_snapshot_policy_skips_the_observation() {
        let mut state = DaemonState::new();
        state.policy = Some(policy(json!({ "confirm": ["snapshot"] })));
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach(&commands("click"), &mut state, &mut resp, None).await;
        assert_eq!(
            resp["data"]["observation"]["skipped"], "confirmation_required",
            "{resp}"
        );
        assert!(
            resp["data"]["observation"].get("snapshot").is_none(),
            "{resp}"
        );
        assert!(
            state.pending_confirmation.is_none(),
            "an observation never parks a confirmation"
        );
    }

    #[tokio::test]
    async fn a_confirmation_category_for_snapshot_skips_the_observation() {
        let mut state = DaemonState::new();
        state.confirm_actions = crate::native::policy::ConfirmActions::parse("snapshot");
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach(&commands("click"), &mut state, &mut resp, None).await;
        assert_eq!(
            resp["data"]["observation"]["skipped"], "confirmation_required",
            "{resp}"
        );
        assert!(state.pending_confirmation.is_none());
    }

    #[tokio::test]
    async fn an_allowed_snapshot_policy_does_not_skip_the_observation() {
        let mut state = DaemonState::new();
        state.policy = Some(policy(json!({ "allow": ["click", "snapshot"] })));
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach(&commands("click"), &mut state, &mut resp, None).await;
        assert!(
            resp["data"]["observation"].get("skipped").is_none(),
            "{resp}"
        );
        assert!(resp["data"]["observation"]["error"].is_string(), "{resp}");
    }

    fn stalled_snapshot<'a>(
        _cmd: &'a Value,
        _state: &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        Box::pin(std::future::pending())
    }

    fn polluting_stalled_snapshot<'a>(
        _cmd: &'a Value,
        state: &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        state.pollute_observation_state();
        Box::pin(std::future::pending())
    }

    fn polluting_failed_snapshot<'a>(
        _cmd: &'a Value,
        state: &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        state.pollute_observation_state();
        Box::pin(async { Err("snapshot failed".to_string()) })
    }

    #[tokio::test]
    async fn a_timed_out_observation_rolls_back_the_page_state() {
        let mut state = DaemonState::new();
        let before = state.observation_state_fingerprint();
        // The polluting runner really moves the checkpointed state, so the
        // restore assertions below cannot pass vacuously.
        let mut probe = DaemonState::new();
        let probe_before = probe.observation_state_fingerprint();
        probe.pollute_observation_state();
        assert_ne!(probe.observation_state_fingerprint(), probe_before);
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            None,
            std::time::Duration::from_millis(5),
            polluting_stalled_snapshot,
        )
        .await;

        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(
            resp["data"]["observation"]["error"], OBSERVATION_TIMED_OUT,
            "{resp}"
        );
        assert_eq!(resp["data"]["clicked"], "#go", "{resp}");
        assert_eq!(
            state.observation_state_fingerprint(),
            before,
            "a timed-out observation must not move refs or baselines"
        );
    }

    #[tokio::test]
    async fn a_failed_observation_rolls_back_the_page_state() {
        let mut state = DaemonState::new();
        let before = state.observation_state_fingerprint();
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            None,
            OBSERVE_TIMEOUT,
            polluting_failed_snapshot,
        )
        .await;

        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(
            resp["data"]["observation"]["error"], "snapshot failed",
            "{resp}"
        );
        assert_eq!(
            state.observation_state_fingerprint(),
            before,
            "a failed observation must not move refs or baselines"
        );
    }

    #[tokio::test]
    async fn a_stalled_snapshot_times_out_without_failing_the_primary_reply() {
        let mut state = DaemonState::new();
        let mut resp =
            json!({ "success": true, "data": { "clicked": "#go" }, "warning": "STILL_SCROLLING" });
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            None,
            std::time::Duration::from_millis(5),
            stalled_snapshot,
        )
        .await;
        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(resp["warning"], "STILL_SCROLLING", "{resp}");
        assert_eq!(resp["data"]["clicked"], "#go", "{resp}");
        assert_eq!(
            resp["data"]["observation"]["error"], OBSERVATION_TIMED_OUT,
            "{resp}"
        );
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn a_webdriver_session_skips_observation_without_touching_backend() {
        let mut state = DaemonState::new();
        state.webdriver = Some(super::super::webdriver::backend::WebDriverSession::new(
            super::super::webdriver::client::WebDriverClient::new_stub_with_session(
                9,
                "obs-wd".to_string(),
            ),
        ));
        let before = state.observation_state_fingerprint();
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            None,
            OBSERVE_TIMEOUT,
            polluting_stalled_snapshot,
        )
        .await;
        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(
            resp["data"]["observation"]["skipped"], "unsupported_engine",
            "{resp}"
        );
        assert_eq!(state.observation_state_fingerprint(), before);
    }

    fn net_event(method: &str, params: Value) -> CdpEvent {
        CdpEvent {
            method: method.to_string(),
            params,
            session_id: None,
        }
    }

    fn in_session(mut event: CdpEvent, session: &str) -> CdpEvent {
        event.session_id = Some(session.to_string());
        event
    }

    /// Chrome stamps the active page's own events with its session id.
    fn top(event: CdpEvent) -> CdpEvent {
        in_session(event, "top")
    }

    fn request_started(method: &str, kind: &str, url: &str, id: &str) -> CdpEvent {
        top(net_event(
            "Network.requestWillBeSent",
            json!({
                "requestId": id,
                "type": kind,
                "request": { "method": method, "url": url },
            }),
        ))
    }

    fn response_received(id: &str, status: u64) -> CdpEvent {
        top(net_event(
            "Network.responseReceived",
            json!({ "requestId": id, "response": { "status": status } }),
        ))
    }

    fn loading_finished(id: &str) -> CdpEvent {
        top(net_event(
            "Network.loadingFinished",
            json!({ "requestId": id }),
        ))
    }

    fn loading_failed(id: &str, error: &str, canceled: bool) -> CdpEvent {
        top(net_event(
            "Network.loadingFailed",
            json!({ "requestId": id, "errorText": error, "canceled": canceled }),
        ))
    }

    fn exception_thrown(description: &str) -> CdpEvent {
        top(net_event(
            "Runtime.exceptionThrown",
            json!({
                "exceptionDetails": {
                    "text": "Uncaught",
                    "exception": { "description": description },
                },
            }),
        ))
    }

    fn dialog_opening_kind(kind: &str) -> CdpEvent {
        top(net_event(
            "Page.javascriptDialogOpening",
            json!({ "message": "hi", "type": kind }),
        ))
    }

    fn dialog_opening() -> CdpEvent {
        dialog_opening_kind("confirm")
    }

    fn sessions(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn settle_rules(track_requests: bool, track_errors: bool) -> SettleRules {
        SettleRules {
            cap: NETWORK_SETTLE_CAP,
            grace: NETWORK_SETTLE_GRACE,
            track_requests,
            track_errors,
            auto_dialog: true,
        }
    }

    /// Runs the settle step against a queued prefix plus timed events, so the
    /// whole timeline is deterministic under a paused clock.
    async fn settle_script(
        queued: Vec<CdpEvent>,
        timed: Vec<(Duration, CdpEvent)>,
        allowed: &HashSet<String>,
        page_url: Option<&str>,
    ) -> NetworkSettle {
        settle_script_with(queued, timed, allowed, page_url, settle_rules(true, true)).await
    }

    async fn settle_script_with(
        queued: Vec<CdpEvent>,
        timed: Vec<(Duration, CdpEvent)>,
        allowed: &HashSet<String>,
        page_url: Option<&str>,
        rules: SettleRules,
    ) -> NetworkSettle {
        settle_script_events(queued, timed, allowed, page_url, rules, 64).await
    }

    async fn settle_script_events(
        queued: Vec<CdpEvent>,
        timed: Vec<(Duration, CdpEvent)>,
        allowed: &HashSet<String>,
        page_url: Option<&str>,
        rules: SettleRules,
        capacity: usize,
    ) -> NetworkSettle {
        let (tx, rx) = tokio::sync::mpsc::channel(capacity.max(queued.len() + 1));
        for event in queued {
            tx.try_send(event).expect("queued event");
        }
        let sender = tokio::spawn({
            let tx = tx.clone();
            async move {
                for (delay, event) in timed {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    if tx.send(event).await.is_err() {
                        return;
                    }
                }
            }
        });
        let mut tap = ObserveNetworkTap {
            rx,
            dropped: Arc::new(AtomicBool::new(false)),
        };
        let settle = settle_network_events(&mut tap, allowed, page_url, rules).await;
        sender.abort();
        settle
    }

    #[tokio::test]
    async fn settle_returns_at_once_without_counted_requests() {
        tokio::time::pause();
        // A static page only painting an image never waits.
        let settle = settle_script(
            vec![
                request_started("GET", "Image", "https://app.example/logo.png", "1"),
                response_received("1", 200),
                loading_finished("1"),
                request_started("GET", "Stylesheet", "https://app.example/app.css", "2"),
                loading_finished("2"),
            ],
            Vec::new(),
            &sessions(&["top"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.waited_ms, 0);
        assert!(settle.settled);
        assert_eq!(settle.requests, 0);
        assert!(settle.pending.is_empty());

        let silent = settle_script(Vec::new(), Vec::new(), &sessions(&["top"]), None).await;
        assert_eq!(silent.waited_ms, 0);
        assert!(silent.settled);
    }

    #[tokio::test]
    async fn settle_waits_out_a_slow_fetch() {
        tokio::time::pause();
        let settle = settle_script(
            vec![request_started(
                "POST",
                "Fetch",
                "https://app.example/api/comment",
                "1",
            )],
            vec![(Duration::from_millis(300), loading_finished("1"))],
            &sessions(&["top"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.requests, 1);
        assert!(settle.settled);
        assert!(settle.pending.is_empty());
        assert!(
            (375..=425).contains(&settle.waited_ms),
            "{}",
            settle.waited_ms
        );
    }

    #[tokio::test]
    async fn settle_waits_out_a_chained_request() {
        tokio::time::pause();
        let settle = settle_script(
            vec![request_started(
                "GET",
                "XHR",
                "https://app.example/api/a",
                "a",
            )],
            vec![
                (Duration::from_millis(100), loading_finished("a")),
                (
                    Duration::from_millis(50),
                    request_started("GET", "XHR", "https://app.example/api/b", "b"),
                ),
                (Duration::from_millis(100), loading_finished("b")),
            ],
            &sessions(&["top"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.requests, 2);
        assert!(settle.settled);
        assert!(
            (325..=375).contains(&settle.waited_ms),
            "{}",
            settle.waited_ms
        );
    }

    #[tokio::test]
    async fn settle_reports_a_hanging_request_at_the_cap() {
        tokio::time::pause();
        let settle = settle_script(
            vec![request_started(
                "GET",
                "Fetch",
                "https://app.example/api/slow",
                "1",
            )],
            Vec::new(),
            &sessions(&["top"]),
            Some("https://app.example/"),
        )
        .await;
        assert!(!settle.settled);
        assert_eq!(settle.waited_ms, 1500);
        assert_eq!(
            settle.pending,
            vec![json!({ "method": "GET", "url": "/api/slow" })]
        );
    }

    #[tokio::test]
    async fn settle_ignores_requests_that_started_before_the_tap() {
        tokio::time::pause();
        let settle = settle_script(
            vec![
                response_received("long-poll", 200),
                response_received("long-poll", 500),
                loading_failed("long-poll", "net::ERR_FAILED", false),
                loading_finished("long-poll"),
            ],
            Vec::new(),
            &sessions(&["top"]),
            None,
        )
        .await;
        assert_eq!(settle.requests, 0);
        assert!(settle.failed.is_empty());
        assert!(settle.pending.is_empty());
        assert_eq!(settle.waited_ms, 0);
    }

    #[tokio::test]
    async fn settle_ignores_events_from_other_sessions() {
        tokio::time::pause();
        let settle = settle_script(
            vec![
                in_session(
                    request_started("GET", "Fetch", "https://app.example/api/bg", "bg"),
                    "background-tab",
                ),
                in_session(exception_thrown("Error: background"), "background-tab"),
                in_session(dialog_opening(), "background-tab"),
            ],
            Vec::new(),
            &sessions(&["top"]),
            None,
        )
        .await;
        assert_eq!(settle.requests, 0);
        assert!(settle.page_errors.is_empty());
        assert!(!settle.dialog);

        let top = settle_script(
            vec![
                in_session(
                    request_started("GET", "Fetch", "https://app.example/api/x", "1"),
                    "top",
                ),
                in_session(loading_finished("1"), "top"),
            ],
            Vec::new(),
            &sessions(&["top"]),
            None,
        )
        .await;
        assert_eq!(top.requests, 1);
        assert!(top.settled);
    }

    #[tokio::test]
    async fn settle_reports_server_errors_only() {
        tokio::time::pause();
        let settle = settle_script(
            vec![
                request_started("GET", "Fetch", "https://app.example/api/fail", "f"),
                response_received("f", 500),
                loading_finished("f"),
                request_started("POST", "XHR", "https://app.example/api/edit", "u"),
                response_received("u", 422),
                loading_finished("u"),
                request_started("GET", "Fetch", "https://app.example/api/cached", "c"),
                response_received("c", 304),
                loading_finished("c"),
                request_started("GET", "Fetch", "https://app.example/api/zero", "z"),
                response_received("z", 0),
                loading_finished("z"),
                request_started("GET", "Fetch", "https://app.example/api/odd", "o"),
                response_received("o", 399),
                loading_finished("o"),
            ],
            Vec::new(),
            &sessions(&["top"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.failed.len(), 2, "{:?}", settle.failed);
        assert_eq!(settle.failed[0]["status"], 500);
        assert_eq!(settle.failed[0]["url"], "/api/fail");
        assert_eq!(settle.failed[1]["status"], 422);
        assert_eq!(settle.failed[1]["method"], "POST");
    }

    #[tokio::test]
    async fn settle_ignores_canceled_and_aborted_failures() {
        tokio::time::pause();
        let settle = settle_script(
            vec![
                request_started("GET", "XHR", "https://app.example/api/a", "a"),
                loading_failed("a", "net::ERR_FAILED", true),
                request_started("GET", "XHR", "https://app.example/api/b", "b"),
                loading_failed("b", "net::ERR_ABORTED", false),
                request_started("GET", "XHR", "https://app.example/api/c", "c"),
                loading_failed("c", "net::ERR_CONNECTION_REFUSED", false),
            ],
            Vec::new(),
            &sessions(&["top"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.failed.len(), 1, "{:?}", settle.failed);
        assert_eq!(settle.failed[0]["error"], "net::ERR_CONNECTION_REFUSED");
        assert_eq!(settle.failed[0]["url"], "/api/c");
        assert!(settle.pending.is_empty());
        assert!(settle.settled);
    }

    #[tokio::test]
    async fn settle_follows_a_redirect_that_reuses_the_request_id() {
        tokio::time::pause();
        let redirect = top(net_event(
            "Network.requestWillBeSent",
            json!({
                "requestId": "r",
                "type": "Document",
                "redirectResponse": { "status": 302 },
                "request": { "method": "GET", "url": "https://app.example/next" },
            }),
        ));
        let settle = settle_script(
            vec![request_started(
                "GET",
                "Document",
                "https://app.example/start",
                "r",
            )],
            vec![
                (Duration::from_millis(10), redirect),
                (Duration::from_millis(200), response_received("r", 500)),
                (Duration::from_millis(50), loading_finished("r")),
            ],
            &sessions(&["top"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.requests, 1);
        assert!(settle.settled);
        assert_eq!(settle.failed.len(), 1);
        assert_eq!(settle.failed[0]["url"], "/next");
        assert!(
            (335..=385).contains(&settle.waited_ms),
            "{}",
            settle.waited_ms
        );
    }

    #[tokio::test]
    async fn settle_strips_queries_fragments_and_foreign_origins() {
        tokio::time::pause();
        let settle = settle_script(
            vec![
                request_started(
                    "GET",
                    "Fetch",
                    "https://app.example/api/comments?token=secret#frag",
                    "1",
                ),
                request_started(
                    "GET",
                    "Fetch",
                    "https://api.example.com:8443/v1/x?key=secret",
                    "2",
                ),
                request_started("GET", "Fetch", "data:text/html,secret", "3"),
                request_started("GET", "Fetch", "blob:https://app.example/abc", "4"),
                request_started(
                    "GET",
                    "Fetch",
                    "https://app.example/quote/%E2%9C%93?token=secret",
                    "5",
                ),
            ],
            Vec::new(),
            &sessions(&["top"]),
            Some("https://app.example/page"),
        )
        .await;
        let urls: Vec<&str> = settle
            .pending
            .iter()
            .map(|pending| pending["url"].as_str().unwrap())
            .collect();
        assert_eq!(
            urls,
            vec![
                "/api/comments",
                "api.example.com:8443/v1/x",
                "data:",
                "blob:",
                "/quote/%E2%9C%93",
            ]
        );
    }

    #[tokio::test]
    async fn settle_caps_pending_failed_and_page_errors() {
        tokio::time::pause();
        let queued = (0..7)
            .map(|index| {
                request_started(
                    "GET",
                    "XHR",
                    &format!("https://app.example/api/{index}"),
                    &format!("r{index}"),
                )
            })
            .collect();
        let settle = settle_script(
            queued,
            Vec::new(),
            &sessions(&["top"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.pending.len(), MAX_SETTLE_PENDING);
        assert_eq!(settle.pending_more, 2);
        assert!(!settle.settled);

        let failing: Vec<CdpEvent> = (0..7)
            .flat_map(|index| {
                [
                    request_started(
                        "GET",
                        "Fetch",
                        &format!("https://app.example/api/{index}"),
                        &format!("f{index}"),
                    ),
                    response_received(&format!("f{index}"), 500),
                    loading_finished(&format!("f{index}")),
                ]
            })
            .collect();
        let settle = settle_script(
            failing,
            Vec::new(),
            &sessions(&["top"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.failed.len(), MAX_SETTLE_FAILED);
        assert_eq!(settle.failed_more, 2);
        assert!(settle.settled);
    }

    #[tokio::test]
    async fn settle_keeps_three_page_errors_at_one_bounded_line_each() {
        tokio::time::pause();
        let long = format!("Error: {}\n    at handler (app.js:1:1)", "x".repeat(500));
        let settle = settle_script(
            vec![
                exception_thrown(&long),
                exception_thrown("Error: second\n    at other (app.js:2:2)"),
                exception_thrown("Uncaught\n    at third (app.js:3:3)"),
                exception_thrown("Error: fourth"),
            ],
            Vec::new(),
            &sessions(&["top"]),
            None,
        )
        .await;
        assert_eq!(settle.page_errors.len(), MAX_SETTLE_PAGE_ERRORS);
        assert_eq!(settle.page_errors[0].chars().count(), MAX_PAGE_ERROR_CHARS);
        assert!(settle.page_errors[0].starts_with("Error: xxx"));
        assert_eq!(settle.page_errors[1], "Error: second");
        assert_eq!(settle.page_errors[2], "Uncaught");
        assert_eq!(settle.waited_ms, 0);
    }

    #[tokio::test]
    async fn settle_stops_at_a_dialog() {
        tokio::time::pause();
        let settle = settle_script(
            vec![request_started(
                "GET",
                "Fetch",
                "https://app.example/api/a",
                "1",
            )],
            vec![(Duration::from_millis(50), dialog_opening())],
            &sessions(&["top"]),
            Some("https://app.example/"),
        )
        .await;
        assert!(settle.dialog);
        assert_eq!(settle.waited_ms, 0);
    }

    /// A reply carries `data.observation.network` only when the caller opened a
    /// tap, and the settle report rides on a failed observation too.
    async fn attach_with_tap(events: Vec<CdpEvent>) -> Value {
        attach_with_tap_state(&mut DaemonState::new(), events).await
    }

    async fn attach_with_tap_state(state: &mut DaemonState, events: Vec<CdpEvent>) -> Value {
        // A tap only exists for a live browser, whose active page reports under a
        // session id. The test state stands one in.
        state.active_iframe_sessions.insert("top".to_string());
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        for event in events {
            tx.try_send(event).expect("tap event");
        }
        let _sender = tx;
        let tap = ObserveNetworkTap {
            rx,
            dropped: Arc::new(AtomicBool::new(false)),
        };
        attach(&commands("click"), state, &mut resp, Some(tap)).await;
        resp
    }

    #[tokio::test]
    async fn an_observation_carries_the_settle_report() {
        tokio::time::pause();
        let resp = attach_with_tap(vec![
            request_started("POST", "Fetch", "https://app.example/api/comment", "1"),
            loading_finished("1"),
        ])
        .await;
        let network = &resp["data"]["observation"]["network"];
        assert_eq!(network["requests"], 1, "{resp}");
        assert_eq!(network["settled"], true, "{resp}");
        assert!(network["pending"].as_array().unwrap().is_empty());
        assert!(resp["data"]["observation"]["error"].is_string(), "{resp}");
    }

    #[tokio::test]
    async fn a_dialog_during_the_settle_skips_the_snapshot() {
        tokio::time::pause();
        let resp = attach_with_tap(vec![dialog_opening()]).await;
        assert_eq!(resp["data"]["observation"], json!({ "skipped": "dialog" }));
    }

    #[tokio::test]
    async fn an_auto_dismissed_alert_during_settle_still_snapshots() {
        tokio::time::pause();
        for kind in ["alert", "beforeunload"] {
            let mut state = DaemonState::new();
            state.active_iframe_sessions.insert("top".to_string());
            assert!(state.auto_dialog);
            let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            for event in [
                request_started("GET", "Fetch", "https://app.example/api/ping", "1"),
                loading_finished("1"),
                dialog_opening_kind(kind),
            ] {
                tx.try_send(event).expect("queued event");
            }
            attach_with(
                &commands("click"),
                &mut state,
                &mut resp,
                Some(ObserveNetworkTap {
                    rx,
                    dropped: Arc::new(AtomicBool::new(false)),
                }),
                OBSERVE_TIMEOUT,
                |_cmd, _state| Box::pin(async { Ok(json!({ "tree": "- button \"ok\"" })) }),
            )
            .await;
            drop(tx);
            assert!(
                resp["data"]["observation"].get("skipped").is_none(),
                "{kind} should not skip with auto_dialog on: {resp}"
            );
            assert_eq!(
                resp["data"]["observation"]["network"]["settled"],
                json!(true),
                "{kind} should still finish settling: {resp}"
            );
            assert_eq!(
                resp["data"]["observation"]["tree"],
                json!("- button \"ok\""),
                "{kind} should keep its snapshot: {resp}"
            );
        }
    }

    #[tokio::test]
    async fn an_alert_during_settle_skips_when_auto_dialog_is_off() {
        tokio::time::pause();
        let mut state = DaemonState::new();
        state.auto_dialog = false;
        let resp = attach_with_tap_state(&mut state, vec![dialog_opening_kind("alert")]).await;
        assert_eq!(resp["data"]["observation"], json!({ "skipped": "dialog" }));
    }

    #[tokio::test]
    async fn an_observation_without_a_tap_has_no_network_report() {
        let mut state = DaemonState::new();
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach(&commands("click"), &mut state, &mut resp, None).await;
        assert!(
            resp["data"]["observation"].get("network").is_none(),
            "{resp}"
        );
    }

    #[test]
    fn active_observation_sessions_skip_background_tab_frames() {
        let mut state = DaemonState::new();
        state
            .iframe_sessions
            .insert("frame-bg".to_string(), "session-bg".to_string());
        state
            .active_iframe_sessions
            .insert("session-active".to_string());
        assert_eq!(
            state.active_observation_sessions(),
            sessions(&["session-active"])
        );
    }

    #[tokio::test]
    async fn settle_ignores_unattributed_events() {
        tokio::time::pause();
        let settle = settle_script(
            vec![
                net_event(
                    "Network.requestWillBeSent",
                    json!({
                        "requestId": "1",
                        "type": "Fetch",
                        "request": { "method": "GET", "url": "https://app.example/api/x" },
                    }),
                ),
                net_event(
                    "Runtime.exceptionThrown",
                    json!({ "exceptionDetails": { "text": "boom" } }),
                ),
                net_event(
                    "Page.javascriptDialogOpening",
                    json!({ "message": "hi", "type": "alert" }),
                ),
            ],
            Vec::new(),
            &sessions(&["top"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.requests, 0);
        assert!(settle.page_errors.is_empty());
        assert!(!settle.dialog);
    }

    #[tokio::test]
    async fn settle_tracks_the_same_request_id_on_two_sessions() {
        tokio::time::pause();
        let settle = settle_script(
            vec![
                in_session(
                    request_started("GET", "XHR", "https://app.example/api/top", "7"),
                    "top",
                ),
                in_session(
                    request_started("GET", "XHR", "https://frame.example/api/frame", "7"),
                    "frame-a",
                ),
            ],
            Vec::new(),
            &sessions(&["top", "frame-a"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.requests, 2);
        assert_eq!(settle.pending.len(), 2, "{:?}", settle.pending);
    }

    #[tokio::test]
    async fn settle_finishes_a_frame_document_on_the_frame_session() {
        tokio::time::pause();
        // Chromium navigates an out-of-process frame from its parent, so the
        // document request starts on the parent's session and finishes on the
        // frame's own session once it commits there.
        let settle = settle_script(
            vec![
                in_session(
                    request_started("GET", "Document", "https://frame.example/inner", "L1"),
                    "top",
                ),
                in_session(response_received("L1", 200), "top"),
                in_session(loading_finished("L1"), "frame-a"),
            ],
            Vec::new(),
            &sessions(&["top", "frame-a"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.requests, 1);
        assert!(settle.pending.is_empty(), "{:?}", settle.pending);
        assert!(settle.settled);
        assert!(settle.waited_ms < 1000, "waited {}ms", settle.waited_ms);

        let failed = settle_script(
            vec![
                in_session(
                    request_started("GET", "Document", "https://frame.example/inner", "L2"),
                    "top",
                ),
                in_session(loading_failed("L2", "net::ERR_FAILED", false), "frame-a"),
            ],
            Vec::new(),
            &sessions(&["top", "frame-a"]),
            Some("https://app.example/"),
        )
        .await;
        assert!(failed.pending.is_empty(), "{:?}", failed.pending);
        assert_eq!(failed.failed.len(), 1, "{:?}", failed.failed);
    }

    #[tokio::test]
    async fn settle_finishes_a_shared_request_id_only_on_its_own_session() {
        tokio::time::pause();
        let settle = settle_script(
            vec![
                in_session(
                    request_started("GET", "XHR", "https://app.example/api/top", "7"),
                    "top",
                ),
                in_session(
                    request_started("GET", "XHR", "https://frame.example/api/frame", "7"),
                    "frame-a",
                ),
                in_session(loading_finished("7"), "frame-a"),
            ],
            Vec::new(),
            &sessions(&["top", "frame-a"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.requests, 2);
        assert_eq!(
            settle.pending,
            vec![json!({ "method": "GET", "url": "/api/top" })]
        );
    }

    #[tokio::test]
    async fn settle_keeps_another_sessions_request_on_an_untracked_finish() {
        tokio::time::pause();
        // A finish on a frame for an id the frame never started does not close
        // the parent's request that shares the id.
        let settle = settle_script(
            vec![
                in_session(
                    request_started("GET", "XHR", "https://app.example/api/top", "7"),
                    "top",
                ),
                in_session(loading_finished("7"), "frame-a"),
            ],
            Vec::new(),
            &sessions(&["top", "frame-a"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.requests, 1);
        assert!(!settle.settled);
        assert_eq!(
            settle.pending,
            vec![json!({ "method": "GET", "url": "/api/top" })]
        );

        // Two open navigations share the id, so the finish cannot name either one.
        let settle = settle_script(
            vec![
                in_session(
                    request_started("GET", "Document", "https://app.example/a", "8"),
                    "top",
                ),
                in_session(
                    request_started("GET", "Document", "https://frame.example/b", "8"),
                    "frame-a",
                ),
                in_session(loading_finished("8"), "frame-b"),
            ],
            Vec::new(),
            &sessions(&["top", "frame-a", "frame-b"]),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.requests, 2);
        assert_eq!(settle.pending.len(), 2, "{:?}", settle.pending);
        assert!(!settle.settled);
    }

    #[tokio::test]
    async fn settle_reports_a_saturated_drain_as_unsettled() {
        tokio::time::pause();
        // Images are never counted, so only the drain bound can stop this one.
        let queued: Vec<CdpEvent> = (0..(MAX_DRAIN_EVENTS + 8))
            .map(|index| {
                request_started(
                    "GET",
                    "Image",
                    &format!("https://app.example/{index}.png"),
                    &format!("i{index}"),
                )
            })
            .collect();
        let settle = settle_script_events(
            queued,
            Vec::new(),
            &sessions(&["top"]),
            Some("https://app.example/"),
            settle_rules(true, true),
            MAX_DRAIN_EVENTS + 16,
        )
        .await;
        assert!(!settle.settled);
        assert_eq!(settle.requests, 0);
        assert_eq!(settle.waited_ms, 0);
    }

    #[tokio::test]
    async fn settle_stops_tracking_past_the_request_bound() {
        tokio::time::pause();
        let total = MAX_TRACKED_REQUESTS + 40;
        let queued: Vec<CdpEvent> = (0..total)
            .map(|index| {
                request_started(
                    "GET",
                    "XHR",
                    &format!("https://app.example/api/{index}"),
                    &format!("r{index}"),
                )
            })
            .collect();
        let settle = settle_script_events(
            queued,
            Vec::new(),
            &sessions(&["top"]),
            Some("https://app.example/"),
            settle_rules(true, true),
            total + 1,
        )
        .await;
        assert_eq!(settle.requests, total);
        assert_eq!(settle.pending.len(), MAX_SETTLE_PENDING);
        assert_eq!(
            settle.pending_more,
            total - MAX_SETTLE_PENDING,
            "the reply must count what it could not store"
        );
        assert!(!settle.settled);
    }

    #[tokio::test]
    async fn settle_reports_a_disconnected_tap_as_unsettled() {
        tokio::time::pause();
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tx.try_send(request_started(
            "GET",
            "Fetch",
            "https://app.example/api/a",
            "1",
        ))
        .unwrap();
        drop(tx);
        let mut tap = ObserveNetworkTap {
            rx,
            dropped: Arc::new(AtomicBool::new(false)),
        };
        let settle = settle_network_events(
            &mut tap,
            &sessions(&["top"]),
            Some("https://app.example/"),
            settle_rules(true, true),
        )
        .await;
        assert!(!settle.settled);
        assert_eq!(settle.pending.len(), 1);
    }

    #[tokio::test]
    async fn settle_bounds_methods_and_failure_text() {
        tokio::time::pause();
        let settle = settle_script(
            vec![
                request_started(&"X".repeat(40), "Fetch", "https://app.example/api/a", "1"),
                loading_failed("1", &format!("failed {}", "y".repeat(500)), false),
            ],
            Vec::new(),
            &sessions(&["top"]),
            Some("https://app.example/"),
        )
        .await;
        let failed = &settle.failed[0];
        assert_eq!(failed["method"], "X".repeat(MAX_SETTLE_METHOD_CHARS));
        assert_eq!(
            failed["error"].as_str().unwrap().chars().count(),
            MAX_SETTLE_ERROR_CHARS
        );
    }

    #[tokio::test]
    async fn a_denied_network_policy_hides_every_request_signal() {
        tokio::time::pause();
        let mut state = DaemonState::new();
        state.policy = Some(policy(json!({ "deny": ["network"] })));
        let resp = attach_with_tap_state(
            &mut state,
            vec![
                request_started(
                    "POST",
                    "Fetch",
                    "https://app.example/api/comment?token=secret",
                    "1",
                ),
                loading_finished("1"),
                exception_thrown("Error: boom"),
            ],
        )
        .await;
        let observation = &resp["data"]["observation"];
        // The snapshot still ran; only the request signals are gone.
        assert!(observation["error"].is_string(), "{resp}");
        assert_eq!(
            observation["network"],
            json!({ "pageErrors": ["Error: boom"] }),
            "{resp}"
        );
        assert!(!resp.to_string().contains("api.example"), "{resp}");
        assert!(!resp.to_string().contains("token=secret"), "{resp}");
    }

    #[tokio::test]
    async fn a_denied_network_policy_omits_the_report_entirely_when_quiet() {
        tokio::time::pause();
        let mut state = DaemonState::new();
        state.policy = Some(policy(json!({ "deny": ["requests"] })));
        let resp = attach_with_tap_state(
            &mut state,
            vec![
                request_started("POST", "Fetch", "https://app.example/api/comment", "1"),
                loading_finished("1"),
            ],
        )
        .await;
        assert!(
            resp["data"]["observation"].get("network").is_none(),
            "{resp}"
        );
        assert!(resp["data"]["observation"]["error"].is_string(), "{resp}");
    }

    #[tokio::test]
    async fn a_denied_errors_policy_hides_page_errors() {
        tokio::time::pause();
        let mut state = DaemonState::new();
        state.policy = Some(policy(json!({ "deny": ["errors"] })));
        let resp = attach_with_tap_state(
            &mut state,
            vec![
                request_started("POST", "Fetch", "https://app.example/api/comment", "1"),
                loading_finished("1"),
                exception_thrown("Error: boom https://alice:s3cr3t@api.example.com/x?token=abc"),
            ],
        )
        .await;
        let network = &resp["data"]["observation"]["network"];
        assert_eq!(network["requests"], 1, "{resp}");
        assert_eq!(network["pageErrors"], json!([]), "{resp}");
        assert!(!resp.to_string().contains("s3cr3t"), "{resp}");
    }

    #[tokio::test]
    async fn a_confirmation_policy_omits_signals_without_parking_one() {
        tokio::time::pause();
        let mut state = DaemonState::new();
        state.policy = Some(policy(json!({ "confirm": ["requests", "errors"] })));
        let resp = attach_with_tap_state(
            &mut state,
            vec![
                request_started("POST", "Fetch", "https://app.example/api/comment", "1"),
                loading_finished("1"),
                exception_thrown("Error: boom"),
            ],
        )
        .await;
        assert!(
            resp["data"]["observation"].get("network").is_none(),
            "{resp}"
        );
        assert!(state.pending_confirmation.is_none());
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn a_fully_denied_policy_still_skips_the_snapshot_for_a_dialog() {
        tokio::time::pause();
        let mut state = DaemonState::new();
        state.policy = Some(policy(json!({ "deny": ["requests", "errors"] })));
        let resp = attach_with_tap_state(&mut state, vec![dialog_opening()]).await;
        assert_eq!(resp["data"]["observation"], json!({ "skipped": "dialog" }));
    }

    #[tokio::test]
    async fn an_observation_redacts_credentials_queries_and_fragments() {
        tokio::time::pause();
        let secret = "https://alice:s3cr3t@api.example.com/secret?token=abc#frag";
        let resp = attach_with_tap_state(
            &mut DaemonState::new(),
            vec![
                request_started("POST", "Fetch", secret, "1"),
                response_received("1", 500),
                loading_finished("1"),
                request_started("GET", "Fetch", "https://app.example/api/blocked", "2"),
                loading_failed("2", &format!("net::ERR_BLOCKED {secret}"), false),
                exception_thrown(&format!("Error: failed on {secret}\n    at app.js:1:1")),
            ],
        )
        .await;
        let observation = resp["data"]["observation"].clone();
        let text_of = |text: crate::output::ObservationText| {
            format!(
                "{}{}",
                text.stdout.unwrap_or_default(),
                text.stderr.unwrap_or_default()
            )
        };
        let rendered = text_of(crate::output::format_observation(
            &observation,
            &crate::output::OutputOptions::default(),
        ));
        // The MCP tool text goes through this same renderer under the reply's
        // nonce, boundaries on.
        let mcp_text = text_of(crate::output::format_observation_with_nonce(
            &observation,
            &crate::output::OutputOptions {
                content_boundaries: true,
                ..crate::output::OutputOptions::default()
            },
            "mcpnonce",
        ));
        let json = resp.to_string();
        for haystack in [&json, &rendered, &mcp_text] {
            assert!(!haystack.contains("s3cr3t"), "{haystack}");
            assert!(!haystack.contains("token=abc"), "{haystack}");
            assert!(!haystack.contains("#frag"), "{haystack}");
            assert!(!haystack.contains("alice"), "{haystack}");
        }
        assert!(json.contains("api.example.com/secret"), "{json}");
        assert!(
            rendered.contains("network: failed POST api.example.com/secret 500"),
            "{rendered}"
        );
        assert!(
            rendered.contains("page error: Error: failed on api.example.com/secret"),
            "{rendered}"
        );
    }

    #[test]
    fn an_empty_session_set_allows_nothing() {
        let empty = HashSet::new();
        assert!(!session_allowed(Some("tab-1"), &empty));
        assert!(!session_allowed(None, &empty));
        assert!(!session_allowed(Some(""), &empty));

        let top = sessions(&["top"]);
        assert!(session_allowed(Some("top"), &top));
        assert!(!session_allowed(None, &top));
        assert!(!session_allowed(Some("background-tab"), &top));

        // A direct page connection names its target with the empty id.
        let direct = sessions(&[""]);
        assert!(session_allowed(None, &direct));
    }

    #[tokio::test]
    async fn settle_rejects_every_event_with_an_empty_session_set() {
        tokio::time::pause();
        let settle = settle_script(
            vec![
                in_session(
                    request_started("GET", "Fetch", "https://app.example/api/x", "1"),
                    "tab-1",
                ),
                net_event(
                    "Runtime.exceptionThrown",
                    json!({ "exceptionDetails": { "text": "boom" } }),
                ),
            ],
            Vec::new(),
            &HashSet::new(),
            Some("https://app.example/"),
        )
        .await;
        assert_eq!(settle.requests, 0);
        assert!(settle.page_errors.is_empty());
        assert!(!settle.dialog);
    }

    #[tokio::test]
    async fn an_observation_redacts_uppercase_urls_and_matrix_parameters() {
        tokio::time::pause();
        let secret = "HTTPS://alice:s3cr3t@api.example.com/p;a=1?token=xyz#frag";
        let resp = attach_with_tap_state(
            &mut DaemonState::new(),
            vec![
                request_started("GET", "Fetch", "https://app.example/api/blocked", "1"),
                loading_failed("1", &format!("net::ERR_BLOCKED ({secret})."), false),
                exception_thrown(&format!("Error: failed at {secret}; retry")),
            ],
        )
        .await;
        let observation = resp["data"]["observation"].clone();
        let rendered = {
            let text = crate::output::format_observation(
                &observation,
                &crate::output::OutputOptions::default(),
            );
            format!(
                "{}{}",
                text.stdout.unwrap_or_default(),
                text.stderr.unwrap_or_default()
            )
        };
        let json = resp.to_string();
        for haystack in [&json, &rendered] {
            assert!(!haystack.contains("s3cr3t"), "{haystack}");
            assert!(!haystack.contains("a=1"), "{haystack}");
            assert!(!haystack.contains("token=xyz"), "{haystack}");
            assert!(!haystack.contains("frag"), "{haystack}");
        }
        assert!(
            rendered.contains(
                "network: failed GET app.example/api/blocked net::ERR_BLOCKED (api.example.com/p)."
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("page error: Error: failed at api.example.com/p;"),
            "{rendered}"
        );
    }

    #[tokio::test]
    async fn a_denied_network_policy_replaces_page_error_urls_with_a_placeholder() {
        tokio::time::pause();
        let mut state = DaemonState::new();
        state.policy = Some(policy(json!({ "deny": ["network"] })));
        let resp = attach_with_tap_state(
            &mut state,
            vec![exception_thrown(
                "Error: failed on https://alice:s3cr3t@api.example.com/secret?token=abc",
            )],
        )
        .await;
        assert_eq!(
            resp["data"]["observation"]["network"],
            json!({ "pageErrors": ["Error: failed on [redacted-url]"] }),
            "{resp}"
        );
        assert!(!resp.to_string().contains("api.example.com"), "{resp}");
        assert!(!resp.to_string().contains("s3cr3t"), "{resp}");
        assert!(!resp.to_string().contains("token=abc"), "{resp}");
    }

    #[tokio::test]
    async fn an_observation_redacts_scheme_relative_urls() {
        tokio::time::pause();
        let secret = "//user:sample@host.test/path;m=1?token=sample#frag";
        let resp = attach_with_tap_state(
            &mut DaemonState::new(),
            vec![
                request_started("GET", "Fetch", "https://app.example/api/rel", "1"),
                loading_failed(
                    "1",
                    &format!("net::ERR_BLOCKED ({secret}) url={secret}"),
                    false,
                ),
                exception_thrown(&format!("Error: failed loading {secret} url={secret}")),
            ],
        )
        .await;
        let json = resp.to_string();
        let rendered = crate::output::format_observation_with_nonce(
            &resp["data"]["observation"],
            &crate::output::OutputOptions::default(),
            "nonce-rel",
        )
        .stdout
        .unwrap();
        for haystack in [&json, &rendered] {
            assert!(!haystack.contains("user:sample"), "{haystack}");
            assert!(!haystack.contains("token=sample"), "{haystack}");
            assert!(!haystack.contains("m=1"), "{haystack}");
            assert!(!haystack.contains("frag"), "{haystack}");
        }
        assert!(rendered.contains("host.test/path"), "{rendered}");
        assert!(rendered.contains("url=host.test/path"), "{rendered}");

        // When network telemetry is policy-denied, scheme-relative URLs in page
        // errors must collapse to the placeholder rather than leaking the host,
        // including behind `key=value` prefixes.
        let mut denied = DaemonState::new();
        denied.policy = Some(policy(json!({ "deny": ["network"] })));
        let denied_resp = attach_with_tap_state(
            &mut denied,
            vec![exception_thrown(&format!(
                "Error: failed loading {secret} url={secret}"
            ))],
        )
        .await;
        assert_eq!(
            denied_resp["data"]["observation"]["network"],
            json!({ "pageErrors": ["Error: failed loading [redacted-url] url=[redacted-url]"] }),
            "{denied_resp}"
        );
        assert!(
            !denied_resp.to_string().contains("host.test"),
            "{denied_resp}"
        );

        // Deeply nested `k1=k2=...=//secret` prefixes must terminate iteratively
        // without overflowing the stack or preserving any unprocessed secret.
        let nested = format!("{}{secret}", "k=".repeat(5_000));
        let nested_resp = attach_with_tap_state(
            &mut DaemonState::new(),
            vec![exception_thrown(&format!("Error: {nested}"))],
        )
        .await;
        let nested_json = nested_resp.to_string();
        assert!(!nested_json.contains("user:sample"), "{nested_json}");
        assert!(!nested_json.contains("token=sample"), "{nested_json}");
        assert!(nested_json.contains("[redacted-url]"), "{nested_json}");
    }

    #[tokio::test]
    async fn a_tap_that_lost_an_event_is_never_settled() {
        tokio::time::pause();
        let dropped = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        // Exactly what the bounded method tap does when its queue is full: keep
        // the first event, fail the second, and say so.
        tx.try_send(request_started(
            "GET",
            "XHR",
            "https://app.example/api/a",
            "1",
        ))
        .unwrap();
        assert!(matches!(
            tx.try_send(request_started(
                "GET",
                "XHR",
                "https://app.example/api/b",
                "2"
            )),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_))
        ));
        dropped.store(true, Ordering::Release);
        drop(tx);
        let mut tap = ObserveNetworkTap { rx, dropped };
        let settle = settle_network_events(
            &mut tap,
            &sessions(&["top"]),
            Some("https://app.example/"),
            settle_rules(true, true),
        )
        .await;
        assert!(!settle.settled);
    }

    #[tokio::test]
    async fn a_tap_that_lost_an_event_still_reports_what_it_delivered() {
        tokio::time::pause();
        // The client already said it dropped an event before this step ran, and a
        // 500 for the request it did deliver is still buffered.
        let dropped = Arc::new(AtomicBool::new(true));
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        for event in [
            request_started("POST", "Fetch", "https://app.example/api/comment", "1"),
            response_received("1", 500),
            loading_finished("1"),
        ] {
            tx.try_send(event).expect("tap event");
        }
        let mut tap = ObserveNetworkTap { rx, dropped };
        let settle = settle_network_events(
            &mut tap,
            &sessions(&["top"]),
            Some("https://app.example/"),
            settle_rules(true, true),
        )
        .await;
        assert_eq!(settle.requests, 1);
        assert_eq!(settle.failed.len(), 1, "{:?}", settle.failed);
        assert_eq!(settle.failed[0]["status"], 500);
        assert_eq!(settle.failed[0]["url"], "/api/comment");
        assert!(settle.pending.is_empty(), "{:?}", settle.pending);
        assert!(!settle.settled);
    }

    #[tokio::test]
    async fn a_page_past_the_request_bound_still_waits_for_what_it_tracks() {
        tokio::time::pause();
        // Every request arrives before any finish, so the tracked set fills before
        // the drain ends. The reply must still wait them out, not return at once.
        let total = MAX_TRACKED_REQUESTS + 1;
        let queued: Vec<CdpEvent> = (0..total)
            .map(|index| {
                request_started(
                    "GET",
                    "XHR",
                    &format!("https://app.example/api/{index}"),
                    &format!("r{index}"),
                )
            })
            .collect();
        let timed: Vec<(Duration, CdpEvent)> = (0..total)
            .map(|index| {
                (
                    Duration::from_millis(1),
                    loading_finished(&format!("r{index}")),
                )
            })
            .collect();
        let settle = settle_script_events(
            queued,
            timed,
            &sessions(&["top"]),
            Some("https://app.example/"),
            settle_rules(true, true),
            total * 2 + 1,
        )
        .await;
        assert_eq!(settle.requests, total);
        assert!(
            settle.waited_ms > 0,
            "a capped drain must still settle what it tracks"
        );
        assert!(settle.pending.is_empty(), "{:?}", settle.pending);
        assert_eq!(
            settle.pending_more, 1,
            "the reply must count the request it could not store"
        );
        assert!(!settle.settled);
    }

    #[test]
    fn page_errors_redact_scheme_less_urls() {
        let page_origin = page_origin_of(Some("https://app.example/"));
        let params = |description: &str| {
            json!({
                "exceptionDetails": {
                    "text": "Uncaught",
                    "exception": { "description": description },
                },
            })
        };
        for (description, allowed, denied) in [
            (
                "Error: request to /api/x?token=secret#frag failed",
                "Error: request to /api/x failed",
                "Error: request to [redacted-url] failed",
            ),
            (
                "Error: request to api.example.com/x?token=secret#frag failed",
                "Error: request to api.example.com/x failed",
                "Error: request to [redacted-url] failed",
            ),
            (
                "Error: request to api.example.com:8443/x?token=secret failed",
                "Error: request to api.example.com:8443/x failed",
                "Error: request to [redacted-url] failed",
            ),
            (
                "Error: request to host:8080/path?q=1 failed",
                "Error: request to host:8080/path failed",
                "Error: request to [redacted-url] failed",
            ),
            (
                "Error: request to localhost:3000/api?token=secret failed",
                "Error: request to localhost:3000/api failed",
                "Error: request to [redacted-url] failed",
            ),
        ] {
            assert_eq!(
                page_error_message(&params(description), page_origin.as_ref(), true).as_deref(),
                Some(allowed),
                "{description}"
            );
            assert_eq!(
                page_error_message(&params(description), page_origin.as_ref(), false).as_deref(),
                Some(denied),
                "{description}"
            );
        }
        // A port the browser would reject still cannot let its query through.
        for description in [
            "Error: at host:99999/x?token=secret",
            "Error: at host:abc/x?token=secret",
            "Error: at host:/x?token=secret",
        ] {
            for allow_url_host in [true, false] {
                let message =
                    page_error_message(&params(description), page_origin.as_ref(), allow_url_host)
                        .expect("message");
                assert!(!message.contains("token=secret"), "{message}");
                assert!(message.contains("Error: at "), "{message}");
            }
        }
        // A path with nothing to strip and a dotted word are not URLs.
        for text in ["Error: open /usr/bin/foo failed", "Error: foo.bar is set"] {
            assert_eq!(
                page_error_message(&params(text), page_origin.as_ref(), false).as_deref(),
                Some(text),
                "{text}"
            );
        }
    }

    #[tokio::test]
    async fn an_observation_redacts_scheme_less_urls_everywhere_it_quotes_them() {
        tokio::time::pause();
        let relative = "/api/x?token=secret#frag";
        let bare = "api.example.com/x?token=secret#frag";
        let resp = attach_with_tap_state(
            &mut DaemonState::new(),
            vec![
                request_started("GET", "Fetch", "https://app.example/api/blocked", "1"),
                loading_failed("1", &format!("net::ERR_BLOCKED {relative} {bare}"), false),
                exception_thrown(&format!("Error: failed on {relative} and {bare}")),
            ],
        )
        .await;
        let json = resp.to_string();
        assert!(!json.contains("token=secret"), "{json}");
        assert!(!json.contains("frag"), "{json}");
        assert_eq!(
            resp["data"]["observation"]["network"]["failed"][0]["error"],
            "net::ERR_BLOCKED /api/x api.example.com/x",
            "{resp}"
        );
        assert_eq!(
            resp["data"]["observation"]["network"]["pageErrors"][0],
            "Error: failed on /api/x and api.example.com/x",
            "{resp}"
        );

        // A policy that denies `network` collapses both forms entirely.
        let mut denied = DaemonState::new();
        denied.policy = Some(policy(json!({ "deny": ["network"] })));
        let denied_resp = attach_with_tap_state(
            &mut denied,
            vec![exception_thrown(&format!(
                "Error: failed on {relative} and {bare}"
            ))],
        )
        .await;
        assert_eq!(
            denied_resp["data"]["observation"]["network"],
            json!({ "pageErrors": ["Error: failed on [redacted-url] and [redacted-url]"] }),
            "{denied_resp}"
        );
        assert!(
            !denied_resp.to_string().contains("api.example.com"),
            "{denied_resp}"
        );
    }

    #[tokio::test]
    async fn an_observation_redacts_scheme_less_urls_with_ports() {
        tokio::time::pause();
        let bare_port = "host:8080/path?q=1";
        let dotted_port = "api.example.com:8443/x?token=secret";
        let resp = attach_with_tap_state(
            &mut DaemonState::new(),
            vec![
                request_started("GET", "Fetch", "https://app.example/api/blocked", "1"),
                loading_failed(
                    "1",
                    &format!("net::ERR_BLOCKED {bare_port} {dotted_port}"),
                    false,
                ),
                exception_thrown(&format!("Error: failed on {bare_port} and {dotted_port}")),
            ],
        )
        .await;
        let json = resp.to_string();
        assert!(!json.contains("q=1"), "{json}");
        assert!(!json.contains("token=secret"), "{json}");
        assert_eq!(
            resp["data"]["observation"]["network"]["failed"][0]["error"],
            "net::ERR_BLOCKED host:8080/path api.example.com:8443/x",
            "{resp}"
        );
        assert_eq!(
            resp["data"]["observation"]["network"]["pageErrors"][0],
            "Error: failed on host:8080/path and api.example.com:8443/x",
            "{resp}"
        );

        // A policy that denies `network` collapses both forms entirely.
        let mut denied = DaemonState::new();
        denied.policy = Some(policy(json!({ "deny": ["network"] })));
        let denied_resp = attach_with_tap_state(
            &mut denied,
            vec![exception_thrown(&format!(
                "Error: failed on {bare_port} and {dotted_port}"
            ))],
        )
        .await;
        assert_eq!(
            denied_resp["data"]["observation"]["network"],
            json!({ "pageErrors": ["Error: failed on [redacted-url] and [redacted-url]"] }),
            "{denied_resp}"
        );
        assert!(!denied_resp.to_string().contains("8080"), "{denied_resp}");
        assert!(!denied_resp.to_string().contains("8443"), "{denied_resp}");

        // Signed/malformed ports, bare root slashes, and nested `://` inside a
        // relative query must all redact cleanly in both policy modes.
        let signed_port = "host:+8080/path?q=secret1";
        let root_slash = "host:8080/?q=secret2";
        let bare_root = "api.example.com/";
        let nested_query = "/api/redirect?next=https://evil.example/secret3";
        let edge_resp = attach_with_tap_state(
            &mut DaemonState::new(),
            vec![exception_thrown(&format!(
                "Error: {signed_port} {root_slash} {bare_root} {nested_query}"
            ))],
        )
        .await;
        let edge_json = edge_resp.to_string();
        assert!(!edge_json.contains("secret1"), "{edge_json}");
        assert!(!edge_json.contains("secret2"), "{edge_json}");
        assert!(!edge_json.contains("secret3"), "{edge_json}");
        assert_eq!(
            edge_resp["data"]["observation"]["network"]["pageErrors"][0],
            "Error: [redacted-url] host:8080/ api.example.com/ /api/redirect",
            "{edge_resp}"
        );

        let mut denied_edge = DaemonState::new();
        denied_edge.policy = Some(policy(json!({ "deny": ["network"] })));
        let denied_edge_resp = attach_with_tap_state(
            &mut denied_edge,
            vec![exception_thrown(&format!(
                "Error: {signed_port} {root_slash} {bare_root} {nested_query}"
            ))],
        )
        .await;
        assert_eq!(
            denied_edge_resp["data"]["observation"]["network"],
            json!({ "pageErrors": ["Error: [redacted-url] [redacted-url] [redacted-url] [redacted-url]"] }),
            "{denied_edge_resp}"
        );
        assert!(
            !denied_edge_resp.to_string().contains("8080"),
            "{denied_edge_resp}"
        );
        assert!(
            !denied_edge_resp.to_string().contains("api.example.com"),
            "{denied_edge_resp}"
        );
    }

    #[tokio::test]
    async fn a_loss_during_the_wait_still_records_a_later_failure() {
        tokio::time::pause();
        let dropped = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tx.try_send(request_started(
            "POST",
            "Fetch",
            "https://app.example/api/comment",
            "1",
        ))
        .expect("tap event");
        // The client reports a drop while the settle step is waiting, then the
        // request answers 500. The wait must not end at the drop.
        let sender = tokio::spawn({
            let tx = tx.clone();
            let dropped = dropped.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                dropped.store(true, Ordering::Release);
                tokio::time::sleep(Duration::from_millis(20)).await;
                if tx.send(response_received("1", 500)).await.is_err() {
                    return;
                }
                let _ = tx.send(loading_finished("1")).await;
            }
        });
        let mut tap = ObserveNetworkTap { rx, dropped };
        let settle = settle_network_events(
            &mut tap,
            &sessions(&["top"]),
            Some("https://app.example/"),
            settle_rules(true, true),
        )
        .await;
        sender.abort();
        assert_eq!(settle.requests, 1);
        assert_eq!(settle.failed.len(), 1, "{:?}", settle.failed);
        assert_eq!(settle.failed[0]["status"], 500);
        assert_eq!(settle.failed[0]["url"], "/api/comment");
        assert!(settle.pending.is_empty(), "{:?}", settle.pending);
        assert!(!settle.settled);
    }
}
