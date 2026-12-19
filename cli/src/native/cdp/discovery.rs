use std::process::Child;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

use super::types::BrowserVersionInfo;
use crate::native::browser_process::{self, ChildOutput, LaunchFailure};
use crate::native::connect::{format_transport_error, is_tls_failure, read_bounded_body};

/// Default timeout for CDP discovery HTTP requests.
pub(crate) const DEFAULT_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);

/// Largest discovery response body that is read before failing.
const MAX_DISCOVERY_BODY: usize = 2 * 1024 * 1024;

/// Redirects a discovery request follows before the chain is cut.
const MAX_DISCOVERY_REDIRECTS: usize = 5;

/// Transport target for discovery send failures, so TLS errors carry the
/// `CDP TLS error:` prefix that marks them terminal.
const DISCOVERY_TARGET: &str = "CDP";

/// Label for bounded discovery body reads, kept so an oversized response keeps
/// its own `CDP discovery response exceeded … bytes` text.
const DISCOVERY_BODY_LABEL: &str = "CDP discovery response";

/// Discover the CDP WebSocket URL for the given host and port.
///
/// Tries three methods in order: `/json/version`, `/json/list`, and a direct
/// WebSocket connection to `/devtools/browser`. The returned URL has its
/// host/port rewritten to match the requested target.
///
/// An optional `query` string (without the leading `?`) is appended to the
/// final WebSocket URL so that user-supplied URL parameters (e.g.
/// `?mode=Hello`) are forwarded to the remote endpoint.
pub async fn discover_cdp_url(
    host: &str,
    port: u16,
    query: Option<&str>,
) -> Result<String, String> {
    discover_cdp_url_with_timeout(host, port, query, DEFAULT_DISCOVERY_TIMEOUT).await
}

/// Like [`discover_cdp_url`], sending `headers` (from `--cdp-headers`) on
/// every discovery request so endpoints that authenticate discovery work.
///
/// When `secure` is true (the user passed an `https://` CDP URL), discovery
/// uses `https://`/`wss://` so auth headers are never sent in plaintext, and
/// there is no silent fallback to an unencrypted scheme.
pub async fn discover_cdp_url_with_headers(
    host: &str,
    port: u16,
    query: Option<&str>,
    headers: &[(String, String)],
    secure: bool,
) -> Result<String, String> {
    discover_cdp_url_with_headers_and_tls(
        host,
        port,
        query,
        headers,
        secure,
        &crate::tls::TrustOptions::default(),
    )
    .await
}

pub async fn discover_cdp_url_with_headers_and_tls(
    host: &str,
    port: u16,
    query: Option<&str>,
    headers: &[(String, String)],
    secure: bool,
    trust: &crate::tls::TrustOptions,
) -> Result<String, String> {
    discover_cdp_url_with_headers_and_tls_timeout(host, port, query, headers, secure, trust, None)
        .await
}

pub async fn discover_cdp_url_with_headers_and_tls_timeout(
    host: &str,
    port: u16,
    query: Option<&str>,
    headers: &[(String, String)],
    secure: bool,
    trust: &crate::tls::TrustOptions,
    connect_timeout: Option<Duration>,
) -> Result<String, String> {
    discover(
        host,
        port,
        query,
        connect_timeout,
        headers,
        secure,
        trust,
        true,
    )
    .await
}

pub(crate) async fn discover_cdp_target_with_tls(
    host: &str,
    port: u16,
    query: Option<&str>,
    headers: &[(String, String)],
    secure: bool,
    trust: &crate::tls::TrustOptions,
) -> Result<String, String> {
    discover_cdp_target_with_tls_and_timeout(host, port, query, headers, secure, trust, None).await
}

pub(crate) async fn discover_cdp_target_with_tls_and_timeout(
    host: &str,
    port: u16,
    query: Option<&str>,
    headers: &[(String, String)],
    secure: bool,
    trust: &crate::tls::TrustOptions,
    connect_timeout: Option<Duration>,
) -> Result<String, String> {
    discover(
        host,
        port,
        query,
        connect_timeout,
        headers,
        secure,
        trust,
        false,
    )
    .await
}

/// Like [`discover_cdp_url`] but with a custom request timeout.
pub async fn discover_cdp_url_with_timeout(
    host: &str,
    port: u16,
    query: Option<&str>,
    timeout: Duration,
) -> Result<String, String> {
    discover(
        host,
        port,
        query,
        Some(timeout),
        &[],
        false,
        &crate::tls::TrustOptions::default(),
        true,
    )
    .await
}

/// HTTP and WebSocket schemes for discovery. `secure` preserves the
/// encryption of the user-supplied CDP URL.
fn discovery_schemes(secure: bool) -> (&'static str, &'static str) {
    if secure {
        ("https", "wss")
    } else {
        ("http", "ws")
    }
}

