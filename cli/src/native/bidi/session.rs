use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Notify;

use super::client::{remote_to_json, unserializable, BidiClient, BidiError, Events, SANDBOX};
use super::contexts::{Contexts, PinSnapshot, Removed};
use super::emulation::{self, Emulation, Settings as EmulationSettings};
use super::firefox::{check_firefox_capabilities, find_firefox, FirefoxProcess};
use super::interact::closed_prompt_owns_hold;
use super::network::{
    Dispatcher, InterceptPhase, Intercepts, NetContext, DOWNLOAD_EVENTS, FETCH_ERROR_EVENT,
    LOG_EVENTS, PASSIVE_NETWORK_EVENTS, REQUEST_EVENT, RESPONSE_COMPLETED_EVENT,
};
use super::permissions;
use super::types::UserPromptOpened;
use crate::native::actions::{EmulatedMedia, PendingDialog};
use crate::native::cdp::chrome::LaunchOptions;
use crate::native::interaction::PendingRelease;
use crate::native::webdriver::backend::OwnedDriver;
use crate::native::webdriver::client::WebDriverClient;
use crate::session_settings::Key;

const START_TIMEOUT: Duration = Duration::from_secs(30);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(15);
/// The error reported when a browser attach step exceeds its budget.
const ATTACH_TIMEOUT_ERROR: &str = "Browser attach timed out after 15 seconds";
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const ATTACHED_RESET_TIMEOUT: Duration = Duration::from_secs(1);
/// The total budget for removing intercepts and releasing the requests they hold on close.
const INTERCEPT_RELEASE_TIMEOUT: Duration = Duration::from_secs(2);

/// The lifecycle and prompt events every BiDi session must receive; failing to subscribe to them
/// aborts the session open.
pub const CORE_CONTEXT_EVENTS: &[&str] = &[
    "browsingContext.contextCreated",
    "browsingContext.contextDestroyed",
    "browsingContext.navigationStarted",
    "browsingContext.domContentLoaded",
    "browsingContext.load",
    "browsingContext.userPromptOpened",
    "browsingContext.userPromptClosed",
];
const FRAGMENT_EVENTS: &[&str] = &["browsingContext.fragmentNavigated"];

/// An optional BiDi event group a command depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventGroup {
    Log,
    Requests,
    ResponseBody,
    NetworkIdle,
    Downloads,
}

impl EventGroup {
    /// The BiDi events a command in this group cannot work without.
    fn required(self) -> &'static [&'static str] {
        const REQUESTS: &[&str] = &[REQUEST_EVENT, RESPONSE_COMPLETED_EVENT];
        const NETWORK_IDLE: &[&str] = &[REQUEST_EVENT, RESPONSE_COMPLETED_EVENT, FETCH_ERROR_EVENT];
        const RESPONSE_BODY: &[&str] = &[RESPONSE_COMPLETED_EVENT];
        match self {
            Self::Log => LOG_EVENTS,
            Self::Requests => REQUESTS,
            Self::ResponseBody => RESPONSE_BODY,
            Self::NetworkIdle => NETWORK_IDLE,
            Self::Downloads => DOWNLOAD_EVENTS,
        }
    }
}

/// Outcome of draining buffered BiDi lifecycle events.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DrainOutcome {
    /// True when the active context (tab or frame) changed.
    pub active_changed: bool,
    /// True when the active top-level tab changed at least once during the drain.
    pub active_tab_changed: bool,
}

/// Desired BiDi data collector scope for a Firefox session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DataCollectorMode {
    Off,
    RequestsOnly,
    HarAndRequests,
}

/// Active BiDi data collector state owned by a `BidiSession`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) enum DataCollectorState {
    #[default]
    Off,
    Active {
        id: String,
        mode: DataCollectorMode,
    },
}

impl DataCollectorState {
    pub(super) fn mode(&self) -> DataCollectorMode {
        match self {
            Self::Off => DataCollectorMode::Off,
            Self::Active { mode, .. } => *mode,
        }
    }
}

/// What a session owes the browser when it closes, fixed when its link is made.
#[allow(clippy::enum_variant_names)]
pub enum SessionEnd {
    SessionEnd,
    /// Ends a WebDriver-created session over HTTP and stops the driver this
    /// daemon started, if it started one.
    HttpDelete(Box<WebDriverClient>, Option<OwnedDriver>),
    SocketOnly,
}

/// A connected BiDi socket and the teardown its session must run.
pub struct BidiLink {
    pub client: Arc<BidiClient>,
    pub end: SessionEnd,
    pub bound: bool,
}

impl BidiLink {
    /// Links a connected client to the teardown that must follow it.
    pub fn new(client: BidiClient, end: SessionEnd, bound: bool) -> Self {
        Self {
            client: Arc::new(client),
            end,
            bound,
        }
    }

    /// Links a probed socket: a bound socket belongs to another client, and an unbound one is
    /// opened and ended by this session.
    pub fn probed(client: BidiClient, bound: bool) -> Self {
        let end = if bound {
            SessionEnd::SocketOnly
        } else {
            SessionEnd::SessionEnd
        };
        Self::new(client, end, bound)
    }

    /// Closes the socket and runs the teardown the link owes the browser. The result only reports
    /// a failed WebDriver session deletion.
    pub async fn close(self) -> Result<(), String> {
        self.end.run(self.client).await
    }
}

impl SessionEnd {
    /// True when the browser behind the session is one this daemon started.
    fn owns_browser(&self) -> bool {
        matches!(self, Self::HttpDelete(_, Some(_)))
    }

    /// Runs this teardown on `client`, closing the socket on every path and reporting a failed
    /// session deletion.
    async fn run(self, client: Arc<BidiClient>) -> Result<(), String> {
        match self {
            SessionEnd::SessionEnd => {
                let _ = client
                    .send_timeout("session.end", json!({}), SHUTDOWN_TIMEOUT)
                    .await;
                client.close().await;
                Ok(())
            }
            SessionEnd::HttpDelete(mut session, driver) => {
                client.close().await;
                drop(client);
                let deleted = session.delete_session().await;
                drop(driver);
                deleted
            }
            SessionEnd::SocketOnly => {
                client.close().await;
                Ok(())
            }
        }
    }

    /// The WebDriver client and owned driver of an `HttpDelete` end, so a session that never adopted
    /// the browser can hand its classic session back intact.
    fn into_classic(self) -> Result<FallbackClassic, SessionEnd> {
        match self {
            SessionEnd::HttpDelete(client, owned_driver) => Ok(FallbackClassic {
                client: *client,
                owned_driver,
            }),
            other => Err(other),
        }
    }
}

/// An intact WebDriver Classic session returned when BiDi startup fails on an upgraded endpoint.
pub struct FallbackClassic {
    pub client: WebDriverClient,
    pub owned_driver: Option<OwnedDriver>,
}

/// Startup outcome of `BidiSession::open_with_fallback`.
pub enum OpenFallbackError {
    /// Startup failed and the session was closed.
    Failed(String),
    /// BiDi startup failed, and the classic session it upgraded from is still open.
    Fallback {
        message: String,
        classic: Box<FallbackClassic>,
    },
}

/// A browser session driven over WebDriver BiDi. Dropping it releases protocol clients and kills
/// only a process this daemon launched.
pub struct BidiSession {
    process: Option<FirefoxProcess>,
    end: SessionEnd,
    started: bool,
    headless: bool,
    pub bidi: Arc<BidiClient>,
    pub auto_dialog: Arc<AtomicBool>,
    pub auto_dialog_changed: Arc<Notify>,
    pub contexts: Contexts,
    /// Durable ref ids keyed by `(context, sharedId, document sharedId)`.
    pub refs: HashMap<(String, String, String), i64>,
    pub next_node_id: i64,
    pub touches: HashMap<String, usize>,
    /// Durable ids of nodes inside open shadow roots, which a stale ref must never recover by role and name.
    pub shadow_ids: std::collections::HashSet<i64>,
    /// Emulation applied to the active tab and replayed onto new tabs.
    pub emulation: Arc<Emulation>,
    /// Permissions the session granted, given to each origin as its tabs load it.
    pub permissions: Arc<tokio::sync::Mutex<permissions::Grants>>,
    /// Launch download directory, restored after `download` redirects it.
    pub download_dir: Option<String>,
    /// Settings this session changed in a browser it does not own.
    /// The download folder set on a browser someone else runs. Firefox keeps it and the
    /// emulation overrides after `session.end`, so close puts them back.
    attached_download_path: Option<String>,
    pub(super) data_collector: DataCollectorState,
    events: Events,
    network_events: Events,
    pub net: NetContext,
    /// Intercept subscriptions the browser accepted and the intercepts installed from them.
    pub(super) intercepts: Intercepts,
    /// Optional event groups the browser accepted, so commands can refuse what it cannot report.
    pub(super) accepted_events: HashSet<&'static str>,
    /// Unfinished requests mapped to their reported browsing contexts.
    pub inflight: HashMap<String, Option<String>>,
    /// Origins of pages this session navigated to, kept so state saves still cover them after the tab moves on.
    pub visited_origins: HashSet<String>,
    /// The running network dispatcher, aborted when the session drops.
    dispatcher: Option<Dispatcher>,
    pub browser_name: String,
    /// Version reported when the session opened, used for HAR browser metadata.
    pub browser_version: String,
    #[cfg(test)]
    owned_for_test: bool,
}

/// The tab the user is looking at in a running browser: the focused one, else a visible one, else
/// any tab that runs scripts. `None` when no tab does, as with the privileged `about:home` of a
/// fresh profile. Focus and visibility are read in the sandbox, where a page cannot fake them
/// to be taken for the tab the session should act on.
async fn selected_tab(bidi: &BidiClient, tree: &Value) -> Option<String> {
    const SELECTED_JS: &str =
        "() => 1 + (document.hasFocus() ? 4 : 0) + (document.visibilityState === 'visible' ? 2 : 0)";
    let tabs: Vec<&str> = tree["contexts"]
        .as_array()?
        .iter()
        .filter_map(|tab| tab["context"].as_str())
        .collect();
    let scores = futures_util::future::join_all(tabs.iter().map(|tab| {
        bidi.call_function_in_sandbox_timeout(tab, SANDBOX, SELECTED_JS, ATTACHED_RESET_TIMEOUT)
    }))
    .await;
    let scores: Vec<u64> = scores
        .iter()
        .map(|score| score.as_ref().ok().and_then(Value::as_u64).unwrap_or(0))
        .collect();
    let best = scores.iter().copied().max().filter(|score| *score > 0)?;
    let index = scores.iter().position(|score| *score == best)?;
    Some(tabs[index].to_string())
}

/// Builds the BiDi `proxy` capability from a `--proxy` value such as `http://host:3128`.
/// The capability cannot ask for TLS to the proxy, so a scheme it cannot honour is rejected.
pub(super) fn proxy_capability(proxy: &str, bypass: Option<&str>) -> Result<Value, String> {
    let (scheme, hostport) = proxy.split_once("://").unwrap_or(("http", proxy));
    let mut cap = match scheme.to_ascii_lowercase().as_str() {
        "http" => json!({"proxyType": "manual", "httpProxy": hostport, "sslProxy": hostport}),
        "socks5" | "socks5h" | "socks" => {
            json!({"proxyType": "manual", "socksProxy": hostport, "socksVersion": 5})
        }
        "socks4" => json!({"proxyType": "manual", "socksProxy": hostport, "socksVersion": 4}),
        other => {
            return Err(format!(
                "{other}:// proxy is not supported with --engine firefox; use http://, socks4://, or socks5://"
            ))
        }
    };
    let no_proxy: Vec<&str> = bypass
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !no_proxy.is_empty() {
        cap["noProxy"] = json!(no_proxy);
    }
    Ok(cap)
}

async fn within_attach_deadline<T>(
    deadline: Option<tokio::time::Instant>,
    future: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, future)
            .await
            .map_err(|_| ATTACH_TIMEOUT_ERROR.to_string())?,
        None => future.await,
    }
}

/// True when a browser refused an event group because it does not implement it.
fn subscription_unsupported(error: &BidiError) -> bool {
    matches!(
        error.code.as_deref(),
        Some(
            "invalid argument"
                | "unsupported operation"
                | "unknown command"
                | "unknown method"
                | "method not found"
        )
    )
}

/// Maps a failed `session.new` reply without echoing the server's own message.
fn session_new_error(error: BidiError) -> String {
    if error.message.contains("Maximum number of active sessions") {
        "The browser already has an active WebDriver BiDi session. End it from the client that holds it, or restart the browser: a session whose client exited without ending it stays until the browser restarts.".to_string()
    } else {
        format!("BiDi session.new failed: {}", error.redacted())
    }
}

/// Makes an attached browser tab-scoped, keeping a color scheme the caller already set.
fn attached_emulation(
    mut settings: EmulationSettings,
    options: &LaunchOptions,
    attached: bool,
) -> EmulationSettings {
    if !attached {
        return settings;
    }
    settings.tab_scoped = true;
    if settings.media.is_none() {
        settings.media = options.color_scheme.as_ref().map(|scheme| EmulatedMedia {
            media: None,
            features: vec![("prefers-color-scheme".to_string(), scheme.clone())],
        });
    }
    settings
}

