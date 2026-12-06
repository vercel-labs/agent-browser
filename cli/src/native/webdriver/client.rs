use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use reqwest::Method;
use serde_json::{json, Value};
use tokio::time::Instant;
use url::Url;

use crate::native::connect::Endpoint;
use crate::tls::{apply_to_reqwest, TrustOptions};

/// The key a W3C WebDriver payload uses for an element reference.
pub const ELEMENT_KEY: &str = "element-6066-11e4-a52e-4f735466cecf";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_REDIRECTS: usize = 10;
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SMALL_RESPONSE: usize = 2 * 1024 * 1024;
const MAX_LARGE_RESPONSE: usize = 64 * 1024 * 1024;
const MAX_DETAIL_CHARS: usize = 512;
const MAX_ERROR_CODE_CHARS: usize = 64;
const INVALID_SESSION_ID: &str = "invalid session id";
const INVALID_ARGUMENT: &str = "invalid argument";
const SESSION_NOT_CREATED: &str = "session not created";
const UNKNOWN_ERROR: &str = "unknown error";
const REDACTED: &str = "<redacted>";
const SECRET_KEYS: [&str; 10] = [
    "authorization",
    "token",
    "access_token",
    "api_key",
    "apikey",
    "key",
    "password",
    "passwd",
    "secret",
    "cookie",
];

/// A failure talking to a WebDriver endpoint. `error` is the W3C error code when
/// the endpoint sent one, and Display renders the message the CLI shows. The
/// transport and capability flags are decided when the error is built, so no
/// caller has to read message text to classify it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError {
    pub error: Option<String>,
    status: Option<u16>,
    message: String,
    transport_lost: bool,
    rejects_bidi: bool,
}