/// Computes the timeout for the next discovery step. When an explicit
/// `deadline` is set, every step shares that single deadline; when unset,
/// each step gets [`DEFAULT_DISCOVERY_TIMEOUT`].
fn discovery_step_timeout(deadline: Option<Instant>) -> Option<Duration> {
    match deadline {
        Some(d) => {
            let remaining = d.saturating_duration_since(Instant::now());
            (!remaining.is_zero()).then_some(remaining)
        }
        None => Some(DEFAULT_DISCOVERY_TIMEOUT),
    }
}

#[allow(clippy::too_many_arguments)]
async fn discover(
    host: &str,
    port: u16,
    query: Option<&str>,
    connect_timeout: Option<Duration>,
    headers: &[(String, String)],
    secure: bool,
    trust: &crate::tls::TrustOptions,
    probe_fallback: bool,
) -> Result<String, String> {
    let deadline = connect_timeout.map(|budget| Instant::now() + budget);

    // Primary: /json/version (standard path)
    let Some(version_timeout) = discovery_step_timeout(deadline) else {
        return Err(format!("Timeout connecting to CDP at {}:{}", host, port));
    };
    let version_err =
        match fetch_cdp_info(host, port, version_timeout, headers, secure, trust).await {
            Ok(info) => {
                if let Some(ws_url) = info.web_socket_debugger_url {
                    let pinned = rewrite_ws_host(&ws_url, host, port, secure)?;
                    return Ok(append_query(&pinned, query));
                }
                format!(
                    "No webSocketDebuggerUrl in /json/version at {}:{}",
                    host, port
                )
            }
            Err(e) if is_terminal_error(&e) => return Err(e),
            Err(e) => e,
        };

    // Fallback: /json/list (returns target list; look for the browser target)
    let Some(list_timeout) = discovery_step_timeout(deadline) else {
        return Err(version_err);
    };
    let list_err = match fetch_cdp_list(host, port, list_timeout, headers, secure, trust).await {
        Ok(ws_url) => {
            let pinned = rewrite_ws_host(&ws_url, host, port, secure)?;
            return Ok(append_query(&pinned, query));
        }
        Err(e) if is_terminal_error(&e) => return Err(e),
        Err(e) => e,
    };

    if !probe_fallback {
        let (_, scheme) = discovery_schemes(secure);
        let ws_url = format!(
            "{}://{}:{}/devtools/browser",
            scheme,
            bracket_ipv6(host),
            port
        );
        return Ok(append_query(&ws_url, query));
    }

    // Final fallback: direct WebSocket at /devtools/browser.
    // Chrome 136+ with UI-based remote debugging (chrome://inspect) exposes
    // CDP over WebSocket but does not serve HTTP discovery endpoints.
    let Some(ws_timeout) = discovery_step_timeout(deadline) else {
        return Err(format!(
            "All CDP discovery methods failed for {}:{}: /json/version: {}; /json/list: {}; WebSocket: timeout",
            host, port, version_err, list_err
        ));
    };
    match discover_cdp_ws(host, port, ws_timeout, headers, secure, trust).await {
        Ok(ws_url) => Ok(append_query(&ws_url, query)),
        Err(ws_err) if is_terminal_error(&ws_err) => Err(ws_err),
        Err(ws_err) => Err(format!(
            "All CDP discovery methods failed for {}:{}: /json/version: {}; /json/list: {}; WebSocket: {}",
            host, port, version_err, list_err, ws_err
        )),
    }
}

/// Bracket an IPv6 address for use in URLs. No-op for IPv4 or already-bracketed addresses.
fn bracket_ipv6(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{}]", host)
    } else {
        host.to_string()
    }
}

/// Fetch `/json/version` from the given host:port and parse the response.
async fn fetch_cdp_info(
    host: &str,
    port: u16,
    timeout: Duration,
    headers: &[(String, String)],
    secure: bool,
    trust: &crate::tls::TrustOptions,
) -> Result<BrowserVersionInfo, String> {
    let (http_scheme, _) = discovery_schemes(secure);
    let url = format!(
        "{}://{}:{}/json/version",
        http_scheme,
        bracket_ipv6(host),
        port
    );

    let body = tokio::time::timeout(timeout, reqwest_get_string(&url, headers, trust))
        .await
        .map_err(|_| format!("Timeout connecting to CDP at {}:{}", host, port))??;

    serde_json::from_str(&body).map_err(|e| format!("Invalid /json/version response: {}", e))
}

/// Rewrites a discovered WebSocket URL onto the target host, port, and scheme
/// that discovery queried. Non-WebSocket or opaque URLs are rejected so a
/// malicious discovery response cannot redirect the dial via authority syntax.
fn rewrite_ws_host(ws_url: &str, host: &str, port: u16, secure: bool) -> Result<String, String> {
    let scheme = if secure { "wss" } else { "ws" };
    let parsed = url::Url::parse(ws_url)
        .map_err(|_| format!("Invalid WebSocket URL in CDP discovery at {host}:{port}"))?;
    if !matches!(parsed.scheme(), "ws" | "wss")
        || parsed.cannot_be_a_base()
        || !parsed.path().starts_with('/')
    {
        return Err(format!(
            "Unsupported WebSocket URL in CDP discovery at {host}:{port}"
        ));
    }
    let mut target = url::Url::parse(&format!("{scheme}://{}:{port}/", bracket_ipv6(host)))
        .map_err(|_| format!("Invalid CDP target {host}:{port}"))?;
    target.set_path(parsed.path());
    target.set_query(parsed.query());
    if !is_expected_ws_target(&target, scheme, host, port) {
        return Err(format!(
            "CDP discovery URL could not be pinned to {host}:{port}"
        ));
    }
    Ok(target.to_string())
}

