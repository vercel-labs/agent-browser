//! Proxy routing for remote CDP WebSocket connections.
//!
//! A `--cdp` endpoint or a provider-issued `wss://` URL can be reachable only
//! through the outbound HTTP proxy the environment names. The WebSocket
//! handshake dials the endpoint itself, so such an endpoint fails name
//! resolution even when the provider API answered through the proxy. This
//! module selects the proxy for one endpoint from `HTTP_PROXY`, `HTTPS_PROXY`
//! and `ALL_PROXY`, honors `NO_PROXY`, and dials the endpoint through an HTTP
//! CONNECT tunnel. TLS verification and the WebSocket handshake then run over
//! that tunnel exactly as on a direct connection.
//!
//! Loopback endpoints are never proxied, which keeps a directly launched
//! browser working when a sandbox exports a proxy without `NO_PROXY`. A proxy
//! setting this module cannot tunnel through is an error rather than a silent
//! direct connection, so a request never leaves outside the proxy the user
//! configured.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::http::{Request, Uri};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::Connector;
use url::Url;

/// The stream a connected CDP WebSocket holds, over TLS for `wss://`.
pub(crate) type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

/// How long the proxy has to accept the TCP connection, take the CONNECT
/// request, and answer it. A proxy that stalls mid-response cannot hang a
/// command for the life of the process.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// A CONNECT response is a status line and a few headers. A peer that sends
/// more than this is not speaking HTTP, so stop reading instead of buffering
/// an unbounded reply.
const MAX_RESPONSE_HEAD_BYTES: usize = 16 * 1024;

/// Marks a message as a routing failure, meaning the proxy setting itself
/// cannot carry the connection. Protocol detection stops on one instead of
/// probing another protocol, which would leave the configured proxy.
const ROUTING_ERROR_PREFIX: &str = "CDP proxy routing failed: ";

/// Whether `message` is a routing failure from this module.
pub(crate) fn is_routing_error(message: &str) -> bool {
    message.contains(ROUTING_ERROR_PREFIX)
}

/// Prefix a message as a routing failure. The message never carries a proxy
/// value, so credentials cannot reach an error report.
pub(crate) fn routing_error(message: impl std::fmt::Display) -> String {
    format!("{ROUTING_ERROR_PREFIX}{message}")
}

/// One proxy variable as the environment holds it. A variable that is set but
/// not valid UTF-8 stays distinct from an unset one: it cannot name a proxy,
/// and the connection must not be sent direct instead.
pub(crate) enum EnvValue {
    Unset,
    Value(String),
    NotUtf8,
}

/// Reads the proxy variables, so the process environment and a test map share
/// one resolver.
pub(crate) trait ProxyEnv {
    fn get(&self, name: &str) -> EnvValue;
}

impl<F: Fn(&str) -> Option<String>> ProxyEnv for F {
    fn get(&self, name: &str) -> EnvValue {
        match self(name) {
            Some(value) => EnvValue::Value(value),
            None => EnvValue::Unset,
        }
    }
}

/// The process environment. `var_os` keeps a set-but-non-UTF-8 variable
/// visible, where `var` would report it unset and send the request direct.
pub(crate) struct ProcessEnv;

impl ProxyEnv for ProcessEnv {
    fn get(&self, name: &str) -> EnvValue {
        match std::env::var_os(name) {
            None => EnvValue::Unset,
            Some(value) => match value.into_string() {
                Ok(value) => EnvValue::Value(value),
                Err(_) => EnvValue::NotUtf8,
            },
        }
    }
}

/// A proxy selected for one WebSocket endpoint.
pub(crate) struct ProxyTunnel {
    /// The proxy as configured, credentials included. They are used for the
    /// `Proxy-Authorization` header only and never reach an error message.
    proxy: Url,
    /// The `host:port` of the endpoint, as written into the CONNECT request.
    authority: String,
}

impl ProxyTunnel {
    /// Open a TCP connection to the proxy and ask it to tunnel to the endpoint.
    /// The returned stream carries the raw tunnel, so the caller can run TLS
    /// and the WebSocket handshake over it.
    pub(crate) async fn open(&self) -> Result<TcpStream, String> {
        if !authority_is_safe(&self.authority) {
            return Err(
                "CDP proxy tunnel target carries characters a CONNECT request cannot".to_string(),
            );
        }
        let host = host_without_brackets(&self.proxy)
            .ok_or_else(|| format!("CDP proxy {} has no host", self.endpoint()))?;
        let port = self.proxy.port_or_known_default().unwrap_or(80);
        let exchange = async {
            let mut stream = dial(&host, port).await.map_err(|error| {
                format!("CDP proxy {} is unreachable: {}", self.endpoint(), error)
            })?;
            stream
                .write_all(self.connect_request().as_bytes())
                .await
                .map_err(|error| {
                    format!(
                        "CDP proxy {} closed before the CONNECT request: {}",
                        self.endpoint(),
                        error
                    )
                })?;
            let head = read_response_head(&mut stream, &self.endpoint()).await?;
            let response = ProxyResponse::parse(&head);
            if response.is_success() {
                return Ok(stream);
            }
            if response.code == Some(407) {
                return Err(format!(
                    "CDP proxy {} requires authentication",
                    self.endpoint()
                ));
            }
            Err(format!(
                "CDP proxy {} refused the tunnel: {}",
                self.endpoint(),
                response.describe()
            ))
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, exchange).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "CDP proxy {} did not answer CONNECT within {} seconds",
                self.endpoint(),
                CONNECT_TIMEOUT.as_secs()
            )),
        }
    }

    fn connect_request(&self) -> String {
        let mut request = format!(
            "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n",
            authority = self.authority
        );
        if let Some(authorization) = self.authorization() {
            request.push_str("Proxy-Authorization: ");
            request.push_str(&authorization);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        request
    }

    /// The `Basic` credential for the proxy, when its URL carries one. The
    /// value is built per request and never logged.
    fn authorization(&self) -> Option<String> {
        if self.proxy.username().is_empty() && self.proxy.password().is_none() {
            return None;
        }
        let user = decode_credential(self.proxy.username());
        let password = self
            .proxy
            .password()
            .map(decode_credential)
            .unwrap_or_default();
        use base64::Engine as _;
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        Some(format!("Basic {token}"))
    }

    /// The proxy without its credentials, for error messages.
    fn endpoint(&self) -> String {
        let scheme = self.proxy.scheme();
        let Some(host) = host_without_brackets(&self.proxy) else {
            return scheme.to_string();
        };
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        match self.proxy.port() {
            Some(port) => format!("{scheme}://{host}:{port}"),
            None => format!("{scheme}://{host}"),
        }
    }
}

/// The host of `url` with no IPv6 brackets. `Url::host_str` keeps the brackets
/// `Url` needs, while a DNS lookup and a `SocketAddr` want the bare literal, so
/// both the dial and the error text start from this form.
fn host_without_brackets(url: &Url) -> Option<String> {
    match url.host()? {
        url::Host::Domain(name) => Some(name.to_string()),
        url::Host::Ipv4(address) => Some(address.to_string()),
        url::Host::Ipv6(address) => Some(address.to_string()),
    }
}

