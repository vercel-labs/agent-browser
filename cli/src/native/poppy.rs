//! Daemon side of `poppy join` (experimental).
//!
//! One action covers the whole join: discovery, then the one-time code is read
//! from the page, handed to the authorizer, and submitted without leaving the
//! daemon. Discovery runs inside the normal dispatch, so action policy,
//! confirmation and the session's domain allowlist apply before any request.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::{timeout, timeout_at, Instant};

use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use url::Url;

use super::actions::DaemonState;
use super::network::DomainFilter;

/// Marks an error string as `poppy:<code>: <message>`.
pub const ERROR_PREFIX: &str = "poppy:";

/// The endpoint page's URL and the code in its form, read from one document.
const READ_CODE: &str = "(() => ({ href: location.href, \
                      code: document.querySelector('form input[name=code]')?.value ?? null }))()";
const SUBMIT: &str = "(() => { const i = document.querySelector('form input[name=code]'); \
                      if (!i || !i.form) return false; i.form.submit(); return true; })()";

const POPPY_NET_BINDING: &str = "__agentBrowserPoppyNet";
const GUARD_EVENT_CAPACITY: usize = 256;
const MAX_BINDING_EVENTS: usize = 64;
const MAX_BINDING_PAYLOAD_BYTES: usize = 4096;
/// Long enough to outlast an in-flight auto-attach setup, which is itself
/// bounded by `AUTO_ATTACHED_SETUP_TIMEOUT`.
const JOIN_CONTROLS_TIMEOUT: Duration = Duration::from_secs(12);

fn generate_release_token() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        bytes.copy_from_slice(&nanos.to_le_bytes());
    }
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

fn poppy_join_guard_script(release_token: &str) -> String {
    let token_json = serde_json::to_string(release_token).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(() => {{
    const _releaseToken = {token_json};
    function _agentBrowserInstallPoppyGuard() {{
        const _global = globalThis;
        if (_global.__agentBrowserPoppyGuardInstalled) return;
        _global.__agentBrowserPoppyGuardInstalled = true;
        const _baseHref = _global.location && _global.location.href ? _global.location.href : 'about:blank';
        const _restorers = [];
        let _notified = 0;
        function _remember(name, orig) {{
            const desc = Object.getOwnPropertyDescriptor(_global, name);
            _restorers.push(() => {{
                if (desc) {{
                    Object.defineProperty(_global, name, desc);
                }} else {{
                    _global[name] = orig;
                }}
            }});
        }}
        function _securityError(message) {{
            if (typeof DOMException === 'function') {{
                return new DOMException(message, 'SecurityError');
            }}
            const err = new Error(message);
            err.name = 'SecurityError';
            return err;
        }}
        function _notify(api, url) {{
            if (_notified >= {max_events}) return;
            _notified += 1;
            try {{
                if (typeof _global.__agentBrowserPoppyNet === 'function') {{
                    _global.__agentBrowserPoppyNet(JSON.stringify({{ api, url }}));
                }}
            }} catch (_) {{}}
        }}
        function _resolveUrl(raw, asWebSocket) {{
            try {{
                const u = new URL(raw, _baseHref);
                if (asWebSocket) {{
                    if (u.protocol === 'http:') u.protocol = 'ws:';
                    if (u.protocol === 'https:') u.protocol = 'wss:';
                }}
                return u.href;
            }} catch (_) {{
                return String(raw);
            }}
        }}
        if (typeof _global.WebSocket === 'function') {{
            const OrigWS = _global.WebSocket;
            _remember('WebSocket', OrigWS);
            const BlockedWS = function(url) {{
                _notify('WebSocket', _resolveUrl(url, true));
                throw _securityError('WebSocket blocked during join');
            }};
            Object.defineProperty(BlockedWS, 'prototype', {{
                value: Object.freeze(Object.create(null)),
                writable: false
            }});
            BlockedWS.CONNECTING = 0;
            BlockedWS.OPEN = 1;
            BlockedWS.CLOSING = 2;
            BlockedWS.CLOSED = 3;
            try {{
                Object.defineProperty(_global, 'WebSocket', {{
                    value: BlockedWS,
                    writable: false,
                    configurable: true
                }});
            }} catch (_) {{
                _global.WebSocket = BlockedWS;
            }}
        }}
        if (typeof _global.fetch === 'function') {{
            const OrigFetch = _global.fetch;
            const OrigRequest = typeof _global.Request === 'function' ? _global.Request : null;
            const reflectApply = Reflect.apply;
            const reqKeepaliveGet = OrigRequest
                ? (Object.getOwnPropertyDescriptor(OrigRequest.prototype, 'keepalive') || {{}}).get
                : null;
            const reqUrlGet = OrigRequest
                ? (Object.getOwnPropertyDescriptor(OrigRequest.prototype, 'url') || {{}}).get
                : null;
            _remember('fetch', OrigFetch);
            const guardedFetch = function(input, init) {{
                // Materialize a single Request when possible so a getter on
                // `init.keepalive` cannot flip from false to true between our
                // check and native `fetch`, and invoke `OrigFetch` through the
                // captured `Reflect.apply` so mutating `Function.prototype.apply`
                // cannot steal `OrigFetch`.
                if (OrigRequest && reqKeepaliveGet) {{
                    const req = init !== undefined ? new OrigRequest(input, init) : new OrigRequest(input);
                    if (reflectApply(reqKeepaliveGet, req, [])) {{
                        const url = reqUrlGet ? reflectApply(reqUrlGet, req, []) : String(input);
                        _notify('Fetch', _resolveUrl(url, false));
                        return Promise.reject(_securityError('keepalive fetch blocked during join'));
                    }}
                    return reflectApply(OrigFetch, _global, [req]);
                }}
                const keepalive = Boolean(
                    (init && typeof init === 'object' && init.keepalive) ||
                    (input && typeof input === 'object' && input.keepalive)
                );
                if (keepalive) {{
                    const rawUrl = typeof input === 'string'
                        ? input
                        : (input && typeof input.url === 'string' ? input.url : String(input));
                    _notify('Fetch', _resolveUrl(rawUrl, false));
                    return Promise.reject(_securityError('keepalive fetch blocked during join'));
                }}
                return reflectApply(OrigFetch, _global, arguments);
            }};
            try {{
                Object.defineProperty(_global, 'fetch', {{
                    value: guardedFetch,
                    writable: false,
                    configurable: true
                }});
            }} catch (_) {{
                _global.fetch = guardedFetch;
            }}
        }}
        function _guardProtoMethod(target, name, replacement) {{
            if (!target || typeof target[name] !== 'function') return;
            const desc = Object.getOwnPropertyDescriptor(target, name);
            _restorers.push(() => {{
                if (desc) {{
                    Object.defineProperty(target, name, desc);
                }} else {{
                    delete target[name];
                }}
            }});
            try {{
                Object.defineProperty(target, name, {{
                    value: replacement,
                    writable: false,
                    configurable: true
                }});
            }} catch (_) {{
                target[name] = replacement;
            }}
        }}
        const blockedBeacon = function(url) {{
            _notify('Beacon', _resolveUrl(url, false));
            return false;
        }};
        if (_global.Navigator && _global.Navigator.prototype) {{
            _guardProtoMethod(_global.Navigator.prototype, 'sendBeacon', blockedBeacon);
        }}
        if (_global.navigator && Object.prototype.hasOwnProperty.call(_global.navigator, 'sendBeacon')) {{
            _guardProtoMethod(_global.navigator, 'sendBeacon', blockedBeacon);
        }}
        if (_global.ServiceWorkerContainer && _global.ServiceWorkerContainer.prototype) {{
            _guardProtoMethod(_global.ServiceWorkerContainer.prototype, 'register', function(scriptURL) {{
                _notify('ServiceWorker', _resolveUrl(scriptURL, false));
                return Promise.reject(_securityError('ServiceWorker registration blocked during join'));
            }});
        }}
        function _blockCtor(name, api) {{
            if (typeof _global[name] !== 'function') return;
            const orig = _global[name];
            const desc = Object.getOwnPropertyDescriptor(_global, name);
            if (desc && desc.configurable === false && desc.writable === false) return;
            _remember(name, orig);
            const Blocked = function(firstArg) {{
                if (api) _notify(api, _resolveUrl(firstArg, false));
                throw _securityError(name + ' blocked during join');
            }};
            Object.defineProperty(Blocked, 'prototype', {{
                value: Object.freeze(Object.create(null)),
                writable: false
            }});
            try {{
                Object.defineProperty(_global, name, {{
                    value: Blocked,
                    writable: false,
                    configurable: true
                }});
            }} catch (_) {{
                _global[name] = Blocked;
            }}
        }}
        _blockCtor('WebTransport', 'WebTransport');
        _blockCtor('WebSocketStream', 'WebSocket');
        _blockCtor('RTCPeerConnection', null);
        _blockCtor('webkitRTCPeerConnection', null);
        _blockCtor('SharedWorker', 'SharedWorker');
        _blockCtor('Worker', 'Worker');
        try {{
            Object.defineProperty(_global, '__agentBrowserPoppyRelease', {{
                value: function(token) {{
                    if (token !== _releaseToken) return false;
                    while (_restorers.length > 0) {{
                        try {{ _restorers.pop()(); }} catch (_) {{}}
                    }}
                    try {{ delete _global.__agentBrowserPoppyGuardInstalled; }} catch (_) {{ _global.__agentBrowserPoppyGuardInstalled = false; }}
                    try {{ delete _global.__agentBrowserPoppyRelease; }} catch (_) {{}}
                    return true;
                }},
                writable: false,
                configurable: true,
                enumerable: false
            }});
        }} catch (_) {{}}
    }}
    _agentBrowserInstallPoppyGuard();
}})()"#,
        token_json = token_json,
        max_events = MAX_BINDING_EVENTS,
    )
}

