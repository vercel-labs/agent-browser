//! Parses endpoints and probes CDP, WebDriver, and BiDi without changing the browser.

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::MaybeTlsStream;
use url::Url;

use super::bidi::client::BidiClient;
use super::browser::{BrowserManager, PreparedCdp};
use super::cdp::client::CdpClient;
use crate::tls::TrustOptions;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_MESSAGE_SIZE: usize = 256 * 1024 * 1024;
const MAX_PROBE_BODY: usize = 2 * 1024 * 1024;
const PORT_WAIT: Duration = Duration::from_secs(2);
const PORT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Whether `url` points at the local loopback interface, where ambient HTTP
/// proxies must not intercept unauthenticated browser-driver control traffic.
pub(crate) fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => {
            host.eq_ignore_ascii_case("localhost")
                || host.to_ascii_lowercase().ends_with(".localhost")
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// WebSocket limits for every remote browser dial, so a peer cannot exhaust
/// daemon memory with an unbounded payload.
pub(crate) fn websocket_config() -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(MAX_MESSAGE_SIZE),
        max_frame_size: Some(MAX_MESSAGE_SIZE),
        ..Default::default()
    }
}

type WsStream = tokio_tungstenite::WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A parsed connection target with endpoint-scoped headers and TLS trust.
///
/// Its label deliberately omits userinfo and query strings.
pub struct Endpoint {
    url: Url,
    headers: Vec<(String, String)>,
    trust: TrustOptions,
    explicit_port: bool,
}

impl Endpoint {
    /// Parses a port, an `http(s)://` URL, or a `ws(s)://` URL and keeps its
    /// path, query, IPv6 authority, and scheme.
    pub fn parse(
        target: &str,
        headers: Vec<(String, String)>,
        trust: TrustOptions,
    ) -> Result<Self, String> {
        let target = target.trim();
        if target.is_empty() {
            return Err("Invalid endpoint. Provide a port number or a URL.".to_string());
        }

        let (normalized, explicit_port) = if let Ok(port) = target.parse::<u16>() {
            if port == 0 {
                return Err("Invalid endpoint port 0".to_string());
            }
            (format!("http://127.0.0.1:{port}/"), true)
        } else {
            (target.to_string(), authority_has_port(target))
        };

        let url = Url::parse(&normalized)
            .map_err(|_| "Invalid endpoint. Provide a port number or a URL.".to_string())?;

        if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
            return Err(format!(
                "Unsupported endpoint scheme '{}'. Use http(s) or ws(s).",
                url.scheme()
            ));
        }
        if url.fragment().is_some() {
            return Err("Endpoint URLs cannot contain a fragment".to_string());
        }
        if url.host().is_none() {
            return Err("Endpoint URL has no host".to_string());
        }
        if url.port() == Some(0) {
            return Err("Invalid endpoint port 0".to_string());
        }

        for (name, value) in &headers {
            let lower = name.to_ascii_lowercase();
            if lower.starts_with(':')
                || lower.starts_with("sec-websocket-")
                || matches!(
                    lower.as_str(),
                    "content-length"
                        | "transfer-encoding"
                        | "connection"
                        | "upgrade"
                        | "proxy-connection"
                        | "keep-alive"
                        | "te"
                        | "trailer"
                )
            {
                return Err(format!("Endpoint header {name} is reserved"));
            }
            HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| format!("Invalid endpoint header name: {name}"))?;
            HeaderValue::from_bytes(value.as_bytes())
                .map_err(|_| format!("Invalid endpoint header value for {name}"))?;
        }

        Ok(Self {
            url,
            headers,
            trust,
            explicit_port,
        })
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    pub fn trust(&self) -> &TrustOptions {
        &self.trust
    }

    /// Returns `scheme://host:port` without userinfo, path, or query.
    pub fn label(&self) -> String {
        match (self.url.host_str(), self.url.port_or_known_default()) {
            (Some(host), Some(port)) => format!("{}://{}:{}", self.url.scheme(), host, port),
            _ => "endpoint".to_string(),
        }
    }

    /// Returns the endpoint headers only for the exact same origin.
    pub fn headers_for(&self, target: &Url) -> &[(String, String)] {
        if target.origin() == self.url.origin() {
            &self.headers
        } else {
            &[]
        }
    }

    /// Builds the WebSocket request for either client, adding no `Origin` of
    /// its own and rejecting header names or values the HTTP stack would drop.
    pub fn websocket_request(
        url: &str,
        headers: &[(String, String)],
    ) -> Result<Request<()>, String> {
        let parsed = Url::parse(url).map_err(|_| "Invalid WebSocket URL".to_string())?;
        if !matches!(parsed.scheme(), "ws" | "wss") {
            return Err("WebSocket URL must use ws:// or wss://".to_string());
        }

        let mut request = parsed
            .as_str()
            .into_client_request()
            .map_err(|_| "Invalid WebSocket URL".to_string())?;
        for (name, value) in headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| format!("Invalid WebSocket header name: {name}"))?;
            let value = HeaderValue::from_bytes(value.as_bytes())
                .map_err(|_| format!("Invalid WebSocket header value for {name}"))?;
            request.headers_mut().insert(name, value);
        }
        Ok(request)
    }

    fn headers_for_derived(&self, target: &Url) -> Vec<(String, String)> {
        headers_on_origin(&self.url, target, &self.headers)
    }

    fn websocket_root(&self) -> Url {
        let mut url = self.url.clone();
        let scheme = match self.url.scheme() {
            "https" => "wss",
            "http" => "ws",
            other => other,
        };
        let _ = url.set_scheme(scheme);
        url
    }

    fn direct_bidi_url(&self) -> Url {
        let mut url = self.websocket_root();
        let base = url.path().trim_end_matches('/').to_string();
        url.set_path(&format!("{base}/session"));
        url
    }

    fn appended_path(&self, segment: &str) -> Url {
        let mut url = self.url.clone();
        let base = url.path().trim_end_matches('/');
        url.set_path(&format!("{base}/{segment}"));
        url
    }

    fn redact(&self, message: &str) -> String {
        let mut secrets = Vec::new();
        if !self.url.username().is_empty() {
            secrets.push(self.url.username().to_string());
        }
        if let Some(password) = self.url.password() {
            if !password.is_empty() {
                secrets.push(password.to_string());
            }
        }
        if let Some(query) = self.url.query() {
            secrets.push(query.to_string());
            for (_, value) in self.url.query_pairs() {
                if !value.is_empty() {
                    secrets.push(value.into_owned());
                }
            }
        }
        for (_, value) in &self.headers {
            if !value.is_empty() {
                secrets.push(value.clone());
            }
        }
        secrets.push(self.url.as_str().to_string());
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));

        let mut redacted = message.to_string();
        for secret in secrets {
            if !secret.is_empty() {
                redacted = redacted.replace(secret.as_str(), "[redacted]");
            }
        }
        if redacted.chars().count() > 500 {
            redacted = redacted.chars().take(500).collect::<String>() + "...";
        }
        redacted
    }
}