/// Open a TCP connection to `host:port`. A host without brackets that parses as
/// an address is dialled as that address, so an IPv6 literal such as `::1`
/// never reaches a name lookup.
async fn dial(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let stream = match host.parse::<IpAddr>() {
        Ok(address) => TcpStream::connect(SocketAddr::new(address, port)).await?,
        Err(_) => TcpStream::connect((host, port)).await?,
    };
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// The proxy that applies to `target`, if one does. `Ok(None)` means connect
/// directly: the endpoint is loopback, `NO_PROXY` covers it, or no proxy
/// variable is set for its scheme.
pub(crate) fn tunnel_for<E: ProxyEnv + ?Sized>(
    target: &Url,
    env: &E,
) -> Result<Option<ProxyTunnel>, String> {
    tunnel_decision(target, env).map_err(routing_error)
}

/// [`tunnel_for`] before its errors are marked as routing failures.
fn tunnel_decision<E: ProxyEnv + ?Sized>(
    target: &Url,
    env: &E,
) -> Result<Option<ProxyTunnel>, String> {
    let Some((host, port)) = target_endpoint(target) else {
        return Ok(None);
    };
    if is_loopback(&host) {
        return Ok(None);
    }
    if bypassed(&host, port, env)? {
        return Ok(None);
    }
    let Some((source, raw)) = proxy_setting(target.scheme(), env)? else {
        return Ok(None);
    };
    let proxy = parse_proxy_url(&raw, source)?;
    ensure_tunnelable(&proxy, source, &host)?;
    Ok(Some(ProxyTunnel {
        proxy,
        authority: authority(&host, port),
    }))
}

/// Whether a connection to the CDP endpoint `input` goes through a proxy. A
/// proxy setting this module rejects counts too, since the endpoint must not be
/// dialled directly either way. Callers use this to skip a direct TCP probe,
/// which would both leave the proxy and stall the connect it is waiting for.
pub(crate) fn applies_to(input: &str) -> bool {
    applies_to_with(input, &ProcessEnv)
}

/// `applies_to`, reading the proxy variables from `env` instead of the process.
pub(crate) fn applies_to_with<E: ProxyEnv + ?Sized>(input: &str, env: &E) -> bool {
    let Ok(url) = Url::parse(input) else {
        return false;
    };
    let Some(target) = as_websocket_url(&url) else {
        return false;
    };
    !matches!(tunnel_for(&target, env), Ok(None))
}

/// The proxy an HTTP request to `url` must use. Discovery and the WebSocket
/// attach must route identically, so the request client asks here instead of
/// reading the proxy variables itself. `Ok(None)` means connect directly.
pub(crate) fn http_proxy<E: ProxyEnv + ?Sized>(url: &Url, env: &E) -> Result<Option<Url>, String> {
    let Some(target) = as_websocket_url(url) else {
        return Ok(None);
    };
    Ok(tunnel_for(&target, env)?.map(|tunnel| tunnel.proxy))
}

/// Route a request client through the proxy this module selects for `url`.
/// Callers keep their TLS and redirect settings; the routing decision stays in
/// one place, so an HTTP request and the WebSocket attach that follows it never
/// diverge.
pub(crate) fn route_through_proxy<E: ProxyEnv + ?Sized>(
    builder: reqwest::ClientBuilder,
    url: &Url,
    env: &E,
) -> Result<reqwest::ClientBuilder, String> {
    let builder = builder.no_proxy();
    match http_proxy(url, env)? {
        Some(proxy) => Ok(builder.proxy(
            reqwest::Proxy::all(proxy.as_str())
                .map_err(|error| routing_error(format!("invalid proxy URL: {error}")))?,
        )),
        None => Ok(builder),
    }
}

/// The WebSocket URL a CDP URL stands for. Discovery probes an `http` endpoint
/// over `ws` and an `https` endpoint over `wss`, so routing a discovery request
/// uses the same scheme decision as the attach that follows it.
fn as_websocket_url(url: &Url) -> Option<Url> {
    let mut url = url.clone();
    match url.scheme() {
        "ws" | "wss" => Some(url),
        "http" => {
            url.set_scheme("ws").ok()?;
            Some(url)
        }
        "https" => {
            url.set_scheme("wss").ok()?;
            Some(url)
        }
        _ => None,
    }
}

/// Why a proxied WebSocket connect failed. Routing errors come from the proxy
/// decision or the tunnel before the handshake; a handshake error stays typed
/// so callers keep their HTTP status and TLS classification.
#[derive(Debug)]
pub(crate) enum ConnectError {
    Routing(String),
    Handshake(Box<tokio_tungstenite::tungstenite::Error>),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Routing(message) => f.write_str(message),
            Self::Handshake(error) => write!(f, "{error}"),
        }
    }
}

/// Open `request` as a WebSocket, through the proxy the environment names.
pub(crate) async fn connect(
    request: Request<()>,
    ws_config: Option<WebSocketConfig>,
    connector: Option<Connector>,
) -> Result<WsStream, ConnectError> {
    connect_with(request, ws_config, connector, &ProcessEnv).await
}

/// `connect`, reading the proxy variables from `env` instead of the process.
pub(crate) async fn connect_with<E: ProxyEnv + ?Sized>(
    request: Request<()>,
    ws_config: Option<WebSocketConfig>,
    connector: Option<Connector>,
    env: &E,
) -> Result<WsStream, ConnectError> {
    let target = Url::parse(&request.uri().to_string())
        .map_err(|error| ConnectError::Routing(format!("Invalid WebSocket URL: {error}")))?;
    let Some(tunnel) = tunnel_for(&target, env).map_err(ConnectError::Routing)? else {
        return tokio_tungstenite::connect_async_tls_with_config(
            request, ws_config, false, connector,
        )
        .await
        .map(|(stream, _)| stream)
        .map_err(|error| ConnectError::Handshake(Box::new(error)));
    };
    let stream = tunnel.open().await.map_err(ConnectError::Routing)?;
    tokio_tungstenite::client_async_tls_with_config(request, stream, ws_config, connector)
        .await
        .map(|(stream, _)| stream)
        .map_err(|error| ConnectError::Handshake(Box::new(error)))
}

/// The endpoint's host and port. `port_or_known_default` knows the `ws` and
/// `wss` defaults, and the host arrives without IPv6 brackets.
fn target_endpoint(target: &Url) -> Option<(String, u16)> {
    if !matches!(target.scheme(), "ws" | "wss") {
        return None;
    }
    let host = match target.host()? {
        url::Host::Domain(name) => name.to_string(),
        url::Host::Ipv4(address) => address.to_string(),
        url::Host::Ipv6(address) => address.to_string(),
    };
    Some((host, target.port_or_known_default()?))
}