/// Returns true when `url` is the `scheme` WebSocket target on `host:port`
/// without embedded credentials.
fn is_expected_ws_target(url: &url::Url, scheme: &str, host: &str, port: u16) -> bool {
    url.scheme() == scheme
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .host_str()
            .is_some_and(|found| strip_brackets(found) == strip_brackets(host))
        && url.port_or_known_default() == Some(port)
}

/// Removes the brackets `url` uses around an IPv6 host.
fn strip_brackets(host: &str) -> &str {
    host.trim_start_matches('[').trim_end_matches(']')
}

/// Append a query string to a URL, preserving any existing query parameters.
fn append_query(url: &str, query: Option<&str>) -> String {
    match query {
        Some(q) if !q.is_empty() => {
            if let Ok(mut parsed) = url::Url::parse(url) {
                {
                    let mut pairs = parsed.query_pairs_mut();
                    pairs.extend_pairs(url::form_urlencoded::parse(q.as_bytes()));
                }
                parsed.to_string()
            } else {
                // Fallback: raw string append
                if url.contains('?') {
                    format!("{}&{}", url, q)
                } else {
                    format!("{}?{}", url, q)
                }
            }
        }
        _ => url.to_string(),
    }
}

/// Fetch `/json/list` and extract the `webSocketDebuggerUrl` from the first
/// target with `type == "browser"`, or the first target if none has that type.
async fn fetch_cdp_list(
    host: &str,
    port: u16,
    timeout: Duration,
    headers: &[(String, String)],
    secure: bool,
    trust: &crate::tls::TrustOptions,
) -> Result<String, String> {
    let (http_scheme, _) = discovery_schemes(secure);
    let url = format!(
        "{}://{}:{}/json/list",
        http_scheme,
        bracket_ipv6(host),
        port
    );

    let body = tokio::time::timeout(timeout, reqwest_get_string(&url, headers, trust))
        .await
        .map_err(|_| format!("Timeout connecting to /json/list at {}:{}", host, port))??;

    let targets: Vec<serde_json::Value> =
        serde_json::from_str(&body).map_err(|e| format!("Invalid /json/list response: {}", e))?;

    // Prefer targets with type "browser", fall back to first target with a ws URL
    let browser_target = targets
        .iter()
        .find(|t| t.get("type").and_then(|v| v.as_str()) == Some("browser"));

    let target = browser_target.or_else(|| targets.first());

    target
        .and_then(|t| t.get("webSocketDebuggerUrl"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "No webSocketDebuggerUrl found in /json/list targets".to_string())
}

/// Discover a CDP endpoint by connecting directly to `ws://host:port/devtools/browser`
/// (`wss://` when `secure`) and verifying it responds to `Browser.getVersion`.
/// Returns the WebSocket URL on success.
async fn discover_cdp_ws(
    host: &str,
    port: u16,
    timeout: Duration,
    headers: &[(String, String)],
    secure: bool,
    trust: &crate::tls::TrustOptions,
) -> Result<String, String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};

    let (_, ws_scheme) = discovery_schemes(secure);
    let ws_url = format!(
        "{}://{}:{}/devtools/browser",
        ws_scheme,
        bracket_ipv6(host),
        port
    );
    let mut request = ws_url
        .as_str()
        .into_client_request()
        .map_err(|e| format!("Invalid WebSocket URL {}: {}", ws_url, e))?;
    for (key, value) in headers {
        if let (Ok(name), Ok(val)) = (key.parse::<HeaderName>(), value.parse::<HeaderValue>()) {
            request.headers_mut().insert(name, val);
        }
    }

    let connector = if secure {
        crate::tls::tungstenite_connector(trust)?
    } else {
        None
    };

    tokio::time::timeout(timeout, async {
        let mut ws_stream = super::proxy::connect(
            request,
            Some(crate::native::connect::websocket_config()),
            connector,
        )
        .await
        .map_err(|error| match error {
            super::proxy::ConnectError::Routing(message) => {
                format!("WebSocket connect failed at {}: {}", ws_url, message)
            }
            super::proxy::ConnectError::Handshake(error) => match &*error {
                tokio_tungstenite::tungstenite::Error::Http(response)
                    if matches!(response.status().as_u16(), 401 | 403) =>
                {
                    format!(
                        "CDP authentication failed (HTTP {})",
                        response.status().as_u16()
                    )
                }
                tokio_tungstenite::tungstenite::Error::Tls(_) => {
                    format!("CDP TLS error: {error}")
                }
                _ => format!("WebSocket connect failed at {}: {}", ws_url, error),
            },
        })?;

        let cmd = r#"{"id":1,"method":"Browser.getVersion"}"#;
        ws_stream
            .send(Message::Text(cmd.into()))
            .await
            .map_err(|e| format!("Failed to send command: {}", e))?;

        #[derive(serde::Deserialize)]
        struct CdpReply {
            id: u64,
        }

        let mut result: Result<(), String> = Err("No valid CDP response received".to_string());
        while let Some(msg) = ws_stream.next().await {
            match msg {
                Ok(Message::Text(text)) => {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                        if value.get("id").and_then(|v| v.as_u64()) == Some(1)
                            && value.get("type").is_none()
                        {
                            result = Ok(());
                            break;
                        }
                    }
                }
                Ok(Message::Close(_)) | Err(_) => break,
                _ => continue,
            }
        }

        let _ = ws_stream.close(None).await;
        result
    })
    .await
    .map_err(|_| format!("Timeout connecting to WebSocket at {}", ws_url))?
    .map(|()| ws_url)
}