impl BidiSession {
    /// Finds and launches Firefox, then opens a BiDi session over the socket it advertises.
    /// The daemon handles automatic prompts so the setting can change without relaunching Firefox.
    pub async fn launch(
        options: &LaunchOptions,
        net: NetContext,
        auto_dialog: bool,
        emulation_settings: EmulationSettings,
    ) -> Result<Self, String> {
        let path = find_firefox(options.executable_path.as_deref())?;
        let launch_options = options.clone();
        let process = tokio::task::spawn_blocking(move || {
            FirefoxProcess::launch(&path, &launch_options, START_TIMEOUT)
        })
        .await
        .map_err(|e| format!("Firefox launch task failed: {e}"))??;

        let url = format!("{}/session", process.bidi_url);
        let client = tokio::time::timeout(START_TIMEOUT, BidiClient::connect(&url))
            .await
            .map_err(|_| "Firefox BiDi connection timed out".to_string())??;
        let link = BidiLink::new(client, SessionEnd::SessionEnd, false);
        Self::open(
            link,
            Some(process),
            options,
            net,
            auto_dialog,
            emulation_settings,
            true,
            None,
        )
        .await
    }

    /// Opens a session over an already-connected BiDi socket, so a probe's connection is reused
    /// instead of dialed again. `require_firefox` rejects a browser whose capabilities do not
    /// describe a supported Firefox; a pre-bound link has no capabilities to check.
    #[allow(clippy::too_many_arguments)]
    pub async fn open(
        link: BidiLink,
        process: Option<FirefoxProcess>,
        options: &LaunchOptions,
        net: NetContext,
        auto_dialog: bool,
        emulation_settings: EmulationSettings,
        require_firefox: bool,
        carried_pin: Option<PinSnapshot>,
    ) -> Result<Self, String> {
        match Self::try_open(
            link,
            process,
            options,
            net,
            auto_dialog,
            emulation_settings,
            require_firefox,
            carried_pin,
        )
        .await
        {
            Ok(session) => Ok(session),
            Err(failed) => {
                let (session, error) = *failed;
                Err(session.abandon(error).await)
            }
        }
    }

    /// Opens a session through a probe's link, returning the classic session it upgraded from when
    /// BiDi startup fails and no Firefox engine is required.
    pub async fn open_with_fallback(
        link: BidiLink,
        options: &LaunchOptions,
        net: NetContext,
        auto_dialog: bool,
        emulation_settings: EmulationSettings,
        require_firefox: bool,
        carried_pin: Option<PinSnapshot>,
    ) -> Result<Self, OpenFallbackError> {
        match Self::try_open(
            link,
            None,
            options,
            net,
            auto_dialog,
            emulation_settings,
            require_firefox,
            carried_pin,
        )
        .await
        {
            Ok(session) => Ok(session),
            Err(failed) => {
                let (session, error) = *failed;
                Err(if require_firefox {
                    OpenFallbackError::Failed(session.abandon(error).await)
                } else {
                    session.fall_back(error).await
                })
            }
        }
    }

    /// Opens the session and applies its settings, returning the half-built session with the error
    /// so the caller decides whether to close it or hand back what the link owns.
    #[allow(clippy::too_many_arguments)]
    async fn try_open(
        link: BidiLink,
        process: Option<FirefoxProcess>,
        options: &LaunchOptions,
        net: NetContext,
        auto_dialog: bool,
        emulation_settings: EmulationSettings,
        require_firefox: bool,
        carried_pin: Option<PinSnapshot>,
    ) -> Result<Self, Box<(Self, String)>> {
        let BidiLink { client, end, bound } = link;
        let attached = process.is_none() && !end.owns_browser();
        let deadline = attached.then(|| tokio::time::Instant::now() + ATTACH_TIMEOUT);
        let end = if bound { end } else { SessionEnd::SessionEnd };
        let emulation_settings = attached_emulation(emulation_settings, options, attached);
        let events = client.subscribe_matching(lifecycle_event);
        let network_events = client.subscribe_buffered();
        let mut session = Self {
            process,
            end,
            started: false,
            headless: !attached && options.headless,
            bidi: client,
            auto_dialog: Arc::new(AtomicBool::new(auto_dialog)),
            auto_dialog_changed: Arc::new(Notify::new()),
            contexts: Contexts::default(),
            refs: HashMap::new(),
            next_node_id: 0,
            touches: HashMap::new(),
            shadow_ids: Default::default(),
            emulation: Arc::new(Emulation::new(emulation_settings)),
            permissions: Arc::new(tokio::sync::Mutex::new(permissions::Grants::default())),
            download_dir: options.download_path.clone(),
            attached_download_path: None,
            data_collector: DataCollectorState::Off,
            events,
            network_events,
            net,
            intercepts: Intercepts::default(),
            accepted_events: HashSet::new(),
            inflight: HashMap::new(),
            visited_origins: HashSet::new(),
            dispatcher: None,
            browser_name: "bidi".to_string(),
            browser_version: String::new(),
            #[cfg(test)]
            owned_for_test: false,
        };
        if let Err(error) = session
            .start(bound, options, require_firefox, deadline, carried_pin)
            .await
        {
            return Err(Box::new((session, error)));
        }
        session.started = true;
        if let Err(error) = session.apply(options, deadline).await {
            return Err(Box::new((session, error)));
        }
        Ok(session)
    }

    /// Closes a session that failed to start, keeping its error and adding any cleanup failure.
    async fn abandon(self, error: String) -> String {
        match self.close_checked().await {
            Ok(()) => error,
            Err(cleanup) => format!("{error}; closing the session also failed: {cleanup}"),
        }
    }

    /// Hands back the classic session behind a link that never committed to BiDi, closing the
    /// session instead when it already owns the browser.
    async fn fall_back(mut self, error: String) -> OpenFallbackError {
        if self.started {
            return OpenFallbackError::Failed(self.abandon(error).await);
        }
        match std::mem::replace(&mut self.end, SessionEnd::SocketOnly).into_classic() {
            Ok(classic) => {
                if let Err(cleanup) = self.release_network().await {
                    self.bidi.close().await;
                    let end =
                        SessionEnd::HttpDelete(Box::new(classic.client), classic.owned_driver);
                    let delete_err = end.run(self.bidi.clone()).await.err();
                    let detail = match delete_err {
                        Some(del) => format!("{error}; {cleanup}; {del}"),
                        None => format!("{error}; {cleanup}"),
                    };
                    return OpenFallbackError::Failed(detail);
                }
                self.bidi.close().await;
                OpenFallbackError::Fallback {
                    message: error,
                    classic: Box::new(classic),
                }
            }
            Err(end) => {
                self.end = end;
                OpenFallbackError::Failed(self.abandon(error).await)
            }
        }
    }

    /// Subscribes to the events the session follows, opens the session when the link is unbound,
    /// and adopts the browser's tabs without disturbing tabs the session does not drive. A failed
    /// `session.new` downgrades teardown to socket-only, because the session it tried to open is
    /// not this session's to end.
    async fn start(
        &mut self,
        bound: bool,
        options: &LaunchOptions,
        require_firefox: bool,
        deadline: Option<tokio::time::Instant>,
        carried_pin: Option<PinSnapshot>,
    ) -> Result<(), String> {
        let pre_bound = match &self.end {
            SessionEnd::HttpDelete(session, _) => Some(session.negotiated_capabilities().clone()),
            _ => None,
        };
        if bound && require_firefox && pre_bound.is_none() {
            return Err("The attached BiDi endpoint is already bound to a session, so its browser cannot be verified as Firefox without session.new capabilities. End that session and attach again, or omit the Firefox engine requirement.".to_string());
        }
        let dispatch_events = super::network::subscribe_dispatcher(&self.bidi);
        let created = if bound {
            None
        } else {
            match Self::create(&self.bidi, options, deadline).await {
                Ok(created) => Some(created),
                Err(error) => {
                    self.end = SessionEnd::SocketOnly;
                    return Err(error);
                }
            }
        };
        let capabilities = match created.as_ref() {
            Some(created) => Some(&created["capabilities"]),
            None => pre_bound.as_ref(),
        };
        if let Some(capabilities) = capabilities {
            if self.process.is_some() || require_firefox {
                check_firefox_capabilities(capabilities)?;
            }
            self.browser_name = capabilities["browserName"]
                .as_str()
                .unwrap_or("bidi")
                .to_string();
            self.browser_version = capabilities["browserVersion"]
                .as_str()
                .unwrap_or_default()
                .to_string();
        }
        let required: Vec<&str> = CORE_CONTEXT_EVENTS.to_vec();
        within_attach_deadline(
            deadline,
            self.bidi
                .send("session.subscribe", json!({"events": required})),
        )
        .await?;
        let mut accepted = HashSet::new();
        for events in [
            FRAGMENT_EVENTS,
            LOG_EVENTS,
            PASSIVE_NETWORK_EVENTS,
            DOWNLOAD_EVENTS,
        ] {
            accepted.extend(self.subscribe_events(events, deadline).await?);
        }
        for phase in InterceptPhase::ALL {
            let event = phase.event();
            if !self
                .subscribe_events(std::slice::from_ref(&event), deadline)
                .await?
                .is_empty()
            {
                accepted.insert(event);
                self.intercepts.record_subscription(phase);
            }
        }
        self.accepted_events = accepted;
        self.dispatcher = Some(super::network::spawn_dispatcher(
            self.bidi.clone(),
            self.net.clone(),
            dispatch_events,
            self.emulation.clone(),
            self.permissions.clone(),
        ));
        if !self.is_attached() {
            within_attach_deadline(
                deadline,
                super::network::add_intercept(self, InterceptPhase::AuthRequired),
            )
            .await?;
        }
        let tree = within_attach_deadline(
            deadline,
            self.bidi.send("browsingContext.getTree", json!({})),
        )
        .await?;
        self.contexts = if self.is_attached() {
            Contexts::from_tree(&tree).unwrap_or_default()
        } else {
            Contexts::from_tree(&tree)?
        };
        // A reattach keeps the pin on its own tab before the browser's focused tab is chosen
        // and configured, so no tab-scoped setup lands on a neighbour (#3011).
        if let Some(pin) = carried_pin.clone() {
            self.contexts.restore_pin(pin);
        }
        let pinned = self.contexts.pinned_context().is_some();
        if self.is_attached() && !pinned && self.contexts.pinned_gone().is_none() {
            let selected = within_attach_deadline(deadline, async {
                Ok(selected_tab(&self.bidi, &tree).await)
            })
            .await?;
            let selected = match selected {
                Some(selected) => selected,
                None => {
                    let created = within_attach_deadline(
                        deadline,
                        self.bidi
                            .send("browsingContext.create", json!({"type": "tab"})),
                    )
                    .await?;
                    self.contexts.record(&created);
                    created["context"]
                        .as_str()
                        .ok_or("Browser did not return the created browsing context")?
                        .to_string()
                }
            };
            self.contexts.activate(&selected);
        }
        if let Some(contexts) = tree["contexts"].as_array() {
            self.record_context_origins(contexts);
        }
        if self.net.needs_request_intercept().await {
            within_attach_deadline(deadline, super::network::ensure_intercept(self)).await?;
        }
        Ok(())
    }