/// Recorded address-space reports, keyed by session and network request id, so
/// two sessions cannot answer for each other.
type AddressSpaces = HashMap<(String, String), Vec<(i64, bool)>>;

/// Whether Chrome's `Preload.preloadEnabledStateUpdated` event confirms that
/// speculative preloading (speculation-rules prefetch and prerender) is
/// disabled via the profile preference (`net.network_prediction_options = 2`).
fn preloading_is_disabled(params: &Value) -> bool {
    params.get("disabledByPreference").and_then(Value::as_bool) == Some(true)
}

/// Verifies via CDP `Preload.enable` that Chrome has speculative preloading
/// disabled before a join installs its guard or navigates. Owned Chrome
/// launches seed `net.network_prediction_options = 2` in profile `Preferences`,
/// which reports `disabledByPreference: true` and stops Chrome from issuing
/// speculation-rules prefetch/prerender requests outside `Fetch.enable`.
async fn require_preloading_disabled(
    client: &super::cdp::client::CdpClient,
    session_id: &str,
    deadline: Instant,
) -> Result<(), String> {
    let mut rx = client.subscribe_methods_bounded(&["Preload.preloadEnabledStateUpdated"], 8);
    let check_deadline = deadline.min(Instant::now() + Duration::from_secs(5));
    let enabled = timeout_at(
        check_deadline,
        client.send_command_no_params("Preload.enable", Some(session_id)),
    )
    .await;
    let check = match enabled {
        Ok(Ok(_)) => {
            let result = timeout_at(check_deadline, async {
                while let Some(event) = rx.recv().await {
                    if event.session_id.as_deref() == Some(session_id) {
                        return Ok(preloading_is_disabled(&event.params));
                    }
                }
                Err("CDP event stream closed while checking Chrome preloading state".to_string())
            })
            .await;
            match result {
                Ok(Ok(true)) => Ok(()),
                Ok(Ok(false)) => Err(
                    "Chrome speculative preloading is enabled; poppy join requires preloading disabled so speculative requests cannot bypass the address guard"
                        .to_string(),
                ),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(
                    "Timed out verifying that Chrome speculative preloading is disabled".to_string(),
                ),
            }
        }
        Ok(Err(e)) => Err(format!("Failed to check Chrome preloading state: {e}")),
        Err(_) => Err("Timed out enabling CDP Preload domain".to_string()),
    };
    let _ = timeout_at(
        check_deadline,
        client.send_command_no_wait("Preload.disable", None, Some(session_id)),
    )
    .await;
    check
}

pub(super) fn fetch_enable_params(_handle_auth_requests: bool) -> Value {
    let mut params = json!({
        "patterns": [
            { "urlPattern": "*" },
            { "urlPattern": "*", "requestStage": "Response" },
        ]
    });
    // Every join tab, popup, out-of-process iframe and worker authenticates to
    // the loopback egress proxy, so the auth challenge always has to be handled.
    params["handleAuthRequests"] = json!(true);
    params
}

const RESPONSE_WAIT: Duration = Duration::from_secs(1);

/// Marks a response the browser fetched through the join's egress proxy, whose
/// destination the proxy validated before connecting.
const PROXIED_ADDRESS: &str = "poppy-proxy";

fn fail(code: &str, message: impl std::fmt::Display) -> String {
    format!("{}{}: {}", ERROR_PREFIX, code, message)
}

/// Holds every request of the join tab to the endpoint's address rules while
/// the join runs. The fetch handler asks it before a request, a redirect hop
/// included, is sent, and fails a refused one, so nothing reaches the refused
/// address. The first refusal fails the join.
#[derive(Clone)]
pub struct JoinGuard {
    sessions: Arc<Mutex<HashSet<String>>>,
    /// Sessions for `other` targets (such as `<link rel="prerender">`
    /// NoStatePrefetch) mapped to their target IDs. They do not answer
    /// `Network.enable`, so every request they attempt through `Fetch.enable`
    /// is failed closed, and they are closed before releasing the guard.
    blocked_other_sessions: Arc<Mutex<HashMap<String, String>>>,
    guard_scripts: Arc<Mutex<Vec<(String, String)>>>,
    release_token: String,
    binding_events: Arc<AtomicUsize>,
    local: bool,
    deadline: Instant,
    blocked: Arc<Mutex<Option<String>>>,
    spaces: Arc<Mutex<AddressSpaces>>,
    /// The address the browser connected to for a response, keyed the same way,
    /// so a missing address-space report still has evidence.
    remotes: Arc<Mutex<HashMap<(String, String), String>>>,
    /// Port of the loopback egress proxy the join tab uses. A connection to
    /// exactly `127.0.0.1:<port>` already passed the pinned address check
    /// before its socket opened.
    proxy_port: Arc<Mutex<Option<u16>>>,
    /// Browser context the join tab lives in, recorded before the tab exists so
    /// a browser-level auto-attach session for it is recognized as the join tab.
    main_context: Arc<Mutex<Option<String>>>,
    /// Target id of the join tab, claimed once by the first attach in that
    /// context.
    main_target: Arc<Mutex<Option<String>>>,
    recorded: Arc<tokio::sync::Notify>,
    code: Arc<Mutex<Option<String>>>,
    phase: Arc<Mutex<GuardPhase>>,
    /// Serializes installing join controls, removing them, and teardown, so no
    /// setup can resume a target after teardown begins.
    controls: Arc<tokio::sync::Mutex<()>>,
}

/// Where a join is in its lifecycle. Targets may only join while `Active`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GuardPhase {
    Active,
    TearingDown,
    Released,
}

/// What happened to a target that attached while a join was tracked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AdoptOutcome {
    /// The join is running and now covers this target.
    Active,
    /// The join is being torn down; the target must stay paused.
    TearingDown,
    /// The join finished; the target is an ordinary one.
    Released,
}

impl JoinGuard {
    /// Builds a guard for tests in sibling modules.
    #[cfg(test)]
    pub fn for_test(session_id: &str) -> Self {
        Self::new(session_id, false, Instant::now() + Duration::from_secs(30))
    }

