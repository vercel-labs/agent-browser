use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

use super::types::BrowserVersionInfo;

/// Default timeout for CDP discovery HTTP requests.
const DEFAULT_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);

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
    discover(
        host,
        port,
        query,
        DEFAULT_DISCOVERY_TIMEOUT,
        headers,
        secure,
        trust,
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
        timeout,
        &[],
        false,
        &crate::tls::TrustOptions::default(),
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

async fn discover(
    host: &str,
    port: u16,
    query: Option<&str>,
    timeout: Duration,
    headers: &[(String, String)],
    secure: bool,
    trust: &crate::tls::TrustOptions,
) -> Result<String, String> {
    // Primary: /json/version (standard path)
    let version_err = match fetch_cdp_info(host, port, timeout, headers, secure, trust).await {
        Ok(info) => {
            if let Some(ws_url) = info.web_socket_debugger_url {
                return Ok(append_query(
                    &rewrite_ws_host(&ws_url, host, port, secure),
                    query,
                ));
            }
            format!(
                "No webSocketDebuggerUrl in /json/version at {}:{}",
                host, port
            )
        }
        Err(e) => e,
    };

    // Fallback: /json/list (returns target list; look for the browser target)
    let list_err = match fetch_cdp_list(host, port, timeout, headers, secure, trust).await {
        Ok(ws_url) => {
            return Ok(append_query(
                &rewrite_ws_host(&ws_url, host, port, secure),
                query,
            ))
        }
        Err(e) => e,
    };

    // Final fallback: direct WebSocket at /devtools/browser.
    // Chrome 136+ with UI-based remote debugging (chrome://inspect) exposes
    // CDP over WebSocket but does not serve HTTP discovery endpoints.
    match discover_cdp_ws(host, port, timeout, headers, secure, trust).await {
        Ok(ws_url) => Ok(append_query(&ws_url, query)),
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
        .map_err(|_| format!("Timeout connecting to CDP at {}:{}", host, port))?
        .map_err(|e| format!("Failed to connect to CDP at {}:{}: {}", host, port, e))?;

    serde_json::from_str(&body).map_err(|e| format!("Invalid /json/version response: {}", e))
}

/// Rewrite the host and port in a WebSocket URL to match the target we
/// actually connected to. Chrome's `/json/version` always returns
/// `ws://127.0.0.1:<local-port>/...` which is unreachable when the
/// browser is on a remote machine or behind a port-forward.
/// When discovery ran over TLS, upgrade the scheme to `wss` so the returned
/// URL keeps the encryption (and auth headers) of the original connection.
fn rewrite_ws_host(ws_url: &str, host: &str, port: u16, secure: bool) -> String {
    if let Ok(mut parsed) = url::Url::parse(ws_url) {
        let _ = parsed.set_host(Some(&bracket_ipv6(host)));
        let _ = parsed.set_port(Some(port));
        if secure {
            let _ = parsed.set_scheme("wss");
        }
        parsed.to_string()
    } else {
        ws_url.to_string()
    }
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
        .map_err(|_| format!("Timeout connecting to /json/list at {}:{}", host, port))?
        .map_err(|e| {
            format!(
                "Failed to connect to /json/list at {}:{}: {}",
                host, port, e
            )
        })?;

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
        let mut ws_stream = super::proxy::connect(request, None, connector)
            .await
            .map_err(|e| format!("WebSocket connect failed at {}: {}", ws_url, e))?;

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
                    if serde_json::from_str::<CdpReply>(&text).is_ok_and(|r| r.id == 1) {
                        result = Ok(());
                        break;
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

async fn reqwest_get_string(
    url: &str,
    headers: &[(String, String)],
    trust: &crate::tls::TrustOptions,
) -> Result<String, String> {
    reqwest_get_string_with_env(url, headers, trust, &|name| std::env::var(name).ok()).await
}

/// `reqwest_get_string`, reading the proxy variables from `env`. Discovery must
/// route exactly as the WebSocket attach does, so the client reads no proxy
/// variable itself and instead uses the one proxy decision `cdp::proxy` makes.
async fn reqwest_get_string_with_env(
    url: &str,
    headers: &[(String, String)],
    trust: &crate::tls::TrustOptions,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<String, String> {
    // The proxy decision below is made once, for `url`. A redirect would name a
    // different target whose routing was never checked, and following it would
    // dial that host directly, outside the environment's proxy policy. A CDP
    // discovery endpoint does not redirect, so refuse the response instead of
    // following it.
    let builder = crate::tls::apply_to_reqwest(reqwest::Client::builder(), trust)?
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
    let parsed = url::Url::parse(url).map_err(|e| format!("Invalid CDP URL {url}: {e}"))?;
    let builder = match super::proxy::http_proxy(&parsed, env)? {
        Some(proxy) => builder.proxy(
            reqwest::Proxy::all(proxy.as_str())
                .map_err(|e| format!("Invalid CDP proxy URL: {e}"))?,
        ),
        None => builder,
    };
    let client = builder.build().map_err(|e| e.to_string())?;
    let mut request = client.get(url);
    for (key, value) in headers {
        request = request.header(key, value);
    }
    let resp = request.send().await.map_err(|e| e.to_string())?;
    if resp.status().is_redirection() {
        let target = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("no Location header");
        return Err(format!(
            "Refusing CDP discovery redirect from {url} to {target}: a CDP discovery endpoint does not redirect"
        ));
    }
    resp.text().await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const HTTP_404: &str =
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    fn http_200(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{}",
            body.len(), body
        )
    }

    async fn accept_http(listener: &TcpListener, response: &str) {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = s.read(&mut buf).await;
        s.write_all(response.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn discovery_sends_cdp_headers_on_json_version() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            s.write_all(http_200(r#"{"webSocketDebuggerUrl":"ws://127.0.0.1:1234/"}"#).as_bytes())
                .await
                .unwrap();
            request
        });

        let headers = vec![("Authorization".to_string(), "Bearer t".to_string())];
        discover_cdp_url_with_headers("127.0.0.1", port, None, &headers, false)
            .await
            .unwrap();
        let request = server.await.unwrap();
        assert!(request.starts_with("get /json/version"), "{request}");
        assert!(request.contains("authorization: bearer t"), "{request}");
    }

    #[tokio::test]
    async fn discovery_does_not_forward_cdp_headers_across_origins() {
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_port = other.local_addr().unwrap().port();
        let other_server = tokio::spawn(async move {
            let Ok(Ok((mut s, _))) =
                tokio::time::timeout(Duration::from_secs(2), other.accept()).await
            else {
                return String::new();
            };
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let _ = s.write_all(HTTP_404.as_bytes()).await;
            String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase()
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://localhost:{other_port}/json/version\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(redirect.as_bytes()).await;
            }
        });

        let headers = vec![("X-API-Key".to_string(), "secret".to_string())];
        let error = discover_cdp_url_with_headers("127.0.0.1", port, None, &headers, false)
            .await
            .unwrap_err();
        assert!(error.contains("Refusing CDP discovery redirect"), "{error}");
        // No request reaches the other origin, so its auth header cannot either.
        let request = other_server.await.unwrap();
        assert!(request.is_empty(), "{request}");
    }

    #[tokio::test]
    async fn discovery_refuses_a_redirect_that_would_bypass_the_proxy_policy() {
        // A loopback discovery endpoint is exempt from the proxy, and its
        // redirect names a host whose routing was never decided. Following it
        // would dial that host directly instead of through the proxy the
        // environment selects, so the redirect must be refused.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            accept_http(
                &listener,
                "HTTP/1.1 302 Found\r\nLocation: http://198.51.100.1/json/version\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        });
        let env =
            |name: &str| (name == "HTTP_PROXY").then(|| "http://proxy.corp.test:3128".to_string());
        let url = format!("http://127.0.0.1:{port}/json/version");
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            reqwest_get_string_with_env(&url, &[], &crate::tls::TrustOptions::default(), &env),
        )
        .await
        .expect("the redirect target must never be dialled")
        .unwrap_err();
        assert!(error.contains("Refusing CDP discovery redirect"), "{error}");
        assert!(error.contains("198.51.100.1"), "{error}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn discovers_ws_url_from_json_version() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            accept_http(
                &listener,
                &http_200(r#"{"webSocketDebuggerUrl":"ws://127.0.0.1:1234/"}"#),
            )
            .await;
        });

        let ws_url = discover_cdp_url("127.0.0.1", port, None).await.unwrap();
        assert_eq!(ws_url, format!("ws://127.0.0.1:{}/", port));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn returns_error_when_version_returns_invalid_json() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            accept_http(&listener, &http_200("not-json")).await;
            // /json/list and ws fallback both fail (server closes)
        });

        let err = discover_cdp_url("127.0.0.1", port, None).await.unwrap_err();
        assert!(err.contains("Invalid /json/version response"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn falls_back_to_json_list_on_version_404() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            accept_http(&listener, HTTP_404).await;
            accept_http(
                &listener,
                &http_200(r#"[{"type":"browser","webSocketDebuggerUrl":"ws://127.0.0.1:1234/devtools/browser/abc"}]"#),
            ).await;
        });

        let ws_url = discover_cdp_url("127.0.0.1", port, None).await.unwrap();
        assert!(ws_url.contains("/devtools/browser/abc"));
        assert!(ws_url.contains(&port.to_string()));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn falls_back_to_ws_when_http_returns_404() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            // /json/version -> 404, /json/list -> 404
            accept_http(&listener, HTTP_404).await;
            accept_http(&listener, HTTP_404).await;

            // WebSocket handshake + respond to Browser.getVersion
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            if let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: serde_json::Value = serde_json::from_str(&text).unwrap();
                let id = req.get("id").unwrap();
                let reply = format!(
                    r#"{{"id":{},"result":{{"protocolVersion":"1.3","product":"Chrome/136"}}}}"#,
                    id
                );
                ws.send(Message::Text(reply)).await.unwrap();
            }
            let _ = ws.close(None).await;
        });

        let ws_url = discover_cdp_url("127.0.0.1", port, None).await.unwrap();
        assert_eq!(ws_url, format!("ws://127.0.0.1:{}/devtools/browser", port));
        server.await.unwrap();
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
        let rewritten = rewrite_ws_host(original, "10.211.55.12", 9223, false);
        assert_eq!(rewritten, "ws://10.211.55.12:9223/devtools/browser/abc");
    }

    #[test]
    fn rewrite_ws_host_upgrades_to_wss_when_secure() {
        let original = "ws://127.0.0.1:9222/devtools/browser/abc";
        let rewritten = rewrite_ws_host(original, "10.211.55.12", 8443, true);
        assert_eq!(rewritten, "wss://10.211.55.12:8443/devtools/browser/abc");
    }

    #[test]
    fn rewrite_ws_host_handles_ipv6() {
        let original = "ws://127.0.0.1:9222/devtools/browser/abc";
        let rewritten = rewrite_ws_host(original, "::1", 9222, false);
        assert_eq!(rewritten, "ws://[::1]:9222/devtools/browser/abc");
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
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            accept_http(
                &listener,
                &http_200(r#"{"webSocketDebuggerUrl":"ws://127.0.0.1:1234/"}"#),
            )
            .await;
        });

        let ws_url = discover_cdp_url("127.0.0.1", port, Some("mode=Hello"))
            .await
            .unwrap();
        assert_eq!(ws_url, format!("ws://127.0.0.1:{}/?mode=Hello", port));
        server.await.unwrap();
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
}