    /// Subscribes to `events`, retrying each event alone when the browser refuses the batch, and
    /// returns the events it accepted. A refused event keeps the session; any other failure aborts it.
    async fn subscribe_events(
        &self,
        events: &[&'static str],
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Vec<&'static str>, String> {
        if self.subscribe_batch(events, deadline).await? {
            return Ok(events.to_vec());
        }
        if events.len() == 1 {
            return Ok(Vec::new());
        }
        let mut accepted = Vec::new();
        for event in events {
            if self
                .subscribe_batch(std::slice::from_ref(event), deadline)
                .await?
            {
                accepted.push(*event);
            }
        }
        Ok(accepted)
    }

    /// Sends one `session.subscribe` call, returning whether the browser accepted it.
    async fn subscribe_batch(
        &self,
        events: &[&'static str],
        deadline: Option<tokio::time::Instant>,
    ) -> Result<bool, String> {
        let command = self
            .bidi
            .send_raw("session.subscribe", json!({"events": events}));
        let subscribed = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, command)
                .await
                .map_err(|_| ATTACH_TIMEOUT_ERROR.to_string())?,
            None => command.await,
        };
        match subscribed {
            Ok(_) => Ok(true),
            Err(error) if subscription_unsupported(&error) => Ok(false),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Sends `session.new` with the capabilities a launch or attach can honour.
    async fn create(
        bidi: &BidiClient,
        options: &LaunchOptions,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Value, String> {
        let mut caps = json!({
            "acceptInsecureCerts": options.ignore_https_errors,
            "unhandledPromptBehavior": {"default": "ignore"},
        });
        if let Some(proxy) = options.proxy.as_deref() {
            caps["proxy"] = proxy_capability(proxy, options.proxy_bypass.as_deref())?;
        }
        within_attach_deadline(deadline, async {
            bidi.send_raw(
                "session.new",
                json!({"capabilities": {"alwaysMatch": caps}}),
            )
            .await
            .map_err(session_new_error)
        })
        .await
    }

    /// Applies the emulation and the settings an attached browser takes in place.
    async fn apply(
        &mut self,
        options: &LaunchOptions,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(), String> {
        // A pinned tab the browser lost leaves the session with no tab to configure, and the
        // next command reports `tab_gone` until a `tab` command binds another one. Only that
        // tab-scoped setup is skipped: the settings that reach the whole browser, such as the
        // download folder, still apply (#3011).
        if self.contexts.pinned_gone().is_none() {
            within_attach_deadline(
                deadline,
                emulation::apply_to_context(self, self.contexts.active()),
            )
            .await?;
        }
        let in_place = [Key::UserAgent, Key::DownloadPath];
        within_attach_deadline(deadline, self.apply_attached_settings(options, &in_place)).await
    }

    fn record_context_origins(&mut self, contexts: &[Value]) {
        for context in contexts {
            if let Some(url) = context["url"].as_str() {
                self.note_visit(url);
            }
            if let Some(children) = context["children"].as_array() {
                self.record_context_origins(children);
            }
        }
    }

    pub fn note_visit(&mut self, url: &str) {
        if let Ok(parsed) = url::Url::parse(url) {
            let origin = parsed.origin().ascii_serialization();
            if origin != "null" {
                self.visited_origins.insert(origin);
            }
        }
    }

    /// The live tab whose cookie jar and origin storage belong to this session, failing with
    /// `tab_gone` when the pinned tab has closed so storage never falls back to the default jar.
    pub fn storage_tab(&self) -> Result<&str, String> {
        if let Some((context, last_url)) = self.contexts.pinned_gone() {
            return Err(super::super::browser::tab_gone_error(context, last_url));
        }
        self.contexts
            .storage_tab()
            .ok_or_else(|| "No active tab".to_string())
    }

    /// The BiDi storage partition of the active context's tab, so a storage command only touches
    /// that tab's cookie jar.
    pub fn active_partition(&self) -> Result<Value, String> {
        Ok(self.contexts.partition(self.storage_tab()?))
    }

    /// Removes the user contexts this session created once their last tab is gone.
    pub async fn release_unused_user_contexts(&mut self) {
        for user_context in self.contexts.take_unused_user_contexts() {
            let _ = self
                .bidi
                .send(
                    "browser.removeUserContext",
                    json!({"userContext": user_context}),
                )
                .await;
        }
    }

    /// True once the Firefox process has exited or its BiDi connection has closed.
    pub fn has_exited(&mut self) -> bool {
        self.process
            .as_mut()
            .is_some_and(FirefoxProcess::has_exited)
            || self.bidi.is_closed()
    }

    /// Whether this session drives a Gecko browser, which reports engine diagnostics as
    /// `javascript` log entries.
    pub fn is_gecko(&self) -> bool {
        self.browser_name.eq_ignore_ascii_case("firefox")
            || self.browser_name.eq_ignore_ascii_case("zen")
            || self.browser_name.eq_ignore_ascii_case("zen browser")
    }

    /// Returns whether this session attached to a browser someone else runs.
    pub(crate) fn is_attached(&self) -> bool {
        #[cfg(test)]
        if self.owned_for_test {
            return false;
        }
        self.process.is_none() && !self.end.owns_browser()
    }

    /// Marks a fake session as daemon-owned in unit tests without spawning a Firefox process.
    #[cfg(test)]
    pub(crate) fn mark_owned(&mut self) {
        self.owned_for_test = true;
    }

    /// Fails with a precondition code when the browser did not accept the events `group` needs.
    pub fn require_event_group(&self, group: EventGroup, feature: &str) -> Result<(), String> {
        let missing: Vec<&str> = group
            .required()
            .iter()
            .copied()
            .filter(|event| !self.accepted_events.contains(event))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(format!(
            "unsupported_event_group: the browser did not accept a subscription to {}; {feature}",
            missing.join(", ")
        ))
    }

    /// Whether the default idle timeout must leave this browser running: the daemon
    /// never stops a headed browser or one it does not own on a timer.
    pub fn blocks_default_idle_shutdown(&self) -> bool {
        self.is_attached() || !self.headless
    }

    /// The tabs that are open now, so an override covers every one of them.
    async fn open_tabs(&self, timeout: Duration) -> Result<Vec<String>, String> {
        let tree = self
            .bidi
            .send_timeout("browsingContext.getTree", json!({"maxDepth": 0}), timeout)
            .await?;
        Ok(tree["contexts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|context| context["context"].as_str().map(str::to_owned))
            .collect())
    }

    /// Applies those of `changed` an attached Firefox takes in place and records what close has
    /// to put back. A setting that did not change is left alone, so it cannot undo what a
    /// command such as `useragent` set since.
    pub async fn apply_attached_settings(
        &mut self,
        options: &LaunchOptions,
        changed: &[Key],
    ) -> Result<(), String> {
        if !self.is_attached() {
            return Ok(());
        }
        if changed.contains(&Key::UserAgent)
            && self.emulation.settings.read().unwrap().user_agent != options.user_agent
        {
            let tabs = self.open_tabs(START_TIMEOUT).await?;
            let results = emulation::send_to_tabs(
                &self.bidi,
                &tabs,
                &(
                    "emulation.setUserAgentOverride",
                    json!({"userAgent": options.user_agent}),
                ),
                START_TIMEOUT,
            )
            .await;
            let own = tabs
                .iter()
                .position(|tab| tab == self.contexts.active_tab())
                .and_then(|index| results.get(index));
            if let Some(Err(error)) = own {
                let error = error.clone();
                let applied_tabs: Vec<String> = tabs
                    .into_iter()
                    .zip(results)
                    .filter_map(|(tab, result)| result.ok().map(|_| tab))
                    .collect();
                if !applied_tabs.is_empty() {
                    let previous = self.emulation.settings.read().unwrap().user_agent.clone();
                    emulation::send_to_tabs(
                        &self.bidi,
                        &applied_tabs,
                        &(
                            "emulation.setUserAgentOverride",
                            json!({"userAgent": previous}),
                        ),
                        ATTACHED_RESET_TIMEOUT,
                    )
                    .await;
                }
                return Err(error);
            }
            self.emulation.settings.write().unwrap().user_agent = options.user_agent.clone();
        }
        if changed.contains(&Key::DownloadPath)
            && self.attached_download_path != options.download_path
        {
            self.set_download_behavior(options.download_path.as_deref())
                .await?;
            self.attached_download_path = options.download_path.clone();
        }
        Ok(())
    }

    /// Points the attached browser's downloads at `path`, or back to its own
    /// setting for `None`.
    async fn set_download_behavior(&self, path: Option<&str>) -> Result<(), String> {
        let behavior = match path {
            Some(path) => json!({"type": "allowed", "destinationFolder": path}),
            None => Value::Null,
        };
        self.bidi
            .send(
                "browser.setDownloadBehavior",
                json!({"downloadBehavior": behavior}),
            )
            .await
            .map(|_| ())
            .map_err(|error| {
                format!("Unable to apply --download-path to attached Firefox: {error}")
            })
    }

    /// Puts the download folder back and clears the emulation overrides this session set in each
    /// tab of a browser it does not own, then takes its permission grants back.
    async fn undo_attached_changes(&self) {
        if !self.is_attached() {
            return;
        }
        if self.attached_download_path.is_some() {
            let _ = self
                .bidi
                .send_timeout(
                    "browser.setDownloadBehavior",
                    json!({"downloadBehavior": null}),
                    ATTACHED_RESET_TIMEOUT,
                )
                .await;
        }
        let tabs = self
            .open_tabs(ATTACHED_RESET_TIMEOUT)
            .await
            .unwrap_or_default();
        let settings = self.emulation.settings.read().unwrap().clone();
        for (command, targets) in emulation::resets(&settings) {
            let targets = targets.as_deref().unwrap_or(&tabs);
            emulation::send_to_tabs(&self.bidi, targets, &command, ATTACHED_RESET_TIMEOUT).await;
        }
        emulation::reset_window_viewports(&self.bidi, &settings, ATTACHED_RESET_TIMEOUT).await;
        self.permissions
            .lock()
            .await
            .revoke(&self.bidi, ATTACHED_RESET_TIMEOUT)
            .await;
    }

    /// Removes this session's intercepts and releases the requests they hold, for a BiDi session
    /// that outlives this socket.
    async fn release_network(&mut self) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + INTERCEPT_RELEASE_TIMEOUT;
        let intercepts = self.intercepts.take_ids();
        let dispatcher = self.dispatcher.take();
        super::network::release_interception(
            &self.bidi, &self.net, intercepts, dispatcher, deadline,
        )
        .await
    }

    /// Undoes what it changed, releases the requests it holds for a socket that outlives this
    /// session, then runs the teardown its link owes the browser, reporting a failed teardown
    /// instead of hiding it.
    pub async fn close_checked(mut self) -> Result<(), String> {
        if self.started {
            self.undo_attached_changes().await;
        }
        let release_err = if matches!(self.end, SessionEnd::SocketOnly) {
            self.release_network().await.err()
        } else {
            None
        };
        let Self {
            end,
            bidi,
            dispatcher,
            ..
        } = self;
        drop(dispatcher);
        let end_result = end.run(bidi).await;
        match (release_err, end_result) {
            (None, Ok(())) => Ok(()),
            (Some(release), Ok(())) => Err(release),
            (None, Err(end)) => Err(end),
            (Some(release), Err(end)) => Err(format!("{release}; {end}")),
        }
    }

    /// Undoes what it changed, then runs the teardown its link owes the browser.
    pub async fn close(self) {
        let _ = self.close_checked().await;
    }

    /// Applies buffered BiDi events and returns whether the active context changed.
    #[cfg(test)]
    pub fn drain_events(&mut self, dialog: &mut Option<PendingDialog>) -> bool {
        self.drain_events_with(dialog, &mut None).active_changed
    }

    /// Applies buffered BiDi events, also letting them unblock or retire a held pointer release.
    pub fn drain_events_with(
        &mut self,
        dialog: &mut Option<PendingDialog>,
        release: &mut Option<PendingRelease>,
    ) -> DrainOutcome {
        let mut outcome = DrainOutcome::default();
        while let Ok(e) = self.events.try_recv() {
            let removed = self.contexts.apply(&e);
            forget_release(&removed, release);
            outcome.active_tab_changed |= removed.active_tab_changed;
            outcome.active_changed |= self.forget(removed, dialog);
            if matches!(
                e["method"].as_str(),
                Some("browsingContext.contextCreated" | "browsingContext.domContentLoaded")
            ) {
                if e["method"].as_str() == Some("browsingContext.domContentLoaded") {
                    if let (Some(context), Some(url)) =
                        (e["params"]["context"].as_str(), e["params"]["url"].as_str())
                    {
                        self.contexts.set_url(context, url);
                    }
                }
                if let Some(url) = e["params"]["url"].as_str() {
                    self.note_visit(url);
                }
            }
            apply_event(
                &e,
                dialog,
                release,
                &self.contexts,
                self.auto_dialog.load(Ordering::Acquire),
            );
        }
        if self.events.has_lost_events() {
            self.events = self.bidi.subscribe_matching(lifecycle_event);
        }
        outcome
    }

    pub(super) fn drain_network_events(&mut self) -> Vec<Value> {
        let mut drained = Vec::new();
        while let Ok(event) = self.network_events.try_recv() {
            self.track_request(&event);
            drained.push(event);
        }
        drained
    }

    /// Tracks request lifetimes.
    pub(super) fn track_request(&mut self, event: &Value) {
        let params = &event["params"];
        let id = params["request"]["request"].as_str();
        match event["method"].as_str() {
            Some("network.beforeRequestSent") => {
                let url = params["request"]["url"].as_str().unwrap_or("");
                if !super::network::is_websocket(url) {
                    if let Some(id) = id {
                        self.inflight.insert(
                            id.to_string(),
                            params["context"].as_str().map(str::to_string),
                        );
                    }
                }
            }
            Some("network.responseCompleted" | "network.fetchError") => {
                if let Some(id) = id {
                    self.inflight.remove(id);
                }
            }
            _ => {}
        }
    }

    /// True while the active tab or one of its descendant frames has an unfinished request.
    pub fn has_inflight_in_active_tab(&self) -> bool {
        self.inflight
            .values()
            .filter_map(|context| context.as_deref())
            .any(|context| self.context_is_in_active_tab(context))
    }

    /// True when `context` is the active tab or one of its frames.
    pub(crate) fn context_is_in_active_tab(&self, context: &str) -> bool {
        self.contexts.tab_of(context) == Some(self.contexts.active_tab())
    }

    /// Records the frame tree under the active tab, so frames created since the last drain can be
    /// placed, and returns it.
    pub(crate) async fn refresh_frame_tree(&mut self) -> Result<Value, String> {
        let tree = self
            .bidi
            .send(
                "browsingContext.getTree",
                json!({"root": self.contexts.active_tab()}),
            )
            .await?;
        let contexts = tree["contexts"].as_array().cloned().unwrap_or_default();
        for info in &contexts {
            self.contexts.record(info);
        }
        self.record_context_origins(&contexts);
        Ok(tree)
    }

    /// True when `context` is the active tab or one of its frames, reading the live frame tree
    /// when the drained events have not described it yet.
    pub(crate) async fn active_tab_contains(&mut self, context: &str) -> bool {
        if self.context_is_in_active_tab(context) {
            return true;
        }
        self.refresh_frame_tree().await.is_ok() && self.context_is_in_active_tab(context)
    }

    /// Forgets a browsing context that is gone and everything nested in it: element refs,
    /// shadow ids, held touch points and any prompt they owned. Returns true when the active
    /// context was among them, which the registry then replaces.
    pub fn forget_context(&mut self, context: &str, dialog: &mut Option<PendingDialog>) -> bool {
        let removed = self.contexts.remove(context);
        self.forget(removed, dialog)
    }

    fn forget(&mut self, removed: Removed, dialog: &mut Option<PendingDialog>) -> bool {
        let gone = &removed.contexts;
        self.emulation.forget_viewports(gone);
        let stale_ids: HashSet<i64> = self
            .refs
            .iter()
            .filter(|((id, _, _), _)| gone.contains(id))
            .map(|(_, id)| *id)
            .collect();
        self.refs.retain(|(id, _, _), _| !gone.contains(id));
        self.shadow_ids.retain(|id| !stale_ids.contains(id));
        self.inflight
            .retain(|_, owner| !owner.as_ref().is_some_and(|owner| gone.contains(owner)));
        self.touches.retain(|context, _| !gone.contains(context));
        if dialog.as_ref().is_some_and(|d| {
            [&d.owner_context, &d.session_id]
                .into_iter()
                .flatten()
                .any(|owner| gone.contains(owner))
        }) {
            *dialog = None;
        }
        if removed.active_changed {
            self.forget_refs();
        }
        removed.active_changed
    }

    /// Drops every element ref along with the documents and shadow ids they were recorded for.
    pub fn forget_refs(&mut self) {
        self.refs.clear();
        self.shadow_ids.clear();
    }

    /// Re-reads the context tree after lost events so refs, prompts and held releases follow what
    /// is still there. Returns true whenever events were lost, which makes the caller reset page state.
    pub async fn reconcile_event_loss(
        &mut self,
        dialog: &mut Option<PendingDialog>,
        release: &mut Option<PendingRelease>,
    ) -> Result<bool, String> {
        let lost = self.bidi.take_event_loss();
        if !lost
            && !self.events.has_lost_events()
            && (!self.contexts.active().is_empty() || self.contexts.pinned_gone().is_some())
        {
            return Ok(false);
        }
        let lost = lost || self.events.has_lost_events();
        if self.events.has_lost_events() {
            self.events = self.bidi.subscribe_matching(lifecycle_event);
        }
        if lost {
            self.inflight.clear();
        }
        let active = self.contexts.active().to_string();
        let tree = self.bidi.send("browsingContext.getTree", json!({})).await?;
        if let Some(contexts) = tree["contexts"].as_array() {
            self.record_context_origins(contexts);
        }
        let was_following = self.contexts.follow_opened_tabs();
        self.contexts.set_follow_opened_tabs(false);
        let removed = self.contexts.sync(&tree);
        self.contexts.set_follow_opened_tabs(was_following);
        if self.contexts.tab_of(&active).is_some() {
            self.contexts.activate(&active);
        }
        forget_release(&removed, release);
        Ok(self.forget(removed, dialog) || lost)
    }

    /// Accepts the prompts the daemon answers itself, following `auto_dialog` as it changes.
    pub fn spawn_auto_dismiss(&self) -> tokio::task::JoinHandle<()> {
        let client = Arc::clone(&self.bidi);
        let mut events = client.subscribe_matching(prompt_lifecycle_event);
        let enabled = Arc::clone(&self.auto_dialog);
        let changed = Arc::clone(&self.auto_dialog_changed);
        tokio::spawn(async move {
            let mut pending = HashSet::<String>::new();
            let track = |event: &Value, pending: &mut HashSet<String>| {
                let params = &event["params"];
                let Some(context) = params["context"].as_str() else {
                    return;
                };
                match event["method"].as_str() {
                    Some("browsingContext.userPromptOpened") => {
                        pending.remove(context);
                        if params["handler"] != "accept" && auto_handles_prompt(params, true) {
                            pending.insert(context.to_string());
                        }
                    }
                    Some("browsingContext.userPromptClosed") => {
                        pending.remove(context);
                    }
                    _ => {}
                }
            };
            loop {
                let received = tokio::select! {
                    biased;
                    event = events.recv() => Some(event),
                    _ = changed.notified() => None,
                };
                match received {
                    Some(Some(event)) => track(&event, &mut pending),
                    Some(None) if events.has_lost_events() => {
                        pending.clear();
                        events = client.subscribe_matching(prompt_lifecycle_event);
                        continue;
                    }
                    Some(None) => break,
                    None => {}
                }
                while let Ok(event) = events.try_recv() {
                    track(&event, &mut pending);
                }
                if enabled.load(Ordering::Acquire) {
                    if let Some(context) = pending.iter().next().cloned() {
                        pending.remove(&context);
                        if let Err(error) = client
                            .send(
                                "browsingContext.handleUserPrompt",
                                json!({"context": context, "accept": true}),
                            )
                            .await
                        {
                            eprintln!("[auto-dismiss] failed to accept Firefox dialog: {error}");
                        }
                        if !pending.is_empty() {
                            changed.notify_one();
                        }
                    }
                }
            }
        })
    }

    /// Runs `fut` until it finishes or a prompt opens in `context` or its owning tab. Returns `None` for the prompt.
    pub async fn race_prompt<T>(
        &self,
        context: &str,
        fut: impl Future<Output = Result<T, String>>,
    ) -> Result<Option<T>, String> {
        let mut events = self.bidi.subscribe_matching(prompt_race_event);
        let mut contexts = self.contexts.clone();
        tokio::pin!(fut);
        loop {
            let event = tokio::select! {
                r = &mut fut => return r.map(Some),
                event = events.recv() => event,
            };
            if events.has_lost_events() {
                return Err("Firefox event queue overflowed while waiting for a dialog".into());
            }
            match event {
                Some(event)
                    if event["method"] == "browsingContext.userPromptOpened"
                        && !auto_handles_prompt(
                            &event["params"],
                            self.auto_dialog.load(Ordering::Acquire),
                        )
                        && [context, contexts.active()].iter().any(|active| {
                            contexts.tab_of(active)
                                == contexts
                                    .tab_of(event["params"]["context"].as_str().unwrap_or_default())
                        }) =>
                {
                    return Ok(None);
                }
                Some(event) => {
                    contexts.apply(&event);
                }
                None => {
                    return Err("Firefox BiDi connection closed while waiting for a dialog".into());
                }
            }
        }
    }

    /// Evaluates `expression` in the active context and returns the decoded value.
    pub async fn eval(&self, expression: &str) -> Result<Value, String> {
        self.eval_in_context(expression, self.contexts.active(), false)
            .await
            .map(|result| result.0)
    }

    /// Evaluates `expression` in the active top-level tab and returns the decoded value.
    pub async fn eval_top(&self, expression: &str) -> Result<Value, String> {
        self.eval_in_context(expression, self.contexts.active_tab(), false)
            .await
            .map(|result| result.0)
    }

    /// Like `eval`, but a script exception yields `null` so callers can keep polling.
    pub async fn eval_lenient(&self, expression: &str) -> Result<Value, String> {
        self.eval_in_context(expression, self.contexts.active(), true)
            .await
            .map(|result| result.0)
    }

    /// Evaluates `expression`, also returning the JavaScript token JSON cannot carry.
    pub async fn eval_result(
        &self,
        expression: &str,
        lenient: bool,
    ) -> Result<(Value, Option<String>), String> {
        self.eval_in_context(expression, self.contexts.active(), lenient)
            .await
    }

    async fn eval_in_context(
        &self,
        expression: &str,
        context: &str,
        lenient: bool,
    ) -> Result<(Value, Option<String>), String> {
        let r = self
            .bidi
            .send(
                "script.evaluate",
                json!({
                    "expression": expression,
                    "target": {"context": context},
                    "awaitPromise": true,
                    "resultOwnership": "none",
                }),
            )
            .await?;
        if r["type"] == "exception" {
            if lenient {
                return Ok((Value::Null, None));
            }
            let d = &r["exceptionDetails"];
            let msg = d["exception"]["value"]
                .as_str()
                .or(d["text"].as_str())
                .unwrap_or("script exception");
            return Err(format!("Evaluation error: {msg}"));
        }
        Ok((remote_to_json(&r["result"]), unserializable(&r["result"])))
    }

    /// The tab that holds the active context.
    pub fn active_tab(&self) -> &str {
        self.contexts.active_tab()
    }

    /// Enables or disables strict tab pinning on this Firefox session.
    pub fn set_pin(&mut self, pin: bool) {
        self.contexts.set_pin(pin);
    }

    /// The pin this session holds, for the session that replaces it after a reconnect.
    pub fn pin_snapshot(&self) -> Option<PinSnapshot> {
        self.contexts.pin_snapshot()
    }

    /// URL of `context`, read from the browsing context tree.
    pub async fn url_in_context(&self, context: &str) -> Result<String, String> {
        let tree = self
            .bidi
            .send("browsingContext.getTree", json!({"root": context}))
            .await?;
        Ok(tree["contexts"][0]["url"]
            .as_str()
            .unwrap_or("")
            .to_string())
    }

    /// URL of the active tab.
    pub async fn url(&self) -> Result<String, String> {
        self.url_in_context(self.active_tab()).await
    }
}

/// The lifecycle events `drain_events` applies, so unrelated floods cannot crowd them out.
fn lifecycle_event(event: &Value) -> bool {
    matches!(
        event["method"].as_str(),
        Some(
            "browsingContext.userPromptOpened"
                | "browsingContext.userPromptClosed"
                | "browsingContext.contextCreated"
                | "browsingContext.contextDestroyed"
                | "browsingContext.domContentLoaded"
        )
    )
}

/// The prompt events the auto-dismiss task answers.
fn prompt_lifecycle_event(event: &Value) -> bool {
    matches!(
        event["method"].as_str(),
        Some("browsingContext.userPromptOpened" | "browsingContext.userPromptClosed")
    )
}

/// The events a command waiting on a dialog follows: prompts, plus the context tree changes that
/// decide which tab a prompt belongs to, so unrelated floods cannot crowd them out.
fn prompt_race_event(event: &Value) -> bool {
    matches!(
        event["method"].as_str(),
        Some(
            "browsingContext.userPromptOpened"
                | "browsingContext.contextCreated"
                | "browsingContext.contextDestroyed"
        )
    )
}

/// True when a dialog with this owner context would block the tab `top_context`.
pub(crate) fn dialog_blocks_tab(owner_context: Option<&str>, top_context: &str) -> bool {
    owner_context.is_none_or(|context| context == top_context)
}

/// Whether Firefox already accepted a prompt or the daemon will automatically accept it.
pub(crate) fn auto_handles_prompt(params: &Value, auto_dialog: bool) -> bool {
    params["handler"] == "accept"
        || (auto_dialog
            && matches!(
                params["type"].as_str(),
                Some("alert" | "beforeunload" | "beforeUnload")
            ))
}

/// Retires a hold whose tab left the tree, and unblocks one whose own context is gone so the next
/// release goes to the tab that is still there.
fn forget_release(removed: &Removed, release: &mut Option<PendingRelease>) {
    let Some(hold) = release.as_mut() else {
        return;
    };
    if hold.tab_removed(&removed.contexts) {
        *release = None;
    } else if hold.context_removed(&removed.contexts) {
        hold.blocked = false;
    }
}

fn apply_event(
    e: &Value,
    dialog: &mut Option<PendingDialog>,
    release: &mut Option<PendingRelease>,
    contexts: &Contexts,
    auto_dialog: bool,
) {
    let p = &e["params"];
    match e["method"].as_str() {
        Some("browsingContext.userPromptOpened") if !auto_handles_prompt(p, auto_dialog) => {
            let prompt: UserPromptOpened = serde_json::from_value(p.clone()).unwrap_or_default();
            *dialog = Some(PendingDialog {
                dialog_type: prompt.kind.unwrap_or_else(|| "alert".to_string()),
                message: prompt.message,
                url: String::new(),
                default_prompt: prompt.default_value,
                owner_context: prompt
                    .context
                    .as_deref()
                    .map(|context| contexts.tab_of(context).unwrap_or(context).to_string()),
                session_id: prompt.context,
            });
        }
        Some("browsingContext.userPromptClosed") => {
            let closed = p["context"].as_str().unwrap_or_default();
            let tracked = dialog.as_ref().and_then(|d| d.session_id.as_deref());
            if let Some(hold) = release.as_mut() {
                if closed_prompt_owns_hold(contexts, hold, closed, tracked) {
                    hold.blocked = false;
                }
            }
            if tracked == p["context"].as_str() {
                *dialog = None;
            }
        }
        _ => {}
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    pub(crate) fn active_only() -> Contexts {
        Contexts::from_tree(&json!({"contexts": [{"context": "ctx-active"}]})).unwrap()
    }

    pub(crate) type Calls = std::sync::Arc<std::sync::Mutex<Vec<String>>>;
    pub(crate) type Messages = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;

    /// A session with no process and a BiDi socket that answers an empty `success`
    /// to every command. The sender injects BiDi events and `Calls` records the methods the socket
    /// received.
    pub(crate) async fn fake_session() -> (
        BidiSession,
        tokio::sync::mpsc::UnboundedSender<Value>,
        Calls,
    ) {
        fake_session_with(|v: &Value| {
            if v["method"] == "browsingContext.getTree" {
                json!({"contexts": [{"context": "ctx-active"}]})
            } else {
                json!({})
            }
        })
        .await
    }

    pub(crate) async fn fake_session_with_trees(
        trees: Vec<Value>,
    ) -> (
        BidiSession,
        tokio::sync::mpsc::UnboundedSender<Value>,
        Calls,
    ) {
        let trees = std::sync::Mutex::new(std::collections::VecDeque::from(trees));
        fake_session_with(move |v| {
            if v["method"] != "browsingContext.getTree" {
                return json!({});
            }
            let mut trees = trees.lock().unwrap();
            if trees.len() > 1 {
                trees.pop_front().unwrap()
            } else {
                trees.front().cloned().unwrap_or(json!({}))
            }
        })
        .await
    }

    /// Like `fake_session`, but `script` supplies the raw result of each `script.callFunction`.
    pub(crate) async fn fake_session_with_script<F>(
        script: F,
    ) -> (
        BidiSession,
        tokio::sync::mpsc::UnboundedSender<Value>,
        Calls,
    )
    where
        F: Fn(&Value) -> Value + Send + 'static,
    {
        fake_session_with(move |v: &Value| {
            if v["method"] == "script.callFunction" {
                script(&v["params"])
            } else {
                json!({})
            }
        })
        .await
    }

    /// A BiDi command reply: a `result` payload, a protocol `error`/`message` pair, or no reply.
    pub(crate) enum FakeReply {
        Result(Value),
        EventsThenResult {
            events: Vec<Value>,
            result: Value,
        },
        Error {
            error: &'static str,
            message: &'static str,
        },
        Silent,
    }

    async fn fake_bidi_client(url: &str) -> Arc<BidiClient> {
        let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        Arc::new(BidiClient::from_stream(ws, 1))
    }

    /// Same as `fake_session`, with `responder` deciding each command's `result`.
    pub(crate) async fn fake_session_with(
        responder: impl Fn(&Value) -> Value + Send + 'static,
    ) -> (
        BidiSession,
        tokio::sync::mpsc::UnboundedSender<Value>,
        Calls,
    ) {
        let (url, tx, calls, _) = fake_bidi_with(responder).await;
        let bidi = fake_bidi_client(&url).await;
        (session_over_bidi(bidi).await, tx, calls)
    }

    /// Same as `fake_session_with`, but `responder` chooses the reply, so a test can reject a
    /// command the way Firefox does or leave it unanswered.
    pub(crate) async fn fake_session_with_replies(
        responder: impl Fn(&Value) -> FakeReply + Send + 'static,
    ) -> (
        BidiSession,
        tokio::sync::mpsc::UnboundedSender<Value>,
        Calls,
    ) {
        let (url, tx, calls, _) = fake_bidi_with_replies(responder).await;
        let bidi = fake_bidi_client(&url).await;
        (session_over_bidi(bidi).await, tx, calls)
    }

    /// A fake session whose BiDi socket has already closed, so `has_exited()` returns true.
    pub(crate) async fn fake_session_dead() -> BidiSession {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            drop(tokio_tungstenite::accept_async(s).await.unwrap());
        });
        let bidi = Arc::new(BidiClient::connect(&url).await.unwrap());
        tokio::time::timeout(Duration::from_secs(1), async {
            while !bidi.is_closed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        session_over_bidi(bidi).await
    }

    async fn session_over_bidi(bidi: Arc<BidiClient>) -> BidiSession {
        let events = bidi.subscribe_matching(lifecycle_event);
        let network_events = bidi.subscribe_buffered();
        test_session(bidi, events, network_events)
    }

    /// One connection of [`fake_bidi_reconnecting`]: the browser's tabs, the tab it reports as
    /// focused (the one an attach makes active), and whether it accepts `session.new`.
    pub(crate) struct ReconnectRound {
        tabs: Vec<&'static str>,
        focused: &'static str,
        accepts_session: bool,
    }

    /// A connection reporting `tabs` with `focused` in front.
    pub(crate) fn reconnect_round(
        tabs: Vec<&'static str>,
        focused: &'static str,
    ) -> ReconnectRound {
        ReconnectRound {
            tabs,
            focused,
            accepts_session: true,
        }
    }

    impl ReconnectRound {
        /// The same browser refusing to open a new session, as one already bound elsewhere does.
        pub(crate) fn refusing_session(mut self) -> Self {
            self.accepts_session = false;
            self
        }
    }

    /// A fake BiDi endpoint on one URL that serves `rounds.len()` connections in order, so a test
    /// can watch the daemon reconnect to the same browser. Each connection is served on its own,
    /// because a browser the daemon does not own keeps the socket of the session it ended alive
    /// until it closes it. Returns the methods the endpoint was sent and the whole messages, so a
    /// test can assert which context a command addressed.
    pub(crate) async fn fake_bidi_reconnecting(
        rounds: Vec<ReconnectRound>,
    ) -> (String, Calls, Messages) {
        use std::sync::Arc;

        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", l.local_addr().unwrap());
        let calls = Calls::default();
        let messages = Messages::default();
        let log = calls.clone();
        let message_log = messages.clone();
        tokio::spawn(async move {
            for round in rounds {
                let Ok((socket, _)) = l.accept().await else {
                    break;
                };
                let log = Arc::clone(&log);
                let message_log = Arc::clone(&message_log);
                tokio::spawn(async move {
                    serve_reconnect_round(socket, round, log, message_log).await
                });
            }
        });
        (url, calls, messages)
    }

    /// Answers one connection of [`fake_bidi_reconnecting`] until the socket closes.
    async fn serve_reconnect_round(
        socket: tokio::net::TcpStream,
        ReconnectRound {
            tabs,
            focused,
            accepts_session,
        }: ReconnectRound,
        log: Calls,
        message_log: Messages,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await else {
            return;
        };
        let negotiated = AtomicBool::new(false);
        loop {
            let Ok(Some(Ok(Message::Text(text)))) =
                tokio::time::timeout(Duration::from_secs(20), ws.next()).await
            else {
                break;
            };
            let Ok(request) = serde_json::from_str::<Value>(&text) else {
                break;
            };
            log.lock()
                .unwrap()
                .push(request["method"].as_str().unwrap_or_default().to_string());
            message_log.lock().unwrap().push(request.clone());
            let reply = match request["method"].as_str() {
                Some("session.status") => {
                    json!({ "type": "success", "id": request["id"], "result": { "ready": true, "message": "" } })
                }
                Some("session.new") if !accepts_session => {
                    json!({ "type": "error", "id": request["id"], "error": "session not created", "message": "a session is already open" })
                }
                Some("session.new") => {
                    negotiated.store(true, Ordering::SeqCst);
                    json!({ "type": "success", "id": request["id"], "result": { "capabilities": {
                        "browserName": "firefox",
                        "browserVersion": "162.0",
                        "userAgent": "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:162.0) Gecko/20100101 Firefox/162.0"
                    } } })
                }
                Some("browsingContext.getTree") if !negotiated.load(Ordering::SeqCst) => {
                    json!({ "type": "error", "id": request["id"], "error": "invalid session id", "message": "no session" })
                }
                Some("browsingContext.getTree") => {
                    let contexts: Vec<Value> = tabs
                        .iter()
                        .map(|tab| json!({ "context": tab, "userContext": "default" }))
                        .collect();
                    json!({ "type": "success", "id": request["id"], "result": { "contexts": contexts } })
                }
                Some("browsingContext.create") => {
                    json!({ "type": "success", "id": request["id"], "result": { "context": "ctx-created" } })
                }
                Some("script.callFunction") => {
                    let context = request["params"]["target"]["context"]
                        .as_str()
                        .unwrap_or_default();
                    let score = if context == focused { 5 } else { 1 };
                    json!({ "type": "success", "id": request["id"], "result": {
                        "type": "success",
                        "result": { "type": "number", "value": score }
                    } })
                }
                _ => json!({ "type": "success", "id": request["id"], "result": {} }),
            };
            if ws.send(Message::Text(reply.to_string())).await.is_err() {
                break;
            }
        }
    }

    pub(crate) async fn fake_bidi_with(
        responder: impl Fn(&Value) -> Value + Send + 'static,
    ) -> (
        String,
        tokio::sync::mpsc::UnboundedSender<Value>,
        Calls,
        Messages,
    ) {
        fake_bidi_with_replies(move |v: &Value| FakeReply::Result(responder(v))).await
    }

    pub(crate) async fn fake_bidi_with_replies(
        responder: impl Fn(&Value) -> FakeReply + Send + 'static,
    ) -> (
        String,
        tokio::sync::mpsc::UnboundedSender<Value>,
        Calls,
        Messages,
    ) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", l.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let calls = Calls::default();
        let log = calls.clone();
        let messages = Messages::default();
        let message_log = messages.clone();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            loop {
                tokio::select! {
                    m = ws.next() => {
                        let Some(Ok(Message::Text(t))) = m else { break };
                        let v: Value = serde_json::from_str(&t).unwrap();
                        log.lock().unwrap().push(v["method"].as_str().unwrap().to_string());
                        message_log.lock().unwrap().push(v.clone());
                        match responder(&v) {
                            FakeReply::Result(result) => {
                                let reply = json!({"type":"success","id":v["id"],"result":result});
                                ws.send(Message::Text(reply.to_string())).await.unwrap();
                            }
                            FakeReply::EventsThenResult { events, result } => {
                                for ev in events {
                                    ws.send(Message::Text(ev.to_string())).await.unwrap();
                                }
                                let reply = json!({"type":"success","id":v["id"],"result":result});
                                ws.send(Message::Text(reply.to_string())).await.unwrap();
                            }
                            FakeReply::Error { error, message } => {
                                let reply = json!({
                                    "type": "error",
                                    "id": v["id"],
                                    "error": error,
                                    "message": message
                                });
                                ws.send(Message::Text(reply.to_string())).await.unwrap();
                            }
                            FakeReply::Silent => {}
                        }
                    }
                    Some(ev) = rx.recv() => {
                        ws.send(Message::Text(ev.to_string())).await.unwrap();
                    }
                }
            }
        });
        (url, tx, calls, messages)
    }

    fn test_session(bidi: Arc<BidiClient>, events: Events, network_events: Events) -> BidiSession {
        test_session_with(bidi, events, network_events, SessionEnd::SessionEnd)
    }

    /// Every event the daemon subscribes to, as a browser that accepts them all reports it.
    pub(crate) fn all_events() -> HashSet<&'static str> {
        [
            FRAGMENT_EVENTS,
            LOG_EVENTS,
            PASSIVE_NETWORK_EVENTS,
            DOWNLOAD_EVENTS,
            &[REQUEST_EVENT],
        ]
        .iter()
        .flat_map(|events| events.iter().copied())
        .collect()
    }

    fn test_session_with(
        bidi: Arc<BidiClient>,
        events: Events,
        network_events: Events,
        end: SessionEnd,
    ) -> BidiSession {
        BidiSession {
            process: None,
            end,
            started: true,
            headless: false,
            bidi,
            auto_dialog: Arc::new(AtomicBool::new(false)),
            auto_dialog_changed: Arc::new(Notify::new()),
            contexts: active_only(),
            refs: HashMap::new(),
            next_node_id: 0,
            touches: HashMap::new(),
            shadow_ids: Default::default(),
            emulation: Arc::default(),
            permissions: Arc::default(),
            download_dir: None,
            attached_download_path: None,
            data_collector: DataCollectorState::Off,
            visited_origins: HashSet::new(),
            events,
            network_events,
            net: NetContext::default(),
            intercepts: Intercepts::subscribed_to_all(),
            accepted_events: all_events(),
            inflight: HashMap::new(),
            dispatcher: None,
            browser_name: "firefox".into(),
            browser_version: "159.0".into(),
            owned_for_test: false,
        }
    }

    #[tokio::test]
    async fn attached_launch_options_are_undone_before_session_end() {
        for (download_path, user_agent, reject) in [
            (None, None, false),
            (Some("/downloads"), None, false),
            (Some("/downloads"), None, true),
            (None, Some("Agent/1.0"), false),
        ] {
            let (url, _tx, _calls, messages) = fake_bidi_with_replies(move |message| {
                if reject && message["method"] == "browser.setDownloadBehavior" {
                    FakeReply::Error {
                        error: "unknown error",
                        message: "failed",
                    }
                } else if message["method"] == "browsingContext.getTree" {
                    FakeReply::Result(json!({"contexts": [{"context": "ctx-active"}]}))
                } else {
                    FakeReply::Result(json!({}))
                }
            })
            .await;
            let bidi = Arc::new(BidiClient::connect(&url).await.unwrap());
            let mut session = session_over_bidi(bidi).await;
            let options = LaunchOptions {
                download_path: download_path.map(str::to_string),
                user_agent: user_agent.map(str::to_string),
                ..LaunchOptions::default()
            };
            assert_eq!(
                session
                    .apply_attached_settings(&options, &[Key::UserAgent, Key::DownloadPath])
                    .await
                    .is_err(),
                reject
            );
            session.close().await;
            let messages = messages.lock().unwrap();
            let commands: Vec<_> = messages
                .iter()
                .map(|message| (message["method"].clone(), message["params"].clone()))
                .collect();
            let mut expected = Vec::new();
            if download_path.is_some() {
                expected.push((
                    json!("browser.setDownloadBehavior"),
                    json!({"downloadBehavior": {"type": "allowed", "destinationFolder": "/downloads"}}),
                ));
                if !reject {
                    expected.push((
                        json!("browser.setDownloadBehavior"),
                        json!({"downloadBehavior": null}),
                    ));
                }
            }
            if user_agent.is_some() {
                expected.push((json!("browsingContext.getTree"), json!({"maxDepth": 0})));
                expected.push((
                    json!("emulation.setUserAgentOverride"),
                    json!({"userAgent": "Agent/1.0", "contexts": ["ctx-active"]}),
                ));
            }
            expected.push((json!("browsingContext.getTree"), json!({"maxDepth": 0})));
            if user_agent.is_some() {
                expected.push((
                    json!("emulation.setUserAgentOverride"),
                    json!({"userAgent": null, "contexts": ["ctx-active"]}),
                ));
            }
            expected.push((json!("session.end"), json!({})));
            assert_eq!(commands, expected);
        }
    }

    /// A command that names a privileged tab is refused whole, so each tab is addressed on its own.
    #[tokio::test]
    async fn attached_user_agent_overrides_and_resets_each_tab_on_its_own() {
        let (url, _tx, _calls, messages) = fake_bidi_with_replies(|message: &Value| {
            if message["method"] == "browsingContext.getTree" {
                return FakeReply::Result(json!({"contexts": [
                    {"context": "ctx-active"},
                    {"context": "ctx-privileged"},
                ]}));
            }
            let names_privileged = message["params"]["contexts"]
                .as_array()
                .is_some_and(|contexts| contexts.contains(&json!("ctx-privileged")));
            if names_privileged {
                return FakeReply::Error {
                    error: "unsupported operation",
                    message: "System access is required",
                };
            }
            FakeReply::Result(json!({}))
        })
        .await;
        let bidi = Arc::new(BidiClient::connect(&url).await.unwrap());
        let mut session = session_over_bidi(bidi).await;
        let options = LaunchOptions {
            user_agent: Some("Agent/1.0".to_string()),
            ..LaunchOptions::default()
        };

        session
            .apply_attached_settings(&options, &[Key::UserAgent])
            .await
            .expect("a privileged tab must not stop the session's own tab");
        session.close().await;

        let messages = messages.lock().unwrap();
        let overrides: Vec<&Value> = messages
            .iter()
            .filter(|message| message["method"] == "emulation.setUserAgentOverride")
            .collect();
        assert_eq!(overrides.len(), 4, "{messages:?}");
        for message in &overrides {
            assert_eq!(
                message["params"]["contexts"].as_array().map(Vec::len),
                Some(1),
                "each tab must be addressed on its own: {message}"
            );
        }
        let sent = |context: &str, user_agent: Value| {
            overrides.iter().any(|message| {
                message["params"]["contexts"] == json!([context])
                    && message["params"]["userAgent"] == user_agent
            })
        };
        assert!(sent("ctx-active", json!("Agent/1.0")));
        assert!(
            sent("ctx-active", Value::Null),
            "close must put the session's own tab back"
        );
    }

    /// A refusal from the tab the session drives is the session's own failure.
    #[tokio::test]
    async fn attached_user_agent_reports_its_own_tab_refusing() {
        let (url, _tx, _calls, _) = fake_bidi_with_replies(|message: &Value| {
            if message["method"] == "browsingContext.getTree" {
                return FakeReply::Result(json!({"contexts": [
                    {"context": "ctx-active"},
                    {"context": "ctx-other"},
                ]}));
            }
            if message["params"]["contexts"] == json!(["ctx-active"]) {
                return FakeReply::Error {
                    error: "unsupported operation",
                    message: "System access is required",
                };
            }
            FakeReply::Result(json!({}))
        })
        .await;
        let bidi = Arc::new(BidiClient::connect(&url).await.unwrap());
        let mut session = session_over_bidi(bidi).await;
        let options = LaunchOptions {
            user_agent: Some("Agent/1.0".to_string()),
            ..LaunchOptions::default()
        };

        let error = session
            .apply_attached_settings(&options, &[Key::UserAgent])
            .await
            .unwrap_err();
        assert!(error.contains("System access is required"), "{error}");
    }

    /// A grant left in the profile of a browser the session does not own is taken back on close.
    #[tokio::test]
    async fn closing_an_attached_session_takes_its_permission_grants_back() {
        let (url, _tx, _calls, messages) = fake_bidi_with_replies(|message: &Value| {
            if message["method"] == "browsingContext.getTree" {
                return FakeReply::Result(json!({"contexts": [{"context": "ctx-active"}]}));
            }
            FakeReply::Result(json!({}))
        })
        .await;
        let bidi = Arc::new(BidiClient::connect(&url).await.unwrap());
        let session = session_over_bidi(bidi).await;
        session
            .permissions
            .lock()
            .await
            .grant(
                &session.bidi,
                &["geolocation".to_string()],
                &["https://example.com/page".to_string()],
            )
            .await
            .unwrap();

        session.close().await;

        let messages = messages.lock().unwrap();
        let last = messages
            .iter()
            .rfind(|message| message["method"] == "permissions.setPermission")
            .expect("close must send permissions.setPermission");
        assert_eq!(last["params"]["state"], "prompt");
        assert_eq!(last["params"]["origin"], "https://example.com");
        assert_eq!(last["params"]["descriptor"]["name"], "geolocation");
    }

    #[test]
    fn proxy_capability_maps_http_and_socks() {
        let http = proxy_capability("http://proxy:3128", Some("a.com, b.com")).unwrap();
        assert_eq!(http["httpProxy"], "proxy:3128");
        assert_eq!(http["sslProxy"], "proxy:3128");
        assert_eq!(http["noProxy"], json!(["a.com", "b.com"]));
        let socks = proxy_capability("socks5://proxy:1080", None).unwrap();
        assert_eq!(socks["socksProxy"], "proxy:1080");
        assert_eq!(socks["socksVersion"], 5);
        assert!(socks.get("noProxy").is_none());
    }

    #[tokio::test]
    async fn destroyed_contexts_reconcile_tabs_and_active_state() {
        let (mut session, tx, _) = fake_session().await;
        session.contexts.record(&json!({"context": "survivor"}));
        session.contexts.set_label("ctx-active", "docs");
        session
            .contexts
            .record(&json!({"context": "child", "parent": "ctx-active"}));
        session.contexts.activate("child");
        session
            .refs
            .insert(("child".into(), "node".into(), "document".into()), 1);
        session.shadow_ids.insert(1);
        let mut state = crate::native::actions::DaemonState::new();
        state
            .ref_map
            .add_with_frame("e1".into(), Some(1), "button", "OK", None, Some("child"));
        state.bidi = Some(session);
        state.active_frame_id = Some("child".into());

        tx.send(json!({"type":"event", "method":"browsingContext.contextDestroyed", "params":{"context":"child", "parent":"ctx-active"}})).unwrap();
        tx.send(json!({"type":"event", "method":"browsingContext.domContentLoaded", "params":{"url":"https://child-event.example/"}})).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                crate::native::bidi::network::drain(&mut state).await;
                if state
                    .bidi
                    .as_ref()
                    .unwrap()
                    .visited_origins
                    .contains("https://child-event.example")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let ff = state.bidi.as_ref().unwrap();
        assert_eq!(ff.contexts.active(), "ctx-active");
        assert!(state.active_frame_id.is_none());
        assert!(ff.refs.is_empty());
        assert!(ff.shadow_ids.is_empty());
        assert!(state.ref_map.get("e1").is_none());

        tx.send(json!({"type":"event", "method":"browsingContext.contextDestroyed", "params":{"context":"ctx-active", "parent":null}})).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                crate::native::bidi::network::drain(&mut state).await;
                if state.bidi.as_ref().unwrap().contexts.active() == "survivor" {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let ff = state.bidi.as_ref().unwrap();
        assert!(ff.contexts.tab("ctx-active").is_none());
        assert!(state.active_frame_id.is_none());
        ff.eval("1 + 1").await.unwrap();
        let err = super::super::tabs::tab_new(&json!({"label":"docs"}), &mut state)
            .await
            .unwrap_err();
        assert_eq!(err, "Firefox did not return a context id for the new tab");

        tx.send(json!({"type":"event", "method":"browsingContext.contextDestroyed", "params":{"context":"ctx-active", "parent":null}})).unwrap();
        tx.send(json!({"type":"event", "method":"browsingContext.contextCreated", "params":{"context":"third", "parent":null}})).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                crate::native::bidi::network::drain(&mut state).await;
                if state.bidi.as_ref().unwrap().contexts.tab("third").is_some() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(state.bidi.as_ref().unwrap().contexts.active(), "survivor");
    }

    #[tokio::test]
    async fn a_frame_missing_from_drained_events_is_still_in_the_active_tab() {
        let (mut ff, _, _) = fake_session_with(|v: &Value| {
            if v["method"] == "browsingContext.getTree" {
                json!({"contexts": [{"context": "ctx-active", "children": [{"context": "ctx-frame"}]}]})
            } else {
                json!({})
            }
        })
        .await;
        assert!(!ff.context_is_in_active_tab("ctx-frame"));
        assert!(ff.active_tab_contains("ctx-frame").await);
        assert!(ff.context_is_in_active_tab("ctx-frame"));
        assert!(!ff.active_tab_contains("ctx-other").await);
    }

    #[tokio::test]
    async fn dropped_events_rebuild_the_context_tree_and_forget_unfinished_requests() {
        let (mut ff, _tx, _) = fake_session_with(|request| match request["method"].as_str() {
            Some("browsingContext.getTree") => json!({"contexts": [{"context": "ctx-next"}]}),
            _ => json!({}),
        })
        .await;
        ff.inflight
            .insert("unfinished".into(), Some("ctx-active".into()));
        assert!(!ff.reconcile_event_loss(&mut None, &mut None).await.unwrap());
        assert_eq!(ff.inflight.len(), 1);

        ff.bidi.lost_events.store(true, Ordering::Relaxed);
        assert!(ff.reconcile_event_loss(&mut None, &mut None).await.unwrap());
        assert!(ff.inflight.is_empty());
        assert_eq!(ff.contexts.active(), "ctx-next");
        assert!(!ff.reconcile_event_loss(&mut None, &mut None).await.unwrap());
    }

    #[tokio::test]
    async fn drain_events_keeps_more_than_broadcast_capacity() {
        let (mut ff, tx, _) = fake_session().await;
        let mut received = ff.bidi.subscribe_buffered();
        for i in 0..2048 {
            tx.send(json!({"type":"event","method":"log.entryAdded","params":{"index":i}}))
                .unwrap();
        }
        for _ in 0..2048 {
            received.recv().await.unwrap();
        }
        assert_eq!(ff.drain_network_events().len(), 2048);
    }

    #[tokio::test]
    async fn page_url_uses_the_top_context_when_a_frame_is_active() {
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let (mut session, _tx, _) = fake_session_with(move |request| {
            seen.lock().unwrap().push(request.clone());
            json!({"contexts": [{"context": "ctx-page", "url": "https://page.example/"}]})
        })
        .await;
        session
            .contexts
            .record(&json!({"context": "ctx-frame", "parent": "ctx-active"}));
        session.contexts.activate("ctx-frame");

        assert_eq!(session.url().await.unwrap(), "https://page.example/");
        assert_eq!(requests.lock().unwrap()[0]["params"]["root"], "ctx-active");
    }

    #[tokio::test]
    async fn tracks_navigation_events_from_any_context() {
        let (mut session, tx, _) = fake_session().await;
        tx.send(json!({"type": "event", "method": "browsingContext.domContentLoaded", "params": {"context": "popup", "url": "https://example.com/page"}})).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                session.drain_events(&mut None);
                if session.visited_origins.contains("https://example.com") {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn prompt_events_set_and_clear_the_dialog() {
        let mut d = None;
        let contexts = Contexts::from_tree(
            &json!({"contexts": [{"context": "top", "children": [{"context": "frame"}]}]}),
        )
        .unwrap();
        let open = json!({"method":"browsingContext.userPromptOpened","params":{"context":"frame","type":"confirm","message":"sure?"}});
        apply_event(&open, &mut d, &mut None, &contexts, false);
        assert_eq!(d.as_ref().unwrap().dialog_type, "confirm");
        assert_eq!(d.as_ref().unwrap().session_id.as_deref(), Some("frame"));
        assert_eq!(d.as_ref().unwrap().owner_context.as_deref(), Some("top"));
        let other =
            json!({"method":"browsingContext.userPromptClosed","params":{"context":"other"}});
        apply_event(&other, &mut d, &mut None, &contexts, false);
        assert!(d.is_some());
        let close =
            json!({"method":"browsingContext.userPromptClosed","params":{"context":"frame"}});
        apply_event(&close, &mut d, &mut None, &contexts, false);
        assert!(d.is_none());
    }

    #[test]
    fn automatic_prompt_filter_keeps_manual_prompts_and_ignores_stale_accepts() {
        for kind in ["alert", "beforeunload", "beforeUnload", "confirm", "prompt"] {
            let automatic = matches!(kind, "alert" | "beforeunload" | "beforeUnload");
            for enabled in [false, true] {
                for handler in ["ignore", "accept"] {
                    let mut dialog = None;
                    apply_event(
                        &json!({"method": "browsingContext.userPromptOpened", "params": {
                            "context": "ctx-active", "type": kind, "handler": handler
                        }}),
                        &mut dialog,
                        &mut None,
                        &active_only(),
                        enabled,
                    );
                    assert_eq!(
                        dialog.is_none(),
                        handler == "accept" || (automatic && enabled),
                        "{kind}, {handler}, enabled={enabled}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn race_prompt_waits_for_auto_alert_but_returns_for_manual_confirm() {
        let (mut session, events, _) = fake_session().await;
        session
            .contexts
            .record(&json!({"context": "frame-parent", "parent": "ctx-active"}));
        session.auto_dialog.store(true, Ordering::Release);
        let waiting =
            session.race_prompt("ctx-active", std::future::pending::<Result<(), String>>());
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err()
        );
        events
            .send(
                json!({"type":"event", "method":"browsingContext.userPromptOpened",
            "params":{"context":"ctx-active", "type":"alert", "handler":"ignore"}}),
            )
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err()
        );
        events
            .send(
                json!({"type":"event", "method":"browsingContext.userPromptOpened",
            "params":{"context":"ctx-active", "type":"confirm", "handler":"ignore"}}),
            )
            .unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(1), &mut waiting)
            .await
            .unwrap()
            .unwrap()
            .is_none());

        session.auto_dialog.store(false, Ordering::Release);
        let racer = session.race_prompt("ctx-active", std::future::pending::<Result<(), String>>());
        tokio::pin!(racer);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut racer)
            .await
            .is_err());
        let background = json!({"type":"event","method":"browsingContext.userPromptOpened","params":{"context":"other"}});
        for _ in 0..2_000 {
            events
                .send(json!({"type":"event","method":"network.beforeRequestSent","params":{"context":"other"}}))
                .unwrap();
        }
        events.send(background).unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(100), &mut racer)
            .await
            .is_err());
        events.send(json!({"type":"event","method":"browsingContext.contextCreated","params":{"context":"frame-child","parent":"frame-parent"}})).unwrap();
        let ours = json!({"type":"event","method":"browsingContext.userPromptOpened","params":{"context":"frame-child"}});
        events.send(ours).unwrap();
        assert!(racer.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn inflight_requests_follow_tab_ancestry_and_end_on_completion_error_or_destroy() {
        let (mut session, _, _) = fake_session().await;
        for tab in [
            json!({"context": "ctx-active", "children": [{"context": "frame", "children": [{"context": "nested"}]}]}),
            json!({"context": "other"}),
        ] {
            session.contexts.record(&tab);
        }
        for (id, context) in [("background", Some("other")), ("unknown", None)] {
            session.track_request(&json!({
                "method": "network.beforeRequestSent",
                "params": {"context": context, "request": {"request": id, "url": "http://example.com/"}},
            }));
        }
        assert!(!session.has_inflight_in_active_tab());
        session.contexts.activate("other");
        assert!(session.has_inflight_in_active_tab());
        session.track_request(&json!({
            "method": "network.fetchError",
            "params": {"request": {"request": "background"}},
        }));
        assert!(!session.has_inflight_in_active_tab());
        session.contexts.activate("frame");
        for id in ["completed", "destroyed"] {
            session.track_request(&json!({
                "method": "network.beforeRequestSent",
                "params": {"context": "nested", "request": {"request": id, "url": "http://example.com/"}},
            }));
        }
        assert!(session.has_inflight_in_active_tab());
        session.track_request(&json!({
            "method": "network.responseCompleted",
            "params": {"request": {"request": "completed"}},
        }));
        assert!(!session.inflight.contains_key("completed"));
        assert!(session.has_inflight_in_active_tab());
        session.forget_context("frame", &mut None);
        assert!(!session.inflight.contains_key("destroyed"));
        assert!(!session.has_inflight_in_active_tab());
    }

    #[tokio::test]
    async fn race_prompt_returns_none_when_a_prompt_opens_on_the_active_context() {
        let (mut s, events, _) = fake_session().await;
        s.contexts
            .record(&json!({"context": "frame-parent", "parent": "ctx-active"}));
        let hang = std::future::pending::<Result<(), String>>();
        let racer = s.race_prompt("ctx-active", hang);
        tokio::pin!(racer);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut racer)
            .await
            .is_err());
        let background = json!({"type":"event","method":"browsingContext.userPromptOpened","params":{"context":"other"}});
        events.send(background).unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(100), &mut racer)
            .await
            .is_err());
        events.send(json!({"type":"event","method":"browsingContext.contextCreated","params":{"context":"frame-child","parent":"frame-parent"}})).unwrap();
        let ours = json!({"type":"event","method":"browsingContext.userPromptOpened","params":{"context":"frame-child"}});
        events.send(ours).unwrap();
        assert!(racer.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn unrelated_events_do_not_crowd_out_lifecycle_events() {
        let (mut session, tx, _) = fake_session().await;
        session.contexts.record(&json!({"context": "doomed"}));
        let mut barrier = session.bidi.subscribe_buffered();
        tx.send(
            json!({"type":"event", "method":"browsingContext.contextDestroyed",
            "params":{"context":"doomed"}}),
        )
        .unwrap();
        tx.send(json!({"type":"event", "method":"browsingContext.userPromptOpened",
            "params":{"context":"ctx-active", "type":"confirm", "message":"sure?", "handler":"ignore"}}))
            .unwrap();
        for i in 0..2_000 {
            let event = if i % 2 == 0 {
                json!({"type":"event", "method":"network.beforeRequestSent", "params":{"context":"other"}})
            } else {
                json!({"type":"event", "method":"log.entryAdded", "params":{"text":"noise"}})
            };
            tx.send(event).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            for _ in 0..2_002 {
                assert!(barrier.recv().await.is_some());
            }
        })
        .await
        .unwrap();
        let mut dialog = None;
        session.drain_events(&mut dialog);
        assert!(session.contexts.tab("doomed").is_none());
        assert_eq!(
            dialog.as_ref().and_then(|d| d.session_id.as_deref()),
            Some("ctx-active")
        );
        assert!(!session.events.has_lost_events());
        assert!(!session.bidi.take_event_loss());
    }

    #[tokio::test]
    async fn lifecycle_overflow_renews_events_and_reconciles_the_tree() {
        let (mut session, tx, calls) = fake_session_with_trees(vec![json!({"contexts": [
            {"context": "ctx-active"},
            {"context": "popup", "originalOpener": "ctx-active"}
        ]})])
        .await;
        for _ in 0..70_000 {
            tx.send(
                json!({"type":"event", "method":"browsingContext.domContentLoaded",
                "params":{"context":"flood"}}),
            )
            .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            while !session.events.has_lost_events() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        session.drain_events(&mut None);
        assert!(!session.events.has_lost_events());

        let trees = |calls: &Calls| {
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|method| *method == "browsingContext.getTree")
                .count()
        };
        let before = trees(&calls);
        assert!(session
            .reconcile_event_loss(&mut None, &mut None)
            .await
            .unwrap());
        assert_eq!(trees(&calls), before + 1);
        assert_eq!(session.contexts.active(), "ctx-active");
        assert!(session.contexts.tab("popup").is_some());

        tx.send(json!({"type":"event", "method":"browsingContext.contextCreated", "params":{"context":"later"}}))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while session.contexts.tab("later").is_none() {
                session.drain_events(&mut None);
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn prompt_race_returns_an_error_when_the_connection_closes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (mut session, _events, _) = fake_session().await;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.close(None).await.unwrap();
        });
        session.bidi = BidiClient::connect(&url).await.unwrap().into();
        let waiting =
            session.race_prompt("ctx-active", std::future::pending::<Result<(), String>>());
        let error = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.contains("connection closed"), "{error}");
        server.await.unwrap();
    }

    fn open_responder(v: &Value) -> Value {
        match v["method"].as_str() {
            Some("session.new") => json!({
                "capabilities": {"browserName": "firefox", "browserVersion": "150.0"}
            }),
            Some("browsingContext.getTree") => json!({"contexts": [{"context": "ctx-active"}]}),
            Some("browsingContext.create") => json!({"context": "ctx-active"}),
            _ => json!({}),
        }
    }

    async fn open_linked(
        end: SessionEnd,
        bound: bool,
        require_firefox: bool,
    ) -> (Result<BidiSession, String>, Calls) {
        let (url, _tx, calls, _) = fake_bidi_with(open_responder).await;
        let link = BidiLink::new(BidiClient::connect(&url).await.unwrap(), end, bound);
        let opened = BidiSession::open(
            link,
            None,
            &LaunchOptions::default(),
            NetContext::default(),
            false,
            EmulationSettings::default(),
            require_firefox,
            None,
        )
        .await;
        (opened, calls)
    }

    #[tokio::test]
    async fn a_bound_link_skips_session_new_and_ends_nothing() {
        let (opened, calls) = open_linked(SessionEnd::SocketOnly, true, false).await;
        let session = opened.unwrap();
        session.close().await;
        let calls = calls.lock().unwrap();
        assert!(!calls.iter().any(|method| method == "session.new"));
        assert!(!calls.iter().any(|method| method == "session.end"));
        assert!(calls.iter().any(|method| method == "session.subscribe"));
    }

    #[tokio::test]
    async fn a_bound_link_runs_the_teardown_it_was_given() {
        let (opened, calls) = open_linked(SessionEnd::SessionEnd, true, false).await;
        opened.unwrap().close().await;
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|method| *method == "session.end")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_failed_session_new_is_never_ended_as_our_own() {
        let (url, _tx, calls, _) = fake_bidi_with_replies(|v: &Value| {
            if v["method"] == "session.new" {
                FakeReply::Error {
                    error: "session not created",
                    message: "Maximum number of active sessions",
                }
            } else {
                FakeReply::Result(json!({}))
            }
        })
        .await;
        let link = BidiLink::new(
            BidiClient::connect(&url).await.unwrap(),
            SessionEnd::SessionEnd,
            false,
        );
        let opened = BidiSession::open(
            link,
            None,
            &LaunchOptions::default(),
            NetContext::default(),
            false,
            EmulationSettings::default(),
            false,
            None,
        )
        .await;
        assert!(opened.is_err());
        assert!(!calls
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "session.end"));
    }

    #[tokio::test]
    async fn a_browser_without_network_or_download_events_still_opens() {
        let (url, _tx, calls, _) = fake_bidi_with_replies(|v: &Value| {
            let network_group = v["params"]["events"].as_array().is_some_and(|events| {
                events.iter().any(|event| {
                    event
                        .as_str()
                        .is_some_and(|event| event.starts_with("network."))
                })
            });
            if v["method"] == "session.subscribe" && network_group {
                return FakeReply::Error {
                    error: "invalid argument",
                    message: "event group not supported",
                };
            }
            match v["method"].as_str() {
                Some("session.new") => FakeReply::Result(json!({
                    "capabilities": {"browserName": "firefox", "browserVersion": "150.0"}
                })),
                Some("browsingContext.getTree") => {
                    FakeReply::Result(json!({"contexts": [{"context": "ctx-active"}]}))
                }
                Some("browsingContext.create") => {
                    FakeReply::Result(json!({"context": "ctx-active"}))
                }
                _ => FakeReply::Result(json!({})),
            }
        })
        .await;
        let link = BidiLink::new(
            BidiClient::connect(&url).await.unwrap(),
            SessionEnd::SessionEnd,
            false,
        );
        let session = BidiSession::open(
            link,
            None,
            &LaunchOptions::default(),
            NetContext::default(),
            false,
            EmulationSettings::default(),
            true,
            None,
        )
        .await
        .unwrap();

        assert!(!session.accepted_events.contains(REQUEST_EVENT));
        session.close().await;

        let subscribes = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|method| *method == "session.subscribe")
            .count();
        assert_eq!(
            subscribes, 10,
            "core, fragment, log, download, one per intercept phase, and a refused passive network batch retried per event"
        );
    }

    #[tokio::test]
    async fn a_socket_only_close_removes_intercepts_and_releases_paused_requests() {
        let (url, _tx, _calls, messages) = fake_bidi_with(|v: &Value| {
            if v["method"] == "network.addIntercept" {
                json!({"intercept": "int-1"})
            } else if v["method"] == "browsingContext.getTree" {
                json!({"contexts": [{"context": "ctx-active"}]})
            } else {
                json!({})
            }
        })
        .await;
        let bidi = Arc::new(BidiClient::connect(&url).await.unwrap());
        let events = bidi.subscribe_matching(lifecycle_event);
        let network_events = bidi.subscribe_buffered();
        let mut session = test_session_with(bidi, events, network_events, SessionEnd::SocketOnly);
        super::super::network::add_intercept(&mut session, InterceptPhase::BeforeRequestSent)
            .await
            .unwrap();
        session
            .net
            .paused
            .lock()
            .await
            .record("req-1".to_string(), InterceptPhase::BeforeRequestSent);
        session
            .net
            .paused
            .lock()
            .await
            .record("req-2".to_string(), InterceptPhase::AuthRequired);

        session.close_checked().await.unwrap();

        let messages = messages.lock().unwrap();
        let remove = messages
            .iter()
            .position(|message| {
                message["method"] == "network.removeIntercept"
                    && message["params"]["intercept"] == "int-1"
            })
            .expect("the intercept is removed");
        let continued = messages
            .iter()
            .position(|message| {
                message["method"] == "network.continueRequest"
                    && message["params"]["request"] == "req-1"
            })
            .expect("the paused request is released");
        let authenticated = messages
            .iter()
            .position(|message| {
                message["method"] == "network.continueWithAuth"
                    && message["params"]["request"] == "req-2"
                    && message["params"]["action"] == "default"
            })
            .expect("the auth request is released with its default action");
        assert!(
            remove < continued && remove < authenticated,
            "intercepts are removed before any release: {messages:?}"
        );
    }

    #[tokio::test]
    async fn an_unbound_link_opens_and_ends_its_own_session() {
        let (opened, calls) = open_linked(SessionEnd::SessionEnd, false, true).await;
        let session = opened.unwrap();
        assert_eq!(session.browser_name, "firefox");
        assert_eq!(session.browser_version, "150.0");
        session.close().await;
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|method| *method == "session.new")
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|method| *method == "session.end")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_bound_link_cannot_silently_skip_a_requested_firefox_check() {
        let (opened, calls) = open_linked(SessionEnd::SocketOnly, true, true).await;
        let error = match opened {
            Err(error) => error,
            Ok(_) => panic!("a bound link cannot verify Firefox"),
        };
        assert!(error.contains("already bound"), "{error}");
        let calls = calls.lock().unwrap();
        assert!(!calls.iter().any(|method| method == "session.new"));
        assert!(!calls.iter().any(|method| method == "session.subscribe"));
    }

    #[tokio::test]
    async fn a_generic_bidi_browser_is_accepted_unless_firefox_is_required() {
        for (require_firefox, accepted) in [(false, true), (true, false)] {
            let (url, _tx, calls, _) = fake_bidi_with(|v: &Value| match v["method"].as_str() {
                Some("session.new") => json!({
                    "capabilities": {"browserName": "chrome", "browserVersion": "120.0"}
                }),
                Some("browsingContext.getTree") => {
                    json!({"contexts": [{"context": "ctx-active"}]})
                }
                Some("browsingContext.create") => json!({"context": "ctx-active"}),
                _ => json!({}),
            })
            .await;
            let link = BidiLink::new(
                BidiClient::connect(&url).await.unwrap(),
                SessionEnd::SessionEnd,
                false,
            );
            let opened = BidiSession::open(
                link,
                None,
                &LaunchOptions::default(),
                NetContext::default(),
                false,
                EmulationSettings::default(),
                require_firefox,
                None,
            )
            .await;
            assert_eq!(
                opened.is_ok(),
                accepted,
                "require_firefox={require_firefox}"
            );
            match opened {
                Ok(session) => {
                    assert_eq!(session.browser_name, "chrome");
                    session.close().await;
                }
                Err(_) => assert!(
                    calls
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|method| method == "session.end"),
                    "a rejected session must be ended"
                ),
            }
        }
    }

    async fn webdriver_with_session(
        capabilities: Value,
        fail_delete: bool,
    ) -> (
        WebDriverClient,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let log = log.clone();
                let capabilities = capabilities.clone();
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4096];
                    let Ok(read) = socket.read(&mut buffer).await else {
                        return;
                    };
                    let request = String::from_utf8_lossy(&buffer[..read]);
                    let line = request.lines().next().unwrap_or_default().to_string();
                    log.lock().unwrap().push(line.clone());
                    let (status, body) = if line.starts_with("POST /session ") {
                        (
                            "200 OK",
                            format!(
                                r#"{{"value":{{"sessionId":"sid-1","capabilities":{capabilities}}}}}"#
                            ),
                        )
                    } else if fail_delete && line.starts_with("DELETE /session/") {
                        (
                            "500 Internal Server Error",
                            r#"{"value":{"error":"unknown error","message":"delete failed"}}"#
                                .to_string(),
                        )
                    } else {
                        ("200 OK", r#"{"value":null}"#.to_string())
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        let endpoint = crate::native::connect::Endpoint::parse(
            &port.to_string(),
            Vec::new(),
            Default::default(),
        )
        .unwrap();
        let client = WebDriverClient::new_session(&endpoint, json!({}))
            .await
            .unwrap();
        (client, requests)
    }

    #[tokio::test]
    async fn http_delete_teardown_deletes_the_webdriver_session() {
        let (webdriver, requests) = webdriver_with_session(json!({}), false).await;
        let (url, _tx, calls, _) = fake_bidi_with(|v: &Value| {
            if v["method"] == "browsingContext.getTree" {
                json!({"contexts": [{"context": "ctx-active"}]})
            } else {
                json!({})
            }
        })
        .await;
        let bidi = Arc::new(BidiClient::connect(&url).await.unwrap());
        let events = bidi.subscribe_matching(lifecycle_event);
        let network_events = bidi.subscribe_buffered();
        let session = test_session_with(
            bidi,
            events,
            network_events,
            SessionEnd::HttpDelete(Box::new(webdriver), None),
        );

        session.close().await;

        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.starts_with("DELETE /session/sid-1 ")),
            "{requests:?}"
        );
        assert!(!calls
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "session.end"));
    }

    async fn open_webdriver_linked(
        capabilities: Value,
        require_firefox: bool,
    ) -> (
        Result<BidiSession, String>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let (webdriver, requests) = webdriver_with_session(capabilities, false).await;
        let (url, _tx, _calls, _) = fake_bidi_with(|v: &Value| match v["method"].as_str() {
            Some("browsingContext.getTree") => json!({"contexts": [{"context": "ctx-active"}]}),
            Some("browsingContext.create") => json!({"context": "ctx-active"}),
            _ => json!({}),
        })
        .await;
        let link = BidiLink::new(
            BidiClient::connect(&url).await.unwrap(),
            SessionEnd::HttpDelete(Box::new(webdriver), None),
            true,
        );
        let opened = BidiSession::open(
            link,
            None,
            &LaunchOptions::default(),
            NetContext::default(),
            false,
            EmulationSettings::default(),
            require_firefox,
            None,
        )
        .await;
        (opened, requests)
    }

    #[tokio::test]
    async fn a_webdriver_bound_link_reports_the_negotiated_browser() {
        let (opened, _) = open_webdriver_linked(
            json!({"browserName": "firefox", "browserVersion": "151.0"}),
            true,
        )
        .await;
        let session = opened.unwrap();
        assert_eq!(session.browser_name, "firefox");
        assert_eq!(session.browser_version, "151.0");
        session.close().await;
    }

    #[tokio::test]
    async fn a_webdriver_bound_link_is_validated_as_firefox_when_required() {
        let (opened, requests) = open_webdriver_linked(
            json!({"browserName": "chrome", "browserVersion": "131.0"}),
            true,
        )
        .await;
        let error = match opened {
            Err(error) => error,
            Ok(session) => {
                session.close().await;
                panic!("a Chrome WebDriver session cannot satisfy the Firefox engine requirement")
            }
        };
        assert!(error.contains("Firefox"), "{error}");
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.starts_with("DELETE /session/sid-1 ")),
            "a rejected session must be ended: {requests:?}"
        );
    }

    async fn webdriver_link_whose_tree_fails(
        fail_delete: bool,
    ) -> (BidiLink, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let (webdriver, requests) = webdriver_with_session(
            json!({"browserName": "firefox", "browserVersion": "151.0"}),
            fail_delete,
        )
        .await;
        let (url, _tx, _calls, _) = fake_bidi_with_replies(|v: &Value| {
            if v["method"] == "browsingContext.getTree" {
                return FakeReply::Error {
                    error: "unknown error",
                    message: "getTree failed",
                };
            }
            FakeReply::Result(json!({}))
        })
        .await;
        let link = BidiLink::new(
            BidiClient::connect(&url).await.unwrap(),
            SessionEnd::HttpDelete(Box::new(webdriver), None),
            true,
        );
        (link, requests)
    }

    #[tokio::test]
    async fn a_failed_bidi_upgrade_hands_back_the_classic_session() {
        let (link, requests) = webdriver_link_whose_tree_fails(false).await;
        let opened = BidiSession::open_with_fallback(
            link,
            &LaunchOptions::default(),
            NetContext::default(),
            false,
            EmulationSettings::default(),
            false,
            None,
        )
        .await;

        let classic = match opened {
            Err(OpenFallbackError::Fallback { message, classic }) => {
                assert!(message.contains("getTree failed"), "{message}");
                classic
            }
            Err(OpenFallbackError::Failed(error)) => panic!("expected a fallback: {error}"),
            Ok(_) => panic!("a failing getTree cannot open a BiDi session"),
        };
        assert!(classic.owned_driver.is_none());
        assert_eq!(classic.client.get_url().await.unwrap(), "");
        assert!(
            !requests
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.starts_with("DELETE ")),
            "the classic session it upgraded from stays open"
        );
    }

    #[tokio::test]
    async fn a_failed_startup_reports_its_cleanup_failure() {
        let (link, requests) = webdriver_link_whose_tree_fails(true).await;
        let error = BidiSession::open(
            link,
            None,
            &LaunchOptions::default(),
            NetContext::default(),
            false,
            EmulationSettings::default(),
            true,
            None,
        )
        .await
        .err()
        .expect("a failing getTree cannot open a session");

        assert!(error.contains("getTree failed"), "{error}");
        assert!(error.contains("closing the session also failed"), "{error}");
        assert!(requests
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.starts_with("DELETE /session/sid-1 ")));
    }

    #[tokio::test]
    async fn an_intercept_is_refused_before_the_browser_when_its_event_was_not_subscribed() {
        let (mut session, _tx, calls) = fake_session().await;
        session.intercepts = Intercepts::default();

        let error =
            super::super::network::add_intercept(&mut session, InterceptPhase::AuthRequired)
                .await
                .unwrap_err();

        assert!(error.contains("network.authRequired"), "{error}");
        let calls = calls.lock().unwrap();
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[tokio::test]
    async fn a_refused_event_batch_is_retried_one_event_at_a_time() {
        let (mut session, _, calls) = fake_session_with_replies(|request| {
            let events = request["params"]["events"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if events.iter().any(|event| event == FETCH_ERROR_EVENT) {
                FakeReply::Error {
                    error: "invalid argument",
                    message: "unknown event",
                }
            } else {
                FakeReply::Result(json!({ "subscription": "sub" }))
            }
        })
        .await;

        let accepted = session
            .subscribe_events(PASSIVE_NETWORK_EVENTS, None)
            .await
            .unwrap();
        assert_eq!(
            accepted,
            [
                crate::native::bidi::network::RESPONSE_STARTED_EVENT,
                RESPONSE_COMPLETED_EVENT
            ]
        );
        let subscriptions = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.as_str() == "session.subscribe")
            .count();
        assert_eq!(subscriptions, 4);

        session.accepted_events = accepted.into_iter().collect();
        let mut state = crate::native::actions::DaemonState::new();
        state.bidi = Some(session);

        for action in ["requests", "request_detail", "har_start"] {
            let error = crate::native::bidi::actions::execute(action, &json!({}), &mut state)
                .await
                .unwrap_err();
            assert!(error.contains(REQUEST_EVENT), "{action}: {error}");
            assert_eq!(
                crate::native::browser::precondition_code(&error),
                Some("unsupported_event_group"),
                "{action}: {error}"
            );
        }

        let console = crate::native::bidi::actions::execute("console", &json!({}), &mut state)
            .await
            .unwrap_err();
        assert!(console.contains(LOG_EVENTS[0]), "{console}");

        let download = crate::native::bidi::actions::execute("download", &json!({}), &mut state)
            .await
            .unwrap_err();
        assert!(download.contains(DOWNLOAD_EVENTS[0]), "{download}");
        assert_eq!(
            crate::native::browser::precondition_code(&download),
            Some("unsupported_event_group")
        );

        state
            .bidi
            .as_mut()
            .unwrap()
            .accepted_events
            .remove(RESPONSE_COMPLETED_EVENT);
        let responsebody =
            crate::native::bidi::actions::execute("responsebody", &json!({"url": "x"}), &mut state)
                .await
                .unwrap_err();
        assert!(
            responsebody.contains(RESPONSE_COMPLETED_EVENT),
            "{responsebody}"
        );
    }
}