    #[cfg(test)]
    fn new(session_id: &str, local: bool, deadline: Instant) -> Self {
        let guard = Self::pending(local, deadline);
        guard
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string());
        guard
    }

    /// A guard that tracks no session yet, for a join whose tab does not exist
    /// until the egress proxy is running.
    fn pending(local: bool, deadline: Instant) -> Self {
        Self {
            sessions: Arc::default(),
            blocked_other_sessions: Arc::default(),
            guard_scripts: Arc::default(),
            release_token: generate_release_token(),
            binding_events: Arc::new(AtomicUsize::new(0)),
            local,
            deadline,
            blocked: Arc::default(),
            spaces: Arc::default(),
            remotes: Arc::default(),
            proxy_port: Arc::default(),
            main_context: Arc::default(),
            main_target: Arc::default(),
            recorded: Arc::default(),
            code: Arc::default(),
            phase: Arc::new(Mutex::new(GuardPhase::Active)),
            controls: Arc::default(),
        }
    }

    pub(super) fn phase(&self) -> GuardPhase {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Marks the join as tearing down. It holds the controls gate, so when it
    /// returns no in-flight setup can still be installing or resuming a target.
    pub(super) async fn begin_teardown(&self) {
        let _gate = self.controls.clone().lock_owned().await;
        let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        if *phase == GuardPhase::Active {
            *phase = GuardPhase::TearingDown;
        }
    }

    pub(super) fn is_tearing_down(&self) -> bool {
        self.phase() == GuardPhase::TearingDown
    }

    /// Marks the join over, so no session installs join controls after this.
    pub(super) fn release(&self) {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) = GuardPhase::Released;
    }

    /// Returns the lock that installing and removing join controls share. Both
    /// sides hold it across their awaits, and teardown takes it too.
    pub(super) async fn controls_gate(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.controls.clone().lock_owned().await
    }

    pub(super) async fn install_session_guard(
        &self,
        client: &super::cdp::client::CdpClient,
        session_id: &str,
        worker_like: bool,
    ) -> Result<(), String> {
        let block_ws = client
            .send_command(
                "Network.setBlockedURLs",
                Some(json!({ "urls": ["ws://*", "wss://*"] })),
                Some(session_id),
            )
            .await;
        if !worker_like {
            block_ws?;
            let _ = client
                .send_command(
                    "Network.setBypassServiceWorker",
                    Some(json!({ "bypass": true })),
                    Some(session_id),
                )
                .await;
            client
                .send_command(
                    "Runtime.addBinding",
                    Some(json!({ "name": POPPY_NET_BINDING })),
                    Some(session_id),
                )
                .await?;
            let script = poppy_join_guard_script(&self.release_token);
            let added = client
                .send_command(
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": script })),
                    Some(session_id),
                )
                .await?;
            if let Some(id) = added.get("identifier").and_then(Value::as_str) {
                self.guard_scripts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((session_id.to_string(), id.to_string()));
            }
        }
        Ok(())
    }

    /// Removes the join's per-session controls. The caller holds the controls
    /// gate. Returns every removal error so the caller can surface it; recorded
    /// script ids are kept when a removal fails.
    async fn remove_session_guards(
        &self,
        client: &super::cdp::client::CdpClient,
        release_constructors: bool,
    ) -> Vec<String> {
        let scripts = self
            .guard_scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut errors = Vec::new();
        for (sid, identifier) in &scripts {
            if let Err(error) = client
                .send_command(
                    "Page.removeScriptToEvaluateOnNewDocument",
                    Some(json!({ "identifier": identifier })),
                    Some(sid),
                )
                .await
            {
                note_guard_removal_error(&mut errors, sid, &error);
            }
        }
        let release_expr = if release_constructors {
            let token_json =
                serde_json::to_string(&self.release_token).unwrap_or_else(|_| "\"\"".to_string());
            Some(format!(
                "typeof globalThis.__agentBrowserPoppyRelease === 'function' && globalThis.__agentBrowserPoppyRelease({token_json})"
            ))
        } else {
            None
        };
        for sid in self.all_sessions() {
            if let Err(error) = client
                .send_command(
                    "Network.setBlockedURLs",
                    Some(json!({ "urls": [] })),
                    Some(&sid),
                )
                .await
            {
                note_guard_removal_error(&mut errors, &sid, &error);
            }
            let _ = client
                .send_command(
                    "Network.setBypassServiceWorker",
                    Some(json!({ "bypass": false })),
                    Some(&sid),
                )
                .await;
            if let Err(error) = client
                .send_command(
                    "Runtime.removeBinding",
                    Some(json!({ "name": POPPY_NET_BINDING })),
                    Some(&sid),
                )
                .await
            {
                note_guard_removal_error(&mut errors, &sid, &error);
            }
            if let Some(expr) = release_expr.as_deref() {
                let _ = client
                    .send_command(
                        "Runtime.evaluate",
                        Some(json!({ "expression": expr })),
                        Some(&sid),
                    )
                    .await;
            }
        }
        if errors.is_empty() {
            self.guard_scripts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        errors
    }

    fn all_sessions(&self) -> HashSet<String> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn redact(&self, message: String) -> String {
        match self
            .code
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
        {
            Some(code) => message.replace(code, "[redacted]"),
            None => message,
        }
    }

    fn record_address_space(&self, session_id: &str, params: &Value) {
        let Some(network_id) = params.get("requestId").and_then(Value::as_str) else {
            return;
        };
        let status = params
            .get("statusCode")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let space = params
            .get("resourceIPAddressSpace")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let admitted = match crate::poppy::check_address_space(space, self.local) {
            Ok(()) => true,
            Err(e) => {
                self.block(e.message);
                false
            }
        };
        self.spaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((session_id.to_string(), network_id.to_string()))
            .or_default()
            .push((status, admitted));
        self.recorded.notify_waiters();
    }

    /// Records the browser context the join tab will be created in, before the
    /// tab exists, so its first attach is recognized even when it arrives
    /// before the join attaches its own canonical session.
    pub(super) fn set_main_context(&self, context_id: &str) {
        *self.main_context.lock().unwrap_or_else(|e| e.into_inner()) = Some(context_id.to_string());
    }

    pub(super) fn main_context_id(&self) -> Option<String> {
        self.main_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn is_main_target(&self, target_id: &str) -> bool {
        !target_id.is_empty()
            && self
                .main_target
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_deref()
                == Some(target_id)
    }

    /// Claims the join tab for `target_id` if no attach claimed it yet, and
    /// reports whether `target_id` is the join tab either way. The claim is
    /// atomic, so two attaches cannot both believe they are the join tab.
    pub(super) fn claim_main_target(&self, target_id: &str) -> bool {
        if target_id.is_empty() {
            return false;
        }
        let mut claimed = self.main_target.lock().unwrap_or_else(|e| e.into_inner());
        match claimed.as_deref() {
            Some(existing) => existing == target_id,
            None => {
                *claimed = Some(target_id.to_string());
                true
            }
        }
    }

    pub(super) fn set_proxy_port(&self, port: u16) {
        *self.proxy_port.lock().unwrap_or_else(|e| e.into_inner()) = Some(port);
    }

    fn is_proxy_connection(&self, remote: &str, remote_port: Option<u64>) -> bool {
        let Some(port) = *self.proxy_port.lock().unwrap_or_else(|e| e.into_inner()) else {
            return false;
        };
        let host = remote.trim_start_matches('[').trim_end_matches(']');
        host == "127.0.0.1" && remote_port == Some(u64::from(port))
    }

    /// Records the address the browser connected to for one response. A
    /// connection to the join's own egress proxy is marked as validated, since
    /// the proxy checked its destination before the socket opened.
    fn record_remote_address(&self, session_id: &str, params: &Value) {
        let Some(network_id) = params.get("requestId").and_then(Value::as_str) else {
            return;
        };
        let Some(response) = params.get("response") else {
            return;
        };
        let Some(remote) = response.get("remoteIPAddress").and_then(Value::as_str) else {
            return;
        };
        let remote_port = response.get("remotePort").and_then(Value::as_u64);
        let recorded = if self.is_proxy_connection(remote, remote_port) {
            PROXIED_ADDRESS.to_string()
        } else {
            remote.to_string()
        };
        self.remotes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((session_id.to_string(), network_id.to_string()))
            .or_insert(recorded);
    }

    /// The refusal for a response whose address the join must not reach, from
    /// the address the browser reported connecting to.
    fn refused_remote(&self, session_id: &str, network_id: &str) -> Option<String> {
        let remotes = self.remotes.lock().unwrap_or_else(|e| e.into_inner());
        let remote = remotes.get(&(session_id.to_string(), network_id.to_string()))?;
        if remote == PROXIED_ADDRESS {
            return None;
        }
        crate::poppy::connected_address_refused(remote, self.local).map(|ip| {
            format!("The browser connected to the non-public address {ip} during the join")
        })
    }

    fn response_verdict(&self, session_id: &str, network_id: &str, status: i64) -> Option<bool> {
        let spaces = self.spaces.lock().unwrap_or_else(|e| e.into_inner());
        let hops = spaces.get(&(session_id.to_string(), network_id.to_string()))?;
        if hops.iter().any(|(_, admitted)| !admitted) {
            return Some(false);
        }
        hops.iter().any(|(s, _)| *s == status).then_some(true)
    }

    pub(super) async fn admits_response(
        &self,
        session_id: &str,
        network_id: &str,
        status: Option<i64>,
    ) -> bool {
        let Some(status) = status.filter(|_| !self.local) else {
            return true;
        };
        let wait_until = self.deadline.min(Instant::now() + RESPONSE_WAIT);
        loop {
            let recorded = self.recorded.notified();
            tokio::pin!(recorded);
            recorded.as_mut().enable();
            if let Some(verdict) = self.response_verdict(session_id, network_id, status) {
                return verdict;
            }
            if timeout_at(wait_until, recorded).await.is_err() {
                if let Some(verdict) = self.response_verdict(session_id, network_id, status) {
                    return verdict;
                }
                // No address-space report arrived. A proxy reports `Unknown`
                // explicitly, and a cache or data URL has no network hop, but a
                // response the browser connected to a non-public address for is
                // refused on that evidence instead of being delivered.
                if let Some(message) = self.refused_remote(session_id, network_id) {
                    self.block(message);
                    return false;
                }
                return true;
            }
        }
    }

    pub(super) fn guards(&self, session_id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(session_id)
    }

    pub(super) fn mark_blocked_other_session(&self, session_id: &str, target_id: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        self.blocked_other_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string(), target_id.to_string());
    }

    pub(super) fn is_blocked_other_session(&self, session_id: &str) -> bool {
        self.blocked_other_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(session_id)
    }

    fn blocked_other_target_ids(&self) -> Vec<String> {
        self.blocked_other_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|id| !id.is_empty())
            .cloned()
            .collect()
    }

    /// Records a session the browser attached while the join runs. The phase is
    /// read and the session recorded under one lock, so teardown either sees the
    /// session or receives `TearingDown`.
    pub(super) fn adopt(&self, session_id: &str) -> AdoptOutcome {
        let phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        match *phase {
            GuardPhase::Active => {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(session_id.to_string());
                AdoptOutcome::Active
            }
            GuardPhase::TearingDown => AdoptOutcome::TearingDown,
            GuardPhase::Released => AdoptOutcome::Released,
        }
    }

    /// Whether the tab may request `url`; a refusal is recorded for the join.
    pub(super) async fn admits(&self, url: &str) -> bool {
        match crate::poppy::check_request(url, self.local, self.deadline).await {
            Ok(()) => true,
            Err(e) => {
                self.block(e.message);
                false
            }
        }
    }

    pub(super) fn block(&self, message: String) {
        let mut blocked = self.blocked.lock().unwrap_or_else(|e| e.into_inner());
        if blocked.is_none() {
            *blocked = Some(message);
        }
    }

    pub(super) fn blocked(&self) -> Option<String> {
        self.blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    async fn check_socket_attempt(&self, api: &str, url: &str, filter: Option<&DomainFilter>) {
        let check = if api == "WebSocket" {
            crate::poppy::check_websocket_request(url, self.local, self.deadline).await
        } else {
            crate::poppy::check_request(url, self.local, self.deadline).await
        };
        if let Err(e) = check {
            self.block(e.message);
            return;
        }
        if let Some(filter) = filter {
            if let Err(message) = filter.check_url(url) {
                self.block(message);
            }
        }
    }

    /// Fails the join if a request was refused, a blocked socket/transport
    /// attempt violated the rules, or a response came from a refused address,
    /// so the join stops before its next step.
    async fn checkpoint(
        &self,
        events: &mut tokio::sync::mpsc::Receiver<super::cdp::types::CdpEvent>,
        filter: Option<&DomainFilter>,
    ) -> Result<(), String> {
        if let Some(message) = self.blocked() {
            return Err(fail("request_blocked", message));
        }
        for _ in 0..GUARD_EVENT_CAPACITY {
            if self.blocked().is_some() || Instant::now() >= self.deadline {
                break;
            }
            let Ok(event) = events.try_recv() else {
                break;
            };
            if !event.session_id.as_deref().is_some_and(|s| self.guards(s)) {
                continue;
            }
            match event.method.as_str() {
                "Network.responseReceived" => {
                    let response = event.params.get("response");
                    let url = response
                        .and_then(|r| r.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let remote = response
                        .and_then(|r| r.get("remoteIPAddress"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    self.record_remote_address(
                        event.session_id.as_deref().unwrap_or_default(),
                        &event.params,
                    );
                    if let Err(e) = crate::poppy::check_connected_address(url, remote) {
                        self.block(e.message);
                        break;
                    }
                }
                "Runtime.bindingCalled" => {
                    if event.params.get("name").and_then(Value::as_str) != Some(POPPY_NET_BINDING) {
                        continue;
                    }
                    let count = self.binding_events.fetch_add(1, Ordering::Relaxed) + 1;
                    if count > MAX_BINDING_EVENTS {
                        self.block(
                            "The join page exceeded the network guard event limit".to_string(),
                        );
                        break;
                    }
                    let Some(payload) = event.params.get("payload").and_then(Value::as_str) else {
                        self.block("The join page sent an invalid network guard event".to_string());
                        break;
                    };
                    if payload.len() > MAX_BINDING_PAYLOAD_BYTES {
                        self.block(
                            "The join page sent an oversized network guard event".to_string(),
                        );
                        break;
                    }
                    let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                        self.block("The join page sent an invalid network guard event".to_string());
                        break;
                    };
                    let api = parsed
                        .get("api")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let url = parsed
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    self.check_socket_attempt(api, url, filter).await;
                }
                "Network.webSocketCreated" => {
                    let url = event
                        .params
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    self.check_socket_attempt("WebSocket", url, filter).await;
                }
                _ => {}
            }
        }
        match self.blocked() {
            Some(message) => Err(fail("request_blocked", message)),
            None => Ok(()),
        }
    }
}

fn same_resource(a: &str, b: &str) -> bool {
    match (Url::parse(a), Url::parse(b)) {
        (Ok(mut a), Ok(mut b)) => {
            a.set_fragment(None);
            b.set_fragment(None);
            a == b
        }
        _ => false,
    }
}

fn check_domain(filter: &Option<DomainFilter>, url: &str) -> Result<(), crate::poppy::JoinError> {
    match filter {
        Some(filter) => filter
            .check_url(url)
            .map_err(|message| crate::poppy::JoinError {
                code: "domain_not_allowed",
                message,
            }),
        None => Ok(()),
    }
}

/// Reads the Company's `poppy.json`. The session's domain allowlist is checked
/// on the discovery URL and on every redirect hop before it is requested, and
/// on the endpoint the document names before the browser navigates to it.
async fn discover(
    cmd: &Value,
    state: &DaemonState,
    deadline: Instant,
) -> Result<crate::poppy::Discovery, String> {
    let url = cmd
        .get("url")
        .and_then(Value::as_str)
        .ok_or("Missing 'url' parameter")?;
    let trust = match cmd.get("tls") {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|e| format!("Invalid TLS options: {e}"))?,
        None => crate::tls::TrustOptions::default(),
    };
    let to_error = |e: crate::poppy::JoinError| fail(e.code, e.message);
    let filter = state.domain_filter.read().await.clone();
    let target = crate::poppy::target(url).map_err(to_error)?;
    let discovery = crate::poppy::fetch(target, deadline, &trust, |hop| {
        check_domain(&filter, hop.as_str())
    })
    .await
    .map_err(to_error)?;
    check_domain(&filter, &discovery.endpoint).map_err(to_error)?;
    Ok(discovery)
}

/// Records a guard removal error unless the session was already gone; a
/// detached session's controls went with it.
fn note_guard_removal_error(errors: &mut Vec<String>, session_id: &str, error: &str) {
    if !super::cdp::client::is_session_detached_error(error) {
        errors.push(format!("{session_id}: {error}"));
    }
}

/// Ends a failed join. The browser is killed and reaped first, and the guard is
/// released and cleared only once that is confirmed. If the kill cannot be
/// confirmed, the guard stays in `TearingDown` so nothing can run unguarded.
async fn finish_failed_join_cleanup(
    state: &mut DaemonState,
    guard: &JoinGuard,
    closed: Result<(), String>,
    result: Result<Value, String>,
) -> Result<Value, String> {
    match closed {
        Ok(()) => {
            let mut slot = state.poppy_guard.write().await;
            guard.release();
            *slot = None;
            drop(slot);
            result
                .map_err(|err| format!("{err}; closed the browser because a join page did not unload"))
        }
        Err(kill_error) => result.map_err(|err| {
            format!(
                "{err}; could not confirm the browser was closed, so the join guard stays in place: {kill_error}"
            )
        }),
    }
}

/// Removes the join's network controls under the controls gate and re-syncs each
/// session's ordinary interception, returning what it could not withdraw.
async fn withdraw_join_controls(state: &DaemonState, guard: &JoinGuard) -> Result<(), String> {
    let client = match state.browser.as_ref() {
        Some(mgr) => mgr.client.clone(),
        None => return Err("Browser not launched".to_string()),
    };
    let withdrawn = timeout(JOIN_CONTROLS_TIMEOUT, async {
        let _gate = guard.controls_gate().await;
        let mut errors = guard.remove_session_guards(&client, true).await;
        for sid in guard.all_sessions() {
            if let Err(error) = super::actions::sync_fetch_interception(state, &sid).await {
                errors.push(format!("Fetch interception on {sid}: {error}"));
            }
        }
        errors
    })
    .await;
    match withdrawn {
        Ok(errors) if errors.is_empty() => Ok(()),
        Ok(errors) => Err(errors.join("; ")),
        Err(_) => Err(format!(
            "timed out after {JOIN_CONTROLS_TIMEOUT:?} removing the join's network controls"
        )),
    }
}

/// Discovery, then steps 1 to 3 of the browser join, with the authorizer between them.
pub(super) async fn handle_join(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let field = |name: &str| {
        cmd.get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("Missing '{}' parameter", name))
    };
    let authorizer = field("authorizer")?;
    let cwd = cmd.get("cwd").and_then(Value::as_str);
    let timeout_ms = state.timeout_ms(cmd);

    state
        .refuse_auto_connect()
        .map_err(|e| fail("auto_connect_refused", e))?;
    state
        .require_owned_browser()
        .map_err(|e| fail("browser_not_owned", e))?;
    // A join depends on certificate verification and on every connection going
    // through its pinned egress proxy, so settings that defeat either are
    // refused before discovery starts.
    let tls_ignored = state.ignore_https_errors()
        || cmd
            .get("tls")
            .and_then(|value| value.get("ignore_https_errors"))
            .and_then(Value::as_bool)
            == Some(true);
    if tls_ignored {
        return Err(fail(
            "join_failed",
            "poppy join cannot run with --ignore-https-errors because TLS certificate verification is required",
        ));
    }
    if state.has_configured_proxy() || state.proxy_credentials.read().await.is_some() {
        return Err(fail(
            "join_failed",
            "poppy join cannot enforce pinned address checks through an external --proxy",
        ));
    }
    if let Some(switch) = state.raw_launch_bypass() {
        return Err(fail(
            "join_failed",
            format!(
                "poppy join cannot run with the raw launch switch {switch} because it defeats TLS verification or the pinned address checks"
            ),
        ));
    }
    // One deadline covers discovery, navigation, the authorizer and the submit.
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let discovery = discover(cmd, state, deadline).await?;

    super::actions::ensure_browser_auto_attach(state)
        .await
        .map_err(|e| fail("join_failed", e))?;
    // Chrome reaches every address of this join through a loopback proxy that
    // validates it before the socket opens, so a rebinding name cannot be
    // checked against one address and connected to another.
    let guard = JoinGuard::pending(discovery.local, deadline);
    let mut proxy = super::poppy_proxy::PoppyProxy::start(
        discovery.local,
        state.domain_filter.clone(),
        guard.clone(),
        deadline,
    )
    .await
    .map_err(|e| fail("join_failed", e))?;
    guard.set_proxy_port(proxy.port());
    let proxy_origin = proxy.origin();
    state
        .poppy_proxy_auth
        .write()
        .await
        .insert(proxy_origin.clone(), proxy.credentials());
    // The join runs in its own browser context so nothing else in the session
    // is routed through the validating proxy or the join's guard.
    let previous_blank_target = {
        let pages = state
            .browser
            .as_ref()
            .map(|mgr| mgr.pages_list())
            .unwrap_or_default();
        match pages.as_slice() {
            [page] if page.url == "about:blank" => Some(page.target_id.clone()),
            _ => None,
        }
    };
    // Registered before the tab exists, so a browser-level auto-attach session
    // for the join tab sees the guard and installs no duplicate controls.
    *state.poppy_guard.write().await = Some(guard.clone());
    let prepared = match prepare_join_tab(state, &proxy, &guard, deadline).await {
        Ok(prepared) => prepared,
        Err((context_id, message)) => {
            return abandon_join_setup(
                state,
                &mut proxy,
                &proxy_origin,
                &guard,
                context_id.as_deref(),
                message,
            )
            .await;
        }
    };
    let session_id = prepared.session_id.clone();
    let _ = guard.adopt(&session_id);
    let client = state
        .browser
        .as_ref()
        .ok_or("Browser not launched")?
        .client
        .clone();
    let mut infos = client.subscribe_methods_bounded(
        &[
            "Network.responseReceivedExtraInfo",
            "Network.responseReceived",
            "Runtime.bindingCalled",
        ],
        GUARD_EVENT_CAPACITY,
    );
    let mut events = client.subscribe_methods_bounded(
        &[
            "Network.responseReceived",
            "Runtime.bindingCalled",
            "Network.webSocketCreated",
        ],
        GUARD_EVENT_CAPACITY,
    );
    let filter = state.domain_filter.read().await.clone();
    let recorder = {
        let guard = guard.clone();
        tokio::spawn(async move {
            let mut binding_seen = 0usize;
            while let Some(event) = infos.recv().await {
                let Some(sid) = event.session_id.clone().filter(|s| guard.guards(s)) else {
                    continue;
                };
                match event.method.as_str() {
                    "Network.responseReceivedExtraInfo" => {
                        guard.record_address_space(&sid, &event.params);
                    }
                    "Network.responseReceived" => {
                        // Kept in the background so a missing address-space
                        // report still has the connected address, even when the
                        // checkpoint loop has not run yet.
                        guard.record_remote_address(&sid, &event.params);
                    }
                    "Runtime.bindingCalled" => {
                        if guard.blocked().is_some()
                            || event.params.get("name").and_then(Value::as_str)
                                != Some(POPPY_NET_BINDING)
                        {
                            continue;
                        }
                        binding_seen += 1;
                        if binding_seen > MAX_BINDING_EVENTS {
                            guard.block(
                                "The join page exceeded the network guard event limit".to_string(),
                            );
                            continue;
                        }
                        if event
                            .params
                            .get("payload")
                            .and_then(Value::as_str)
                            .is_some_and(|p| p.len() > MAX_BINDING_PAYLOAD_BYTES)
                        {
                            guard.block(
                                "The join page sent an oversized network guard event".to_string(),
                            );
                        }
                    }
                    _ => {}
                }
            }
        })
    };
    *state.poppy_guard.write().await = Some(guard.clone());
    let setup_result = match super::actions::sync_fetch_interception(state, &session_id).await {
        Err(e) => Err(fail("join_failed", e)),
        Ok(()) => guard
            .install_session_guard(&client, &session_id, false)
            .await
            .map_err(|e| fail("join_failed", e)),
    };
    let result = match setup_result {
        Err(e) => Err(e),
        Ok(()) => {
            let join = run_join(
                state,
                &guard,
                &mut events,
                filter.as_ref(),
                &discovery.endpoint,
                &authorizer,
                &discovery.origin,
                cwd,
                deadline,
            );
            timeout_at(deadline, join).await.unwrap_or_else(|_| {
                Err(fail(
                    "join_failed",
                    format!(
                        "Timed out after {}ms waiting for the join to finish",
                        timeout_ms
                    ),
                ))
            })
        }
    };
    drop(events);
    let result = match guard.blocked() {
        Some(message) => Err(fail("request_blocked", message)),
        None => result,
    };
    let result = result.map_err(|e| guard.redact(e));
    let join_succeeded = result.is_ok();
    let result = if join_succeeded {
        // Hold the controls gate while closing any join-time `other` targets so
        // no new `other` target can register mid-finalization and every known
        // `other` target is confirmed closed before `guard.release()`.
        let finalize_failure = {
            let _gate = guard.controls_gate().await;
            let other_targets = guard.blocked_other_target_ids();
            let mut close_error: Option<String> = None;
            for target_id in other_targets {
                let closed = timeout_at(
                    Instant::now() + Duration::from_secs(2),
                    client.send_command(
                        "Target.closeTarget",
                        Some(json!({ "targetId": target_id })),
                        None,
                    ),
                )
                .await;
                let confirmed = matches!(
                    &closed,
                    Ok(Ok(val)) if val.get("success").and_then(Value::as_bool) != Some(false)
                );
                if !confirmed {
                    close_error = Some(format!(
                        "Failed to confirm closure of background target {target_id} before releasing the join guard"
                    ));
                    break;
                }
            }
            if let Some(message) = guard.blocked() {
                Some(fail("request_blocked", message))
            } else if let Some(err) = close_error {
                Some(fail("join_failed", err))
            } else {
                // Release while still holding the controls gate so any waiting
                // setup observes `Released` instead of installing join controls.
                guard.release();
                None
            }
        };
        if let Some(failure) = finalize_failure {
            let err = Err(guard.redact(failure));
            stop_join_proxy(state, &mut proxy, &proxy_origin).await;
            guard.begin_teardown().await;
            let closed = super::actions::close_browser_after_failed_join(state).await;
            finish_failed_join_cleanup(state, &guard, closed, err).await
        } else {
            // The browser keeps using the proxy, so it stays authenticating and
            // filtered, but it no longer validates addresses.
            proxy.switch_to_post_join(discovery.local).await;
            state.poppy_proxies.push(proxy);
            *state.poppy_guard.write().await = None;
            if let Err(error) = withdraw_join_controls(state, &guard).await {
                eprintln!(
                    "Joined the browser but could not remove the join's network controls: {error}"
                );
            }
            // The session's own blank tab is not part of the join, so it is
            // closed once the join tab is the landing page.
            if let Some(target_id) = previous_blank_target {
                let closed = client
                    .send_command(
                        "Target.closeTarget",
                        Some(json!({ "targetId": target_id.clone() })),
                        None,
                    )
                    .await;
                if closed.is_ok() {
                    if let Some(mgr) = state.browser.as_mut() {
                        mgr.remove_page_by_target_id(&target_id);
                    }
                }
            }
            result
        }
    } else {
        // A failure after the guard was installed can leave a page or popup that
        // ran without it, so the only safe end is a confirmed browser kill: the
        // whole process tree dies before the guard is cleared.
        stop_join_proxy(state, &mut proxy, &proxy_origin).await;
        guard.begin_teardown().await;
        let closed = super::actions::close_browser_after_failed_join(state).await;
        finish_failed_join_cleanup(state, &guard, closed, result).await
    };
    recorder.abort();
    result
}

