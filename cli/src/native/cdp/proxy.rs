//! Proxy routing for remote CDP WebSocket attachments.
//!
//! A `--cdp` endpoint or a provider-returned `wss` URL can be reachable only
//! through the environment's outbound HTTP proxy. The WebSocket connector dials
//! the endpoint directly, so those setups fail during name resolution even
//! when the provider API itself worked through the proxy. This module picks the
//! proxy for one endpoint from `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY`,
//! honors `NO_PROXY`, and opens an HTTP CONNECT tunnel. TLS verification and the
//! WebSocket handshake then run over that tunnel as before.
//!
//! Loopback targets are never proxied, which matches Chrome's implicit bypass
//! rules and keeps a locally launched browser working when a sandbox exports a
//! proxy without `NO_PROXY`. Only `http://` proxies are tunneled; SOCKS proxies
//! keep the previous direct behavior.

use std::net::IpAddr;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use url::Url;

/// A CONNECT response carries a status line and a few headers. Reading more
/// than this means the peer is not speaking HTTP, so give up instead of
/// buffering an unbounded reply.
const MAX_PROXY_HEADER_BYTES: usize = 16 * 1024;

/// The proxy selected for one WebSocket endpoint.
pub(crate) struct ProxyTunnel {
    proxy: Url,
    /// `host:port` of the endpoint, as written into the CONNECT request.
    authority: String,
}

impl ProxyTunnel {
    /// Open a TCP connection to the proxy and ask it to tunnel to the endpoint.
    /// The returned stream carries raw HTTP CONNECT traffic, so the caller can
    /// run TLS and the WebSocket handshake over it.
    pub(crate) async fn open(self) -> Result<TcpStream, String> {
        let host = self
            .proxy
            .host_str()
            .ok_or_else(|| format!("CDP proxy {} has no host", self.describe()))?
            .to_string();
        let port = self.proxy.port_or_known_default().unwrap_or(80);
        let mut stream = TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|e| format!("CDP proxy connect to {} failed: {}", self.describe(), e))?;

        let mut request = format!(
            "CONNECT {} HTTP/1.1\r\nHost: {}\r\n",
            self.authority, self.authority
        );
        if let Some(authorization) = self.authorization() {
            request.push_str(&format!("Proxy-Authorization: {}\r\n", authorization));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.map_err(|e| {
            format!(
                "CDP proxy {} did not accept CONNECT: {}",
                self.describe(),
                e
            )
        })?;

        let response = read_headers(&mut stream).await?;
        let status = response
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_string();
        let code = status.split_whitespace().nth(1).unwrap_or_default();
        match code {
            "200" => Ok(stream),
            "407" => Err(format!(
                "CDP proxy {} requires authentication",
                self.describe()
            )),
            _ => Err(format!(
                "CDP proxy {} refused the tunnel: {}",
                self.describe(),
                status
            )),
        }
    }

    /// The `Basic` credential for the proxy, when its URL carries one. The
    /// value is built per request and never logged, so credentials do not reach
    /// error text or traces.
    fn authorization(&self) -> Option<String> {
        if self.proxy.username().is_empty() && self.proxy.password().is_none() {
            return None;
        }
        let user = percent_decode(self.proxy.username());
        let password = self
            .proxy
            .password()
            .map(percent_decode)
            .unwrap_or_default();
        use base64::Engine as _;
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        Some(format!("Basic {token}"))
    }

    fn describe(&self) -> String {
        let host = self.proxy.host_str().unwrap_or_default();
        match self.proxy.port() {
            Some(port) => format!("http://{host}:{port}"),
            None => format!("http://{host}"),
        }
    }
}