/// Returns `headers` only when `target` keeps `origin`'s host, port, and
/// transport security, so endpoint credentials never leave the configured
/// origin or move between encrypted and cleartext transports.
pub(crate) fn headers_on_origin(
    origin: &Url,
    target: &Url,
    headers: &[(String, String)],
) -> Vec<(String, String)> {
    let same_security = transport_security(origin.scheme())
        .zip(transport_security(target.scheme()))
        .is_some_and(|(origin_secure, target_secure)| origin_secure == target_secure);
    if same_security
        && origin.host() == target.host()
        && origin.port_or_known_default() == target.port_or_known_default()
    {
        headers.to_vec()
    } else {
        Vec::new()
    }
}

/// Maps an endpoint scheme to whether it encrypts the transport, treating
/// HTTP and WebSocket schemes as one pair each.
fn transport_security(scheme: &str) -> Option<bool> {
    match scheme {
        "http" | "ws" => Some(false),
        "https" | "wss" => Some(true),
        _ => None,
    }
}

/// Returns true when `target` is an explicit WebSocket URL whose path starts with `/session`.
pub fn is_bidi_session_url(target: &str) -> bool {
    let Ok(url) = Url::parse(target.trim()) else {
        return false;
    };
    matches!(url.scheme(), "ws" | "wss")
        && (url.path() == "/session" || url.path().starts_with("/session/"))
}

/// What a probe found on the wire, with any already-dialed transport.
pub enum Probe {
    Cdp(PreparedCdp),
    Bidi { client: BidiClient, bound: bool },
    WebDriver,
}

impl Probe {
    /// Closes a probed transport without ending a session it does not own.
    pub async fn close(self) {
        match self {
            Probe::Cdp(prepared) => prepared.close().await,
            Probe::Bidi { client, .. } => drop(client),
            Probe::WebDriver => {}
        }
    }
}

struct Failure {
    message: String,
    terminal: bool,
    refused: bool,
}

impl Failure {
    fn retry(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: false,
            refused: false,
        }
    }

    fn refused(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: false,
            refused: true,
        }
    }

    fn terminal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: true,
            refused: false,
        }
    }
}

enum Wire {
    Cdp,
    Bidi { bound: bool },
}

enum WebDriverProbe {
    Ready,
    Unrecognized,
}

/// Detects the endpoint protocol without mutating the browser.
#[cfg(test)]
pub async fn probe(endpoint: &Endpoint) -> Result<Probe, String> {
    probe_with_timeout(endpoint, None).await
}

/// Detects the endpoint protocol without mutating the browser, using
/// `connect_timeout` as the shared connection/discovery/probe deadline when
/// specified.
pub async fn probe_with_timeout(
    endpoint: &Endpoint,
    connect_timeout: Option<Duration>,
) -> Result<Probe, String> {
    let deadline = connect_timeout.map(|budget| Instant::now() + budget);
    match probe_inner(endpoint, deadline).await {
        Ok(probe) => Ok(probe),
        Err(failure) => Err(endpoint.redact(&failure.message)),
    }
}

/// Remaining time before `deadline` (`None` if already expired), or `default`
/// when no shared deadline was configured.
pub(crate) fn remaining_budget(deadline: Option<Instant>, default: Duration) -> Option<Duration> {
    match deadline {
        Some(d) => {
            let remaining = d.saturating_duration_since(Instant::now());
            (!remaining.is_zero()).then_some(remaining)
        }
        None => Some(default),
    }
}

fn deadline_expired(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|d| Instant::now() >= d)
}

/// Polls the endpoint's port until it stops refusing connections or `window`
/// elapses, so a driver that starts a moment late is still reachable.
pub(super) async fn wait_while_port_refuses(url: &Url, window: Duration) {
    // An endpoint the environment routes through a proxy is left alone: a
    // direct TCP dial would leave the proxy and stall on a port the proxy never
    // exposes.
    if super::cdp::proxy::applies_to(url.as_str()) {
        return;
    }
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return;
    };
    let address = format!("{host}:{port}");
    let deadline = Instant::now() + window;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, TcpStream::connect(&address)).await {
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
            _ => return,
        }
        if Instant::now() + PORT_POLL_INTERVAL >= deadline {
            return;
        }
        tokio::time::sleep(PORT_POLL_INTERVAL).await;
    }
}

async fn probe_inner(endpoint: &Endpoint, deadline: Option<Instant>) -> Result<Probe, Failure> {
    match endpoint.url().scheme() {
        "ws" | "wss" => {
            probe_websocket(
                endpoint,
                endpoint.url(),
                true,
                endpoint.explicit_port,
                deadline,
            )
            .await
        }
        "http" | "https" if !endpoint.explicit_port && is_root_path(endpoint.url()) => {
            probe_http_root(endpoint, deadline).await
        }
        "http" | "https" => {
            if endpoint.explicit_port {
                let window = remaining_budget(deadline, PORT_WAIT).unwrap_or(Duration::ZERO);
                wait_while_port_refuses(endpoint.url(), window).await;
            }
            probe_http_endpoint(endpoint, deadline).await
        }
        scheme => Err(Failure::terminal(format!(
            "Unsupported endpoint scheme '{scheme}'"
        ))),
    }
}

/// Probes a root HTTP(S) endpoint without a port: the root as a WebSocket, then
/// CDP discovery on the default port, WebDriver, and a BiDi session.
async fn probe_http_root(endpoint: &Endpoint, deadline: Option<Instant>) -> Result<Probe, Failure> {
    let root = endpoint.websocket_root();
    let ws_error = match probe_websocket(endpoint, &root, false, false, deadline).await {
        Ok(probe) => return Ok(probe),
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) if deadline_expired(deadline) => return Err(failure),
        Err(failure) => failure.message,
    };

    let (cdp_failure, credentials_rejected) =
        match BrowserManager::resolve_cdp_target_with_http_discovery(
            endpoint.url().as_str(),
            Some(endpoint.headers().to_vec()),
            endpoint.trust(),
            deadline.map(|d| d.saturating_duration_since(Instant::now())),
        )
        .await
        {
            Ok(prepared) => return Ok(Probe::Cdp(prepared)),
            Err(error) => classify_cdp_failure(error),
        };
    if cdp_failure.terminal || deadline_expired(deadline) {
        return Err(cdp_failure);
    }
    let webdriver_error = match probe_webdriver(endpoint, deadline).await {
        Ok(WebDriverProbe::Ready) => return Ok(Probe::WebDriver),
        Ok(WebDriverProbe::Unrecognized) => None,
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) if deadline_expired(deadline) => return Err(failure),
        Err(failure) => Some(failure.message),
    };

    let bidi_url = session_url(&root);
    let bidi_error = match probe_websocket(endpoint, &bidi_url, false, false, deadline).await {
        Ok(probe) => return Ok(probe),
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) => failure.message,
    };

    Err(connect_failure(
        &endpoint.label(),
        Some(ws_error),
        cdp_failure.message,
        webdriver_error,
        bidi_error,
        credentials_rejected,
    ))
}