/// Stops a join's egress proxy and forgets its credentials, so the browser can
/// no longer reach anything through it.
async fn stop_join_proxy(
    state: &DaemonState,
    proxy: &mut super::poppy_proxy::PoppyProxy,
    proxy_origin: &str,
) {
    proxy.stop();
    state.poppy_proxy_auth.write().await.remove(proxy_origin);
}

/// Undoes a join setup that failed before its guard was installed: the proxy
/// stops, its credentials go away, and the isolated context is disposed, so the
/// session's browser is left untouched.
async fn abandon_join_setup(
    state: &mut DaemonState,
    proxy: &mut super::poppy_proxy::PoppyProxy,
    proxy_origin: &str,
    guard: &JoinGuard,
    context_id: Option<&str>,
    message: String,
) -> Result<Value, String> {
    stop_join_proxy(state, proxy, proxy_origin).await;
    guard.begin_teardown().await;
    *state.poppy_guard.write().await = None;
    let disposed = match context_id {
        Some(context_id) => match state.browser.as_ref().map(|mgr| mgr.client.clone()) {
            Some(client) => timeout(
                Duration::from_secs(2),
                client.send_command(
                    "Target.disposeBrowserContext",
                    Some(json!({ "browserContextId": context_id })),
                    None,
                ),
            )
            .await
            .map(|result| result.is_ok())
            .unwrap_or(false),
            None => false,
        },
        // A context that timed out while being created may still exist.
        None => false,
    };
    if !disposed {
        // A context that may still exist could hold a page the join cannot
        // control, so the browser is killed instead of being left behind.
        return match super::actions::close_browser_after_failed_join(state).await {
            Ok(()) => Err(fail(
                "join_failed",
                format!(
                    "{message}; closed the browser because the join's browser context could not be disposed"
                ),
            )),
            Err(kill_error) => Err(fail(
                "join_failed",
                format!("{message}; could not confirm the browser was closed: {kill_error}"),
            )),
        };
    }
    Err(fail("join_failed", message))
}