/// `host:port`, with brackets around an IPv6 literal as HTTP requires.
fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Whether an authority can sit in a CONNECT request line and `Host` header
/// unchanged. Only printable, non-space ASCII may, so a host can never add a
/// header or end the request line early.
fn authority_is_safe(authority: &str) -> bool {
    !authority.is_empty() && authority.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Whether `host` names this machine. Chrome bypasses these names implicitly,
/// so a locally launched browser keeps working with a proxy in the
/// environment. A trailing DNS root dot and an IPv4-mapped IPv6 literal name
/// the same loopback address, so both are canonicalized first.
fn is_loopback(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    match lower.parse::<IpAddr>() {
        Ok(IpAddr::V4(address)) => address.is_loopback(),
        Ok(IpAddr::V6(address)) => {
            address.is_loopback()
                || address
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| mapped.is_loopback())
        }
        Err(_) => false,
    }
}

/// Whether `NO_PROXY` sends this endpoint direct. `NO_PROXY` wins over
/// `no_proxy`, as in curl and reqwest.
fn bypassed<E: ProxyEnv + ?Sized>(host: &str, port: u16, env: &E) -> Result<bool, String> {
    let raw = match env.get("NO_PROXY") {
        EnvValue::Unset => env.get("no_proxy"),
        value => value,
    };
    let raw = match raw {
        EnvValue::Unset => return Ok(false),
        EnvValue::NotUtf8 => return Err(not_utf8_error("NO_PROXY")),
        EnvValue::Value(raw) => raw,
    };
    Ok(raw
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| pattern_matches(entry, host, port)))
}

/// A proxy variable this process cannot read must fail closed rather than look
/// unset, which would connect around the proxy the user configured.
fn not_utf8_error(name: &str) -> String {
    format!("{name} is set but is not valid UTF-8; unset it or use an http:// proxy URL")
}

/// One `NO_PROXY` entry. `*` matches every host, an address or CIDR matches
/// addresses, and any other entry matches that domain and its subdomains. An
/// entry may end in `:port` to cover one port. Matching ignores case.
fn pattern_matches(pattern: &str, host: &str, port: u16) -> bool {
    if pattern == "*" {
        return true;
    }
    let Some((pattern, pattern_port)) = split_pattern_port(pattern) else {
        return false;
    };
    if pattern_port.is_some_and(|pattern_port| pattern_port != port) {
        return false;
    }
    if let Some((network, bits)) = split_cidr(pattern) {
        return host
            .parse::<IpAddr>()
            .is_ok_and(|address| in_network(address, network, bits));
    }
    if let Ok(address) = pattern.parse::<IpAddr>() {
        return host.parse::<IpAddr>().is_ok_and(|target| target == address);
    }
    let domain = pattern
        .strip_prefix("*.")
        .unwrap_or(pattern)
        .trim_matches('.');
    if domain.is_empty() {
        return false;
    }
    let domain = domain.to_ascii_lowercase();
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// Split a trailing `:port` from an entry, leaving IPv6 literals intact. A
/// bracketed entry must hold a valid IPv6 literal and then either nothing or a
/// valid `:port`; a malformed entry is rejected instead of matching a broader
/// host than it names.
fn split_pattern_port(pattern: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = pattern.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        if tail.is_empty() {
            return Some((host, None));
        }
        let port = tail.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }
    if pattern.contains(['[', ']']) {
        return None;
    }
    if pattern.matches(':').count() == 1 {
        if let Some((host, port)) = pattern.rsplit_once(':') {
            if let Ok(port) = port.parse() {
                return Some((host, Some(port)));
            }
        }
    }
    Some((pattern, None))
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

/// The proxy variable for a WebSocket scheme, and its value. `ALL_PROXY`
/// covers a scheme with no variable of its own.
fn proxy_setting<E: ProxyEnv + ?Sized>(
    scheme: &str,
    env: &E,
) -> Result<Option<(&'static str, String)>, String> {
    // httpoxy: a CGI request can set HTTP_PROXY, so no proxy variable is
    // trusted there.
    if !matches!(env.get("REQUEST_METHOD"), EnvValue::Unset) {
        return Ok(None);
    }
    let names: [&'static str; 4] = if scheme.eq_ignore_ascii_case("wss") {
        ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    for name in names {
        if let Some(value) = read_var(env, name)? {
            return Ok(Some((name, value)));
        }
    }
    Ok(None)
}

fn read_var<E: ProxyEnv + ?Sized>(env: &E, name: &str) -> Result<Option<String>, String> {
    match env.get(name) {
        EnvValue::Unset => Ok(None),
        EnvValue::NotUtf8 => Err(not_utf8_error(name)),
        EnvValue::Value(value) => {
            let value = value.trim().to_string();
            Ok((!value.is_empty()).then_some(value))
        }
    }
}

/// Parse a proxy variable, naming the variable rather than its value in an
/// error so an embedded credential stays out of the message.
fn parse_proxy_url(raw: &str, source: &str) -> Result<Url, String> {
    let candidate = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    let proxy = Url::parse(&candidate)
        .map_err(|error| format!("invalid proxy URL in {source}: {error}"))?;
    ensure_http_proxy_uri(&proxy, source)?;
    Ok(proxy)
}

/// reqwest hands the proxy URL to hyper, which re-parses it as an `http::Uri`
/// and silently drops a proxy it cannot parse, sending the request direct.
/// `url::Url` accepts a few values `http::Uri` does not, so reject them here
/// and name the variable instead of its value.
fn ensure_http_proxy_uri(proxy: &Url, source: &str) -> Result<(), String> {
    match proxy.as_str().parse::<Uri>() {
        Ok(uri) if uri.authority().is_some() => Ok(()),
        _ => Err(format!(
            "the proxy in {source} cannot be parsed as an HTTP proxy URI; use an http:// proxy"
        )),
    }
}

/// Reject a proxy this module cannot tunnel through. Connecting directly
/// instead would send a request outside the proxy the user configured.
fn ensure_tunnelable(proxy: &Url, source: &str, host: &str) -> Result<(), String> {
    match proxy.scheme() {
        "http" if proxy.host_str().is_some() => Ok(()),
        "http" => Err(format!("the proxy in {source} has no host")),
        "https" => Err(format!(
            "{source} names an https:// proxy, which cannot tunnel a CDP connection; use an http:// proxy"
        )),
        "socks5" | "socks5h" | "socks4" | "socks4a" | "socks" => Err(format!(
            "{source} names a SOCKS proxy, which cannot tunnel a CDP connection; use an http:// proxy or add {host} to NO_PROXY"
        )),
        other => Err(format!(
            "{source} names an unsupported proxy scheme '{other}'; use an http:// proxy or add {host} to NO_PROXY"
        )),
    }
}

/// Read up to the end of the CONNECT response head.
async fn read_response_head(stream: &mut TcpStream, endpoint: &str) -> Result<String, String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|error| format!("CDP proxy {endpoint} did not answer CONNECT: {error}"))?;
        if read == 0 {
            return Err(format!(
                "CDP proxy {endpoint} closed the connection before answering CONNECT"
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = head_end(&buffer) {
            return Ok(String::from_utf8_lossy(&buffer[..end]).into_owned());
        }
        if buffer.len() > MAX_RESPONSE_HEAD_BYTES {
            return Err(format!(
                "CDP proxy {endpoint} sent over {MAX_RESPONSE_HEAD_BYTES} bytes for its CONNECT response"
            ));
        }
    }
}

fn head_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|start| start + 4)
        .or_else(|| {
            buffer
                .windows(2)
                .position(|window| window == b"\n\n")
                .map(|start| start + 2)
        })
}