/// Probes an HTTP(S) endpoint with CDP discovery, WebDriver, and then a BiDi session.
async fn probe_http_endpoint(
    endpoint: &Endpoint,
    deadline: Option<Instant>,
) -> Result<Probe, Failure> {
    let (cdp_failure, credentials_rejected) =
        match BrowserManager::resolve_cdp_target_with_discovery(
            endpoint.url().as_str(),
            Some(endpoint.headers().to_vec()),
            endpoint.trust(),
            endpoint.explicit_port,
            deadline.map(|d| d.saturating_duration_since(Instant::now())),
        )
        .await
        {
            Ok(prepared) => return Ok(Probe::Cdp(prepared)),
            Err(error) => classify_cdp_failure(error),
        };
    if cdp_failure.terminal || deadline_expired(deadline) {
        return Err(cdp_failure);
    }
    let webdriver_error = match probe_webdriver(endpoint, deadline).await {
        Ok(WebDriverProbe::Ready) => return Ok(Probe::WebDriver),
        Ok(WebDriverProbe::Unrecognized) => None,
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) if deadline_expired(deadline) => return Err(failure),
        Err(failure) => Some(failure.message),
    };

    let bidi_url = endpoint.direct_bidi_url();
    let bidi_error = match probe_websocket(endpoint, &bidi_url, false, false, deadline).await {
        Ok(probe) => return Ok(probe),
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) => failure.message,
    };

    Err(connect_failure(
        &endpoint.label(),
        None,
        cdp_failure.message,
        webdriver_error,
        bidi_error,
        credentials_rejected,
    ))
}

/// Sorts a failed CDP attempt into a terminal or retryable failure and reports
/// whether the endpoint rejected the credentials, which alone is not terminal.
fn classify_cdp_failure(error: String) -> (Failure, bool) {
    // A proxy setting that cannot carry this endpoint is terminal: probing
    // another protocol would leave the proxy the user configured.
    if is_tls_failure(&error) || super::cdp::proxy::is_routing_error(&error) {
        return (Failure::terminal(error), false);
    }
    let credentials_rejected = is_authentication_error(&error);
    (Failure::retry(error), credentials_rejected)
}

/// Builds the failure once every protocol attempt failed; rejected credentials
/// make it terminal.
fn connect_failure(
    label: &str,
    websocket_error: Option<String>,
    cdp_error: String,
    webdriver_error: Option<String>,
    bidi_error: String,
    credentials_rejected: bool,
) -> Failure {
    let mut message = format!("Could not connect to {label}");
    if let Some(error) = websocket_error {
        message.push_str(&format!(": WebSocket: {error}"));
    }
    message.push_str(&format!(
        ": CDP: {cdp_error}; WebDriver: {}; WebDriver BiDi: {bidi_error}",
        webdriver_error.as_deref().unwrap_or("no /status response")
    ));
    if credentials_rejected {
        Failure::terminal(message)
    } else {
        Failure::retry(message)
    }
}

async fn probe_websocket(
    endpoint: &Endpoint,
    target: &Url,
    allow_session_fallback: bool,
    retry_refused: bool,
    deadline: Option<Instant>,
) -> Result<Probe, Failure> {
    let mut selected = target.clone();
    let mut headers = endpoint.headers_for_derived(&selected);
    let mut stream = match dial_websocket_with_wait(
        endpoint,
        &selected,
        &headers,
        retry_refused,
        deadline,
    )
    .await
    {
        Ok(stream) => stream,
        Err(failure)
            if !failure.terminal
                && !deadline_expired(deadline)
                && allow_session_fallback
                && is_root_path(target) =>
        {
            selected = session_url(target);
            headers = endpoint.headers_for_derived(&selected);
            dial_websocket(endpoint, &selected, &headers, deadline).await?
        }
        Err(failure) => return Err(failure),
    };

    match classify_websocket(&mut stream, &endpoint.label(), deadline).await? {
        Wire::Cdp => {
            let client = CdpClient::from_stream(stream).map_err(|error| {
                Failure::retry(format!("CDP probe of {} failed: {error}", endpoint.label()))
            })?;
            Ok(Probe::Cdp(PreparedCdp::from_client(
                client,
                selected.as_str().to_string(),
            )))
        }
        Wire::Bidi { bound } => Ok(Probe::Bidi {
            client: BidiClient::from_stream(stream, 3),
            bound,
        }),
    }
}

/// Dials the WebSocket through the environment's proxy and, when `retry_refused`
/// is set, retries only `ConnectionRefused` until `deadline` (or `PORT_WAIT`)
/// without opening a throwaway TCP connection ahead of a ready server.
async fn dial_websocket_with_wait(
    endpoint: &Endpoint,
    target: &Url,
    headers: &[(String, String)],
    retry_refused: bool,
    deadline: Option<Instant>,
) -> Result<WsStream, Failure> {
    let retry_deadline = deadline.unwrap_or_else(|| Instant::now() + PORT_WAIT);
    loop {
        match dial_websocket(endpoint, target, headers, deadline).await {
            Ok(stream) => return Ok(stream),
            Err(failure)
                if retry_refused
                    && failure.refused
                    && Instant::now() + PORT_POLL_INTERVAL < retry_deadline =>
            {
                tokio::time::sleep(PORT_POLL_INTERVAL).await;
            }
            Err(failure) => return Err(failure),
        }
    }
}

async fn dial_websocket(
    endpoint: &Endpoint,
    target: &Url,
    headers: &[(String, String)],
    deadline: Option<Instant>,
) -> Result<WsStream, Failure> {
    let request = Endpoint::websocket_request(target.as_str(), headers)
        .map_err(|error| Failure::retry(format!("{error} for {}", endpoint.label())))?;
    let connector = if target.scheme() == "wss" {
        crate::tls::tungstenite_connector(endpoint.trust())
            .map_err(|error| Failure::terminal(format!("Endpoint TLS error: {error}")))?
    } else {
        None
    };
    let config = websocket_config();
    let label = endpoint.label();
    let Some(timeout) = remaining_budget(deadline, CONNECT_TIMEOUT) else {
        return Err(Failure::retry(format!("Timed out connecting to {label}")));
    };
    match tokio::time::timeout(
        timeout,
        super::cdp::proxy::connect(request, Some(config), connector),
    )
    .await
    {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(super::cdp::proxy::ConnectError::Routing(message))) => {
            let detail = format!("WebSocket connection to {label} failed: {message}");
            // A proxy setting that cannot carry this endpoint is terminal:
            // probing another protocol would leave the proxy the user
            // configured. A tunnel that refused this one connection is not.
            if super::cdp::proxy::is_routing_error(&message) {
                Err(Failure::terminal(detail))
            } else {
                Err(Failure::retry(detail))
            }
        }
        Ok(Err(super::cdp::proxy::ConnectError::Handshake(error))) => {
            Err(websocket_failure(*error, &label))
        }
        Err(_) => Err(Failure::retry(format!("Timed out connecting to {label}"))),
    }
}

fn websocket_failure(error: tokio_tungstenite::tungstenite::Error, label: &str) -> Failure {
    if let tokio_tungstenite::tungstenite::Error::Http(response) = &error {
        let status = response.status().as_u16();
        if matches!(status, 401 | 403) {
            return Failure::terminal(format!(
                "Endpoint authentication failed (HTTP {status}) at {label}"
            ));
        }
    }
    if has_tls_error(&error) {
        return Failure::terminal(format!("Endpoint TLS error: {error}"));
    }
    if matches!(&error, tokio_tungstenite::tungstenite::Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused)
    {
        return Failure::refused(format!("WebSocket connection to {label} failed: {error}"));
    }
    Failure::retry(format!("WebSocket connection to {label} failed: {error}"))
}