/// The browser context and tab a join runs in.
struct PreparedJoin {
    #[allow(dead_code)]
    context_id: String,
    session_id: String,
}

/// Creates the isolated context whose connections use `proxy`, then the join
/// tab inside it, and returns the tab's session once it is ready. Every step is
/// bounded by the join deadline, so a browser that stops answering cannot hold
/// the join open past it.
async fn prepare_join_tab(
    state: &mut DaemonState,
    proxy: &super::poppy_proxy::PoppyProxy,
    guard: &JoinGuard,
    deadline: Instant,
) -> Result<PreparedJoin, (Option<String>, String)> {
    let context_id = match timeout_at(deadline, create_join_context(state, proxy)).await {
        Ok(Ok(context_id)) => context_id,
        Ok(Err(message)) => return Err((None, message)),
        Err(_) => {
            return Err((
                None,
                "Creating the join's browser context timed out".to_string(),
            ))
        }
    };
    guard.set_main_context(&context_id);
    let session_id = match timeout_at(deadline, create_join_tab(state, &context_id)).await {
        Ok(Ok(session_id)) => session_id,
        Ok(Err(message)) => return Err((Some(context_id), message)),
        Err(_) => {
            return Err((
                Some(context_id),
                "Creating the join tab timed out".to_string(),
            ))
        }
    };
    let setup = timeout_at(
        deadline,
        super::actions::apply_session_setup(state, &session_id),
    )
    .await;
    match setup {
        Ok(Ok(())) => {}
        Ok(Err(message)) => return Err((Some(context_id), message)),
        Err(_) => {
            return Err((
                Some(context_id),
                "Applying the session setup to the join tab timed out".to_string(),
            ))
        }
    }
    let client = match state.browser.as_ref() {
        Some(mgr) => mgr.client.clone(),
        None => return Err((Some(context_id), "Browser not launched".to_string())),
    };
    let preloading = timeout_at(
        deadline,
        require_preloading_disabled(&client, &session_id, deadline),
    )
    .await;
    match preloading {
        Ok(Ok(())) => {}
        Ok(Err(message)) => return Err((Some(context_id), message)),
        Err(_) => {
            return Err((
                Some(context_id),
                "Checking the join tab's preloading state timed out".to_string(),
            ))
        }
    }
    Ok(PreparedJoin {
        context_id,
        session_id,
    })
}