fn is_terminal_error(error: &str) -> bool {
    error.starts_with("CDP authentication failed (")
        || is_tls_failure(error)
        || super::proxy::is_routing_error(error)
}

async fn reqwest_get_string(
    url: &str,
    headers: &[(String, String)],
    trust: &crate::tls::TrustOptions,
) -> Result<String, String> {
    reqwest_get_string_with_env(url, headers, trust, &super::proxy::ProcessEnv).await
}

/// `reqwest_get_string`, reading the proxy variables from `env`. Discovery must
/// route exactly as the WebSocket attach does, so the client reads no proxy
/// variable itself and instead uses the one proxy decision `cdp::proxy` makes.
async fn reqwest_get_string_with_env(
    url: &str,
    headers: &[(String, String)],
    trust: &crate::tls::TrustOptions,
    env: &(impl super::proxy::ProxyEnv + ?Sized),
) -> Result<String, String> {
    let builder = crate::tls::apply_to_reqwest(reqwest::Client::builder(), trust)?
        .redirect(reqwest::redirect::Policy::custom(discovery_redirect));
    let parsed = url::Url::parse(url).map_err(|e| format!("Invalid CDP URL {url}: {e}"))?;
    let builder = super::proxy::route_through_proxy(builder, &parsed, env)?;
    let client = builder.build().map_err(|e| e.to_string())?;
    let mut request = client.get(url);
    for (key, value) in headers {
        request = request.header(key, value);
    }
    let resp = request.send().await.map_err(|error| {
        let formatted = format_transport_error(&error, DISCOVERY_TARGET);
        if is_tls_failure(&formatted) {
            formatted
        } else if error.is_timeout() {
            format!("Timeout connecting to CDP: {formatted}")
        } else {
            format!("Failed to connect to CDP: {formatted}")
        }
    })?;
    let status = resp.status().as_u16();
    if matches!(status, 401 | 403) {
        return Err(format!("CDP authentication failed (HTTP {status})"));
    }
    if (300..400).contains(&status) {
        return Err(format!("CDP discovery redirect refused (HTTP {status})"));
    }
    let body = read_bounded_body(resp, MAX_DISCOVERY_BODY, DISCOVERY_BODY_LABEL).await?;
    String::from_utf8(body).map_err(|_| "CDP discovery response was not UTF-8".to_string())
}

/// Keeps a discovery redirect only on the original origin and within the limit.
fn discovery_redirect(attempt: reqwest::redirect::Attempt<'_>) -> reqwest::redirect::Action {
    if redirects_to_origin(attempt.previous(), attempt.url()) {
        attempt.follow()
    } else {
        attempt.stop()
    }
}

/// Returns true when `next` keeps the first request's origin and stays under
/// [`MAX_DISCOVERY_REDIRECTS`], so discovery never crosses origins or drops TLS.
fn redirects_to_origin(previous: &[url::Url], next: &url::Url) -> bool {
    previous.len() < MAX_DISCOVERY_REDIRECTS
        && previous
            .first()
            .is_some_and(|origin| origin.origin() == next.origin())
}