fn has_tls_error(error: &tokio_tungstenite::tungstenite::Error) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(item) = current {
        if item.downcast_ref::<rustls::Error>().is_some() {
            return true;
        }
        if item.is::<tokio_tungstenite::tungstenite::error::TlsError>() {
            return true;
        }
        current = item.source();
    }
    false
}

async fn classify_websocket(
    stream: &mut WsStream,
    label: &str,
    deadline: Option<Instant>,
) -> Result<Wire, Failure> {
    let status = probe_command(
        stream,
        1,
        json!({"id": 1, "method": "session.status", "params": {}}),
        label,
        deadline,
    )
    .await?;
    if !matches!(
        status.get("type").and_then(Value::as_str),
        Some("success") | Some("error")
    ) {
        return Ok(Wire::Cdp);
    }

    let tree = probe_command(
        stream,
        2,
        json!({"id": 2, "method": "browsingContext.getTree", "params": {}}),
        label,
        deadline,
    )
    .await?;
    match tree.get("type").and_then(Value::as_str) {
        Some("success") => Ok(Wire::Bidi { bound: true }),
        Some("error") => {
            let code = crate::native::bidi::client::safe_error_code(
                tree.get("error").and_then(Value::as_str),
            );
            if code == "invalid session id" {
                return Ok(Wire::Bidi { bound: false });
            }
            Err(Failure::retry(format!(
                "BiDi probe of {label} failed with {code}"
            )))
        }
        _ => Err(Failure::retry(format!(
            "BiDi probe of {label} returned an unrecognized response"
        ))),
    }
}

async fn probe_command(
    stream: &mut WsStream,
    id: u64,
    message: Value,
    label: &str,
    deadline: Option<Instant>,
) -> Result<Value, Failure> {
    let deadline = deadline.unwrap_or_else(|| Instant::now() + PROBE_TIMEOUT);
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(Failure::retry(format!(
            "Timed out waiting for probe reply from {label}"
        )));
    }
    tokio::time::timeout(remaining, stream.send(Message::Text(message.to_string())))
        .await
        .map_err(|_| Failure::retry(format!("Timed out sending probe to {label}")))?
        .map_err(|error| Failure::retry(format!("Probe send to {label} failed: {error}")))?;
    read_reply(stream, id, deadline, label).await
}

async fn read_reply(
    stream: &mut WsStream,
    id: u64,
    deadline: Instant,
    label: &str,
) -> Result<Value, Failure> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Failure::retry(format!(
                "Timed out waiting for probe reply from {label}"
            )));
        }
        match tokio::time::timeout(remaining, stream.next()).await {
            Err(_) => {
                return Err(Failure::retry(format!(
                    "Timed out waiting for probe reply from {label}"
                )))
            }
            Ok(None) => {
                return Err(Failure::retry(format!(
                    "Probe connection to {label} closed"
                )))
            }
            Ok(Some(Err(error))) => {
                return Err(Failure::retry(format!(
                    "Probe connection to {label} failed: {error}"
                )))
            }
            Ok(Some(Ok(Message::Text(text)))) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if value.get("id").and_then(Value::as_u64) == Some(id) {
                    return Ok(value);
                }
            }
            Ok(Some(Ok(_))) => {}
        }
    }
}

async fn probe_webdriver(
    endpoint: &Endpoint,
    deadline: Option<Instant>,
) -> Result<WebDriverProbe, Failure> {
    let url = endpoint.appended_path("status");
    let label = endpoint.label();
    let Some(timeout) = remaining_budget(deadline, PROBE_TIMEOUT) else {
        return Err(Failure::retry(format!(
            "Timed out probing WebDriver at {label}"
        )));
    };
    let mut builder = crate::tls::apply_to_reqwest(reqwest::Client::builder(), endpoint.trust())
        .map_err(|error| Failure::terminal(format!("Endpoint TLS error: {error}")))?
        .no_proxy();
    // The protocol fallback routes through the same proxy decision as the CDP
    // attach, so it never leaves the proxy the environment selects.
    builder = super::cdp::proxy::route_through_proxy(builder, &url, &super::cdp::proxy::ProcessEnv)
        .map_err(Failure::terminal)?;
    let client = builder
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let same_origin = attempt
                .previous()
                .first()
                .is_some_and(|first| first.origin() == attempt.url().origin());
            if same_origin {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .map_err(|error| Failure::retry(format!("WebDriver client for {label} failed: {error}")))?;

    let mut request = client.get(url.clone());
    for (name, value) in endpoint.headers_for(&url) {
        request = request.header(name, value);
    }
    let request_target = format!("WebDriver status request to {label}");
    let response = request
        .send()
        .await
        .map_err(|error| transport_failure(error, &request_target))?;

    let status = response.status().as_u16();
    if matches!(status, 401 | 403) {
        return Err(Failure::terminal(authentication_failure(status, &label)));
    }
    if status != 200 {
        return Ok(WebDriverProbe::Unrecognized);
    }

    let body_target = format!("WebDriver status response from {label}");
    let body = read_bounded_body(response, MAX_PROBE_BODY, &body_target)
        .await
        .map_err(transport_failure_message)?;
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return Ok(WebDriverProbe::Unrecognized);
    };
    let value = &body["value"];
    match value.get("ready").and_then(Value::as_bool) {
        Some(_) => Ok(WebDriverProbe::Ready),
        None => Ok(WebDriverProbe::Unrecognized),
    }
}