/// The proxy that applies to `target`, if any. Unsupported proxy schemes and
/// loopback or `NO_PROXY` targets answer `None`, so the caller connects direct.
pub(crate) fn proxy_for(
    target: &Url,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Option<ProxyTunnel>, String> {
    let Some((host, port)) = endpoint(target) else {
        return Ok(None);
    };
    if is_loopback(&host) || bypassed(&host, port, env) {
        return Ok(None);
    }
    let secure = target.scheme().eq_ignore_ascii_case("wss");
    let proxy = crate::native::flow::net::env_proxies(env)?
        .into_iter()
        .find(|proxy| proxy.for_https == secure)
        .map(|proxy| proxy.url);
    let Some(proxy) = proxy else {
        return Ok(None);
    };
    if proxy.scheme() != "http" {
        return Ok(None);
    }
    Ok(Some(ProxyTunnel {
        proxy,
        authority: authority(&host, port),
    }))
}

/// The endpoint host and port a proxied connection dials. `port_or_known_default`
/// knows the `ws` and `wss` defaults.
fn endpoint(target: &Url) -> Option<(String, u16)> {
    // `host_str` keeps the brackets around an IPv6 literal, and `authority`
    // adds them back, so strip them here.
    let host = target
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = target.port_or_known_default()?;
    Some((host, port))
}

/// `host:port`, with brackets around an IPv6 literal as HTTP requires.
fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{}]:{}", host, port)
    } else {
        format!("{}:{}", host, port)
    }
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Whether `NO_PROXY` sends this endpoint direct. `NO_PROXY` wins over
/// `no_proxy`, as in reqwest and curl.
fn bypassed(host: &str, port: u16, env: &impl Fn(&str) -> Option<String>) -> bool {
    let Some(raw) = env("NO_PROXY").or_else(|| env("no_proxy")) else {
        return false;
    };
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| pattern_matches(entry, host, port))
}

/// One `NO_PROXY` entry. `*` matches everything, an IP or CIDR matches
/// addresses, and any other entry matches that domain and its subdomains. An
/// entry may end in `:port` to cover one port.
fn pattern_matches(pattern: &str, host: &str, port: u16) -> bool {
    if pattern == "*" {
        return true;
    }
    let (pattern, pattern_port) = split_pattern_port(pattern);
    if pattern_port.is_some_and(|pattern_port| pattern_port != port) {
        return false;
    }
    if let Some((network, bits)) = split_cidr(pattern) {
        return host
            .parse::<IpAddr>()
            .is_ok_and(|target| in_network(target, network, bits));
    }
    if let Ok(address) = pattern.parse::<IpAddr>() {
        return host.parse::<IpAddr>().is_ok_and(|target| target == address);
    }
    let domain = pattern
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    domain.is_empty() || host == domain || host.ends_with(&format!(".{}", domain))
}

/// Split a trailing `:port` from an entry, leaving IPv6 literals intact.
fn split_pattern_port(pattern: &str) -> (&str, Option<u16>) {
    if let Some(rest) = pattern.strip_prefix('[') {
        if let Some((host, tail)) = rest.split_once(']') {
            let port = tail.strip_prefix(':').and_then(|port| port.parse().ok());
            return (host, port);
        }
    }
    if pattern.matches(':').count() == 1 {
        if let Some((host, port)) = pattern.rsplit_once(':') {
            if let Ok(port) = port.parse::<u16>() {
                return (host, Some(port));
            }
        }
    }
    (pattern, None)
}

fn split_cidr(pattern: &str) -> Option<(IpAddr, u8)> {
    let (address, bits) = pattern.split_once('/')?;
    let address = address.parse::<IpAddr>().ok()?;
    let bits = bits.parse::<u8>().ok()?;
    let width = if address.is_ipv4() { 32 } else { 128 };
    (bits <= width).then_some((address, bits))
}

fn in_network(target: IpAddr, network: IpAddr, bits: u8) -> bool {
    match (target, network) {
        (IpAddr::V4(target), IpAddr::V4(network)) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0);
            (u32::from(target) & mask) == (u32::from(network) & mask)
        }
        (IpAddr::V6(target), IpAddr::V6(network)) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(bits)).unwrap_or(0);
            (u128::from(target) & mask) == (u128::from(network) & mask)
        }
        _ => false,
    }
}

/// Read up to the end of the CONNECT response headers.
async fn read_headers(stream: &mut TcpStream) -> Result<String, String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|e| format!("CDP proxy did not answer CONNECT: {}", e))?;
        if read == 0 {
            return Err("CDP proxy closed the connection before answering CONNECT".to_string());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = header_end(&buffer) {
            return Ok(String::from_utf8_lossy(&buffer[..end]).into_owned());
        }
        if buffer.len() > MAX_PROXY_HEADER_BYTES {
            return Err("CDP proxy sent an oversized CONNECT response".to_string());
        }
    }
}