/// Waits for a spawned browser to advertise its CDP endpoint, refusing an
/// answer that does not come from this launch's own process.
pub(crate) async fn wait_for_cdp(
    label: &str,
    child: &mut Child,
    port: u16,
    output: &ChildOutput,
    startup_timeout: Duration,
    poll_interval: Duration,
    discovery_timeout: Duration,
) -> Result<String, LaunchFailure> {
    let deadline = Instant::now() + startup_timeout;
    let mut last_probe = None;
    let mut competing_listener = false;

    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(exited(label, Some(status), last_probe.as_deref(), child, output).await);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(
            remaining,
            discover_cdp_url_with_timeout("127.0.0.1", port, None, discovery_timeout),
        )
        .await
        {
            Ok(Ok(url)) => match child.try_wait() {
                Ok(None) => {
                    match browser_process::listening_port_ownership(child.id(), port).await {
                        browser_process::PortOwnership::Owned
                        | browser_process::PortOwnership::Unknown => return Ok(url),
                        browser_process::PortOwnership::OtherProcess => {
                            competing_listener = true;
                            last_probe =
                                Some(format!("Port {port} is already in use by another process"));
                        }
                    }
                }
                _ => return Err(exited(label, None, last_probe.as_deref(), child, output).await),
            },
            Ok(Err(error)) => last_probe = Some(error),
            Err(_) => last_probe = Some("CDP discovery exceeded the startup deadline".to_string()),
        }

        if Instant::now() >= deadline {
            let message = format!(
                "driver_failed_to_start: Timed out after {}ms waiting for {label} CDP endpoint on port {port}{}{}",
                startup_timeout.as_millis(),
                probe_detail(last_probe.as_deref()),
                output.detail()
            );
            return Err(if competing_listener {
                LaunchFailure::conflict(message)
            } else {
                LaunchFailure::fatal(message)
            });
        }

        tokio::time::sleep(poll_interval.min(deadline.saturating_duration_since(Instant::now())))
            .await;
    }
}

async fn exited(
    label: &str,
    status: Option<std::process::ExitStatus>,
    last_probe: Option<&str>,
    child: &mut Child,
    output: &ChildOutput,
) -> LaunchFailure {
    let status = status
        .map(|status| format!(" (status: {status})"))
        .unwrap_or_default();
    browser_process::exited(
        format!(
            "driver_failed_to_start: {label} exited before CDP became ready{status}{}",
            probe_detail(last_probe)
        ),
        child,
        output,
    )
    .await
}