/// Reads a response body up to `max_bytes`, failing as soon as the declared
/// or streamed size passes the limit.
pub(crate) async fn read_bounded_body(
    mut response: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let oversized = || body_limit_error(label, max_bytes);
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(oversized());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format_transport(&error, label, "Endpoint"))?
    {
        let remaining = max_bytes.saturating_sub(body.len());
        if chunk.len() > remaining {
            return Err(oversized());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(super) fn body_limit_error(label: &str, max_bytes: usize) -> String {
    format!("{label} exceeded {max_bytes} bytes")
}

/// Returns whether a request failed because of TLS.
pub(crate) fn is_tls_error(error: &reqwest::Error) -> bool {
    tls_cause(error).is_some()
}

/// Formats a request failure with its target, dropping the URL and naming the
/// TLS cause when there is one.
pub(crate) fn format_transport_error(error: &reqwest::Error, target: &str) -> String {
    format_transport(error, target, target)
}

fn format_transport(error: &reqwest::Error, target: &str, tls_target: &str) -> String {
    if let Some(tls) = tls_cause(error) {
        format!("{tls_target} TLS error: {tls}")
    } else if error.is_timeout() {
        format!("{target} timed out")
    } else if let Some(detail) = transport_detail(error) {
        format!("{target} failed: {detail}")
    } else {
        format!("{target} failed")
    }
}

fn tls_cause(error: &reqwest::Error) -> Option<&rustls::Error> {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if let Some(tls) = current.downcast_ref::<rustls::Error>() {
            return Some(tls);
        }
        cause = current.source();
    }
    None
}

/// Renders a request failure with the URL it names removed, or nothing when
/// the URL cannot be removed with certainty.
fn transport_detail(error: &reqwest::Error) -> Option<String> {
    let display = error.to_string();
    let Some(url) = error.url() else {
        return Some(display);
    };
    display
        .strip_suffix(&format!(" for url ({url})"))
        .map(str::to_string)
}

/// Maps a request failure to a terminal TLS failure or a retryable one.
fn transport_failure(error: reqwest::Error, target: &str) -> Failure {
    let message = format_transport(&error, target, "Endpoint");
    if is_tls_error(&error) {
        Failure::terminal(message)
    } else {
        Failure::retry(message)
    }
}

fn transport_failure_message(message: String) -> Failure {
    if is_tls_failure(&message) {
        Failure::terminal(message)
    } else {
        Failure::retry(message)
    }
}

fn authentication_failure(status: u16, label: &str) -> String {
    format!("Endpoint authentication failed (HTTP {status}) at {label}")
}

pub(super) fn is_tls_failure(message: &str) -> bool {
    message.starts_with("CDP TLS error:") || message.starts_with("Endpoint TLS error:")
}

fn is_authentication_error(error: &str) -> bool {
    error.starts_with("CDP authentication failed (")
        || error.starts_with("Endpoint authentication failed (")
}

fn authority_has_port(target: &str) -> bool {
    let Some((_, rest)) = target.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(rest) = host.strip_prefix('[') {
        let Some((_, after)) = rest.split_once(']') else {
            return false;
        };
        return after.strip_prefix(':').is_some_and(|port| {
            !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
        });
    }
    host.rsplit_once(':')
        .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
}

fn is_root_path(url: &Url) -> bool {
    url.path().is_empty() || url.path() == "/"
}

fn session_url(url: &Url) -> Url {
    let mut next = url.clone();
    next.set_path("/session");
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::test_wire::{
        spawn_http, spawn_http_ws, spawn_ws, HttpReply, MockServer, RecordedRequest, WsHandler,
    };
    use serde_json::{json, Value};

    fn route(request: &RecordedRequest) -> &str {
        request.path.split('?').next().unwrap_or_default()
    }

    fn paths(server: &MockServer) -> Vec<String> {
        server
            .requests()
            .iter()
            .map(|request| route(request).to_string())
            .collect()
    }

    fn not_found() -> HttpReply {
        HttpReply::status("404 Not Found", "")
    }

    fn version_info(request: &RecordedRequest, path: &str) -> HttpReply {
        if route(request) != "/json/version" {
            return not_found();
        }
        let host = request.header("host").unwrap_or_default();
        HttpReply::json(json!({"webSocketDebuggerUrl": format!("ws://{host}{path}")}).to_string())
    }

    fn status_reply(ready: bool) -> HttpReply {
        HttpReply::json(json!({"value": {"ready": ready}}).to_string())
    }

    fn status_server(
        path: &'static str,
        reply: fn() -> HttpReply,
    ) -> impl Fn(RecordedRequest) -> HttpReply + Send + Sync + 'static {
        move |request: RecordedRequest| {
            if route(&request) == path {
                reply()
            } else {
                not_found()
            }
        }
    }

    fn handler_at<H>(
        path: &'static str,
        handler: H,
    ) -> impl Fn(&RecordedRequest) -> Option<WsHandler> + Send + Sync + 'static
    where
        H: Clone + Fn(Value) -> Option<Value> + Send + Sync + 'static,
    {
        move |request: &RecordedRequest| {
            if route(request) == path {
                Some(Box::new(handler.clone()))
            } else {
                None
            }
        }
    }

    fn request_id(message: &Value) -> Value {
        message.get("id").cloned().unwrap_or_else(|| json!(0))
    }

    fn cdp_reply(message: Value) -> Option<Value> {
        let id = request_id(&message);
        match message.get("method").and_then(Value::as_str) {
            Some("session.status") => Some(json!({
                "id": id,
                "error": {"code": -32601, "message": "'session.status' wasn't found"}
            })),
            _ => Some(json!({"id": id, "result": {}})),
        }
    }

    fn bidi_reply(bound: bool) -> impl Clone + Fn(Value) -> Option<Value> + Send + Sync + 'static {
        move |message: Value| {
            let id = request_id(&message);
            let reply = match (message.get("method").and_then(Value::as_str), bound) {
                (Some("session.status"), _) => json!({
                    "type": "success",
                    "id": id,
                    "result": {"ready": true, "message": ""}
                }),
                (Some("browsingContext.getTree"), true) => json!({
                    "type": "success",
                    "id": id,
                    "result": {"contexts": []}
                }),
                (Some("browsingContext.getTree"), false) => json!({
                    "type": "error",
                    "id": id,
                    "error": "invalid session id",
                    "message": "no session"
                }),
                _ => json!({"type": "success", "id": id, "result": {}}),
            };
            Some(reply)
        }
    }

    fn bidi_error_reply(
        code: &'static str,
        detail: &'static str,
    ) -> impl Clone + Fn(Value) -> Option<Value> + Send + Sync + 'static {
        move |message: Value| {
            let id = request_id(&message);
            let reply = match message.get("method").and_then(Value::as_str) {
                Some("browsingContext.getTree") => json!({
                    "type": "error",
                    "id": id,
                    "error": code,
                    "message": detail
                }),
                _ => json!({
                    "type": "success",
                    "id": id,
                    "result": {"ready": true, "message": ""}
                }),
            };
            Some(reply)
        }
    }

    fn endpoint(target: &str) -> Endpoint {
        Endpoint::parse(target, Vec::new(), TrustOptions::default()).unwrap()
    }

    const PROXY_VARS: [&str; 8] = [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ];

    #[tokio::test]
    async fn a_proxy_routing_failure_stops_protocol_detection() {
        let guard = crate::test_utils::EnvGuard::new(&PROXY_VARS);
        for name in PROXY_VARS {
            guard.remove(name);
        }
        guard.set("HTTPS_PROXY", "socks5://proxy.corp:1080");

        // `cdp.proxy.invalid` never resolves, so a direct probe would fail with
        // a name error instead of the proxy setting this must report.
        let Err(error) = probe(&endpoint("https://cdp.proxy.invalid:9222")).await else {
            panic!("a proxied attach must not connect");
        };
        assert!(
            crate::native::cdp::proxy::is_routing_error(&error),
            "{error}"
        );
        assert!(error.contains("SOCKS proxy"), "{error}");
        assert!(!error.contains("WebDriver"), "{error}");
    }

    #[tokio::test]
    async fn a_healthy_proxy_keeps_protocol_detection_on_the_proxy() {
        let guard = crate::test_utils::EnvGuard::new(&PROXY_VARS);
        for name in PROXY_VARS {
            guard.remove(name);
        }

        // A forward proxy that answers the CDP discovery paths with 404 and the
        // WebDriver status path with a ready browser. The endpoint itself never
        // resolves, so reaching it proves the proxy carried every request.
        let proxy = spawn_http(|request: RecordedRequest| {
            if request.method == "CONNECT" {
                return HttpReply::status("405 Method Not Allowed", "");
            }
            if request.path.ends_with("/status") {
                HttpReply::json(json!({"value": {"ready": true}}).to_string())
            } else {
                HttpReply::status("404 Not Found", "")
            }
        })
        .await;
        // An empty uppercase variable falls through to the lowercase one.
        guard.set("HTTP_PROXY", "");
        guard.set("http_proxy", &format!("http://127.0.0.1:{}", proxy.port));

        let Probe::WebDriver = probe(&endpoint("http://cdp.proxy.test:9222"))
            .await
            .unwrap()
        else {
            panic!("a healthy proxy must let protocol detection continue");
        };

        let paths: Vec<String> = proxy
            .requests()
            .into_iter()
            .map(|request| request.path)
            .collect();
        assert!(
            paths.iter().any(|path| path.ends_with("/json/version")),
            "{paths:?}"
        );
        assert!(
            paths.iter().any(|path| path.ends_with("/status")),
            "{paths:?}"
        );
    }

    #[tokio::test]
    async fn bare_port_json_version_probes_cdp() {
        let server = spawn_http_ws(
            |request: RecordedRequest| version_info(&request, "/devtools/browser/test"),
            handler_at("/devtools/browser/test", cdp_reply),
        )
        .await;

        let probe = probe(&endpoint(&server.port.to_string())).await.unwrap();
        let Probe::Cdp(prepared) = probe else {
            panic!("expected a CDP probe");
        };
        let expected = format!("ws://127.0.0.1:{}/devtools/browser/test", server.port);
        assert_eq!(prepared.ws_url(), expected.as_str());
        prepared.close().await;
    }

    #[tokio::test]
    async fn webdriver_status_ready_preserves_the_base_path() {
        let server = spawn_http(status_server("/wd/hub/status", || status_reply(true))).await;
        let target = format!("http://127.0.0.1:{}/wd/hub", server.port);
        let probe = probe(&endpoint(&target)).await.unwrap();
        assert!(matches!(probe, Probe::WebDriver));
        assert!(paths(&server).iter().any(|path| path == "/wd/hub/status"));
    }

    #[tokio::test]
    async fn root_http_endpoint_without_explicit_port_probes_webdriver() {
        let server = spawn_http(status_server("/status", || status_reply(true))).await;
        let mut endpoint = endpoint(&format!("http://127.0.0.1:{}", server.port));
        endpoint.explicit_port = false;
        let probe = probe(&endpoint).await.unwrap();
        assert!(matches!(probe, Probe::WebDriver));
        assert!(paths(&server).iter().any(|path| path == "/status"));
    }

    #[tokio::test]
    async fn root_http_endpoint_without_explicit_port_probes_cdp_discovery() {
        let server = spawn_http_ws(
            |request: RecordedRequest| {
                if route(&request) == "/status" {
                    status_reply(true)
                } else {
                    version_info(&request, "/devtools/browser/root")
                }
            },
            handler_at("/devtools/browser/root", cdp_reply),
        )
        .await;
        let mut endpoint = endpoint(&format!("http://127.0.0.1:{}", server.port));
        endpoint.explicit_port = false;
        let probe = probe(&endpoint).await.unwrap();
        assert!(matches!(&probe, Probe::Cdp(_)));
        let paths = paths(&server);
        assert!(
            paths.iter().any(|path| path == "/json/version"),
            "{paths:?}"
        );
        assert!(!paths.iter().any(|path| path == "/status"), "{paths:?}");
        probe.close().await;
    }

    #[tokio::test]
    async fn webdriver_status_not_ready_still_probes_webdriver() {
        let server = spawn_http(status_server("/status", || {
            HttpReply::json(
                json!({"value": {
                    "ready": false,
                    "message": "starting token=topsecret <b>retry</b>"
                }})
                .to_string(),
            )
        }))
        .await;
        let target = format!("http://127.0.0.1:{}", server.port);
        let probe = probe(&endpoint(&target)).await.unwrap();
        assert!(matches!(probe, Probe::WebDriver));
    }

    #[tokio::test]
    async fn webdriver_auth_failure_is_terminal() {
        let server = spawn_http(status_server("/status", || {
            HttpReply::status("401 Unauthorized", "")
        }))
        .await;
        let target = format!("http://127.0.0.1:{}", server.port);
        let error = match probe(&endpoint(&target)).await {
            Ok(_) => panic!("an authenticated server must stop the probe"),
            Err(error) => error,
        };
        assert!(error.contains("authentication failed"), "{error}");
        assert!(!paths(&server).iter().any(|path| path == "/session"));
    }

    #[tokio::test]
    async fn speculative_json_version_auth_does_not_block_webdriver_status() {
        let status = status_server("/wd/hub/status", || status_reply(true));
        let server = spawn_http(move |request: RecordedRequest| {
            if route(&request) == "/json/version" {
                HttpReply::status("403 Forbidden", "")
            } else {
                status(request)
            }
        })
        .await;

        let target = format!("http://127.0.0.1:{}/wd/hub", server.port);
        let probe = probe(&endpoint(&target)).await.unwrap();
        assert!(matches!(probe, Probe::WebDriver));
        let paths = paths(&server);
        let version = paths
            .iter()
            .position(|path| path == "/json/version")
            .unwrap_or_else(|| panic!("no /json/version request: {paths:?}"));
        let status = paths
            .iter()
            .position(|path| path == "/wd/hub/status")
            .unwrap_or_else(|| panic!("no /status request: {paths:?}"));
        assert!(version < status, "{paths:?}");
    }

    #[tokio::test]
    async fn http_fallback_reuses_the_unbound_bidi_socket() {
        let server = spawn_http_ws(
            |_request: RecordedRequest| not_found(),
            handler_at("/session", bidi_reply(false)),
        )
        .await;
        let target = format!("http://127.0.0.1:{}", server.port);
        let headers = vec![("Authorization".to_string(), "Bearer token".to_string())];
        let endpoint = Endpoint::parse(&target, headers, TrustOptions::default()).unwrap();
        let Probe::Bidi { client, bound } = probe(&endpoint).await.unwrap() else {
            panic!("expected a BiDi probe");
        };
        assert!(!bound);

        client.send("session.new", json!({})).await.unwrap();
        let ids: Vec<u64> = server
            .messages()
            .iter()
            .filter_map(|message| message.get("id").and_then(Value::as_u64))
            .collect();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(
            paths(&server)
                .iter()
                .filter(|path| path.as_str() == "/session")
                .count(),
            1
        );
        let record = server
            .requests()
            .into_iter()
            .find(|request| route(request) == "/session")
            .expect("no /session request");
        assert!(record.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("authorization") && value.as_str() == "Bearer token"
        }));
    }

    #[tokio::test]
    async fn http_fallback_keeps_the_base_path_for_bidi() {
        let server = spawn_http_ws(
            |_request: RecordedRequest| not_found(),
            handler_at("/proxy/session", bidi_reply(false)),
        )
        .await;
        let target = format!("http://127.0.0.1:{}/proxy", server.port);
        let probe = probe(&endpoint(&target)).await.unwrap();
        assert!(matches!(&probe, Probe::Bidi { bound: false, .. }));
        assert_eq!(
            paths(&server)
                .iter()
                .filter(|path| path.as_str() == "/proxy/session")
                .count(),
            1
        );
        probe.close().await;
    }

    #[tokio::test]
    async fn websocket_root_falls_back_to_the_session_url() {
        let server = spawn_http_ws(
            |_request: RecordedRequest| not_found(),
            |request: &RecordedRequest| match route(request) {
                "/session" => Some(Box::new(bidi_reply(false)) as WsHandler),
                _ => None,
            },
        )
        .await;
        let target = format!("ws://127.0.0.1:{}", server.port);
        let Probe::Bidi { bound, .. } = probe(&endpoint(&target)).await.unwrap() else {
            panic!("expected a BiDi probe");
        };
        assert!(!bound);
        assert!(paths(&server).iter().any(|path| path == "/"));
        assert_eq!(
            paths(&server)
                .iter()
                .filter(|path| path.as_str() == "/session")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn direct_websocket_path_can_be_bound_bidi() {
        let server = spawn_ws(bidi_reply(true)).await;
        let target = format!("ws://127.0.0.1:{}/custom/proxy/path", server.port);
        let probe = probe(&endpoint(&target)).await.unwrap();
        match &probe {
            Probe::Bidi { bound, .. } => assert!(bound),
            _ => panic!("expected a BiDi probe"),
        }
        assert_eq!(paths(&server), vec!["/custom/proxy/path".to_string()]);
        probe.close().await;
        assert!(!server.messages().iter().any(|message| {
            message.get("method").and_then(Value::as_str) == Some("session.end")
        }));
    }

    #[tokio::test]
    async fn direct_websocket_path_can_be_cdp() {
        let server = spawn_ws(cdp_reply).await;
        let target = format!("ws://127.0.0.1:{}/custom/cdp", server.port);
        let Probe::Cdp(prepared) = probe(&endpoint(&target)).await.unwrap() else {
            panic!("expected a CDP probe");
        };
        assert_eq!(prepared.ws_url(), target.as_str());
        assert_eq!(paths(&server).len(), 1);
        prepared.close().await;
    }

    #[tokio::test]
    async fn websocket_endpoint_waits_for_a_late_port() {
        use futures_util::{SinkExt, StreamExt};

        let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = reserved.local_addr().unwrap().port();
        drop(reserved);

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            let mut websocket = loop {
                let (stream, _) = listener.accept().await.unwrap();
                if let Ok(websocket) = tokio_tungstenite::accept_async(stream).await {
                    break websocket;
                }
            };
            while let Some(Ok(message)) = websocket.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let Ok(message) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(reply) = cdp_reply(message) {
                    websocket
                        .send(Message::Text(reply.to_string()))
                        .await
                        .unwrap();
                }
            }
        });

        let target = format!("ws://127.0.0.1:{port}/devtools/browser/late");
        let probe = probe(&endpoint(&target)).await.unwrap();
        assert!(matches!(probe, Probe::Cdp(_)));
        probe.close().await;
    }

    #[tokio::test]
    async fn upstream_errors_do_not_echo_endpoint_secrets() {
        let server = spawn_http(status_server("/status", || {
            HttpReply::json(
                json!({"value": {
                    "message": "rejected token=topsecret pass=hunter2"
                }})
                .to_string(),
            )
        }))
        .await;
        let target = format!(
            "http://user:hunter2@127.0.0.1:{}/?token=topsecret",
            server.port
        );
        let error = match probe(&endpoint(&target)).await {
            Ok(_) => panic!("an unrecognized status must exhaust the probe"),
            Err(error) => error,
        };
        assert!(error.contains("Could not connect"), "{error}");
        assert!(!error.contains("topsecret"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }

    #[tokio::test]
    async fn bidi_probe_errors_do_not_echo_endpoint_secrets() {
        let server = spawn_ws(bidi_error_reply("unknown command", "echo topsecret")).await;
        let target = format!("ws://127.0.0.1:{}/custom/path?token=topsecret", server.port);
        let error = match probe(&endpoint(&target)).await {
            Ok(_) => panic!("an unrecognized BiDi error must fail the probe"),
            Err(error) => error,
        };
        assert!(error.contains("unknown command"), "{error}");
        assert!(!error.contains("topsecret"), "{error}");
    }

    #[tokio::test]
    async fn bidi_probe_reports_a_malformed_error_code_as_a_protocol_error() {
        let server = spawn_ws(bidi_error_reply("x token=topsecret", "")).await;
        let target = format!("ws://127.0.0.1:{}/custom/path", server.port);
        let error = match probe(&endpoint(&target)).await {
            Ok(_) => panic!("a malformed BiDi error code must fail the probe"),
            Err(error) => error,
        };
        assert!(error.contains("protocol error"), "{error}");
        assert!(!error.contains("topsecret"), "{error}");
    }

    #[tokio::test]
    async fn bounded_body_accepts_the_exact_limit_and_rejects_one_more_byte() {
        let server = spawn_http(|_request: RecordedRequest| {
            HttpReply::CloseDelimited("12345678".to_string())
        })
        .await;
        let base = format!("http://127.0.0.1:{}", server.port);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let response = client.get(format!("{base}/exact")).send().await.unwrap();
        assert!(response.content_length().is_none());
        let body = read_bounded_body(response, 8, "test body").await.unwrap();
        assert_eq!(body, b"12345678".to_vec());

        let response = client.get(format!("{base}/over")).send().await.unwrap();
        assert!(response.content_length().is_none());
        let error = read_bounded_body(response, 7, "test body")
            .await
            .unwrap_err();
        assert_eq!(error, "test body exceeded 7 bytes");
    }

    #[tokio::test]
    async fn transport_failures_do_not_echo_request_url_secrets() {
        let server = spawn_http(|_| HttpReply::status("invalid", "")).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let error = client
            .get(format!("http://127.0.0.1:{}/?token=topsecret", server.port))
            .send()
            .await
            .unwrap_err();
        assert!(error
            .url()
            .is_some_and(|url| url.query() == Some("token=topsecret")));
        let message = format_transport_error(&error, "CDP");
        assert!(message.starts_with("CDP failed"), "{message}");
        assert!(!message.contains("topsecret"), "{message}");
    }

    #[test]
    fn headers_stay_on_origin_and_labels_hide_secrets() {
        let headers = vec![("Authorization".to_string(), "Bearer secret".to_string())];
        let endpoint = Endpoint::parse(
            "https://user:pass@example.com:8443/wd/hub?token=shh",
            headers.clone(),
            TrustOptions::default(),
        )
        .unwrap();

        assert_eq!(endpoint.label(), "https://example.com:8443");
        let default_port =
            Endpoint::parse("https://example.com", vec![], TrustOptions::default()).unwrap();
        assert_eq!(default_port.label(), "https://example.com:443");
        assert!(!endpoint.label().contains("user"));
        assert!(!endpoint.label().contains("pass"));
        assert!(!endpoint.label().contains("token"));

        let same = Url::parse("https://example.com:8443/status").unwrap();
        assert_eq!(endpoint.headers_for(&same), headers.as_slice());

        for other in [
            "https://other.example:8443/status",
            "https://example.com:9443/status",
            "http://example.com:8443/status",
            "ws://example.com:8443/session",
        ] {
            let target = Url::parse(other).unwrap();
            assert!(endpoint.headers_for(&target).is_empty(), "{other}");
        }
    }

    #[test]
    fn endpoint_headers_never_follow_a_guessed_port() {
        let headers = vec![("Authorization".to_string(), "Bearer secret".to_string())];
        let endpoint = Endpoint::parse(
            "https://grid.example/wd/hub",
            headers.clone(),
            TrustOptions::default(),
        )
        .unwrap();

        let discovery = Url::parse("https://grid.example:443/json/version").unwrap();
        assert_eq!(endpoint.headers_for(&discovery), headers.as_slice());

        for other in [
            "https://grid.example:9222/json/version",
            "http://grid.example:443/json/version",
            "https://other.example:443/json/version",
        ] {
            let target = Url::parse(other).unwrap();
            assert!(endpoint.headers_for(&target).is_empty(), "{other}");
        }

        let derived = Url::parse("wss://grid.example:443/session").unwrap();
        assert_eq!(endpoint.headers_for_derived(&derived), headers);
        let downgraded = Url::parse("ws://grid.example:443/session").unwrap();
        assert!(endpoint.headers_for_derived(&downgraded).is_empty());
    }

    #[test]
    fn derived_headers_need_a_matching_transport_pair() {
        let headers = vec![("Authorization".to_string(), "Bearer secret".to_string())];

        for (origin, target) in [
            (
                "http://grid.example:9222",
                "http://grid.example:9222/json/version",
            ),
            (
                "http://grid.example:9222",
                "ws://grid.example:9222/devtools/browser",
            ),
            (
                "https://grid.example:4443",
                "https://grid.example:4443/json/version",
            ),
            (
                "https://grid.example:4443",
                "wss://grid.example:4443/devtools/browser",
            ),
        ] {
            let origin = Url::parse(origin).unwrap();
            let target = Url::parse(target).unwrap();
            assert_eq!(
                headers_on_origin(&origin, &target, &headers),
                headers,
                "{origin} -> {target}"
            );
        }

        for (origin, target) in [
            (
                "http://grid.example:9222",
                "https://grid.example:9222/devtools/browser",
            ),
            (
                "http://grid.example:9222",
                "wss://grid.example:9222/devtools/browser",
            ),
            (
                "https://grid.example:4443",
                "http://grid.example:4443/devtools/browser",
            ),
            (
                "https://grid.example:4443",
                "ws://grid.example:4443/devtools/browser",
            ),
            (
                "http://grid.example:9222",
                "ws://grid.example:9223/devtools/browser",
            ),
            (
                "http://grid.example:9222",
                "ws://other.example:9222/devtools/browser",
            ),
        ] {
            let origin = Url::parse(origin).unwrap();
            let target = Url::parse(target).unwrap();
            assert!(
                headers_on_origin(&origin, &target, &headers).is_empty(),
                "{origin} -> {target}"
            );
        }
    }

    #[test]
    fn endpoint_parsing_keeps_paths_and_rejects_bad_targets() {
        let parsed = Endpoint::parse(
            " http://[::1]:9222/wd/hub?x=1 ",
            Vec::new(),
            TrustOptions::default(),
        )
        .unwrap();
        assert_eq!(parsed.url().path(), "/wd/hub");
        assert_eq!(parsed.url().query(), Some("x=1"));
        assert_eq!(parsed.label(), "http://[::1]:9222");
        assert!(parsed.explicit_port);
        assert!(
            Endpoint::parse(
                "https://example.com:443",
                Vec::new(),
                TrustOptions::default()
            )
            .unwrap()
            .explicit_port
        );
        assert!(
            !Endpoint::parse("https://example.com", Vec::new(), TrustOptions::default())
                .unwrap()
                .explicit_port
        );

        assert!(Endpoint::parse("0", Vec::new(), TrustOptions::default()).is_err());
        assert!(Endpoint::parse("ftp://example.com", Vec::new(), TrustOptions::default()).is_err());
        assert!(Endpoint::parse(
            "http://example.com/#frag",
            Vec::new(),
            TrustOptions::default()
        )
        .is_err());
        assert!(is_loopback_url(
            &Url::parse("http://127.0.0.1:4444/").unwrap()
        ));
        assert!(is_loopback_url(
            &Url::parse("http://localhost:4444/").unwrap()
        ));
        assert!(is_loopback_url(&Url::parse("http://[::1]:4444/").unwrap()));
        assert!(!is_loopback_url(
            &Url::parse("https://grid.example/wd/hub").unwrap()
        ));
        assert!(Endpoint::parse(
            "http://127.0.0.1:9222",
            vec![("bad name".to_string(), "value".to_string())],
            TrustOptions::default()
        )
        .is_err());
    }

    #[test]
    fn endpoint_parsing_rejects_reserved_headers() {
        for name in ["Sec-WebSocket-Key", "Transfer-Encoding", ":authority"] {
            let error = Endpoint::parse(
                "9222",
                vec![(name.to_string(), "x".to_string())],
                TrustOptions::default(),
            )
            .err()
            .expect("reserved header should fail");
            assert!(error.contains("reserved"), "{name}: {error}");
        }

        for (name, val) in [("Host", "localhost"), ("Authorization", "Bearer token")] {
            assert!(
                Endpoint::parse(
                    "9222",
                    vec![(name.to_string(), val.to_string())],
                    TrustOptions::default(),
                )
                .is_ok(),
                "{name} should be allowed"
            );
        }
    }

    #[tokio::test]
    async fn probe_with_timeout_honors_custom_connect_timeout_for_slow_cdp_ws() {
        async fn spawn_slow_cdp_ws(delay: Duration) -> (u16, tokio::task::JoinHandle<()>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let handle = tokio::spawn(async move {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::time::sleep(delay).await;
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                if let Some(Ok(Message::Text(text))) = ws.next().await {
                    let cmd: Value = serde_json::from_str(&text).unwrap();
                    // Answer with a CDP-shaped error (no BiDi `type` field) so probe classifies as CDP.
                    let reply = json!({
                        "id": cmd["id"],
                        "error": {"code": -32601, "message": "'session.status' wasn't found"}
                    });
                    let _ = ws.send(Message::Text(reply.to_string())).await;
                }
                let _ = tokio::time::timeout(Duration::from_millis(500), ws.next()).await;
            });
            (port, handle)
        }

        let (short_port, short_handle) = spawn_slow_cdp_ws(Duration::from_millis(350)).await;
        let short_ep = Endpoint::parse(
            &format!("ws://127.0.0.1:{short_port}/devtools/browser/slow"),
            Vec::new(),
            TrustOptions::default(),
        )
        .unwrap();
        let err = probe_with_timeout(&short_ep, Some(Duration::from_millis(100)))
            .await
            .err()
            .expect("short connect timeout should fail");
        assert!(err.contains("Timed out"), "{err}");
        let _ = short_handle.await;

        let (long_port, long_handle) = spawn_slow_cdp_ws(Duration::from_millis(300)).await;
        let long_ep = Endpoint::parse(
            &format!("ws://127.0.0.1:{long_port}/devtools/browser/slow"),
            Vec::new(),
            TrustOptions::default(),
        )
        .unwrap();
        let probed = probe_with_timeout(&long_ep, Some(Duration::from_secs(2)))
            .await
            .expect("raised connect timeout should classify CDP");
        assert!(matches!(probed, Probe::Cdp(_)));
        probed.close().await;
        let _ = long_handle.await;
    }
}
