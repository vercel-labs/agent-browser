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
}

impl Failure {
    fn retry(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: false,
        }
    }

    fn terminal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            terminal: true,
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
pub async fn probe(endpoint: &Endpoint) -> Result<Probe, String> {
    match probe_inner(endpoint).await {
        Ok(probe) => Ok(probe),
        Err(failure) => Err(endpoint.redact(&failure.message)),
    }
}

async fn probe_inner(endpoint: &Endpoint) -> Result<Probe, Failure> {
    match endpoint.url().scheme() {
        "ws" | "wss" => probe_websocket(endpoint, endpoint.url(), true).await,
        "http" | "https" if !endpoint.explicit_port && is_root_path(endpoint.url()) => {
            probe_http_root(endpoint).await
        }
        "http" | "https" => probe_http_endpoint(endpoint).await,
        scheme => Err(Failure::terminal(format!(
            "Unsupported endpoint scheme '{scheme}'"
        ))),
    }
}

/// Probes a root HTTP(S) endpoint without a port: the root as a WebSocket, then
/// CDP discovery on the default port, WebDriver, and a BiDi session.
async fn probe_http_root(endpoint: &Endpoint) -> Result<Probe, Failure> {
    let root = endpoint.websocket_root();
    let ws_error = match probe_websocket(endpoint, &root, false).await {
        Ok(probe) => return Ok(probe),
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) => failure.message,
    };

    let (cdp_failure, credentials_rejected) =
        match BrowserManager::resolve_cdp_target_with_http_discovery(
            endpoint.url().as_str(),
            Some(endpoint.headers().to_vec()),
            endpoint.trust(),
        )
        .await
        {
            Ok(prepared) => return Ok(Probe::Cdp(prepared)),
            Err(error) => classify_cdp_failure(error),
        };
    if cdp_failure.terminal {
        return Err(cdp_failure);
    }

    let webdriver_error = match probe_webdriver(endpoint).await {
        Ok(WebDriverProbe::Ready) => return Ok(Probe::WebDriver),
        Ok(WebDriverProbe::Unrecognized) => None,
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) => Some(failure.message),
    };

    let bidi_url = session_url(&root);
    let bidi_error = match probe_websocket(endpoint, &bidi_url, false).await {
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
async fn probe_http_endpoint(endpoint: &Endpoint) -> Result<Probe, Failure> {
    let (cdp_failure, credentials_rejected) =
        match BrowserManager::resolve_cdp_target_with_discovery(
            endpoint.url().as_str(),
            Some(endpoint.headers().to_vec()),
            endpoint.trust(),
            endpoint.explicit_port,
        )
        .await
        {
            Ok(prepared) => return Ok(Probe::Cdp(prepared)),
            Err(error) => classify_cdp_failure(error),
        };
    if cdp_failure.terminal {
        return Err(cdp_failure);
    }

    let webdriver_error = match probe_webdriver(endpoint).await {
        Ok(WebDriverProbe::Ready) => return Ok(Probe::WebDriver),
        Ok(WebDriverProbe::Unrecognized) => None,
        Err(failure) if failure.terminal => return Err(failure),
        Err(failure) => Some(failure.message),
    };

    let bidi_url = endpoint.direct_bidi_url();
    let bidi_error = match probe_websocket(endpoint, &bidi_url, false).await {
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
    if is_tls_error(&error) {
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
) -> Result<Probe, Failure> {
    let mut selected = target.clone();
    let mut headers = endpoint.headers_for_derived(&selected);
    let mut stream = match dial_websocket(endpoint, &selected, &headers).await {
        Ok(stream) => stream,
        Err(failure) if !failure.terminal && allow_session_fallback && is_root_path(target) => {
            selected = session_url(target);
            headers = endpoint.headers_for_derived(&selected);
            dial_websocket(endpoint, &selected, &headers).await?
        }
        Err(failure) => return Err(failure),
    };

    match classify_websocket(&mut stream, &endpoint.label()).await? {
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

async fn dial_websocket(
    endpoint: &Endpoint,
    target: &Url,
    headers: &[(String, String)],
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
    match tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async_tls_with_config(request, Some(config), false, connector),
    )
    .await
    {
        Ok(Ok((stream, _))) => Ok(stream),
        Ok(Err(error)) => Err(websocket_failure(error, &label)),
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

async fn classify_websocket(stream: &mut WsStream, label: &str) -> Result<Wire, Failure> {
    let status = probe_command(
        stream,
        1,
        json!({"id": 1, "method": "session.status", "params": {}}),
        label,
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
) -> Result<Value, Failure> {
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let remaining = deadline.saturating_duration_since(Instant::now());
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

async fn probe_webdriver(endpoint: &Endpoint) -> Result<WebDriverProbe, Failure> {
    let url = endpoint.appended_path("status");
    let label = endpoint.label();
    let builder = crate::tls::apply_to_reqwest(reqwest::Client::builder(), endpoint.trust())
        .map_err(|error| Failure::terminal(format!("Endpoint TLS error: {error}")))?;
    let client = builder
        .timeout(PROBE_TIMEOUT)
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
    let response = request
        .send()
        .await
        .map_err(|error| request_failure(error, &label))?;

    let status = response.status().as_u16();
    if matches!(status, 401 | 403) {
        return Err(Failure::terminal(authentication_failure(status, &label)));
    }
    if status != 200 {
        return Ok(WebDriverProbe::Unrecognized);
    }

    let body = match read_probe_body(response, &label).await {
        Ok(body) => body,
        Err(failure) => return Err(failure),
    };
    let Ok(body) = serde_json::from_slice::<Value>(&body) else {
        return Ok(WebDriverProbe::Unrecognized);
    };
    let value = &body["value"];
    match value.get("ready").and_then(Value::as_bool) {
        Some(true) => Ok(WebDriverProbe::Ready),
        Some(false) => Err(Failure::terminal(format!(
            "WebDriver endpoint at {label} is not ready"
        ))),
        None => Ok(WebDriverProbe::Unrecognized),
    }
}

/// Reads a `/status` body up to [`MAX_PROBE_BODY`] bytes before parsing it.
async fn read_probe_body(mut response: reqwest::Response, label: &str) -> Result<Vec<u8>, Failure> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| request_failure(error, label))?
    {
        if body.len() + chunk.len() > MAX_PROBE_BODY {
            return Err(Failure::retry(format!(
                "WebDriver status response from {label} exceeded {MAX_PROBE_BODY} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn request_failure(error: reqwest::Error, label: &str) -> Failure {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    while let Some(current) = cause {
        if let Some(tls) = current.downcast_ref::<rustls::Error>() {
            return Failure::terminal(format!("Endpoint TLS error: {tls}"));
        }
        cause = current.source();
    }
    Failure::retry(format!(
        "WebDriver status request to {label} failed: {}",
        error.without_url()
    ))
}

fn authentication_failure(status: u16, label: &str) -> String {
    format!("Endpoint authentication failed (HTTP {status}) at {label}")
}

fn is_tls_error(error: &str) -> bool {
    error.starts_with("CDP TLS error:") || error.starts_with("Endpoint TLS error:")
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
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    use tokio_tungstenite::tungstenite::Message;

    #[derive(Clone)]
    enum FakeWire {
        Cdp,
        Bidi { bound: bool },
        BidiError { code: String, message: String },
    }

    #[derive(Clone)]
    struct Recorded {
        path: String,
        headers: Vec<(String, String)>,
    }

    struct FakeServer {
        port: u16,
        records: Arc<StdMutex<Vec<Recorded>>>,
        messages: Arc<StdMutex<Vec<(String, u64)>>>,
        task: JoinHandle<()>,
    }

    impl Drop for FakeServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[derive(Clone)]
    struct HttpConfig {
        version_ws: Option<String>,
        status: Option<(String, u16, Value)>,
        routes: Vec<(String, FakeWire)>,
        records: Arc<StdMutex<Vec<Recorded>>>,
        messages: Arc<StdMutex<Vec<(String, u64)>>>,
    }

    async fn http_server(
        version_ws: Option<&str>,
        status: Option<(&str, u16, Value)>,
        routes: Vec<(&str, FakeWire)>,
    ) -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let records = Arc::new(StdMutex::new(Vec::new()));
        let messages = Arc::new(StdMutex::new(Vec::new()));
        let config = HttpConfig {
            version_ws: version_ws.map(|path| format!("ws://127.0.0.1:{port}{path}")),
            status: status.map(|(path, code, body)| (path.to_string(), code, body)),
            routes: routes
                .into_iter()
                .map(|(path, wire)| (path.to_string(), wire))
                .collect(),
            records: records.clone(),
            messages: messages.clone(),
        };
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let config = config.clone();
                tokio::spawn(async move {
                    handle_http(stream, config).await;
                });
            }
        });
        FakeServer {
            port,
            records,
            messages,
            task,
        }
    }

    async fn ws_server(wire: FakeWire) -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let records = Arc::new(StdMutex::new(Vec::new()));
        let messages = Arc::new(StdMutex::new(Vec::new()));
        let task = tokio::spawn({
            let records = records.clone();
            let messages = messages.clone();
            async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let wire = wire.clone();
                    let records = records.clone();
                    let messages = messages.clone();
                    tokio::spawn(async move {
                        serve_websocket(stream, wire, records, messages).await;
                    });
                }
            }
        });
        FakeServer {
            port,
            records,
            messages,
            task,
        }
    }

    async fn handle_http(mut stream: TcpStream, config: HttpConfig) {
        let Some(head) = peek_head(&stream).await else {
            return;
        };
        if head.is_empty() {
            return;
        }
        let path = request_path(&head);
        let websocket = is_websocket(&head);

        if websocket {
            let route = config
                .routes
                .iter()
                .find(|(route, _)| route == &path)
                .map(|(_, wire)| wire.clone());
            if let Some(wire) = route {
                serve_websocket(stream, wire, config.records, config.messages).await;
                return;
            }
            record(&config.records, &path, &head);
            drain_head(&mut stream).await;
            respond(&mut stream, 404, "").await;
            return;
        }

        record(&config.records, &path, &head);
        drain_head(&mut stream).await;

        if path == "/json/version" {
            if let Some(ws) = &config.version_ws {
                let body = json!({ "webSocketDebuggerUrl": ws }).to_string();
                respond(&mut stream, 200, &body).await;
                return;
            }
        }
        if let Some((route, code, body)) = &config.status {
            if route == &path {
                respond(&mut stream, *code, &body.to_string()).await;
                return;
            }
        }
        respond(&mut stream, 404, "").await;
    }

    async fn serve_websocket(
        stream: TcpStream,
        wire: FakeWire,
        records: Arc<StdMutex<Vec<Recorded>>>,
        messages: Arc<StdMutex<Vec<(String, u64)>>>,
    ) {
        let handshake = accept_hdr_async(stream, move |request: &Request, response: Response| {
            let path = request.uri().path().to_string();
            let headers = request
                .headers()
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_string(),
                        value.to_str().unwrap_or_default().to_string(),
                    )
                })
                .collect();
            records.lock().unwrap().push(Recorded { path, headers });
            Ok(response)
        })
        .await;
        let Ok(mut stream) = handshake else {
            return;
        };

        while let Some(Ok(message)) = stream.next().await {
            let Message::Text(text) = message else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let id = value.get("id").and_then(Value::as_u64).unwrap_or(0);
            let method = value
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            messages.lock().unwrap().push((method.clone(), id));
            let reply = match (wire.clone(), method.as_str()) {
                (FakeWire::Cdp, "session.status") => json!({
                    "id": id,
                    "error": {"code": -32601, "message": "'session.status' wasn't found"}
                }),
                (FakeWire::Cdp, _) => json!({"id": id, "result": {}}),
                (FakeWire::Bidi { .. }, "session.status") => json!({
                    "type": "success",
                    "id": id,
                    "result": {"ready": true, "message": ""}
                }),
                (FakeWire::Bidi { bound: true }, "browsingContext.getTree") => json!({
                    "type": "success",
                    "id": id,
                    "result": {"contexts": []}
                }),
                (FakeWire::Bidi { bound: false }, "browsingContext.getTree") => json!({
                    "type": "error",
                    "id": id,
                    "error": "invalid session id",
                    "message": "no session"
                }),
                (FakeWire::BidiError { code, message }, "browsingContext.getTree") => json!({
                    "type": "error",
                    "id": id,
                    "error": code,
                    "message": message
                }),
                (FakeWire::BidiError { .. }, "session.status") => json!({
                    "type": "success",
                    "id": id,
                    "result": {"ready": true, "message": ""}
                }),
                (FakeWire::Bidi { .. }, _) | (FakeWire::BidiError { .. }, _) => {
                    json!({"type": "success", "id": id, "result": {}})
                }
            };
            if stream.send(Message::Text(reply.to_string())).await.is_err() {
                return;
            }
        }
    }

    async fn peek_head(stream: &TcpStream) -> Option<Vec<u8>> {
        let mut buffer = vec![0u8; 8192];
        for _ in 0..200 {
            let read = stream.peek(&mut buffer).await.ok()?;
            if read == 0 {
                return Some(Vec::new());
            }
            let head = &buffer[..read];
            if head.windows(4).any(|window| window == b"\r\n\r\n") {
                return Some(head.to_vec());
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        Some(Vec::new())
    }

    async fn drain_head(stream: &mut TcpStream) {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 512];
        while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => bytes.extend_from_slice(&chunk[..read]),
            }
            if bytes.len() > 64 * 1024 {
                break;
            }
        }
    }

    async fn respond(stream: &mut TcpStream, code: u16, body: &str) {
        let reason = match code {
            200 => "OK",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            _ => "Error",
        };
        let response = format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    fn record(records: &Arc<StdMutex<Vec<Recorded>>>, path: &str, head: &[u8]) {
        records.lock().unwrap().push(Recorded {
            path: path.to_string(),
            headers: parse_headers(head),
        });
    }

    fn parse_headers(head: &[u8]) -> Vec<(String, String)> {
        let text = String::from_utf8_lossy(head);
        text.lines()
            .skip(1)
            .take_while(|line| !line.is_empty())
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.trim().to_string(), value.trim().to_string()))
            })
            .collect()
    }

    fn request_path(head: &[u8]) -> String {
        let text = String::from_utf8_lossy(head);
        text.lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/")
            .split('?')
            .next()
            .unwrap_or("/")
            .to_string()
    }

    fn is_websocket(head: &[u8]) -> bool {
        String::from_utf8_lossy(head)
            .to_ascii_lowercase()
            .contains("\r\nupgrade: websocket")
    }

    fn paths(server: &FakeServer) -> Vec<String> {
        server
            .records
            .lock()
            .unwrap()
            .iter()
            .map(|record| record.path.clone())
            .collect()
    }

    fn messages(server: &FakeServer) -> Vec<(String, u64)> {
        server.messages.lock().unwrap().clone()
    }

    fn endpoint(target: &str) -> Endpoint {
        Endpoint::parse(target, Vec::new(), TrustOptions::default()).unwrap()
    }

    #[tokio::test]
    async fn bare_port_json_version_probes_cdp() {
        let server = http_server(
            Some("/devtools/browser/test"),
            None,
            vec![("/devtools/browser/test", FakeWire::Cdp)],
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
        let server = http_server(
            None,
            Some((
                "/wd/hub/status",
                200,
                json!({"value": {"ready": true, "message": ""}}),
            )),
            vec![],
        )
        .await;
        let target = format!("http://127.0.0.1:{}/wd/hub", server.port);
        let probe = probe(&endpoint(&target)).await.unwrap();
        assert!(matches!(probe, Probe::WebDriver));
        assert!(paths(&server).iter().any(|path| path == "/wd/hub/status"));
    }

    #[tokio::test]
    async fn root_http_endpoint_without_explicit_port_probes_webdriver() {
        let server = http_server(
            None,
            Some(("/status", 200, json!({"value": {"ready": true}}))),
            vec![],
        )
        .await;
        let mut endpoint = endpoint(&format!("http://127.0.0.1:{}", server.port));
        endpoint.explicit_port = false;
        let probe = probe(&endpoint).await.unwrap();
        assert!(matches!(probe, Probe::WebDriver));
        assert!(paths(&server).iter().any(|path| path == "/status"));
    }

    #[tokio::test]
    async fn root_http_endpoint_without_explicit_port_probes_cdp_discovery() {
        let server = http_server(
            Some("/devtools/browser/root"),
            Some(("/status", 200, json!({"value": {"ready": true}}))),
            vec![("/devtools/browser/root", FakeWire::Cdp)],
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
    async fn webdriver_status_not_ready_is_terminal() {
        let server = http_server(
            None,
            Some((
                "/status",
                200,
                json!({"value": {
                    "ready": false,
                    "message": "starting token=topsecret <b>retry</b>"
                }}),
            )),
            vec![],
        )
        .await;
        let target = format!("http://127.0.0.1:{}", server.port);
        let endpoint = endpoint(&target);
        let error = match probe(&endpoint).await {
            Ok(_) => panic!("a not-ready server must stop the probe"),
            Err(error) => error,
        };
        assert_eq!(
            error,
            format!("WebDriver endpoint at {} is not ready", endpoint.label())
        );
        assert!(!error.contains("starting"), "{error}");
        assert!(!error.contains("topsecret"), "{error}");
        assert!(!paths(&server).iter().any(|path| path == "/session"));
    }

    #[tokio::test]
    async fn webdriver_auth_failure_is_terminal() {
        let server = http_server(
            None,
            Some(("/status", 401, json!({"value": {"ready": false}}))),
            vec![],
        )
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
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let records = Arc::new(StdMutex::new(Vec::new()));
        let messages = Arc::new(StdMutex::new(Vec::new()));
        let task = tokio::spawn({
            let records = records.clone();
            async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let records = records.clone();
                    tokio::spawn(async move {
                        let Some(head) = peek_head(&stream).await else {
                            return;
                        };
                        if head.is_empty() {
                            return;
                        }
                        let path = request_path(&head);
                        record(&records, &path, &head);
                        drain_head(&mut stream).await;
                        match path.as_str() {
                            "/json/version" => respond(&mut stream, 403, "").await,
                            "/wd/hub/status" => {
                                let body = json!({"value": {"ready": true}}).to_string();
                                respond(&mut stream, 200, &body).await
                            }
                            _ => respond(&mut stream, 404, "").await,
                        }
                    });
                }
            }
        });
        let server = FakeServer {
            port,
            records,
            messages,
            task,
        };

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
        let server = http_server(
            None,
            None,
            vec![("/session", FakeWire::Bidi { bound: false })],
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
        let ids: Vec<u64> = messages(&server).into_iter().map(|(_, id)| id).collect();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(
            paths(&server)
                .iter()
                .filter(|path| path.as_str() == "/session")
                .count(),
            1
        );
        let record = server
            .records
            .lock()
            .unwrap()
            .iter()
            .find(|record| record.path == "/session")
            .cloned()
            .unwrap();
        assert!(record.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("authorization") && value == "Bearer token"
        }));
    }

    #[tokio::test]
    async fn http_fallback_keeps_the_base_path_for_bidi() {
        let server = http_server(
            None,
            None,
            vec![("/proxy/session", FakeWire::Bidi { bound: false })],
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
        let server = http_server(
            None,
            None,
            vec![("/session", FakeWire::Bidi { bound: false })],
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
        let server = ws_server(FakeWire::Bidi { bound: true }).await;
        let target = format!("ws://127.0.0.1:{}/custom/proxy/path", server.port);
        let probe = probe(&endpoint(&target)).await.unwrap();
        match &probe {
            Probe::Bidi { bound, .. } => assert!(bound),
            _ => panic!("expected a BiDi probe"),
        }
        assert_eq!(paths(&server), vec!["/custom/proxy/path".to_string()]);
        probe.close().await;
        assert!(!messages(&server)
            .iter()
            .any(|(method, _)| method == "session.end"));
    }

    #[tokio::test]
    async fn direct_websocket_path_can_be_cdp() {
        let server = ws_server(FakeWire::Cdp).await;
        let target = format!("ws://127.0.0.1:{}/custom/cdp", server.port);
        let Probe::Cdp(prepared) = probe(&endpoint(&target)).await.unwrap() else {
            panic!("expected a CDP probe");
        };
        assert_eq!(prepared.ws_url(), target.as_str());
        assert_eq!(paths(&server).len(), 1);
        prepared.close().await;
    }

    #[tokio::test]
    async fn upstream_errors_do_not_echo_endpoint_secrets() {
        let server = http_server(
            None,
            Some((
                "/status",
                200,
                json!({"value": {
                    "ready": false,
                    "message": "rejected token=topsecret pass=hunter2"
                }}),
            )),
            vec![],
        )
        .await;
        let target = format!(
            "http://user:hunter2@127.0.0.1:{}/?token=topsecret",
            server.port
        );
        let error = match probe(&endpoint(&target)).await {
            Ok(_) => panic!("a not-ready server must stop the probe"),
            Err(error) => error,
        };
        assert!(error.contains("not ready"), "{error}");
        assert!(!error.contains("topsecret"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }

    #[tokio::test]
    async fn bidi_probe_errors_do_not_echo_endpoint_secrets() {
        let server = ws_server(FakeWire::BidiError {
            code: "unknown command".to_string(),
            message: "echo topsecret".to_string(),
        })
        .await;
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
        let server = ws_server(FakeWire::BidiError {
            code: "x token=topsecret".to_string(),
            message: String::new(),
        })
        .await;
        let target = format!("ws://127.0.0.1:{}/custom/path", server.port);
        let error = match probe(&endpoint(&target)).await {
            Ok(_) => panic!("a malformed BiDi error code must fail the probe"),
            Err(error) => error,
        };
        assert!(error.contains("protocol error"), "{error}");
        assert!(!error.contains("topsecret"), "{error}");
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
        assert!(Endpoint::parse(
            "http://127.0.0.1:9222",
            vec![("bad name".to_string(), "value".to_string())],
            TrustOptions::default()
        )
        .is_err());
    }
}