/// The status of a CONNECT response. The proxy controls everything after the
/// numeric code, so the reason phrase is dropped instead of reported: it could
/// carry credentials or terminal escape sequences into an error message.
struct ProxyResponse {
    code: Option<u16>,
}

impl ProxyResponse {
    fn parse(head: &str) -> Self {
        let line = head.lines().next().unwrap_or_default().trim();
        let mut parts = line.split(' ');
        let version = parts.next().unwrap_or_default();
        let code = parts
            .next()
            .filter(|_| version.starts_with("HTTP/"))
            .and_then(|code| code.parse().ok());
        Self { code }
    }

    fn is_success(&self) -> bool {
        matches!(self.code, Some(200..=299))
    }

    /// The validated numeric status, never the proxy's own wording.
    fn describe(&self) -> String {
        match self.code {
            Some(407) => "407 Proxy Authentication Required".to_string(),
            Some(code) => format!("HTTP {code}"),
            None => "malformed response".to_string(),
        }
    }
}

/// Decode percent escapes in proxy credentials once, keeping the raw value
/// when the escapes do not decode.
fn decode_credential(credential: &str) -> String {
    urlencoding::decode(credential)
        .map(|decoded| decoded.into_owned())
        .unwrap_or_else(|_| credential.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Message;

    /// A CA and a server certificate for `cdp.proxy.test`, valid for ten
    /// years and generated for these tests only.
    const TEST_CA_DER: &str = "MIIBrTCCAVOgAwIBAgIUFWxbDTOg83sjZwAZG+RcJ4HuSYwwCgYIKoZIzj0EAwIwJDEiMCAGA1UEAwwZYWdlbnQtYnJvd3NlciBjZHAgdGVzdCBDQTAeFw0yNjEyMDcyMDUxNDRaFw0zNjEyMDQyMDUxNDRaMCQxIjAgBgNVBAMMGWFnZW50LWJyb3dzZXIgY2RwIHRlc3QgQ0EwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAAR9NzjNYk6i663Pi3Sz364uzZUrI0YiGz38Co+5AHmu2tDvmlVqS0B3uJsRT4cOVUd2R2eQyy3MAYxuVSi+234co2MwYTAdBgNVHQ4EFgQUbqzSFHOOxRM6h4WEvaLyrgyB2l0wHwYDVR0jBBgwFoAUbqzSFHOOxRM6h4WEvaLyrgyB2l0wDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwCgYIKoZIzj0EAwIDSAAwRQIgSyAioxiVXn9PyLTcHcliwJUDXBaeTmHw7beZp7DdqggCIQCFz9SHxD6QzV8fTSpygABxqB8e6QajSUNxMdphTVnJJA==";
    const TEST_SERVER_CERT_DER: &str = "MIIB4zCCAYigAwIBAgIUUn2qwWMi1IBtfN1C1NVpw70jGn0wCgYIKoZIzj0EAwIwJDEiMCAGA1UEAwwZYWdlbnQtYnJvd3NlciBjZHAgdGVzdCBDQTAeFw0yNjEyMDcyMDUxNDRaFw0zNjEyMDQyMDUxNDRaMBkxFzAVBgNVBAMMDmNkcC5wcm94eS50ZXN0MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAErx9TZBtj372FyqlDpvwqjBMKTUiXGrNzTM6yZlNUaHIpXwqOEyrHTq/pjCT2QRJR/qaw5X+8Dyo1Yw/CzbPv+KOBojCBnzAMBgNVHRMBAf8EAjAAMA4GA1UdDwEB/wQEAwIHgDATBgNVHSUEDDAKBggrBgEFBQcDATAqBgNVHREEIzAhgg5jZHAucHJveHkudGVzdIIJbG9jYWxob3N0hwR/AAABMB0GA1UdDgQWBBSRXeuv0o2ESna6nIiYeATbs5hdcDAfBgNVHSMEGDAWgBRurNIUc47FEzqHhYS9ovKuDIHaXTAKBggqhkjOPQQDAgNJADBGAiEA29nbkpLc5YlZuIOjOoKcR06iECpQhmGQFwP19LIPC/wCIQDYnjmyUJUk9NRPijHtur48oQ+QNYxeV3oaxmUST9WxDw==";
    const TEST_SERVER_KEY_DER: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg5COE4FsqfN+QDsmRLA2TYtMxW/vVKsqIX/4W1uyKPaKhRANCAASvH1NkG2PfvYXKqUOm/CqMEwpNSJcas3NMzrJmU1RocilfCo4TKsdOr+mMJPZBElH+prDlf7wPKjVjD8LNs+/4";

    fn tunnel(target: &str, pairs: &[(&str, &str)]) -> Option<String> {
        tunnel_for(&Url::parse(target).unwrap(), &|name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
        .unwrap()
        .map(|tunnel| tunnel.endpoint())
    }

    fn tunnel_error(target: &str, pairs: &[(&str, &str)]) -> String {
        match tunnel_for(&Url::parse(target).unwrap(), &|name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }) {
            Err(error) => error,
            Ok(Some(_)) => panic!("{target} should not be proxied"),
            Ok(None) => panic!("{target} should report a proxy error"),
        }
    }

    #[test]
    fn the_https_proxy_covers_wss_and_the_http_proxy_covers_ws() {
        let pairs = [
            ("HTTP_PROXY", "http://plain.corp:3128"),
            ("HTTPS_PROXY", "http://secure.corp:3128"),
        ];
        assert_eq!(
            tunnel("wss://cdp.example.com/ws", &pairs).as_deref(),
            Some("http://secure.corp:3128")
        );
        assert_eq!(
            tunnel("ws://cdp.example.com/ws", &pairs).as_deref(),
            Some("http://plain.corp:3128")
        );
    }

    fn env_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn an_ipv6_proxy_literal_is_dialled_and_reported_with_one_bracket_pair() {
        let pairs = [("HTTPS_PROXY", "http://proxyuser:s3cret@[::1]:8443")];
        let tunnel = tunnel_for(
            &Url::parse("wss://cdp.example.com/ws").unwrap(),
            &env_from(&pairs),
        )
        .unwrap()
        .unwrap();
        assert_eq!(tunnel.endpoint(), "http://[::1]:8443");
        assert_eq!(host_without_brackets(&tunnel.proxy).as_deref(), Some("::1"));
        assert!(!tunnel.endpoint().contains("[["));
        assert!(!tunnel.endpoint().contains("s3cret"));
    }

    #[tokio::test]
    async fn ws_connects_through_an_ipv6_connect_proxy() {
        let target = echo_server(None).await;
        let proxy = mock_proxy_bound("[::1]:0", target, None, None).await;
        assert!(proxy.addr.is_ipv6(), "{}", proxy.addr);
        // `SocketAddr` keeps the brackets a proxy URL needs, so this is the
        // `http://[::1]:PORT` form that used to fail both the dial and the
        // error text.
        let proxy_url = format!("http://{}", proxy.addr);
        let request = format!("ws://cdp.proxy.test:{}/cdp", target.port())
            .into_client_request()
            .unwrap();
        let stream = connect_with(request, None, None, &move |name: &str| {
            (name == "HTTP_PROXY").then(|| proxy_url.clone())
        })
        .await
        .unwrap();
        assert_eq!(round_trip(stream).await, "ping");

        let seen = proxy.seen();
        let head = seen.first().expect("the proxy should see a CONNECT");
        assert!(
            head.starts_with(&format!(
                "CONNECT cdp.proxy.test:{} HTTP/1.1\r\n",
                target.port()
            )),
            "{head}"
        );
    }

    #[test]
    fn a_proxy_applies_to_every_endpoint_shape() {
        let secure = [("HTTPS_PROXY", "http://secure.corp:3128")];
        for input in [
            "wss://cdp.example.com/devtools/browser",
            "https://cdp.example.com:9222",
            "https://cdp.example.com",
        ] {
            assert!(applies_to_with(input, &env_from(&secure)), "{input}");
        }
        let plain = [("HTTP_PROXY", "http://plain.corp:3128")];
        for input in [
            "http://cdp.example.com:9222",
            "ws://cdp.example.com/devtools/browser",
        ] {
            assert!(applies_to_with(input, &env_from(&plain)), "{input}");
        }

        // Nothing to route: loopback, a bare port, another scheme, no variable.
        for input in [
            "https://localhost:9222",
            "https://127.0.0.1:9222",
            "wss://[::1]/devtools/browser",
            "wss://[::ffff:127.0.0.1]/devtools/browser",
            "9222",
            "firefox://9333",
            "not a url",
        ] {
            assert!(!applies_to_with(input, &env_from(&secure)), "{input}");
        }
        assert!(!applies_to_with("wss://cdp.example.com/ws", &|_: &str| {
            None::<String>
        }));

        // A proxy this module rejects still forbids a direct dial, while an
        // explicit NO_PROXY entry still allows one.
        let socks = [("HTTPS_PROXY", "socks5://proxy.corp:1080")];
        assert!(applies_to_with(
            "https://cdp.example.com:9222",
            &env_from(&socks)
        ));
        let bypassed = [
            ("HTTPS_PROXY", "socks5://proxy.corp:1080"),
            ("NO_PROXY", "cdp.example.com"),
        ];
        assert!(!applies_to_with(
            "https://cdp.example.com:9222",
            &env_from(&bypassed)
        ));
    }

    #[test]
    fn an_http_request_takes_the_same_proxy_decision_as_the_attach() {
        let pairs = [("HTTPS_PROXY", "http://secure.corp:3128")];
        let discovery = Url::parse("https://cdp.example.com:9222/json/version").unwrap();
        let proxy = http_proxy(&discovery, &env_from(&pairs))
            .unwrap()
            .expect("https discovery is proxied");
        assert_eq!(proxy.as_str(), "http://secure.corp:3128/");
        let attach = tunnel_for(
            &Url::parse("wss://cdp.example.com:9222/devtools/browser").unwrap(),
            &env_from(&pairs),
        )
        .unwrap()
        .unwrap();
        assert_eq!(attach.endpoint(), "http://secure.corp:3128");

        for url in [
            "https://localhost:9222/json/version",
            "https://127.0.0.1:9222/json/version",
            "https://[::1]:9222/json/version",
        ] {
            let url = Url::parse(url).unwrap();
            assert!(
                http_proxy(&url, &env_from(&pairs)).unwrap().is_none(),
                "{url}"
            );
        }

        // NO_PROXY port rules and empty variables resolve as they do for the
        // attach, so discovery cannot disagree with the WebSocket.
        let by_port = [
            ("HTTPS_PROXY", "http://secure.corp:3128"),
            ("NO_PROXY", "cdp.example.com:9222"),
        ];
        assert!(http_proxy(&discovery, &env_from(&by_port))
            .unwrap()
            .is_none());
        let other_port = Url::parse("https://cdp.example.com:9443/json/version").unwrap();
        assert!(http_proxy(&other_port, &env_from(&by_port))
            .unwrap()
            .is_some());
        let empty = [("HTTPS_PROXY", ""), ("ALL_PROXY", "http://all.corp:3128")];
        assert_eq!(
            http_proxy(&discovery, &env_from(&empty))
                .unwrap()
                .unwrap()
                .as_str(),
            "http://all.corp:3128/"
        );

        // A proxy this module cannot tunnel through is an error, never a
        // request that leaves the proxy.
        let socks = [("HTTPS_PROXY", "socks5://proxyuser:s3cret@proxy.corp:1080")];
        let error = http_proxy(&discovery, &env_from(&socks)).unwrap_err();
        assert!(error.contains("SOCKS proxy"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
    }

    #[test]
    fn all_proxy_covers_both_schemes_and_lowercase_variables_apply() {
        let all = [("ALL_PROXY", "http://all.corp:3128")];
        assert_eq!(
            tunnel("wss://cdp.example.com/ws", &all).as_deref(),
            Some("http://all.corp:3128")
        );
        assert_eq!(
            tunnel("ws://cdp.example.com/ws", &all).as_deref(),
            Some("http://all.corp:3128")
        );

        let lower = [("https_proxy", "http://lower.corp:3128")];
        assert_eq!(
            tunnel("wss://cdp.example.com/ws", &lower).as_deref(),
            Some("http://lower.corp:3128")
        );
    }

    #[test]
    fn the_uppercase_variable_wins_and_an_empty_one_falls_through() {
        let pairs = [
            ("HTTPS_PROXY", "http://upper.corp:3128"),
            ("https_proxy", "http://lower.corp:3128"),
        ];
        assert_eq!(
            tunnel("wss://cdp.example.com/ws", &pairs).as_deref(),
            Some("http://upper.corp:3128")
        );

        let empty = [
            ("HTTPS_PROXY", ""),
            ("https_proxy", "http://lower.corp:3128"),
        ];
        assert_eq!(
            tunnel("wss://cdp.example.com/ws", &empty).as_deref(),
            Some("http://lower.corp:3128")
        );
    }

    #[test]
    fn a_proxy_without_a_scheme_is_an_http_proxy() {
        let pairs = [("HTTPS_PROXY", "proxy.corp:3128")];
        assert_eq!(
            tunnel("wss://cdp.example.com/ws", &pairs).as_deref(),
            Some("http://proxy.corp:3128")
        );
    }

    #[test]
    fn no_proxy_matches_exact_hosts_and_subdomains() {
        let pairs = [
            ("HTTPS_PROXY", "http://secure.corp:3128"),
            (
                "NO_PROXY",
                "kernel.sh, .internal.test, *.corp.test, Example.COM., other.test:9443",
            ),
        ];
        for target in [
            "wss://kernel.sh/ws",
            "wss://a.b.internal.test/ws",
            "wss://internal.test/ws",
            "wss://api.corp.test/ws",
            "wss://corp.test/ws",
            "wss://example.com/ws",
            "wss://example.com./ws",
            "wss://other.test:9443/ws",
        ] {
            assert_eq!(tunnel(target, &pairs), None, "{target}");
        }
        for target in [
            "wss://notkernel.sh/ws",
            "wss://kernel.sh.evil.test/ws",
            "wss://other.test/ws",
            "wss://other.test:9444/ws",
            "wss://example.org/ws",
        ] {
            assert_eq!(
                tunnel(target, &pairs).as_deref(),
                Some("http://secure.corp:3128"),
                "{target}"
            );
        }
    }

    #[test]
    fn no_proxy_matches_addresses_and_cidr_blocks() {
        let pairs = [
            ("HTTPS_PROXY", "http://secure.corp:3128"),
            ("NO_PROXY", "10.0.0.0/8, 192.168.1.7, [fd00::1], fd10::/16"),
        ];
        for target in [
            "wss://10.4.5.6/ws",
            "wss://192.168.1.7/ws",
            "wss://[fd00::1]/ws",
            "wss://[fd10:1::2]/ws",
        ] {
            assert_eq!(tunnel(target, &pairs), None, "{target}");
        }
        for target in [
            "wss://11.4.5.6/ws",
            "wss://192.168.1.8/ws",
            "wss://[fd00::2]/ws",
        ] {
            assert_eq!(
                tunnel(target, &pairs).as_deref(),
                Some("http://secure.corp:3128"),
                "{target}"
            );
        }
    }

    #[test]
    fn a_wildcard_no_proxy_disables_every_proxy() {
        let pairs = [
            ("HTTPS_PROXY", "http://secure.corp:3128"),
            ("NO_PROXY", "*"),
        ];
        assert_eq!(tunnel("wss://cdp.example.com/ws", &pairs), None);
    }

    #[test]
    fn loopback_endpoints_are_never_proxied() {
        let pairs = [("HTTPS_PROXY", "http://secure.corp:3128")];
        for target in [
            "wss://localhost:9222/devtools/browser",
            "wss://localhost.:9222/devtools/browser",
            "wss://app.localhost/devtools/browser",
            "wss://127.0.0.1:9222/devtools/browser",
            "wss://127.9.9.9:9222/devtools/browser",
            "wss://[::1]:9222/devtools/browser",
            "wss://[::ffff:127.0.0.1]:9222/devtools/browser",
        ] {
            assert_eq!(tunnel(target, &pairs), None, "{target}");
        }
    }

    #[test]
    fn a_malformed_bracketed_no_proxy_entry_does_not_bypass_the_proxy() {
        let pairs = [
            ("HTTPS_PROXY", "http://secure.corp:3128"),
            (
                "NO_PROXY",
                "[fd00::9]junk, [fd00::9]:nope, [not-an-address], fd00::1, [fd00::2]:9443, plain.test:9443",
            ),
        ];
        // Every entry above is either malformed or names another port, so none
        // may widen the bypass to these endpoints.
        for (target, expected) in [
            ("wss://[fd00::9]/ws", Some("http://secure.corp:3128")),
            ("wss://[fd00::9]:9443/ws", Some("http://secure.corp:3128")),
            ("wss://[fd00::2]/ws", Some("http://secure.corp:3128")),
            ("wss://plain.test/ws", Some("http://secure.corp:3128")),
            // The valid entries still match exactly.
            ("wss://[fd00::2]:9443/ws", None),
            ("wss://plain.test:9443/ws", None),
            ("wss://[fd00::1]/ws", None),
        ] {
            assert_eq!(tunnel(target, &pairs).as_deref(), expected, "{target}");
        }
    }

    #[test]
    fn no_proxy_falls_back_to_the_lowercase_variable() {
        let pairs = [
            ("HTTPS_PROXY", "http://secure.corp:3128"),
            ("no_proxy", "cdp.example.com"),
        ];
        assert_eq!(tunnel("wss://cdp.example.com/ws", &pairs), None);
    }

    #[test]
    fn a_socks_proxy_is_a_clear_error_without_credentials() {
        let pairs = [("ALL_PROXY", "socks5://proxyuser:s3cret@proxy.corp:1080")];
        let error = tunnel_error("wss://cdp.example.com/ws", &pairs);
        assert!(error.contains("SOCKS proxy"), "{error}");
        assert!(error.contains("ALL_PROXY"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
        assert!(!error.contains("proxyuser"), "{error}");
    }

    #[test]
    fn an_https_proxy_is_a_clear_error() {
        let pairs = [("HTTPS_PROXY", "https://proxy.corp:3128")];
        let error = tunnel_error("wss://cdp.example.com/ws", &pairs);
        assert!(error.contains("https:// proxy"), "{error}");
    }

    #[test]
    fn an_invalid_proxy_url_names_the_variable_but_not_its_value() {
        let pairs = [("HTTPS_PROXY", "http://proxyuser:s3cret@:3128")];
        let error = tunnel_error("wss://cdp.example.com/ws", &pairs);
        assert!(
            error.contains("invalid proxy URL in HTTPS_PROXY"),
            "{error}"
        );
        assert!(!error.contains("s3cret"), "{error}");
    }

    #[test]
    fn a_proxy_url_that_is_not_an_http_uri_is_rejected() {
        // reqwest re-parses a proxy URL as an `http::Uri` and silently drops one
        // it cannot parse, which would send the request direct. The guard names
        // the variable, never the value.
        let proxy = Url::parse("file:///tmp/private-proxy").unwrap();
        let error = ensure_http_proxy_uri(&proxy, "HTTPS_PROXY").unwrap_err();
        assert!(error.contains("HTTPS_PROXY"), "{error}");
        assert!(!error.contains("private-proxy"), "{error}");
    }

    #[test]
    fn every_accepted_proxy_url_is_an_http_uri() {
        for raw in [
            "proxy.example.com:3128",
            "http://user:pass@proxy.example.com:3128",
            "http://\u{fc}n\u{ef}code.example:3128",
            "http://[::1]:3128",
        ] {
            let proxy = parse_proxy_url(raw, "HTTPS_PROXY").unwrap();
            assert!(proxy.as_str().parse::<Uri>().is_ok(), "{raw}");
        }
    }

    /// A variable this process holds but cannot decode as UTF-8.
    struct NotUtf8Env;

    impl ProxyEnv for NotUtf8Env {
        fn get(&self, name: &str) -> EnvValue {
            match name {
                "HTTPS_PROXY" | "HTTP_PROXY" => EnvValue::NotUtf8,
                _ => EnvValue::Unset,
            }
        }
    }

    #[test]
    fn a_non_utf8_proxy_variable_fails_closed_as_a_routing_error() {
        for target in ["wss://cdp.example.com/ws", "ws://cdp.example.com/ws"] {
            let Err(error) = tunnel_for(&Url::parse(target).unwrap(), &NotUtf8Env) else {
                panic!("{target} must report the unreadable variable");
            };
            assert!(is_routing_error(&error), "{error}");
            assert!(error.contains("not valid UTF-8"), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_process_reader_keeps_a_non_utf8_value_visible() {
        use std::os::unix::ffi::OsStringExt;
        let name = "AGENT_BROWSER_TEST_NON_UTF8_PROXY";
        let _guard = crate::test_utils::EnvGuard::new(&[name]);
        std::env::set_var(name, std::ffi::OsString::from_vec(vec![b'h', 0x80]));
        assert!(matches!(ProcessEnv.get(name), EnvValue::NotUtf8));
    }

    #[test]
    fn a_cgi_request_does_not_trust_http_proxy() {
        let pairs = [
            ("REQUEST_METHOD", "GET"),
            ("HTTPS_PROXY", "http://secure.corp:3128"),
        ];
        assert_eq!(tunnel("wss://cdp.example.com/ws", &pairs), None);
    }

    #[test]
    fn the_connect_request_carries_host_and_decoded_credentials() {
        let pairs = [(
            "HTTPS_PROXY",
            "http://proxyuser:s3cret%3Apw@proxy.corp:3128",
        )];
        let tunnel = tunnel_for(
            &Url::parse("wss://cdp.example.com/devtools/browser").unwrap(),
            &|name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            },
        )
        .unwrap()
        .unwrap();
        let request = tunnel.connect_request();
        assert!(
            request.starts_with(
                "CONNECT cdp.example.com:443 HTTP/1.1\r\nHost: cdp.example.com:443\r\n"
            ),
            "{request}"
        );
        let mut expected = String::from("Proxy-Authorization: Basic ");
        use base64::Engine as _;
        expected.push_str(&base64::engine::general_purpose::STANDARD.encode("proxyuser:s3cret:pw"));
        assert!(request.contains(&expected), "{request}");
        assert!(request.ends_with("\r\n\r\n"), "{request}");
    }

    #[test]
    fn a_header_cannot_be_injected_through_the_target_host() {
        for target in [
            "wss://evil%0d%0aX-Injected:%201/cdp",
            "wss://a\r\nb/cdp",
            "wss://a b/cdp",
        ] {
            // The URL parser removes or rejects control characters, and the
            // authority guard rejects whatever still reaches it.
            let Ok(url) = Url::parse(target) else {
                continue;
            };
            let Some((host, port)) = target_endpoint(&url) else {
                continue;
            };
            assert!(
                authority_is_safe(&authority(&host, port)),
                "{target} produced an unsafe authority"
            );
        }
        assert_eq!(authority("2001:db8::1", 443), "[2001:db8::1]:443");
        assert_eq!(authority("cdp.example.com", 9222), "cdp.example.com:9222");
        assert!(authority_is_safe("cdp.example.com:9222"));
        assert!(!authority_is_safe("cdp.example.com\r\nX-Injected: 1"));
        assert!(!authority_is_safe("cdp.example.com:9222 extra"));
    }

    #[tokio::test]
    async fn a_tunnel_target_with_a_header_break_is_rejected_before_connecting() {
        let tunnel = ProxyTunnel {
            proxy: Url::parse("http://127.0.0.1:1").unwrap(),
            authority: "evil.test:443\r\nX-Injected: 1".to_string(),
        };
        let error = tunnel.open().await.unwrap_err();
        assert!(error.contains("cannot"), "{error}");
    }

    #[test]
    fn a_connect_response_is_classified_by_status() {
        let ok = ProxyResponse::parse("HTTP/1.1 200 Connection established\r\n\r\n");
        assert!(ok.is_success());
        assert_eq!(ok.describe(), "HTTP 200");

        assert!(ProxyResponse::parse("HTTP/1.0 204 No Content\r\n\r\n").is_success());

        let denied = ProxyResponse::parse("HTTP/1.1 403 Forbidden\r\n\r\n");
        assert!(!denied.is_success());
        assert_eq!(denied.code, Some(403));
        assert_eq!(denied.describe(), "HTTP 403");

        let auth = ProxyResponse::parse("HTTP/1.1 407 Proxy Authentication Required\r\n\r\n");
        assert_eq!(auth.code, Some(407));
        assert_eq!(auth.describe(), "407 Proxy Authentication Required");

        let garbage = ProxyResponse::parse("not http\r\n\r\n");
        assert!(!garbage.is_success());
        assert_eq!(garbage.describe(), "malformed response");
    }

    #[test]
    fn a_proxy_reason_phrase_is_never_reported() {
        for (line, expected) in [
            ("HTTP/1.1 403 s3cret-token", "HTTP 403"),
            ("HTTP/1.1 403 \u{1b}[31mevil\u{7}", "HTTP 403"),
            ("HTTP/1.1 502 Proxyuser:Passw0rd@internal", "HTTP 502"),
        ] {
            let response = ProxyResponse::parse(&format!("{line}\r\n\r\n"));
            assert_eq!(response.describe(), expected, "{line}");
            assert!(!response.describe().contains("s3cret"), "{line}");
            assert!(!response.describe().contains('\u{1b}'), "{line}");
            assert!(!response.describe().contains("Passw0rd"), "{line}");
        }
    }

    // A proxy that records what it was asked and tunnels to a fixed target.
    struct MockProxy {
        addr: SocketAddr,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl MockProxy {
        fn seen(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    fn basic(user: &str, password: &str) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
    }

    /// Start an HTTP CONNECT proxy in front of `upstream`. It requires
    /// `authorization` when given one, and answers `refusal` instead of
    /// tunnelling when given one.
    async fn mock_proxy(
        upstream: SocketAddr,
        authorization: Option<String>,
        refusal: Option<&'static str>,
    ) -> MockProxy {
        mock_proxy_bound("127.0.0.1:0", upstream, authorization, refusal).await
    }

    /// `mock_proxy`, listening on `bind` so a test can reach it over IPv6.
    async fn mock_proxy_bound(
        bind: &str,
        upstream: SocketAddr,
        authorization: Option<String>,
        refusal: Option<&'static str>,
    ) -> MockProxy {
        let listener = TcpListener::bind(bind).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    return;
                };
                let authorization = authorization.clone();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while head_end(&head).is_none() {
                        let Ok(read) = client.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        head.extend_from_slice(&chunk[..read]);
                        if head.len() > MAX_RESPONSE_HEAD_BYTES {
                            return;
                        }
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    recorded.lock().unwrap().push(head.clone());
                    if let Some(refusal) = refusal {
                        let _ = client
                            .write_all(format!("{refusal}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                            .await;
                        return;
                    }
                    if let Some(expected) = authorization {
                        if !head.contains(&format!("Proxy-Authorization: Basic {expected}")) {
                            let _ = client
                                .write_all(
                                    b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"cdp\"\r\nContent-Length: 0\r\n\r\n",
                                )
                                .await;
                            return;
                        }
                    }
                    let Ok(mut server) = TcpStream::connect(upstream).await else {
                        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                        return;
                    };
                    let _ = client
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .await;
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                });
            }
        });
        MockProxy { addr, seen }
    }

    /// Start a WebSocket server that echoes one message, over TLS when
    /// `server_config` is given.
    async fn echo_server(server_config: Option<Arc<rustls::ServerConfig>>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let Some(server_config) = server_config.clone() else {
                    tokio::spawn(async move {
                        if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                            if let Some(Ok(Message::Text(text))) = ws.next().await {
                                let _ = ws.send(Message::Text(text)).await;
                            }
                        }
                    });
                    continue;
                };
                // The rustls acceptor is not a dependency of the binary, so
                // run the TLS server on its own thread with blocking rustls.
                std::thread::spawn(move || {
                    let Ok(stream) = stream.into_std() else {
                        return;
                    };
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let connection = rustls::ServerConnection::new(server_config).unwrap();
                    let tls = rustls::StreamOwned::new(connection, stream);
                    if let Ok(mut ws) = tokio_tungstenite::tungstenite::accept(tls) {
                        if let Ok(Message::Text(text)) = ws.read() {
                            let _ = ws.send(Message::Text(text));
                        }
                    }
                });
            }
        });
        addr
    }

    async fn round_trip(stream: WsStream) -> String {
        let (mut sink, mut source) = stream.split();
        sink.send(Message::Text("ping".into())).await.unwrap();
        match tokio::time::timeout(Duration::from_secs(5), source.next())
            .await
            .expect("echo should arrive")
        {
            Some(Ok(Message::Text(text))) => text,
            other => panic!("expected a text echo, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ws_connects_through_a_local_connect_proxy() {
        let target = echo_server(None).await;
        let proxy = mock_proxy(target, None, None).await;
        let request = format!("ws://cdp.proxy.test:{}/devtools/browser", target.port())
            .into_client_request()
            .unwrap();
        let proxy_url = format!("http://{}", proxy.addr);
        let stream = connect_with(request, None, None, &move |name: &str| {
            (name == "HTTP_PROXY").then(|| proxy_url.clone())
        })
        .await
        .unwrap();
        assert_eq!(round_trip(stream).await, "ping");

        let seen = proxy.seen();
        let head = seen.first().expect("the proxy should see a CONNECT");
        assert!(
            head.starts_with(&format!(
                "CONNECT cdp.proxy.test:{} HTTP/1.1\r\n",
                target.port()
            )),
            "{head}"
        );
        assert!(
            head.contains(&format!("Host: cdp.proxy.test:{}", target.port())),
            "{head}"
        );
    }

    #[tokio::test]
    async fn wss_connects_through_a_local_connect_proxy() {
        let dir = tempfile::tempdir().unwrap();
        let ca = crate::tls::test_support::write_pem(dir.path(), "cdp-test-ca.pem", TEST_CA_DER);
        let server_config =
            crate::tls::test_support::server_config(TEST_SERVER_CERT_DER, TEST_SERVER_KEY_DER);
        let target = echo_server(Some(server_config)).await;
        let proxy = mock_proxy(target, None, None).await;
        let trust = crate::tls::TrustOptions {
            ca_cert: Some(ca.to_string_lossy().into_owned()),
            ..crate::tls::TrustOptions::default()
        };
        let connector = crate::tls::tungstenite_connector(&trust).unwrap();

        let proxy_url = format!("http://{}", proxy.addr);
        let request = format!("wss://cdp.proxy.test:{}/cdp", target.port())
            .into_client_request()
            .unwrap();
        let stream = connect_with(request, None, connector, &move |name: &str| {
            (name == "HTTPS_PROXY").then(|| proxy_url.clone())
        })
        .await
        .unwrap();
        assert_eq!(round_trip(stream).await, "ping");

        let seen = proxy.seen();
        let head = seen.first().expect("the proxy should see a CONNECT");
        assert!(
            head.starts_with(&format!(
                "CONNECT cdp.proxy.test:{} HTTP/1.1\r\n",
                target.port()
            )),
            "{head}"
        );
    }

    #[tokio::test]
    async fn a_proxied_connection_sends_proxy_authorization() {
        let target = echo_server(None).await;
        let expected = basic("proxyuser", "s3cret:pw");
        let proxy = mock_proxy(target, Some(expected), None).await;
        let proxy_url = format!("http://proxyuser:s3cret%3Apw@{}", proxy.addr);
        let request = format!("ws://cdp.proxy.test:{}/cdp", target.port())
            .into_client_request()
            .unwrap();
        let stream = connect_with(request, None, None, &move |name: &str| {
            (name == "HTTP_PROXY").then(|| proxy_url.clone())
        })
        .await
        .unwrap();
        assert_eq!(round_trip(stream).await, "ping");
        assert!(!proxy.seen()[0].contains("s3cret%3Apw"));
    }

    #[tokio::test]
    async fn a_proxy_that_requires_authentication_reports_it_without_credentials() {
        let target = echo_server(None).await;
        let proxy = mock_proxy(target, Some(basic("proxyuser", "s3cret")), None).await;
        let proxy_url = format!("http://{}", proxy.addr);
        let request = format!("ws://cdp.proxy.test:{}/cdp", target.port())
            .into_client_request()
            .unwrap();
        let error = connect_with(request, None, None, &move |name: &str| {
            (name == "HTTP_PROXY").then(|| proxy_url.clone())
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("requires authentication"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
    }

    #[tokio::test]
    async fn a_refused_tunnel_reports_only_the_status_code() {
        let target = echo_server(None).await;
        let proxy = mock_proxy(target, None, Some("HTTP/1.1 403 Forbidden by s3cret")).await;
        let proxy_url = format!("http://proxyuser:s3cret@{}", proxy.addr);
        let request = format!("ws://cdp.proxy.test:{}/cdp", target.port())
            .into_client_request()
            .unwrap();
        let error = connect_with(request, None, None, &move |name: &str| {
            (name == "HTTP_PROXY").then(|| proxy_url.clone())
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("refused the tunnel"), "{error}");
        assert!(error.contains("HTTP 403"), "{error}");
        assert!(!error.contains("Forbidden"), "{error}");
        assert!(!error.contains("s3cret"), "{error}");
    }

    #[tokio::test]
    async fn an_oversized_connect_response_is_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                // Never end the head, and keep writing past the bound.
                let _ = socket
                    .write_all(&vec![b'x'; MAX_RESPONSE_HEAD_BYTES + 4096])
                    .await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        let proxy_url = format!("http://{addr}");
        let request = "ws://cdp.proxy.test:80/cdp".into_client_request().unwrap();
        let error = connect_with(request, None, None, &move |name: &str| {
            (name == "HTTP_PROXY").then(|| proxy_url.clone())
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("CONNECT response"), "{error}");
    }
}