impl ProtocolError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            error: None,
            status: None,
            message: message.into(),
            transport_lost: false,
            rejects_bidi: false,
        }
    }

    /// A failure to send or read the request itself, which leaves the session state unknown.
    fn transport(message: impl Into<String>) -> Self {
        Self {
            transport_lost: true,
            ..Self::new(message)
        }
    }

    /// An HTTP status failure, which never includes the response body.
    fn status(code: u16) -> Self {
        Self {
            status: Some(code),
            message: format!("WebDriver request failed with HTTP {}", code),
            ..Self::new("")
        }
    }

    /// A W3C command error, with a code validated to a known shape. `message` is
    /// only kept for paths whose text is useful; sensitive paths drop it but still
    /// classify the raw text at construction.
    fn command(code: &str, message: &str, status: u16, path: &str) -> Self {
        let error = if valid_error_code(code) {
            code.to_string()
        } else {
            UNKNOWN_ERROR.to_string()
        };
        Self {
            rejects_bidi: path == "/session" && classify_capability_rejection(&error, message),
            message: if suppresses_driver_message(path) {
                String::new()
            } else {
                sanitize_detail(message)
            },
            error: Some(error),
            status: Some(status),
            transport_lost: false,
        }
    }

    fn is_authentication_failure(&self) -> bool {
        matches!(self.status, Some(401 | 403))
    }

    /// Whether the driver confirmed the session no longer exists, so teardown is already done.
    fn is_gone(&self) -> bool {
        self.error.as_deref() == Some(INVALID_SESSION_ID)
    }

    /// Whether session creation was refused over the BiDi capability, so retrying
    /// without it can succeed. Computed from the raw driver text at construction.
    pub(crate) fn rejects_bidi_capability(&self) -> bool {
        self.rejects_bidi
    }
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.error {
            Some(error) if self.message.is_empty() => write!(f, "{}", error),
            Some(error) => write!(f, "{}: {}", error, self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

impl From<ProtocolError> for String {
    fn from(error: ProtocolError) -> Self {
        error.to_string()
    }
}

/// A WebDriver session on a local driver or a remote endpoint, reached through
/// the endpoint's base path with its headers and TLS trust.
pub struct WebDriverClient {
    client: reqwest::Client,
    base_url: Url,
    session_id: Option<String>,
    capabilities: Value,
    timeout: Duration,
    dead: std::sync::atomic::AtomicBool,
}

impl WebDriverClient {
    /// Opens a W3C session on `endpoint` with `capabilities` as `alwaysMatch`.
    pub async fn new_session(
        endpoint: &Endpoint,
        capabilities: Value,
    ) -> Result<Self, ProtocolError> {
        let mut session = Self::from_endpoint(endpoint)?;
        let capabilities = if capabilities.get("alwaysMatch").is_some()
            || capabilities.get("firstMatch").is_some()
        {
            capabilities
        } else {
            json!({"alwaysMatch": capabilities})
        };
        let body = json!({"capabilities": capabilities});
        let response = session
            .request(Method::POST, "/session", Some(&body))
            .await?;

        let session_id = response
            .get("value")
            .and_then(|value| value.get("sessionId"))
            .and_then(Value::as_str)
            .ok_or_else(|| ProtocolError::new("No sessionId in response"))?
            .to_string();
        session.session_id = Some(session_id);
        session.capabilities = response
            .get("value")
            .and_then(|value| value.get("capabilities"))
            .cloned()
            .unwrap_or(Value::Null);
        Ok(session)
    }

    fn from_endpoint(endpoint: &Endpoint) -> Result<Self, ProtocolError> {
        Ok(Self {
            client: http_client(endpoint.trust(), endpoint.headers())?,
            base_url: endpoint.url().clone(),
            session_id: None,
            capabilities: Value::Null,
            timeout: REQUEST_TIMEOUT,
            dead: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The capabilities the driver negotiated for the session.
    pub fn negotiated_capabilities(&self) -> &Value {
        &self.capabilities
    }

    /// A client for tests that never reaches a driver.
    #[cfg(test)]
    pub fn new_stub() -> Self {
        Self::stub(1, None)
    }

    /// A client for tests on `port` that already has a session.
    #[cfg(test)]
    pub fn new_stub_with_session(port: u16, session_id: String) -> Self {
        Self::stub(port, Some(session_id))
    }

    #[cfg(test)]
    fn stub(port: u16, session_id: Option<String>) -> Self {
        Self {
            client: http_client(&TrustOptions::default(), &[]).expect("a test HTTP client builds"),
            base_url: local_url(port),
            session_id,
            capabilities: Value::Null,
            timeout: REQUEST_TIMEOUT,
            dead: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Deletes the session within a bounded cleanup budget.
    ///
    /// A session the driver already dropped counts as closed; a real network or
    /// server failure is reported so teardown is not silently skipped.
    pub async fn delete_session(&mut self) -> Result<(), String> {
        let Some(session_id) = self.session_id.take() else {
            return Ok(());
        };
        let path = format!("/session/{session_id}");
        match tokio::time::timeout(CLEANUP_TIMEOUT, self.request(Method::DELETE, &path, None)).await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) if error.is_gone() => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("Timed out deleting the WebDriver session".to_string()),
        }
    }

    pub async fn navigate(&self, url: &str) -> Result<(), String> {
        self.call(Method::POST, "/url", Some(&json!({"url": url})))
            .await?;
        Ok(())
    }

    pub async fn get_window_handles(&self) -> Result<Vec<String>, String> {
        let response = self.call(Method::GET, "/window/handles", None).await?;
        serde_json::from_value(response["value"].clone())
            .map_err(|e| format!("Invalid window handles response: {}", e))
    }

    pub async fn get_url(&self) -> Result<String, String> {
        let response = self.call(Method::GET, "/url", None).await?;
        Ok(response["value"].as_str().unwrap_or("").to_string())
    }

    pub async fn get_title(&self) -> Result<String, String> {
        let response = self.call(Method::GET, "/title", None).await?;
        Ok(response["value"].as_str().unwrap_or("").to_string())
    }

    pub async fn find_element(&self, using: &str, value: &str) -> Result<String, String> {
        let response = self
            .call(
                Method::POST,
                "/element",
                Some(&json!({"using": using, "value": value})),
            )
            .await
            .map_err(|error| locator_error(error, using, value))?;
        let element_value = response.get("value").ok_or("No element in response")?;
        element_id_from_value(element_value)
    }

    /// Clicks an element with the driver's Element Click, which selects an `<option>` in a select.
    pub async fn click_element(&self, element_id: &str) -> Result<(), String> {
        self.call(
            Method::POST,
            &format!("/element/{}/click", element_id),
            Some(&json!({})),
        )
        .await?;
        Ok(())
    }

    /// Switches to the child frame `element` of the current frame, or to the top-level frame for `None`.
    pub async fn switch_to_frame(&self, element: Option<&str>) -> Result<(), String> {
        let id = element.map_or(Value::Null, |e| json!({ ELEMENT_KEY: e }));
        self.call(Method::POST, "/frame", Some(&json!({"id": id})))
            .await?;
        Ok(())
    }

    pub async fn switch_to_parent_frame(&self) -> Result<(), String> {
        self.call(Method::POST, "/frame/parent", Some(&json!({})))
            .await?;
        Ok(())
    }

    pub async fn send_keys(&self, element_id: &str, text: &str) -> Result<(), String> {
        self.call(
            Method::POST,
            &format!("/element/{}/value", element_id),
            Some(&json!({"text": text})),
        )
        .await?;
        Ok(())
    }

    pub async fn clear_element(&self, element_id: &str) -> Result<(), String> {
        self.call(
            Method::POST,
            &format!("/element/{}/clear", element_id),
            Some(&json!({})),
        )
        .await?;
        Ok(())
    }

    pub async fn execute_script(&self, script: &str, args: Vec<Value>) -> Result<Value, String> {
        let response = self
            .call(
                Method::POST,
                "/execute/sync",
                Some(&json!({"script": script, "args": args})),
            )
            .await?;
        Ok(response.get("value").cloned().unwrap_or(Value::Null))
    }

    pub async fn screenshot(&self) -> Result<String, String> {
        let response = self.call(Method::GET, "/screenshot", None).await?;
        Ok(response["value"].as_str().unwrap_or("").to_string())
    }

    /// Screenshots one element, which the session must already be switched into.
    pub async fn element_screenshot(&self, element_id: &str) -> Result<String, String> {
        let response = self
            .call(
                Method::GET,
                &format!("/element/{}/screenshot", element_id),
                None,
            )
            .await?;
        Ok(response["value"].as_str().unwrap_or("").to_string())
    }

    pub async fn get_cookies(&self) -> Result<Value, String> {
        let response = self.call(Method::GET, "/cookie", None).await?;
        Ok(response.get("value").cloned().unwrap_or(Value::Null))
    }

    pub async fn get_page_source(&self) -> Result<String, String> {
        let response = self.call(Method::GET, "/source", None).await?;
        Ok(response["value"].as_str().unwrap_or("").to_string())
    }

    pub async fn back(&self) -> Result<(), String> {
        self.call(Method::POST, "/back", Some(&json!({}))).await?;
        Ok(())
    }

    pub async fn forward(&self) -> Result<(), String> {
        self.call(Method::POST, "/forward", Some(&json!({})))
            .await?;
        Ok(())
    }

    pub async fn refresh(&self) -> Result<(), String> {
        self.call(Method::POST, "/refresh", Some(&json!({})))
            .await?;
        Ok(())
    }

    /// Reads whether the endpoint is ready to create sessions.
    pub async fn status(endpoint: &Endpoint) -> Result<bool, String> {
        let client = Self::from_endpoint(endpoint).map_err(String::from)?;
        let response = client
            .request(Method::GET, "/status", None)
            .await
            .map_err(String::from)?;
        response["value"]["ready"]
            .as_bool()
            .ok_or_else(|| "Invalid WebDriver status response: missing value.ready".to_string())
    }

    /// Polls the endpoint until it is ready or the timeout expires.
    pub async fn wait_until_ready(endpoint: &Endpoint, timeout: Duration) -> Result<(), String> {
        let client = Self::from_endpoint(endpoint).map_err(String::from)?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, client.request(Method::GET, "/status", None))
                .await
            {
                Ok(Ok(response)) if response["value"]["ready"].as_bool() == Some(true) => {
                    return Ok(())
                }
                Ok(Err(error)) if error.is_authentication_failure() => {
                    return Err(error.to_string())
                }
                _ => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(READY_POLL_INTERVAL.min(remaining)).await;
        }
        Err("Timed out waiting for the WebDriver endpoint to become ready".to_string())
    }

    pub fn session_id_pub(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Dispatches W3C action sequences to the client's current session.
    pub async fn execute_actions(&self, actions: &Value) -> Result<(), String> {
        self.call(Method::POST, "/actions", Some(actions)).await?;
        Ok(())
    }

    /// Returns the active session id.
    pub fn session_id(&self) -> Result<&str, String> {
        self.session_id
            .as_deref()
            .ok_or_else(|| "No active WebDriver session".to_string())
    }

    /// Returns the endpoint's base URL.
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// Whether a previous session request proved the session is gone or the endpoint is unreachable.
    pub fn is_dead(&self) -> bool {
        self.dead.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sends a W3C command for the active session.
    pub async fn call(
        &self,
        method: Method,
        session_path: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let path = format!("/session/{}{}", self.session_id()?, session_path);
        match self.request(method, &path, body).await {
            Ok(value) => Ok(value),
            Err(err) => {
                if err.is_gone() || err.transport_lost {
                    self.dead.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Err(String::from(err))
            }
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, ProtocolError> {
        let mut request = self
            .client
            .request(method, self.endpoint_url(path))
            .timeout(self.timeout);
        if let Some(body) = body {
            request = request.json(body);
        }

        let resp = request.send().await.map_err(send_error)?;
        let status = resp.status();
        let json_body = match read_body(resp, response_limit(path)).await {
            Ok(body) => body,
            Err(error) if !status.is_success() => {
                return Err(ProtocolError {
                    transport_lost: error.transport_lost,
                    ..ProtocolError::status(status.as_u16())
                });
            }
            Err(error) => return Err(error),
        };

        if json_body.trim().is_empty() {
            if !status.is_success() {
                return Err(ProtocolError::status(status.as_u16()));
            }
            return Ok(json!({}));
        }

        let response: Value = match serde_json::from_str(&json_body) {
            Ok(response) => response,
            Err(error) => {
                return Err(if !status.is_success() {
                    ProtocolError::status(status.as_u16())
                } else if suppresses_driver_message(path) {
                    ProtocolError::new(format!("Invalid JSON response: {error}"))
                } else {
                    ProtocolError::new(format!(
                        "Invalid JSON response: {} (body: {})",
                        error,
                        sanitize_detail(&json_body)
                    ))
                });
            }
        };
        if !status.is_success() {
            if let Some(error) = response["value"].get("error") {
                let code = error.as_str().unwrap_or_default();
                let message = response["value"]["message"].as_str().unwrap_or_default();
                return Err(ProtocolError::command(code, message, status.as_u16(), path));
            }
            return Err(ProtocolError::status(status.as_u16()));
        }
        Ok(response)
    }

    fn endpoint_url(&self, path: &str) -> Url {
        let mut url = self.base_url.clone();
        let base = url.path().trim_end_matches('/');
        url.set_path(&format!("{}{}", base, path));
        url
    }
}

#[cfg(test)]
fn local_url(port: u16) -> Url {
    Url::parse(&format!("http://127.0.0.1:{}/", port)).expect("a loopback URL is valid")
}

/// Follows a redirect only while it keeps the endpoint's origin, so headers such
/// as `Authorization` never reach another host.
fn redirect_policy() -> Policy {
    Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|first| first.origin() == attempt.url().origin());
        if same_origin {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// Translates a find-element failure for the CLI.
///
/// A genuine locator miss arrives as a "no such element" WebDriver error. It
/// becomes the anchored locator-miss shape the rest of the CLI produces, so it
/// keeps the selector detail and receives the AI-friendly guidance that
/// `to_ai_friendly_error` reserves for locator misses. Other errors pass through.
fn locator_error(error: String, using: &str, value: &str) -> String {
    if error.starts_with("no such element") {
        format!("No element found by {} '{}'", using, value)
    } else {
        error
    }
}

/// Extracts the element id from a WebDriver find-element `value` payload. A
/// payload without an element id is malformed and keeps the protocol-shaped message.
fn element_id_from_value(element_value: &Value) -> Result<String, String> {
    element_value
        .get(ELEMENT_KEY)
        .or_else(|| element_value.get("ELEMENT"))
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or("No element ID in response".to_string())
}

/// A W3C error code is a short lowercase token such as `invalid session id`.
fn valid_error_code(code: &str) -> bool {
    code.len() <= MAX_ERROR_CODE_CHARS
        && !code.trim().is_empty()
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b' ')
}

/// Whether session creation was refused over the requested capabilities rather
/// than an operational failure, so dropping the BiDi preference can succeed.
fn classify_capability_rejection(code: &str, message: &str) -> bool {
    match code {
        INVALID_ARGUMENT => true,
        SESSION_NOT_CREATED => {
            let message = message.to_ascii_lowercase();
            message.contains("websocket")
                || (message.contains("match") && message.contains("capabilit"))
        }
        _ => false,
    }
}

/// Session creation and status report text that can echo the request payload, so
/// their failures show only the error code.
fn suppresses_driver_message(path: &str) -> bool {
    matches!(path, "/session" | "/status")
}

fn http_client(
    trust: &TrustOptions,
    headers: &[(String, String)],
) -> Result<reqwest::Client, ProtocolError> {
    let mut default_headers = reqwest::header::HeaderMap::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| ProtocolError::new("Invalid WebDriver endpoint header name"))?;
        let value = HeaderValue::from_bytes(value.as_bytes())
            .map_err(|_| ProtocolError::new("Invalid WebDriver endpoint header value"))?;
        default_headers.insert(name, value);
    }

    let builder = apply_to_reqwest(reqwest::Client::builder(), trust)
        .map_err(|error| ProtocolError::new(format!("Endpoint TLS error: {}", error)))?
        .default_headers(default_headers)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(redirect_policy());
    builder.build().map_err(|error| {
        ProtocolError::new(format!(
            "Failed to build HTTP client: {}",
            error.without_url()
        ))
    })
}

fn send_error(error: reqwest::Error) -> ProtocolError {
    if error.is_timeout() {
        ProtocolError::transport("WebDriver request timed out")
    } else {
        ProtocolError::transport(format!("Connection failed: {}", error.without_url()))
    }
}

fn read_error(error: reqwest::Error) -> ProtocolError {
    if error.is_timeout() {
        ProtocolError::transport("WebDriver request timed out")
    } else {
        ProtocolError::transport(format!("Read failed: {}", error.without_url()))
    }
}

/// The largest body a command may return, which is generous only where the payload is an image,
/// a PDF, or the page source.
fn response_limit(path: &str) -> usize {
    const LARGE: [&str; 3] = ["/screenshot", "/print", "/source"];
    if LARGE.iter().any(|suffix| path.ends_with(suffix)) {
        MAX_LARGE_RESPONSE
    } else {
        MAX_SMALL_RESPONSE
    }
}

/// Reads a response body in chunks, failing once it passes `limit` instead of buffering it all.
async fn read_body(mut response: reqwest::Response, limit: usize) -> Result<String, ProtocolError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(oversized(limit));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(read_error)? {
        if body.len() + chunk.len() > limit {
            return Err(oversized(limit));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body)
        .map_err(|_| ProtocolError::new("WebDriver response was not valid UTF-8"))
}

fn oversized(limit: usize) -> ProtocolError {
    ProtocolError::new(format!(
        "WebDriver response exceeded the {} MiB limit",
        limit / (1024 * 1024)
    ))
}

/// One line of driver or proxy text with credentials, query strings, and secret values removed,
/// cut to a fixed length so an error never carries a whole page or a token.
fn sanitize_detail(raw: &str) -> String {
    let bounded: String = raw.chars().take(MAX_DETAIL_CHARS * 8).collect();
    let tokens: Vec<&str> = bounded.split_whitespace().collect();
    let mut kept: Vec<String> = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        index += 1;
        if let Some((key, value)) = token.split_once('=') {
            if !value.is_empty() && is_secret_key(key) {
                kept.push(format!("{key}={REDACTED}"));
                continue;
            }
        }
        if let Some(key) = token.strip_suffix(':') {
            if is_secret_key(key) {
                kept.push(format!("{key}: {REDACTED}"));
                if tokens
                    .get(index)
                    .is_some_and(|next| next.eq_ignore_ascii_case("bearer"))
                {
                    index += 1;
                }
                index += 1;
                continue;
            }
        }
        if token.eq_ignore_ascii_case("bearer") && index < tokens.len() {
            kept.push(format!("Bearer {REDACTED}"));
            index += 1;
            continue;
        }
        if token.contains("://") {
            kept.push(redact_url(token));
            continue;
        }
        kept.push(token.to_string());
    }
    truncate_chars(&kept.join(" "), MAX_DETAIL_CHARS)
}

fn is_secret_key(name: &str) -> bool {
    let name = name
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .replace('-', "_")
        .to_ascii_lowercase();
    SECRET_KEYS.contains(&name.as_str())
}

/// Drops the userinfo and the query from a URL, keeping the host the reader needs.
fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest
        .find(|c: char| {
            matches!(
                c,
                '/' | '?' | '#' | '"' | '\'' | '<' | '>' | ')' | ']' | ','
            )
        })
        .unwrap_or(rest.len());
    let authority = &rest[..end];
    let tail = &rest[end..];
    let authority = match authority.rsplit_once('@') {
        Some((_, host)) => format!("{REDACTED}@{host}"),
        None => authority.to_string(),
    };
    let without_query = tail.split_once('?').map_or(tail, |(head, _)| head);
    let without_query = without_query
        .split_once('#')
        .map_or(without_query, |(head, _)| head);
    let has_query = tail.contains('?');
    let suffix = if has_query {
        format!("?{REDACTED}")
    } else {
        String::new()
    };
    format!("{scheme}://{authority}{without_query}{suffix}")
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max.saturating_sub(3)).collect();
    truncated.push_str("...");
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    struct Reply {
        status: &'static str,
        headers: Vec<(&'static str, String)>,
        body: String,
    }

    impl Reply {
        fn json(body: &str) -> Self {
            Self {
                status: "200 OK",
                headers: Vec::new(),
                body: body.to_string(),
            }
        }

        fn status(status: &'static str, body: &str) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: body.to_string(),
            }
        }

        fn empty() -> Self {
            Self::status("200 OK", "")
        }

        fn redirect(location: String) -> Self {
            Self {
                status: "302 Found",
                headers: vec![("location", location)],
                body: String::new(),
            }
        }
    }

    struct Request {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: Value,
    }

    impl Request {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).map(String::as_str)
        }
    }

    fn endpoint(port: u16, path: &str, headers: Vec<(String, String)>) -> Endpoint {
        Endpoint::parse(
            &format!("http://127.0.0.1:{}{}", port, path),
            headers,
            TrustOptions::default(),
        )
        .unwrap()
    }

    fn headers_end(buffer: &[u8]) -> Option<usize> {
        buffer
            .windows(4)
            .position(|window| window == b"\r\n\r\n".as_slice())
    }

    async fn read_request(stream: &mut TcpStream) -> Request {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = stream.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let Some(end) = headers_end(&buffer) else {
                continue;
            };
            let head = String::from_utf8_lossy(&buffer[..end]).to_string();
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buffer.len() >= end + 4 + length {
                break;
            }
        }

        let text = String::from_utf8_lossy(&buffer);
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_ref(), ""));
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default();
        let (method, path) = request_line
            .split_once(' ')
            .map(|(method, rest)| {
                (
                    method.to_string(),
                    rest.split(' ').next().unwrap_or(rest).to_string(),
                )
            })
            .unwrap_or_default();
        let headers: HashMap<String, String> = lines
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
            })
            .collect();
        Request {
            method,
            path,
            headers,
            body: serde_json::from_str(body).unwrap_or(Value::Null),
        }
    }

    fn spawn_server(
        listener: TcpListener,
        replies: Vec<Reply>,
    ) -> tokio::task::JoinHandle<Vec<Request>> {
        tokio::spawn(async move {
            let mut requests = Vec::new();
            for reply in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_request(&mut stream).await;
                let mut response = format!(
                    "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.status,
                    reply.body.len()
                );
                for (name, value) in &reply.headers {
                    response.push_str(&format!("{}: {}\r\n", name, value));
                }
                response.push_str("\r\n");
                response.push_str(&reply.body);
                stream.write_all(response.as_bytes()).await.unwrap();
                requests.push(request);
            }
            requests
        })
    }

    async fn mock_server(replies: Vec<Reply>) -> (u16, tokio::task::JoinHandle<Vec<Request>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (port, spawn_server(listener, replies))
    }

    async fn hang_accepting_one_request() -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut stream).await;
            std::future::pending::<()>().await;
        });
        (port, server)
    }

    #[test]
    fn test_session_id_none() {
        let client = WebDriverClient::new_stub();
        let result = client.session_id();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("No active WebDriver session"));
    }

    /// In the WebDriver engine a genuine locator miss surfaces as a
    /// "no such element" error; it must translate to the anchored
    /// locator-miss shape (selector included) so `to_ai_friendly_error`
    /// appends its guidance, exactly as the CDP engine's misses do.
    #[test]
    fn test_find_element_miss_translates_to_locator_miss() {
        let err = locator_error(
            "no such element: An element could not be located on the page using the given search parameters.".to_string(),
            "css selector",
            ".missing",
        );
        assert_eq!(err, "No element found by css selector '.missing'");
    }

    #[test]
    fn test_find_element_id_extracted_from_w3c_payload() {
        let payload = json!({ "element-6066-11e4-a52e-4f735466cecf": "abc123" });
        assert_eq!(element_id_from_value(&payload).unwrap(), "abc123");
    }

    /// A payload with neither an error nor an element id is genuinely
    /// malformed; it keeps the protocol-shaped message, which
    /// `to_ai_friendly_error` deliberately passes through unchanged.
    #[test]
    fn test_find_element_malformed_payload_keeps_protocol_message() {
        let payload = json!({ "unexpected": true });
        let err = element_id_from_value(&payload).expect_err("no id is malformed");
        assert_eq!(err, "No element ID in response");
    }

    /// A 200 OK evaluation returning `{error: ...}` is a JS value, while a non-2xx
    /// WebDriver error payload is an error.
    #[tokio::test]
    async fn test_http_200_error_property_is_value_while_non_2xx_is_error() {
        let (port, server) = mock_server(vec![
            Reply::json(r#"{"value":{"error":"boom"}}"#),
            Reply::status(
                "404 Not Found",
                r#"{"value":{"error":"no such element","message":"Missing"}}"#,
            ),
        ])
        .await;

        let client = WebDriverClient::new_stub_with_session(port, "s1".to_string());
        let val = client
            .execute_script("return ({error: 'boom'})", vec![])
            .await
            .expect("200 OK with error field should return the JS object");
        assert_eq!(val, json!({ "error": "boom" }));

        let err = client
            .find_element("css selector", ".missing")
            .await
            .expect_err("404 WebDriver error should fail");
        assert_eq!(err, "No element found by css selector '.missing'");
        server.await.unwrap();
    }

    /// Session creation must keep the endpoint's base path, send its headers, and
    /// name the capabilities as `alwaysMatch`.
    #[tokio::test]
    async fn new_session_posts_capabilities_below_the_endpoint_path() {
        let (port, server) = mock_server(vec![Reply::json(
            r#"{"value":{"sessionId":"abc","capabilities":{"browserName":"safari"}}}"#,
        )])
        .await;
        let endpoint = endpoint(
            port,
            "/wd/hub",
            vec![("authorization".to_string(), "Bearer token".to_string())],
        );

        let client = WebDriverClient::new_session(&endpoint, json!({ "browserName": "safari" }))
            .await
            .unwrap();

        assert_eq!(client.session_id_pub(), Some("abc"));
        assert_eq!(client.negotiated_capabilities()["browserName"], "safari");

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/wd/hub/session");
        assert_eq!(requests[0].header("authorization"), Some("Bearer token"));
        assert_eq!(
            requests[0].body["capabilities"]["alwaysMatch"]["browserName"],
            "safari"
        );
    }

    #[tokio::test]
    async fn new_session_preserves_a_capabilities_wrapper() {
        let (port, server) = mock_server(vec![Reply::json(
            r#"{"value":{"sessionId":"abc","capabilities":{}}}"#,
        )])
        .await;
        let endpoint = endpoint(port, "/wd/hub", Vec::new());
        let capabilities = json!({"alwaysMatch": {"browserName": "firefox"}, "firstMatch": [{}]});
        WebDriverClient::new_session(&endpoint, capabilities.clone())
            .await
            .unwrap();
        let requests = server.await.unwrap();
        assert_eq!(requests[0].body["capabilities"], capabilities);
    }

    #[tokio::test]
    async fn a_session_response_without_an_id_fails() {
        let (port, server) = mock_server(vec![Reply::json(r#"{"value":{}}"#)]).await;
        let endpoint = endpoint(port, "", Vec::new());

        let error = match WebDriverClient::new_session(&endpoint, json!({})).await {
            Ok(_) => panic!("a session without an id must fail"),
            Err(error) => error,
        };

        assert_eq!(error.to_string(), "No sessionId in response");
        assert!(error.error.is_none());
        server.await.unwrap();
    }

    /// A trailing slash and a query on the endpoint survive, so grid tokens and
    /// `/wd/hub` prefixes reach every command, including the session-scoped ones.
    #[tokio::test]
    async fn session_commands_keep_the_endpoint_path_and_query() {
        let (port, server) = mock_server(vec![
            Reply::json(r#"{"value":{"sessionId":"abc"}}"#),
            Reply::json(r#"{"value":null}"#),
        ])
        .await;
        let endpoint = endpoint(port, "/wd/hub/?token=secret", Vec::new());

        let client = WebDriverClient::new_session(&endpoint, json!({}))
            .await
            .unwrap();
        client.navigate("https://example.test/").await.unwrap();

        let requests = server.await.unwrap();
        assert_eq!(requests[0].path, "/wd/hub/session?token=secret");
        assert_eq!(requests[1].path, "/wd/hub/session/abc/url?token=secret");
        assert_eq!(requests[1].body["url"], "https://example.test/");
    }

    #[tokio::test]
    async fn w3c_error_payload_becomes_a_typed_command_error() {
        let (port, server) = mock_server(vec![Reply::status(
            "404 Not Found",
            r#"{"value":{"error":"no such element","message":"Missing"}}"#,
        )])
        .await;
        let client = WebDriverClient::new_stub_with_session(port, "s1".to_string());

        let error = client
            .request(Method::GET, "/url", None)
            .await
            .expect_err("a 404 must fail");

        assert_eq!(error.error.as_deref(), Some("no such element"));
        assert_eq!(error.to_string(), "no such element: Missing");
        server.await.unwrap();
    }

    /// A driver error code is only trusted when it has the W3C shape, so stray text
    /// cannot pose as a protocol error.
    #[tokio::test]
    async fn an_invalid_error_code_becomes_unknown_error() {
        let long_code = "a".repeat(MAX_ERROR_CODE_CHARS + 1);
        let (port, server) = mock_server(vec![
            Reply::status(
                "500 Internal Server Error",
                r#"{"value":{"error":"Session Not Created","message":"boom"}}"#,
            ),
            Reply::status(
                "500 Internal Server Error",
                r#"{"value":{"error":"","message":"boom"}}"#,
            ),
            Reply {
                status: "500 Internal Server Error",
                headers: Vec::new(),
                body: format!(r#"{{"value":{{"error":"{long_code}","message":"boom"}}}}"#),
            },
        ])
        .await;
        let client = WebDriverClient::new_stub_with_session(port, "s1".to_string());

        for _ in 0..3 {
            let error = client
                .call(Method::GET, "/url", None)
                .await
                .expect_err("a 500 must fail");
            assert_eq!(error, "unknown error: boom");
        }
        server.await.unwrap();
    }

    /// Session creation and status can echo the request in their text, so only the
    /// validated code is shown, while the capability flag still reads the raw text.
    #[tokio::test]
    async fn session_errors_suppress_the_driver_message_and_keep_the_classification() {
        let (port, server) = mock_server(vec![Reply::status(
            "500 Internal Server Error",
            r#"{"value":{"error":"session not created","message":"Unable to find a matching set of capabilities token=abc123"}}"#,
        )])
        .await;
        let endpoint = endpoint(port, "", Vec::new());

        let error = match WebDriverClient::new_session(&endpoint, json!({})).await {
            Ok(_) => panic!("a 500 must fail session creation"),
            Err(error) => error,
        };

        assert_eq!(error.error.as_deref(), Some("session not created"));
        assert_eq!(error.to_string(), "session not created");
        assert!(!error.to_string().contains("abc123"));
        assert!(error.rejects_bidi_capability());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn status_errors_suppress_the_driver_message() {
        let (port, server) = mock_server(vec![Reply::status(
            "500 Internal Server Error",
            r#"{"value":{"error":"unknown error","message":"leaked upstream detail"}}"#,
        )])
        .await;
        let endpoint = endpoint(port, "", Vec::new());

        let error = WebDriverClient::status(&endpoint)
            .await
            .expect_err("a 500 must fail the status read");

        assert_eq!(error, "unknown error");
        assert!(!error.contains("upstream"));
        server.await.unwrap();
    }

    /// Session creation is retried without BiDi only for a capability refusal, never
    /// for an operational failure that a retry cannot fix.
    #[test]
    fn capability_rejections_are_classified_from_the_driver_text() {
        let rejects = |code: &str, message: &str| {
            ProtocolError::command(code, message, 500, "/session").rejects_bidi_capability()
        };
        assert!(rejects(
            "invalid argument",
            "unknown capability: webSocketUrl"
        ));
        assert!(rejects(
            "invalid argument",
            "WebSocket URL is not supported"
        ));
        assert!(rejects("invalid argument", ""));
        assert!(rejects("invalid argument", "unsupported request"));
        assert!(rejects(
            "session not created",
            "Unable to find a matching set of capabilities"
        ));
        assert!(rejects(
            "session not created",
            "Unrecognized capability: webSocketUrl"
        ));
        assert!(!rejects(
            "session not created",
            "Chrome failed to start: exited abnormally (DevToolsActivePort file doesn't exist)"
        ));
        assert!(!rejects(
            "session not created",
            "cannot find binary path for the browser"
        ));
        assert!(!rejects("unknown error", "websocketurl rejected"));
        assert!(!rejects("invalid session id", "session gone"));
    }

    /// A driver can echo the request body in a non-JSON failure, so only the status is shown.
    #[tokio::test]
    async fn a_non_json_error_body_shows_only_the_http_status() {
        let (port, server) =
            mock_server(vec![Reply::status("502 Bad Gateway", "upstream said no")]).await;
        let client = WebDriverClient::new_stub_with_session(port, "s1".to_string());

        let error = client
            .call(Method::GET, "/url", None)
            .await
            .expect_err("a 502 must fail");

        assert_eq!(error, "WebDriver request failed with HTTP 502");
        assert!(!error.contains("upstream"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_non_json_success_body_is_an_invalid_body_error() {
        let (port, server) = mock_server(vec![Reply::status("200 OK", "not json")]).await;
        let client = WebDriverClient::new_stub_with_session(port, "s1".to_string());

        let error = client
            .request(Method::GET, "/status", None)
            .await
            .expect_err("a non-JSON body must fail");

        assert!(error.error.is_none());
        assert!(
            error.to_string().starts_with("Invalid JSON response: "),
            "got: {}",
            error
        );
        assert!(!error.to_string().contains("not json"), "got: {error}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn an_empty_success_body_is_an_empty_object() {
        let (port, server) = mock_server(vec![Reply::empty()]).await;
        let client = WebDriverClient::new_stub_with_session(port, "s1".to_string());

        assert_eq!(
            client.request(Method::GET, "/status", None).await.unwrap(),
            json!({})
        );
        server.await.unwrap();
    }

    /// Endpoint headers carry credentials, so a redirect to another origin is
    /// reported instead of followed.
    #[tokio::test]
    async fn a_cross_origin_redirect_is_not_followed() {
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_port = target.local_addr().unwrap().port();
        let (port, server) = mock_server(vec![Reply::redirect(format!(
            "http://127.0.0.1:{}/wd/hub/session",
            target_port
        ))])
        .await;
        let endpoint = endpoint(
            port,
            "/wd/hub",
            vec![("authorization".to_string(), "Bearer token".to_string())],
        );

        let error = match WebDriverClient::new_session(&endpoint, json!({})).await {
            Ok(_) => panic!("a cross-origin redirect must fail"),
            Err(error) => error,
        };

        assert!(error.to_string().contains("HTTP 302"), "got: {}", error);
        let requests = server.await.unwrap();
        assert_eq!(requests[0].header("authorization"), Some("Bearer token"));
        let leaked = tokio::time::timeout(Duration::from_millis(250), target.accept()).await;
        assert!(
            leaked.is_err(),
            "the redirect target must not receive the request"
        );
    }

    #[tokio::test]
    async fn a_same_origin_redirect_keeps_the_endpoint_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = spawn_server(
            listener,
            vec![
                Reply::json(r#"{"value":{"sessionId":"abc"}}"#),
                Reply::redirect(format!("http://127.0.0.1:{}/wd/hub/status", port)),
                Reply::json(r#"{"value":{"ready":true}}"#),
            ],
        );
        let endpoint = endpoint(
            port,
            "/wd/hub",
            vec![("authorization".to_string(), "Bearer token".to_string())],
        );

        WebDriverClient::new_session(&endpoint, json!({}))
            .await
            .unwrap();
        let status = WebDriverClient::status(&endpoint).await.unwrap();

        assert!(status);
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].path, "/wd/hub/status");
        assert_eq!(requests[2].header("authorization"), Some("Bearer token"));
    }

    /// A driver that accepts the connection and never answers must not hang the command.
    #[tokio::test]
    async fn a_hung_endpoint_times_out() {
        let (port, server) = hang_accepting_one_request().await;
        let mut client = WebDriverClient::new_stub_with_session(port, "s1".to_string());
        client.timeout = Duration::from_millis(100);

        let error = client
            .request(Method::GET, "/status", None)
            .await
            .expect_err("a hung endpoint must time out");

        assert_eq!(error.to_string(), "WebDriver request timed out");
        server.abort();
    }

    /// The wait deadline must cover the status request itself, not only the pauses between polls.
    #[tokio::test]
    async fn wait_until_ready_is_bounded_by_its_deadline() {
        let (port, server) = hang_accepting_one_request().await;
        let endpoint = endpoint(port, "/wd/hub", Vec::new());
        let started = std::time::Instant::now();

        let error = WebDriverClient::wait_until_ready(&endpoint, Duration::from_millis(200))
            .await
            .expect_err("a hung endpoint must not become ready");

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the wait ran past its deadline: {:?}",
            started.elapsed()
        );
        assert_eq!(
            error,
            "Timed out waiting for the WebDriver endpoint to become ready"
        );
        server.abort();
    }

    #[tokio::test]
    async fn wait_until_ready_polls_until_the_endpoint_reports_ready() {
        let (port, server) = mock_server(vec![
            Reply::json(r#"{"value":{"ready":false}}"#),
            Reply::json(r#"{"value":{"ready":true}}"#),
        ])
        .await;
        let endpoint = endpoint(port, "/wd/hub", Vec::new());

        WebDriverClient::wait_until_ready(&endpoint, Duration::from_secs(2))
            .await
            .unwrap();

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests
            .iter()
            .all(|request| request.path == "/wd/hub/status"));
    }

    #[tokio::test]
    async fn execute_actions_targets_the_stored_session() {
        let (port, server) = mock_server(vec![Reply::json(r#"{"value":null}"#)]).await;
        let client = WebDriverClient::new_stub_with_session(port, "abc".to_string());
        let actions = json!({"actions":[{"type":"pointer","id":"mouse","actions":[{"type":"pointerDown","button":0}]}]});

        client.execute_actions(&actions).await.unwrap();

        let requests = server.await.unwrap();
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/session/abc/actions");
        assert_eq!(requests[0].body, actions);
    }

    /// A transport failure leaves the session state unknown, so the client is dead
    /// and later commands do not keep using a connection that is gone.
    #[tokio::test]
    async fn a_transport_failure_marks_the_session_dead() {
        let (port, server) = hang_accepting_one_request().await;
        let mut client = WebDriverClient::new_stub_with_session(port, "s1".to_string());
        client.timeout = Duration::from_millis(100);

        let error = client
            .call(Method::GET, "/url", None)
            .await
            .expect_err("a hung endpoint must fail");

        assert_eq!(error, "WebDriver request timed out");
        assert!(client.is_dead());
        server.abort();
    }

    #[tokio::test]
    async fn an_invalid_session_id_marks_the_session_dead() {
        let (port, server) = mock_server(vec![Reply::status(
            "404 Not Found",
            r#"{"value":{"error":"invalid session id","message":"no such session"}}"#,
        )])
        .await;
        let client = WebDriverClient::new_stub_with_session(port, "s1".to_string());

        let error = client
            .call(Method::GET, "/url", None)
            .await
            .expect_err("an invalid session id must fail");

        assert_eq!(error, "invalid session id: no such session");
        assert!(client.is_dead());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_command_error_leaves_the_session_alive() {
        let (port, server) = mock_server(vec![Reply::status(
            "500 Internal Server Error",
            r#"{"value":{"error":"unknown error","message":"boom"}}"#,
        )])
        .await;
        let client = WebDriverClient::new_stub_with_session(port, "s1".to_string());

        client
            .call(Method::GET, "/url", None)
            .await
            .expect_err("a 500 must fail");

        assert!(!client.is_dead());
        server.await.unwrap();
    }

    /// An error message reaches the CLI, so URLs lose their userinfo and query and secret
    /// values are replaced without leaking the text they carried.
    #[test]
    fn details_redact_credentials_query_tokens_and_secret_values() {
        let detail = sanitize_detail(
            "failed at https://user:secret@grid.test/wd/hub?token=abc123 Authorization: Bearer tok123",
        );
        assert_eq!(
            detail,
            "failed at https://<redacted>@grid.test/wd/hub?<redacted> Authorization: <redacted>"
        );
        assert!(!detail.contains("secret"));
        assert!(!detail.contains("abc123"));
        assert!(!detail.contains("tok123"));
        assert_eq!(
            sanitize_detail("token=abc api_key=def password=ghi"),
            "token=<redacted> api_key=<redacted> password=<redacted>"
        );
        assert_eq!(sanitize_detail("upstream said no"), "upstream said no");
    }

    #[test]
    fn long_details_are_cut_to_a_bounded_length() {
        let detail = sanitize_detail(&"x".repeat(4096));
        assert_eq!(detail.chars().count(), MAX_DETAIL_CHARS);
        assert!(detail.ends_with("..."));
    }

    #[test]
    fn bulk_payloads_are_the_only_ones_allowed_a_large_body() {
        assert_eq!(response_limit("/session/s1/screenshot"), MAX_LARGE_RESPONSE);
        assert_eq!(
            response_limit("/session/s1/element/e1/screenshot"),
            MAX_LARGE_RESPONSE
        );
        assert_eq!(response_limit("/session/s1/print"), MAX_LARGE_RESPONSE);
        assert_eq!(response_limit("/session/s1/source"), MAX_LARGE_RESPONSE);
        assert_eq!(response_limit("/session/s1/url"), MAX_SMALL_RESPONSE);
    }

    /// The driver's own message is the part a proxy or a capability echo leaks through.
    #[tokio::test]
    async fn a_w3c_error_message_is_sanitized() {
        let (port, server) = mock_server(vec![Reply::status(
            "500 Internal Server Error",
            r#"{"value":{"error":"unknown error","message":"failed at https://user:secret@grid.test/wd?token=abc123 Authorization: Bearer tok123"}}"#,
        )])
        .await;
        let client = WebDriverClient::new_stub_with_session(port, "s1".to_string());

        let error = client
            .request(Method::GET, "/url", None)
            .await
            .expect_err("a 500 must fail");

        assert_eq!(error.error.as_deref(), Some("unknown error"));
        let message = error.to_string();
        assert!(message.contains("<redacted>"), "got: {message}");
        for secret in ["secret", "abc123", "tok123"] {
            assert!(!message.contains(secret), "{secret} leaked: {message}");
        }
        server.await.unwrap();
    }

    /// A driver that already dropped the session needs no teardown, so close succeeds.
    #[tokio::test]
    async fn deleting_a_gone_session_counts_as_closed() {
        let (port, server) = mock_server(vec![Reply::status(
            "404 Not Found",
            r#"{"value":{"error":"invalid session id","message":"no such session"}}"#,
        )])
        .await;
        let mut client = WebDriverClient::new_stub_with_session(port, "s1".to_string());

        assert_eq!(client.delete_session().await, Ok(()));
        assert!(client.session_id_pub().is_none());
        let requests = server.await.unwrap();
        assert_eq!(requests[0].method, "DELETE");
        assert_eq!(requests[0].path, "/session/s1");
    }

    /// A real teardown failure must surface instead of looking like a clean close.
    #[tokio::test]
    async fn deleting_a_session_reports_a_server_error() {
        let (port, server) = mock_server(vec![Reply::status(
            "500 Internal Server Error",
            r#"{"value":{"error":"unknown error","message":"driver crashed"}}"#,
        )])
        .await;
        let mut client = WebDriverClient::new_stub_with_session(port, "s1".to_string());

        let error = client
            .delete_session()
            .await
            .expect_err("a 500 must fail teardown");
        assert!(error.contains("driver crashed"), "got: {error}");
        assert!(client.session_id_pub().is_none());
        server.await.unwrap();
    }

    /// A 404 that names a different WebDriver error is a real teardown failure, not a
    /// closed session, so it must surface.
    #[tokio::test]
    async fn deleting_a_session_reports_a_404_unknown_command() {
        let (port, server) = mock_server(vec![Reply::status(
            "404 Not Found",
            r#"{"value":{"error":"unknown command","message":"no such link"}}"#,
        )])
        .await;
        let mut client = WebDriverClient::new_stub_with_session(port, "s1".to_string());

        let error = client
            .delete_session()
            .await
            .expect_err("a 404 unknown command must fail teardown");
        assert!(error.contains("unknown command"), "got: {error}");
        server.await.unwrap();
    }

    /// A bodyless 404 is unconfirmed, so it must not count as a closed session either.
    #[tokio::test]
    async fn deleting_a_session_reports_a_404_without_a_session_error() {
        let (port, server) = mock_server(vec![Reply::status("404 Not Found", "")]).await;
        let mut client = WebDriverClient::new_stub_with_session(port, "s1".to_string());

        let error = client
            .delete_session()
            .await
            .expect_err("an unconfirmed 404 must fail teardown");
        assert_eq!(error, "WebDriver request failed with HTTP 404");
        server.await.unwrap();
    }
}