fn header_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|start| start + 4)
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Message;

    fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    fn proxy_of(target: &str, pairs: &[(&str, &str)]) -> Option<String> {
        proxy_for(&Url::parse(target).unwrap(), &env_of(pairs))
            .unwrap()
            .map(|tunnel| tunnel.describe())
    }

    #[test]
    fn a_secure_endpoint_uses_the_https_proxy_and_plain_ws_does_not() {
        let pairs = [
            ("HTTP_PROXY", "http://plain.corp:3128"),
            ("HTTPS_PROXY", "http://secure.corp:3128"),
        ];
        assert_eq!(
            proxy_of("wss://cdp.kernel.sh/ws", &pairs).as_deref(),
            Some("http://secure.corp:3128")
        );
        assert_eq!(
            proxy_of("ws://cdp.kernel.sh/ws", &pairs).as_deref(),
            Some("http://plain.corp:3128")
        );
    }

    #[test]
    fn all_proxy_covers_both_schemes() {
        let pairs = [("ALL_PROXY", "http://all.corp:3128")];
        assert_eq!(
            proxy_of("wss://cdp.kernel.sh/ws", &pairs).as_deref(),
            Some("http://all.corp:3128")
        );
        assert_eq!(
            proxy_of("ws://cdp.kernel.sh/ws", &pairs).as_deref(),
            Some("http://all.corp:3128")
        );
    }

    #[test]
    fn no_proxy_entries_bypass_matching_endpoints() {
        let pairs = [
            ("HTTPS_PROXY", "http://secure.corp:3128"),
            (
                "NO_PROXY",
                "kernel.sh, .internal.test, 10.0.0.0/8, 192.168.1.7:9443",
            ),
        ];
        for target in [
            "wss://kernel.sh/ws",
            "wss://a.b.internal.test/ws",
            "wss://10.4.5.6/ws",
            "wss://192.168.1.7:9443/ws",
        ] {
            assert_eq!(proxy_of(target, &pairs), None, "{target}");
        }
        for target in [
            "wss://notkernel.sh/ws",
            "wss://192.168.1.8:9443/ws",
            "wss://192.168.1.7/ws",
            "wss://1.2.3.4/ws",
        ] {
            assert_eq!(
                proxy_of(target, &pairs).as_deref(),
                Some("http://secure.corp:3128"),
                "{target}"
            );
        }
    }

    #[test]
    fn a_wildcard_no_proxy_disables_the_proxy() {
        let pairs = [
            ("HTTPS_PROXY", "http://secure.corp:3128"),
            ("NO_PROXY", "*"),
        ];
        assert_eq!(proxy_of("wss://cdp.kernel.sh/ws", &pairs), None);
    }

    #[test]
    fn the_lowercase_variable_is_read_when_uppercase_is_unset() {
        let pairs = [
            ("https_proxy", "http://secure.corp:3128"),
            ("no_proxy", "kernel.sh"),
        ];
        assert_eq!(proxy_of("wss://cdp.kernel.sh/ws", &pairs), None);
        assert_eq!(
            proxy_of("wss://cdp.other.sh/ws", &pairs).as_deref(),
            Some("http://secure.corp:3128")
        );
    }

    #[test]
    fn a_local_browser_is_never_sent_through_a_proxy() {
        let pairs = [("HTTP_PROXY", "http://plain.corp:3128")];
        for target in [
            "ws://127.0.0.1:9222/devtools/browser/x",
            "ws://localhost:9222/devtools/browser/x",
            "ws://[::1]:9222/devtools/browser/x",
        ] {
            assert_eq!(proxy_of(target, &pairs), None, "{target}");
        }
    }

    #[test]
    fn socks_proxies_keep_the_direct_connection() {
        let pairs = [("ALL_PROXY", "socks5://socks.corp:1080")];
        assert_eq!(proxy_of("wss://cdp.kernel.sh/ws", &pairs), None);
    }

    #[test]
    fn credentials_go_to_the_proxy_but_never_into_descriptions() {
        let pairs = [("HTTPS_PROXY", "http://user:p%40ss@secure.corp:3128")];
        let tunnel = proxy_for(
            &Url::parse("wss://cdp.kernel.sh/ws").unwrap(),
            &env_of(&pairs),
        )
        .unwrap()
        .unwrap();
        use base64::Engine as _;
        assert_eq!(
            tunnel.authorization().unwrap(),
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode("user:p@ss")
            )
        );
        let described = tunnel.describe();
        assert_eq!(described, "http://secure.corp:3128");
        assert!(!described.contains("user") && !described.contains("p@ss"));
    }

    #[test]
    fn authorities_and_default_ports_are_written_for_connect() {
        assert_eq!(authority("cdp.kernel.sh", 443), "cdp.kernel.sh:443");
        assert_eq!(authority("::1", 9222), "[::1]:9222");
        assert_eq!(
            endpoint(&Url::parse("wss://cdp.kernel.sh/ws").unwrap()),
            Some(("cdp.kernel.sh".to_string(), 443))
        );
        assert_eq!(
            endpoint(&Url::parse("ws://cdp.kernel.sh/ws").unwrap()),
            Some(("cdp.kernel.sh".to_string(), 80))
        );
    }

    /// A proxy that answers one CONNECT itself, records the request, and pipes
    /// bytes to `upstream` when the status is a success.
    async fn serve_connect_proxy(
        status: &'static str,
        upstream: std::net::SocketAddr,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            seen.lock().unwrap().push(line.trim().to_string());
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).await.unwrap();
                let trimmed = header.trim().to_string();
                if trimmed.is_empty() {
                    break;
                }
                seen.lock().unwrap().push(trimmed);
            }
            let mut client = reader.into_inner();
            client
                .write_all(format!("HTTP/1.1 {status}\r\n\r\n").as_bytes())
                .await
                .unwrap();
            if !status.starts_with("200") {
                return;
            }
            let mut upstream_stream = TcpStream::connect(upstream).await.unwrap();
            tokio::io::copy_bidirectional(&mut client, &mut upstream_stream)
                .await
                .unwrap();
        });
        port
    }

    #[tokio::test]
    async fn a_proxied_endpoint_reaches_a_websocket_server_through_connect() {
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = socket.next().await {
                socket.send(message).await.unwrap();
            }
        });

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let proxy_port =
            serve_connect_proxy("200 Connection Established", ws_addr, seen.clone()).await;
        let proxy = format!("http://127.0.0.1:{proxy_port}");
        let pairs = [("HTTP_PROXY", proxy.as_str())];
        let target = Url::parse(&format!("ws://cdp.test:{}/ws", ws_addr.port())).unwrap();
        let tunnel = proxy_for(&target, &env_of(&pairs)).unwrap().expect("proxy");
        let stream = tunnel.open().await.unwrap();

        let request = format!("ws://cdp.test:{}/ws", ws_addr.port())
            .into_client_request()
            .unwrap();
        let (mut socket, _) =
            tokio_tungstenite::client_async_tls_with_config(request, stream, None, None)
                .await
                .unwrap();
        socket
            .send(Message::Text("hello".to_string()))
            .await
            .unwrap();
        let echoed = socket.next().await.unwrap().unwrap();
        assert_eq!(echoed.to_text().unwrap(), "hello");

        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen.first().cloned(),
            Some(format!("CONNECT cdp.test:{} HTTP/1.1", ws_addr.port()))
        );
    }

    #[tokio::test]
    async fn a_rejected_tunnel_reports_the_status_without_credentials() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let proxy_port = serve_connect_proxy(
            "407 Proxy Authentication Required",
            "127.0.0.1:1".parse().unwrap(),
            seen.clone(),
        )
        .await;
        let proxy = format!("http://user:secret@127.0.0.1:{proxy_port}");
        let pairs = [("HTTPS_PROXY", proxy.as_str())];
        let tunnel = proxy_for(
            &Url::parse("wss://cdp.kernel.sh/ws").unwrap(),
            &env_of(&pairs),
        )
        .unwrap()
        .unwrap();
        let error = tunnel.open().await.expect_err("rejected");
        assert!(error.contains("requires authentication"), "{error}");
        assert!(
            !error.contains("secret") && !error.contains("user:"),
            "{error}"
        );
        let seen = seen.lock().unwrap().clone();
        assert!(
            seen.iter()
                .any(|header| header.starts_with("Proxy-Authorization: Basic")),
            "{seen:?}"
        );
    }
}