/// Creates the isolated browser context whose connections go through `proxy`.
async fn create_join_context(
    state: &DaemonState,
    proxy: &super::poppy_proxy::PoppyProxy,
) -> Result<String, String> {
    let client = &state.browser.as_ref().ok_or("Browser not launched")?.client;
    let created = client
        .send_command(
            "Target.createBrowserContext",
            Some(json!({
                "proxyServer": proxy.origin(),
                "proxyBypassList": "<-loopback>",
            })),
            None,
        )
        .await?;
    created
        .get("browserContextId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "Failed to create the join's browser context".to_string())
}

/// Creates the join tab in `context_id` and makes it the active tab.
async fn create_join_tab(state: &mut DaemonState, context_id: &str) -> Result<String, String> {
    let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
    let created: super::cdp::types::CreateTargetResult = mgr
        .client
        .send_command_typed(
            "Target.createTarget",
            &json!({ "url": "about:blank", "browserContextId": context_id }),
            None,
        )
        .await?;
    let attach: super::cdp::types::AttachToTargetResult = mgr
        .client
        .send_command_typed(
            "Target.attachToTarget",
            &super::cdp::types::AttachToTargetParams {
                target_id: created.target_id.clone(),
                flatten: true,
            },
            None,
        )
        .await?;
    // Browser-level auto-attach may have paused the new tab, and a paused
    // renderer cannot answer the domain commands below, so the join's own
    // session resumes it first.
    mgr.resume_if_waiting_pub(&attach.session_id).await?;
    mgr.prepare_domains_pub(&attach.session_id).await?;
    let tab_id = mgr.assign_tab_id();
    mgr.add_page(super::browser::PageInfo {
        tab_id,
        label: None,
        target_id: created.target_id,
        session_id: attach.session_id.clone(),
        url: "about:blank".to_string(),
        title: String::new(),
        target_type: "page".to_string(),
    });
    Ok(attach.session_id)
}

#[allow(clippy::too_many_arguments)]
async fn run_join(
    state: &mut DaemonState,
    guard: &JoinGuard,
    events: &mut tokio::sync::mpsc::Receiver<super::cdp::types::CdpEvent>,
    filter: Option<&DomainFilter>,
    endpoint: &str,
    authorizer: &str,
    origin: &str,
    cwd: Option<&str>,
    deadline: Instant,
) -> Result<Value, String> {
    let navigated = super::actions::handle_navigate(&json!({ "url": endpoint }), state).await;
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let page = mgr.evaluate(READ_CODE, None).await;
    *guard.code.lock().unwrap_or_else(|e| e.into_inner()) = page
        .as_ref()
        .ok()
        .and_then(|p| p.get("code"))
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    guard.checkpoint(events, filter).await?;
    navigated.map_err(|e| fail("join_failed", e))?;
    let page = page.map_err(|e| fail("join_failed", e))?;
    let href = page.get("href").and_then(Value::as_str).unwrap_or_default();
    // The code is read only from the endpoint the Company published.
    if !same_resource(href, endpoint) {
        return Err(fail(
            "join_failed",
            "The browser session page is not the endpoint the Company published",
        ));
    }
    let code = page
        .get("code")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_string)
        .ok_or_else(|| fail("join_failed", "The browser session page has no code form"))?;
    guard.checkpoint(events, filter).await?;

    let input = json!({
        "code": code,
        "authorize_url": format!("{}/authorize", endpoint.trim_end_matches('/')),
        "origin": origin,
        "poppy_version": "1.0",
    });
    let signed_in = run_authorizer(authorizer, cwd, &input, &code, deadline).await?;
    guard.checkpoint(events, filter).await?;

    // Subscribe before submitting so the navigation cannot be missed.
    let session_id = mgr.active_session_id()?.to_string();
    let mut nav_events = mgr.client.subscribe();
    let submitted = mgr
        .evaluate(SUBMIT, None)
        .await
        .map_err(|e| fail("join_failed", e))?;
    if submitted != json!(true) {
        return Err(fail(
            "join_failed",
            "The page no longer shows the join form",
        ));
    }
    let wait = async {
        loop {
            match nav_events.recv().await {
                Ok(event)
                    if event.session_id.as_deref() == Some(session_id.as_str())
                        && event.method == "Page.frameNavigated"
                        && event.params.pointer("/frame/parentId").is_none() =>
                {
                    return Ok(event
                        .params
                        .pointer("/frame/url")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string());
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    return Err(fail("join_failed", "CDP event stream closed"))
                }
            }
        }
    };
    let url = timeout_at(deadline, wait)
        .await
        .map_err(|_| fail("join_failed", "Timed out waiting for the join to finish"))??;
    guard.checkpoint(events, filter).await?;
    // A Company's error page stays on the endpoint; success leaves it.
    if same_resource(&url, endpoint) {
        return Err(fail(
            "join_failed",
            "The Company did not accept the browser session form",
        ));
    }
    // A target that fails to load commits a browser error page, not a site page.
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(fail(
            "join_failed",
            "The page the join redirected to did not load",
        ));
    }
    // A redirect the domain filter blocked commits a synthetic error page.
    if let Some(filter) = state.domain_filter.read().await.as_ref() {
        if filter.check_url(&url).is_err() {
            return Err(fail(
                "join_failed",
                "The join redirected to a host outside the allowed domains",
            ));
        }
    }
    let url = url.replace(&code, "[redacted]");
    state.ref_map.invalidate_page(&session_id);
    Ok(json!({ "experimental": true, "joined": true, "signed_in": signed_in, "url": url }))
}

fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", command]);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command]);
        cmd
    }
}

/// Runs the authorizer with `input` as one JSON line on stdin and returns
/// whether it signed the browser in.
async fn run_authorizer(
    command: &str,
    cwd: Option<&str>,
    input: &Value,
    code: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let failed = |message: String| fail("authorizer_failed", message);
    let mut cmd = shell_command(command);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| failed(format!("Could not start authorizer: {}", e)))?;
    let line = format!("{}\n", input);
    let mut stdin = child.stdin.take();
    let run = async move {
        if let Some(pipe) = stdin.as_mut() {
            // A broken pipe means the authorizer exited unread; its status explains why.
            let _ = pipe.write_all(line.as_bytes()).await;
        }
        drop(stdin);
        child.wait_with_output().await
    };
    let output = timeout_at(deadline, run)
        .await
        .map_err(|_| failed("Authorizer did not finish before the join timed out".to_string()))?
        .map_err(|e| failed(format!("Could not wait for authorizer: {}", e)))?;
    interpret_output(
        output.status.success(),
        &String::from_utf8_lossy(&output.stdout),
        code,
    )
}

/// `{"signed_in": bool}` with exit 0, or `{"error": "<code>"}` with a nonzero exit.
fn interpret_output(success: bool, stdout: &str, code: &str) -> Result<bool, String> {
    let parsed: Option<Value> = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| serde_json::from_str(line.trim()).ok());
    if !success {
        let error = parsed
            .as_ref()
            .and_then(|v| v.get("error"))
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty() && !e.contains(code));
        return Err(match error {
            Some(error) => fail(error, "The authorizer reported an error"),
            None => fail(
                "authorizer_failed",
                "The authorizer failed without an error code",
            ),
        });
    }
    parsed
        .as_ref()
        .and_then(|v| v.get("signed_in"))
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            fail(
                "authorizer_failed",
                "The authorizer exited 0 without a JSON line containing signed_in",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_ms(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    #[test]
    fn authorizer_output_is_interpreted() {
        assert_eq!(
            interpret_output(true, "{\"signed_in\":true}\n", "bc_1"),
            Ok(true)
        );
        assert_eq!(
            interpret_output(true, "noise\n{\"signed_in\":false}", "bc_1"),
            Ok(false)
        );
        assert_eq!(
            interpret_output(false, "{\"error\":\"insufficient_scope\"}", "bc_1").unwrap_err(),
            "poppy:insufficient_scope: The authorizer reported an error"
        );
    }

    #[test]
    fn malformed_authorizer_output_is_authorizer_failed() {
        for (success, stdout) in [
            (true, ""),
            (true, "{\"signed_in\":\"yes\"}"),
            (false, ""),
            (false, "not json"),
            (false, "{\"error\":\"\"}"),
            (false, "{\"error\":\"leak_bc_1\"}"),
        ] {
            let err = interpret_output(success, stdout, "bc_1").unwrap_err();
            assert!(
                err.starts_with("poppy:authorizer_failed: "),
                "{stdout}: {err}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_authorizer_gets_one_json_line_in_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker"), "").unwrap();
        let script = "read line; case \"$line\" in *bc_1*) [ -f marker ] && \
                      echo '{\"signed_in\":true}' || echo '{\"signed_in\":false}';; esac";
        let cwd = dir.path().to_str().unwrap();
        let input = json!({ "code": "bc_1" });
        assert_eq!(
            run_authorizer(script, Some(cwd), &input, "bc_1", in_ms(5_000)).await,
            Ok(true)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_slow_authorizer_is_stopped_at_the_timeout() {
        let started = std::time::Instant::now();
        let err = run_authorizer("sleep 5", None, &json!({}), "bc_1", in_ms(100))
            .await
            .unwrap_err();
        assert!(
            err.contains("did not finish before the join timed out"),
            "{err}"
        );
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn same_resource_ignores_fragments() {
        assert!(same_resource("http://h/a#x", "http://h/a"));
        assert!(!same_resource("http://h/", "http://h/a"));
    }

    #[tokio::test]
    async fn a_public_join_refuses_a_response_from_a_non_public_address() {
        let _hooks = crate::poppy::TEST_ADDRESS_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let guard = JoinGuard::new("s1", false, in_ms(5_000));
        guard.record_remote_address(
            "s1",
            &json!({ "requestId": "n1", "response": { "remoteIPAddress": "127.0.0.1" } }),
        );
        // No address-space report arrives, so the connected address decides.
        assert!(!guard.admits_response("s1", "n1", Some(200)).await);
        assert!(guard.blocked().is_some());

        let guard = JoinGuard::new("s2", false, in_ms(5_000));
        guard.record_remote_address(
            "s2",
            &json!({ "requestId": "n2", "response": { "remoteIPAddress": "93.184.216.34" } }),
        );
        assert!(guard.admits_response("s2", "n2", Some(200)).await);
        assert!(guard.blocked().is_none());

        // Another session's evidence never answers for this one.
        let guard = JoinGuard::new("s3", false, in_ms(5_000));
        guard.record_remote_address(
            "other",
            &json!({ "requestId": "n3", "response": { "remoteIPAddress": "127.0.0.1" } }),
        );
        assert!(guard.admits_response("s3", "n3", Some(200)).await);
    }

    #[tokio::test]
    async fn checkpoint_stops_at_first_block_and_bounds_binding_flood() {
        let _hooks = crate::poppy::TEST_ADDRESS_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let guard = JoinGuard::new("s1", false, in_ms(5_000));
        let (tx, mut rx) = tokio::sync::mpsc::channel(GUARD_EVENT_CAPACITY);
        for i in 0..GUARD_EVENT_CAPACITY {
            tx.try_send(super::super::cdp::types::CdpEvent {
                method: "Runtime.bindingCalled".to_string(),
                params: json!({
                    "name": POPPY_NET_BINDING,
                    "payload": json!({
                        "api": "WebSocket",
                        "url": format!("ws://127.0.0.1:{}/ws", 8000 + i),
                    })
                    .to_string(),
                }),
                session_id: Some("s1".to_string()),
            })
            .unwrap();
        }
        let err = guard.checkpoint(&mut rx, None).await.unwrap_err();
        assert!(err.starts_with("poppy:request_blocked: "), "{err}");
        assert_eq!(guard.binding_events.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn checkpoint_blocks_excessive_and_oversized_binding_events() {
        let guard = JoinGuard::new("s1", false, in_ms(5_000));
        let (tx, mut rx) = tokio::sync::mpsc::channel(GUARD_EVENT_CAPACITY);
        for _ in 0..=MAX_BINDING_EVENTS {
            tx.try_send(super::super::cdp::types::CdpEvent {
                method: "Runtime.bindingCalled".to_string(),
                params: json!({
                    "name": POPPY_NET_BINDING,
                    "payload": json!({
                        "api": "WebSocket",
                        "url": "wss://93.184.216.34/ws",
                    })
                    .to_string(),
                }),
                session_id: Some("s1".to_string()),
            })
            .unwrap();
        }
        let err = guard.checkpoint(&mut rx, None).await.unwrap_err();
        assert!(
            err.contains("exceeded the network guard event limit"),
            "{err}"
        );

        let guard = JoinGuard::new("s1", false, in_ms(5_000));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        tx.try_send(super::super::cdp::types::CdpEvent {
            method: "Runtime.bindingCalled".to_string(),
            params: json!({
                "name": POPPY_NET_BINDING,
                "payload": "x".repeat(MAX_BINDING_PAYLOAD_BYTES + 1),
            }),
            session_id: Some("s1".to_string()),
        })
        .unwrap();
        let err = guard.checkpoint(&mut rx, None).await.unwrap_err();
        assert!(err.contains("oversized network guard event"), "{err}");
    }

    /// Fake CDP endpoint that accepts one connection and answers every command.
    async fn spawn_idle_cdp_server() -> String {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let Ok(command) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let reply = json!({ "id": command["id"], "result": {} });
                if ws.send(Message::Text(reply.to_string())).await.is_err() {
                    return;
                }
            }
        });
        url
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_confirmed_kill_clears_the_guard_after_a_failed_join() {
        let url = spawn_idle_cdp_server().await;
        let client = super::super::cdp::client::CdpClient::connect(&url)
            .await
            .unwrap();
        let child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut state = DaemonState::new();
        state.browser = Some(
            super::super::browser::BrowserManager::for_test_with_process(
                client,
                url,
                super::super::browser::BrowserProcess::Chrome(
                    super::super::cdp::chrome::ChromeProcess::for_test(child),
                ),
            ),
        );
        let guard = JoinGuard::for_test("s1");
        *state.poppy_guard.write().await = Some(guard.clone());

        guard.begin_teardown().await;
        let closed = super::super::actions::close_browser_after_failed_join(&mut state).await;
        let err = finish_failed_join_cleanup(
            &mut state,
            &guard,
            closed,
            Err(fail("join_failed", "boom")),
        )
        .await
        .unwrap_err();

        assert!(
            !process_is_alive(pid),
            "the browser must be dead and reaped"
        );
        assert!(state.browser.is_none());
        assert!(
            state.poppy_guard.read().await.is_none(),
            "the guard clears once the kill is confirmed"
        );
        assert_eq!(guard.phase(), GuardPhase::Released);
        assert!(
            err.contains("closed the browser because a join page did not unload"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_unconfirmed_kill_keeps_the_guard_in_teardown() {
        let mut state = DaemonState::new();
        let guard = JoinGuard::for_test("s1");
        *state.poppy_guard.write().await = Some(guard.clone());
        guard.begin_teardown().await;

        let err = finish_failed_join_cleanup(
            &mut state,
            &guard,
            Err("the process would not die".to_string()),
            Err(fail("join_failed", "boom")),
        )
        .await
        .unwrap_err();

        assert_eq!(guard.phase(), GuardPhase::TearingDown);
        assert!(
            state.poppy_guard.read().await.is_some(),
            "the guard stays while the process is not confirmed dead"
        );
        assert!(err.contains("the process would not die"), "{err}");
    }

    #[tokio::test]
    async fn require_preloading_disabled_accepts_disabled_and_rejects_enabled() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        async fn spawn_preload_mock(event_params: Value) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let msg: Value = serde_json::from_str(&txt).unwrap();
                    let id = msg["id"].as_u64();
                    let method = msg["method"].as_str().unwrap_or("");
                    let sid = msg.get("sessionId").and_then(Value::as_str);
                    if method == "Preload.enable" {
                        let ev = json!({
                            "method": "Preload.preloadEnabledStateUpdated",
                            "params": event_params,
                            "sessionId": sid,
                        });
                        let _ = ws.send(Message::Text(ev.to_string().into())).await;
                    }
                    if let Some(id) = id {
                        let resp = json!({ "id": id, "result": {} });
                        let _ = ws.send(Message::Text(resp.to_string().into())).await;
                    }
                }
            });
            format!("ws://{addr}")
        }

        let ok_url = spawn_preload_mock(json!({
            "disabledByPreference": true,
            "disabledByDataSaver": false,
            "disabledByBatterySaver": false,
            "disabledByHoldbackPrefetchSpeculationRules": false,
            "disabledByHoldbackPrerenderSpeculationRules": false,
        }))
        .await;
        let ok_client = super::super::cdp::client::CdpClient::connect(&ok_url)
            .await
            .unwrap();
        require_preloading_disabled(&ok_client, "S-1", in_ms(5_000))
            .await
            .expect("disabledByPreference=true must be accepted");

        let bad_url = spawn_preload_mock(json!({
            "disabledByPreference": false,
            "disabledByDataSaver": false,
            "disabledByBatterySaver": false,
            "disabledByHoldbackPrefetchSpeculationRules": false,
            "disabledByHoldbackPrerenderSpeculationRules": false,
        }))
        .await;
        let bad_client = super::super::cdp::client::CdpClient::connect(&bad_url)
            .await
            .unwrap();
        let err = require_preloading_disabled(&bad_client, "S-1", in_ms(5_000))
            .await
            .unwrap_err();
        assert!(
            err.contains("speculative preloading is enabled"),
            "unexpected error: {err}"
        );

        // An event for a different session ID must not satisfy `S-1`.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let msg: Value = serde_json::from_str(&txt).unwrap();
                let id = msg["id"].as_u64();
                if msg["method"].as_str() == Some("Preload.enable") {
                    let ev = json!({
                        "method": "Preload.preloadEnabledStateUpdated",
                        "params": { "disabledByPreference": true },
                        "sessionId": "FOREIGN",
                    });
                    let _ = ws.send(Message::Text(ev.to_string().into())).await;
                }
                if let Some(id) = id {
                    let resp = json!({ "id": id, "result": {} });
                    let _ = ws.send(Message::Text(resp.to_string().into())).await;
                }
            }
        });
        let foreign_client = super::super::cdp::client::CdpClient::connect(&format!("ws://{addr}"))
            .await
            .unwrap();
        let err = require_preloading_disabled(&foreign_client, "S-1", in_ms(250))
            .await
            .unwrap_err();
        assert!(err.contains("Timed out"), "unexpected error: {err}");

        // Marking an `other` session removes it from normal page/worker
        // sessions so success withdrawal never sends Runtime/Network cleanup.
        let guard = JoinGuard::for_test("s1");
        assert_eq!(guard.adopt("s-other"), AdoptOutcome::Active);
        guard.mark_blocked_other_session("s-other", "T-OTHER");
        assert!(!guard.guards("s-other"));
        assert!(guard.is_blocked_other_session("s-other"));
        assert_eq!(
            guard.blocked_other_target_ids(),
            vec!["T-OTHER".to_string()]
        );
    }

    #[cfg(unix)]
    fn process_is_alive(pid: u32) -> bool {
        // Signal 0 only checks for the process; once it is killed and reaped the
        // call fails.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
}