fn probe_detail(last_probe: Option<&str>) -> String {
    match last_probe {
        Some(error) => format!("\nLast probe error: {error}"),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::test_wire::{
        spawn_http, spawn_http_ws, spawn_scripted_http, HttpReply, WsHandler, WsReply,
    };
    use serde_json::{json, Value};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn version_info() -> HttpReply {
        HttpReply::json(r#"{"webSocketDebuggerUrl":"ws://127.0.0.1:1234/"}"#)
    }

    fn version_reply() -> WsHandler {
        Box::new(|message: Value| -> WsReply {
            let id = message.get("id").cloned()?;
            Some(json!({
                "id": id,
                "result": {"protocolVersion": "1.3", "product": "Chrome/136"}
            }))
        })
    }

    #[tokio::test]
    async fn authentication_failure_stops_discovery() {
        for (denied, status) in [("401 Unauthorized", 401), ("403 Forbidden", 403)] {
            let server = spawn_http(move |_| HttpReply::status(denied, "")).await;
            let error = discover_cdp_url("127.0.0.1", server.port, None)
                .await
                .unwrap_err();
            assert!(error.contains(&format!("HTTP {status}")), "{error}");
            assert_eq!(
                server.requests().len(),
                1,
                "discovery retried after HTTP {status}"
            );
        }
    }

    #[tokio::test]
    async fn discovery_sends_cdp_headers_on_json_version() {
        let server = spawn_http(|_| version_info()).await;

        let headers = vec![("Authorization".to_string(), "Bearer t".to_string())];
        discover_cdp_url_with_headers("127.0.0.1", server.port, None, &headers, false)
            .await
            .unwrap();
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "discovery made extra requests");
        assert_eq!(requests[0].path, "/json/version");
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].header("authorization"), Some("Bearer t"));
    }

    #[tokio::test]
    async fn discovery_does_not_forward_cdp_headers_across_origins() {
        let other = spawn_http(|_| HttpReply::status("404 Not Found", "")).await;
        let other_port = other.port;
        let redirect = spawn_http(move |_| {
            HttpReply::redirect(format!("http://localhost:{other_port}/json/version"))
        })
        .await;

        let headers = vec![("X-API-Key".to_string(), "secret".to_string())];
        let _ =
            discover_cdp_url_with_headers("127.0.0.1", redirect.port, None, &headers, false).await;
        assert!(
            other.requests().is_empty(),
            "discovery followed a cross-origin redirect with CDP headers"
        );
    }

    #[tokio::test]
    async fn discovery_refuses_a_redirect_that_would_bypass_the_proxy_policy() {
        // A loopback discovery endpoint is exempt from the proxy, and its
        // redirect names a host whose routing was never decided. Following it
        // would dial that host directly instead of through the proxy the
        // environment selects, so the redirect must be refused.
        let server = spawn_http(|_| HttpReply::redirect("http://198.51.100.1/json/version")).await;
        let env =
            |name: &str| (name == "HTTP_PROXY").then(|| "http://proxy.corp.test:3128".to_string());
        let url = format!("http://127.0.0.1:{}/json/version", server.port);
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            reqwest_get_string_with_env(&url, &[], &crate::tls::TrustOptions::default(), &env),
        )
        .await
        .expect("the redirect target must never be dialled")
        .unwrap_err();
        assert!(error.contains("CDP discovery redirect refused"), "{error}");
        assert_eq!(
            server.requests().len(),
            1,
            "the redirect target was dialled"
        );
    }

    #[tokio::test]
    async fn discovers_ws_url_from_json_version() {
        let server = spawn_http(|_| version_info()).await;

        let ws_url = discover_cdp_url("127.0.0.1", server.port, None)
            .await
            .unwrap();
        assert_eq!(ws_url, format!("ws://127.0.0.1:{}/", server.port));
    }

    #[tokio::test]
    async fn returns_error_when_version_returns_invalid_json() {
        let server = spawn_http(|_| HttpReply::json("not-json")).await;

        let err = discover_cdp_url("127.0.0.1", server.port, None)
            .await
            .unwrap_err();
        assert!(err.contains("Invalid /json/version response"), "{err}");
    }

    #[tokio::test]
    async fn falls_back_to_json_list_on_version_404() {
        let server = spawn_scripted_http([
            HttpReply::status("404 Not Found", ""),
            HttpReply::json(
                r#"[{"type":"browser","webSocketDebuggerUrl":"ws://127.0.0.1:1234/devtools/browser/abc"}]"#,
            ),
        ])
        .await;

        let ws_url = discover_cdp_url("127.0.0.1", server.port, None)
            .await
            .unwrap();
        assert!(ws_url.contains("/devtools/browser/abc"), "{ws_url}");
        assert!(ws_url.contains(&server.port.to_string()), "{ws_url}");
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "discovery made extra requests");
        assert_eq!(requests[0].path, "/json/version");
        assert_eq!(requests[1].path, "/json/list");
    }

    #[tokio::test]
    async fn falls_back_to_ws_when_http_returns_404() {
        let server = spawn_http_ws(
            |_| HttpReply::status("404 Not Found", ""),
            |_| Some(version_reply()),
        )
        .await;

        let ws_url = discover_cdp_url("127.0.0.1", server.port, None)
            .await
            .unwrap();
        assert_eq!(
            ws_url,
            format!("ws://127.0.0.1:{}/devtools/browser", server.port)
        );
        let messages = server.messages();
        assert_eq!(messages.len(), 1, "discovery sent extra commands");
        assert_eq!(messages[0]["method"], "Browser.getVersion");
    }

    #[tokio::test]
    async fn secure_discovery_never_sends_headers_in_plaintext() {
        // Plaintext server: every discovery method of a secure (https) target
        // must attempt TLS and fail rather than downgrading to http/ws and
        // leaking the auth header onto the wire.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut captured = Vec::new();
            for _ in 0..3 {
                let accept = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await;
                let Ok(Ok((mut s, _))) = accept else { break };
                let mut buf = [0u8; 2048];
                let n = tokio::time::timeout(Duration::from_secs(1), s.read(&mut buf))
                    .await
                    .unwrap_or(Ok(0))
                    .unwrap_or(0);
                captured.extend_from_slice(&buf[..n]);
            }
            captured
        });

        let headers = vec![(
            "Authorization".to_string(),
            "Bearer secret-token".to_string(),
        )];
        let err = discover_cdp_url_with_headers("127.0.0.1", port, None, &headers, true)
            .await
            .unwrap_err();
        assert!(err.contains("All CDP discovery methods failed"), "{err}");
        let captured = String::from_utf8_lossy(&server.await.unwrap()).to_string();
        assert!(!captured.contains("secret-token"), "{captured}");
        assert!(!captured.contains("GET /json"), "{captured}");
    }

    #[test]
    fn rewrite_ws_host_replaces_host_and_port() {
        let original = "ws://127.0.0.1:9222/devtools/browser/abc";
        let rewritten = rewrite_ws_host(original, "10.211.55.12", 9223, false).unwrap();
        assert_eq!(rewritten, "ws://10.211.55.12:9223/devtools/browser/abc");
    }

    #[test]
    fn rewrite_ws_host_upgrades_to_wss_when_secure() {
        let original = "ws://127.0.0.1:9222/devtools/browser/abc";
        let rewritten = rewrite_ws_host(original, "10.211.55.12", 8443, true).unwrap();
        assert_eq!(rewritten, "wss://10.211.55.12:8443/devtools/browser/abc");
    }

    #[test]
    fn rewrite_ws_host_handles_ipv6() {
        let original = "ws://127.0.0.1:9222/devtools/browser/abc";
        let rewritten = rewrite_ws_host(original, "::1", 9222, false).unwrap();
        assert_eq!(rewritten, "ws://[::1]:9222/devtools/browser/abc");
    }

    #[test]
    fn rewrite_ws_host_keeps_port_80_when_secure() {
        let original = "ws://127.0.0.1:9222/devtools/browser/abc";
        let rewritten = rewrite_ws_host(original, "grid.example", 80, true).unwrap();
        assert_eq!(rewritten, "wss://grid.example:80/devtools/browser/abc");
        let parsed = url::Url::parse(&rewritten).unwrap();
        assert_eq!(parsed.scheme(), "wss");
        assert_eq!(parsed.port_or_known_default(), Some(80));
    }

    #[test]
    fn rewrite_ws_host_keeps_plain_port_80() {
        let original = "ws://127.0.0.1:9222/devtools/browser/abc";
        let rewritten = rewrite_ws_host(original, "grid.example", 80, false).unwrap();
        let parsed = url::Url::parse(&rewritten).unwrap();
        assert_eq!(parsed.scheme(), "ws");
        assert_eq!(parsed.host_str(), Some("grid.example"));
        assert_eq!(parsed.port_or_known_default(), Some(80));
    }

    #[test]
    fn rewrite_ws_host_pins_scheme_host_and_port() {
        let original = "wss://elsewhere.example:443/devtools/browser/abc?token=xyz";
        let rewritten = rewrite_ws_host(original, "10.211.55.12", 9223, false).unwrap();
        assert_eq!(
            rewritten,
            "ws://10.211.55.12:9223/devtools/browser/abc?token=xyz"
        );
    }

    #[test]
    fn rewrite_ws_host_rejects_opaque_and_non_ws_urls() {
        for bad in [
            "data:@127.0.0.1:9999/evil",
            "javascript:@127.0.0.1:9999/evil",
            "http://127.0.0.1:9222/devtools/browser/abc",
            "not-a-url",
        ] {
            assert!(
                rewrite_ws_host(bad, "grid.example", 9222, true).is_err(),
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn append_query_adds_params_to_url_without_query() {
        let url = "ws://127.0.0.1:9222/devtools/browser/abc";
        let result = append_query(url, Some("mode=Hello"));
        assert_eq!(
            result,
            "ws://127.0.0.1:9222/devtools/browser/abc?mode=Hello"
        );
    }

    #[test]
    fn append_query_merges_with_existing_query() {
        let url = "ws://127.0.0.1:9222/devtools/browser/abc?token=xyz";
        let result = append_query(url, Some("mode=Hello"));
        assert_eq!(
            result,
            "ws://127.0.0.1:9222/devtools/browser/abc?token=xyz&mode=Hello"
        );
    }

    #[test]
    fn append_query_noop_for_none() {
        let url = "ws://127.0.0.1:9222/devtools/browser/abc";
        let result = append_query(url, None);
        assert_eq!(result, url);
    }

    #[test]
    fn append_query_noop_for_empty() {
        let url = "ws://127.0.0.1:9222/devtools/browser/abc";
        let result = append_query(url, Some(""));
        assert_eq!(result, url);
    }

    #[test]
    fn append_query_handles_multiple_params() {
        let url = "ws://127.0.0.1:9222/devtools/browser/abc";
        let result = append_query(url, Some("mode=Hello&token=abc"));
        assert_eq!(
            result,
            "ws://127.0.0.1:9222/devtools/browser/abc?mode=Hello&token=abc"
        );
    }

    #[tokio::test]
    async fn discover_preserves_query_params() {
        let server = spawn_http(|_| version_info()).await;

        let ws_url = discover_cdp_url("127.0.0.1", server.port, Some("mode=Hello"))
            .await
            .unwrap();
        assert_eq!(
            ws_url,
            format!("ws://127.0.0.1:{}/?mode=Hello", server.port)
        );
    }

    #[tokio::test]
    async fn discovery_pins_the_dial_to_the_requested_target() {
        let server = spawn_http(|_| {
            HttpReply::json(
                r#"{"webSocketDebuggerUrl":"wss://elsewhere.example:443/devtools/browser/abc"}"#,
            )
        })
        .await;

        let ws_url = discover_cdp_url("127.0.0.1", server.port, Some("mode=Hello"))
            .await
            .unwrap();
        assert_eq!(
            ws_url,
            format!(
                "ws://127.0.0.1:{}/devtools/browser/abc?mode=Hello",
                server.port
            )
        );
    }

    #[test]
    fn redirect_policy_stays_on_the_original_origin() {
        let origin = url::Url::parse("https://grid.example/json/version").unwrap();
        let same_origin = url::Url::parse("https://grid.example/json/list").unwrap();
        assert!(redirects_to_origin(
            std::slice::from_ref(&origin),
            &same_origin
        ));
        for other in [
            "http://grid.example/json/list",
            "https://grid.example:9222/json/list",
            "https://other.example/json/list",
        ] {
            let next = url::Url::parse(other).unwrap();
            assert!(
                !redirects_to_origin(std::slice::from_ref(&origin), &next),
                "{other}"
            );
        }

        let chain: Vec<url::Url> = (0..MAX_DISCOVERY_REDIRECTS)
            .map(|_| origin.clone())
            .collect();
        assert!(redirects_to_origin(
            &chain[..MAX_DISCOVERY_REDIRECTS - 1],
            &same_origin
        ));
        assert!(!redirects_to_origin(&chain, &same_origin));
    }

    #[tokio::test]
    async fn headerless_discovery_refuses_cross_origin_redirects() {
        let other = spawn_http(|_| HttpReply::status("404 Not Found", "")).await;
        let other_port = other.port;
        let redirect = spawn_http(move |_| {
            HttpReply::redirect(format!("http://127.0.0.1:{other_port}/json/version"))
        })
        .await;

        let error = discover_cdp_url("127.0.0.1", redirect.port, None)
            .await
            .unwrap_err();
        assert!(error.contains("redirect refused"), "{error}");
        assert!(
            other.requests().is_empty(),
            "a headerless discovery followed a cross-origin redirect"
        );
    }

    #[tokio::test]
    async fn loopback_discovery_ignores_http_proxy() {
        let server = spawn_http(|_| HttpReply::json("{\"ok\":true}")).await;
        let guard =
            crate::test_utils::EnvGuard::new(&["HTTP_PROXY", "http_proxy", "NO_PROXY", "no_proxy"]);
        guard.set("HTTP_PROXY", "http://127.0.0.1:9");
        guard.set("http_proxy", "http://127.0.0.1:9");
        guard.remove("NO_PROXY");
        guard.remove("no_proxy");

        let body = reqwest_get_string(
            &format!("http://127.0.0.1:{}/json/version", server.port),
            &[],
            &crate::tls::TrustOptions::default(),
        )
        .await
        .expect("loopback discovery must bypass the ambient HTTP proxy");
        assert_eq!(body, "{\"ok\":true}");
    }

    fn http_200(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{}",
            body.len(),
            body
        )
    }

    /// A forward proxy that answers any request itself, recording what it saw.
    async fn forward_proxy(
        response: String,
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let recorded = recorded.clone();
                let response = response.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        head.extend_from_slice(&chunk[..read]);
                    }
                    recorded
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&head).into_owned());
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (addr, seen)
    }

    #[tokio::test]
    async fn cdp_discovery_uses_the_proxy_the_attach_would_use() {
        let (addr, seen) = forward_proxy(http_200(r#"{"Browser":"Chrome/"}"#)).await;
        let env = move |name: &str| (name == "HTTP_PROXY").then(|| format!("http://{addr}"));
        // The host does not resolve, so reaching it proves the proxy carried it.
        let body = reqwest_get_string_with_env(
            "http://cdp.proxy.test:9222/json/version",
            &[],
            &crate::tls::TrustOptions::default(),
            &env,
        )
        .await
        .unwrap();
        assert!(body.contains("Browser"), "{body}");

        let seen = seen.lock().unwrap();
        let head = seen.first().expect("the proxy should see the request");
        assert!(
            head.starts_with("GET http://cdp.proxy.test:9222/json/version HTTP/1.1\r\n"),
            "{head}"
        );
    }

    #[tokio::test]
    async fn cdp_discovery_never_sends_a_request_around_an_unsupported_proxy() {
        let env = |name: &str| {
            (name == "HTTP_PROXY").then(|| "socks5://proxyuser:s3cret@proxy.corp:1080".to_string())
        };
        let error = reqwest_get_string_with_env(
            "http://cdp.proxy.test:9222/json/version",
            &[],
            &crate::tls::TrustOptions::default(),
            &env,
        )
        .await
        .unwrap_err();
        assert!(error.contains("SOCKS proxy"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
    }

    #[tokio::test]
    async fn discovery_honors_custom_connect_timeout_against_slow_server() {
        async fn spawn_delayed_version_server(
            delay: Duration,
        ) -> (u16, tokio::task::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let handle = tokio::spawn(async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    tokio::time::sleep(delay).await;
                    let body = format!(
                        r#"{{"webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/slow"}}"#
                    );
                    let _ = socket.write_all(http_200(&body).as_bytes()).await;
                }
            });
            (port, handle)
        }

        // Short timeout fails while the slow server is still starting up.
        let (short_port, short_handle) =
            spawn_delayed_version_server(Duration::from_millis(400)).await;
        let err = discover_cdp_url_with_headers_and_tls_timeout(
            "127.0.0.1",
            short_port,
            None,
            &[],
            false,
            &crate::tls::TrustOptions::default(),
            Some(Duration::from_millis(120)),
        )
        .await
        .unwrap_err();
        assert!(err.contains("Timeout"), "{err}");
        let _ = short_handle.await;

        // Raised timeout waits out the startup delay and resolves the WebSocket URL.
        let (long_port, long_handle) =
            spawn_delayed_version_server(Duration::from_millis(350)).await;
        let ws_url = discover_cdp_url_with_headers_and_tls_timeout(
            "127.0.0.1",
            long_port,
            None,
            &[],
            false,
            &crate::tls::TrustOptions::default(),
            Some(Duration::from_secs(2)),
        )
        .await
        .unwrap();
        assert_eq!(
            ws_url,
            format!("ws://127.0.0.1:{long_port}/devtools/browser/slow")
        );
        long_handle.await.unwrap();
    }
}
