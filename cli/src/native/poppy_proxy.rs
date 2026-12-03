//! A local authenticated egress proxy that pins every connection the join tab
//! makes to an address that was validated before the socket opened.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::{timeout, timeout_at, Instant};
use url::Url;

use super::network::DomainFilter;
use super::poppy::JoinGuard;

/// Concurrent connections the proxy serves before it stops accepting.
const MAX_CONNECTIONS: usize = 128;
/// Largest request head the proxy reads, so a client cannot grow it unbounded.
const MAX_HEAD_BYTES: usize = 32 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PROXY_USER: &str = "poppy";

const AUTH_REQUIRED: &str = "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"poppy\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const FORBIDDEN: &str = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const BAD_REQUEST: &str =
    "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const BAD_GATEWAY: &str =
    "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const ESTABLISHED: &str = "HTTP/1.1 200 Connection Established\r\n\r\n";

/// How the proxy treats a connection.
#[derive(Clone)]
enum ProxyMode {
    /// A join is running: every address is validated before a socket opens, and
    /// a refusal fails the join.
    Join {
        local: bool,
        guard: JoinGuard,
        deadline: Instant,
    },
    /// The join finished: the proxy still authenticates and still honors the
    /// domain filter, but no longer validates addresses.
    Passthrough,
}

#[derive(Clone)]
struct Shared {
    /// The `Proxy-Authorization` value the browser must present.
    auth: Arc<String>,
    mode: Arc<RwLock<ProxyMode>>,
    filter: Arc<RwLock<Option<DomainFilter>>>,
    permits: Arc<Semaphore>,
}

impl Shared {
    fn authorized(&self, presented: Option<&str>) -> bool {
        presented
            .is_some_and(|value| constant_time_eq(value.trim().as_bytes(), self.auth.as_bytes()))
    }

    /// A domain the allowlist does not cover is refused without failing the
    /// join, because Chrome's own background traffic uses the same proxy.
    async fn host_allowed(&self, host: &str) -> bool {
        let filter = self.filter.read().await;
        match filter.as_ref() {
            Some(filter) => filter.is_allowed(host),
            None => true,
        }
    }

    async fn mode(&self) -> ProxyMode {
        self.mode.read().await.clone()
    }
}

/// A running egress proxy. Dropping it stops the listener.
pub(super) struct PoppyProxy {
    shared: Arc<Shared>,
    port: u16,
    credentials: (String, String),
    listener: Option<JoinHandle<()>>,
    stopped: Arc<AtomicBool>,
}

pub(super) type PoppyProxyHandle = PoppyProxy;

impl PoppyProxy {
    /// Starts the proxy in join mode for one join.
    pub(super) async fn start(
        local: bool,
        filter: Arc<RwLock<Option<DomainFilter>>>,
        guard: JoinGuard,
        deadline: Instant,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|error| format!("Could not bind the poppy egress proxy: {error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("Could not read the poppy egress proxy address: {error}"))?
            .port();
        let secret = random_secret();
        let credentials = (PROXY_USER.to_string(), secret.clone());
        let auth = Arc::new(format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{PROXY_USER}:{secret}"))
        ));
        let shared = Arc::new(Shared {
            auth,
            mode: Arc::new(RwLock::new(ProxyMode::Join {
                local,
                guard,
                deadline,
            })),
            filter,
            permits: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        });
        let stopped = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(serve(listener, shared.clone(), stopped.clone()));
        Ok(Self {
            shared,
            port,
            credentials,
            listener: Some(task),
            stopped,
        })
    }

    pub(super) fn port(&self) -> u16 {
        self.port
    }

    pub(super) fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub(super) fn credentials(&self) -> (String, String) {
        self.credentials.clone()
    }

    /// Keeps the proxy alive after a successful join without validating
    /// addresses: the browser keeps using it, and the filter still applies.
    pub(super) async fn switch_to_passthrough(&self) {
        *self.shared.mode.write().await = ProxyMode::Passthrough;
    }

    pub(super) fn stop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(task) = self.listener.take() {
            task.abort();
        }
    }
}

impl Drop for PoppyProxy {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn serve(listener: TcpListener, shared: Arc<Shared>, stopped: Arc<AtomicBool>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        if stopped.load(Ordering::SeqCst) {
            return;
        }
        let shared = shared.clone();
        tokio::spawn(async move {
            let Ok(permit) = shared.permits.clone().acquire_owned().await else {
                return;
            };
            let _ = handle_connection(shared, stream).await;
            drop(permit);
        });
    }
}

async fn handle_connection(shared: Arc<Shared>, mut stream: TcpStream) -> io::Result<()> {
    let head = match timeout(HEAD_TIMEOUT, read_head(&mut stream)).await {
        Ok(Ok(head)) => head,
        Ok(Err(_)) | Err(_) => return Ok(()),
    };
    let Some(request) = Request::parse(&head.head) else {
        return respond(&mut stream, BAD_REQUEST).await;
    };
    if !shared.authorized(request.header("proxy-authorization")) {
        return respond(&mut stream, AUTH_REQUIRED).await;
    }
    let mode = shared.mode().await;
    if request.method.eq_ignore_ascii_case("CONNECT") {
        handle_connect(&shared, &mode, &mut stream, &request, head.rest).await
    } else {
        handle_http(&shared, &mode, &mut stream, &request, head.rest).await
    }
}

/// Opens a validated upstream connection, or reports why it did not.
enum ConnectError {
    /// The address was refused, and the join is already failed.
    Blocked,
    /// No socket to a validated address could be opened.
    Unreachable,
}

async fn connect_for(mode: &ProxyMode, host: &str, port: u16) -> Result<TcpStream, ConnectError> {
    let addrs: Vec<std::net::SocketAddr> = match mode {
        ProxyMode::Join {
            local,
            guard,
            deadline,
        } => {
            let deadline = (*deadline).min(Instant::now() + CONNECT_TIMEOUT);
            let resolved = timeout_at(
                deadline,
                crate::poppy::resolve_and_validate_egress_host(host, port, *local, deadline),
            )
            .await;
            match resolved {
                Ok(Ok(addrs)) => addrs,
                Ok(Err(error)) => {
                    guard.block(error.message);
                    return Err(ConnectError::Blocked);
                }
                Err(_) => {
                    guard.block(format!(
                        "Resolving {host} for the join timed out before an address could be checked"
                    ));
                    return Err(ConnectError::Blocked);
                }
            }
        }
        ProxyMode::Passthrough => {
            let deadline = Instant::now() + CONNECT_TIMEOUT;
            let resolved = timeout_at(deadline, tokio::net::lookup_host((host, port))).await;
            match resolved {
                Ok(Ok(addrs)) => addrs.collect(),
                _ => return Err(ConnectError::Unreachable),
            }
        }
    };
    if addrs.is_empty() {
        return Err(ConnectError::Unreachable);
    }
    match timeout(CONNECT_TIMEOUT, TcpStream::connect(&addrs[..])).await {
        Ok(Ok(stream)) => Ok(stream),
        _ => Err(ConnectError::Unreachable),
    }
}

async fn handle_connect(
    shared: &Arc<Shared>,
    mode: &ProxyMode,
    stream: &mut TcpStream,
    request: &Request,
    rest: Vec<u8>,
) -> io::Result<()> {
    let Some((host, port)) = parse_authority(&request.target) else {
        return respond(stream, BAD_REQUEST).await;
    };
    if !shared.host_allowed(&host).await {
        return respond(stream, FORBIDDEN).await;
    }
    let mut upstream = match connect_for(mode, &host, port).await {
        Ok(upstream) => upstream,
        Err(ConnectError::Blocked) => return respond(stream, FORBIDDEN).await,
        Err(ConnectError::Unreachable) => return respond(stream, BAD_GATEWAY).await,
    };
    respond(stream, ESTABLISHED).await?;
    if !rest.is_empty() {
        upstream.write_all(&rest).await?;
    }
    let _ = tokio::io::copy_bidirectional(stream, &mut upstream).await;
    Ok(())
}

async fn handle_http(
    shared: &Arc<Shared>,
    mode: &ProxyMode,
    stream: &mut TcpStream,
    request: &Request,
    rest: Vec<u8>,
) -> io::Result<()> {
    let Ok(url) = Url::parse(&request.target) else {
        return respond(stream, BAD_REQUEST).await;
    };
    // A plaintext WebSocket arrives in absolute form with the `ws` scheme.
    if !matches!(url.scheme(), "http" | "ws" | "wss") {
        return respond(stream, FORBIDDEN).await;
    }
    let Some(host) = url.host_str().map(str::to_string) else {
        return respond(stream, BAD_REQUEST).await;
    };
    let port = url.port_or_known_default().unwrap_or(80);
    if !shared.host_allowed(&host).await {
        return respond(stream, FORBIDDEN).await;
    }
    // A WebSocket's own scheme policy belongs to the page guard; the proxy
    // only pins the address it connects to.
    if url.scheme() == "http" {
        if let ProxyMode::Join { local, guard, .. } = mode {
            if let Err(error) = crate::poppy::check_egress_scheme(&url, *local) {
                guard.block(error.message);
                return respond(stream, FORBIDDEN).await;
            }
        }
    }
    let mut upstream = match connect_for(mode, &host, port).await {
        Ok(upstream) => upstream,
        Err(ConnectError::Blocked) => return respond(stream, FORBIDDEN).await,
        Err(ConnectError::Unreachable) => return respond(stream, BAD_GATEWAY).await,
    };
    let mut head = Vec::with_capacity(512);
    head.extend_from_slice(
        format!(
            "{} {} {}\r\n",
            request.method,
            path_and_query(&url),
            request.version
        )
        .as_bytes(),
    );
    // A WebSocket handshake needs its own `Connection: Upgrade`, so it keeps
    // the client's connection headers; everything else is closed after the
    // response so a connection cannot be reused across hosts.
    let websocket = matches!(url.scheme(), "ws" | "wss");
    for (name, value) in &request.headers {
        // The proxy's own credentials must never reach the origin.
        if name.eq_ignore_ascii_case("proxy-authorization")
            || name.eq_ignore_ascii_case("proxy-connection")
        {
            continue;
        }
        if !websocket
            && (name.eq_ignore_ascii_case("connection") || name.eq_ignore_ascii_case("keep-alive"))
        {
            continue;
        }
        head.extend_from_slice(format!("{}: {}\r\n", name, value).as_bytes());
    }
    head.extend_from_slice(if websocket {
        b"\r\n"
    } else {
        b"Connection: close\r\n\r\n"
    });
    upstream.write_all(&head).await?;
    if !rest.is_empty() {
        upstream.write_all(&rest).await?;
    }
    let _ = tokio::io::copy_bidirectional(stream, &mut upstream).await;
    Ok(())
}

/// Writes a response head. The socket is closed by the caller returning, which
/// for `200 Connection Established` keeps the tunnel open in both directions.
async fn respond(stream: &mut TcpStream, response: &str) -> io::Result<()> {
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await
}

struct Head {
    head: Vec<u8>,
    rest: Vec<u8>,
}

async fn read_head(stream: &mut TcpStream) -> io::Result<Head> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = find(&buf, b"\r\n\r\n") {
            let split = end + 4;
            return Ok(Head {
                head: buf[..split].to_vec(),
                rest: buf[split..].to_vec(),
            });
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "head too large"));
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"));
        }
        buf.extend_from_slice(&chunk[..read]);
    }
}

struct Request {
    method: String,
    target: String,
    version: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn parse(head: &[u8]) -> Option<Self> {
        let text = String::from_utf8_lossy(head);
        let mut lines = text.split("\r\n");
        let mut parts = lines.next()?.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();
        let version = parts.next()?.to_string();
        if !version.starts_with("HTTP/1.") {
            return None;
        }
        let mut headers = Vec::new();
        for line in lines {
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(':')?;
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
        Some(Self {
            method,
            target,
            version,
            headers,
        })
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Parses a `CONNECT` authority as `host:port`, accepting a bracketed IPv6
/// literal, and refusing anything a URL parser would not treat as one.
fn parse_authority(authority: &str) -> Option<(String, u16)> {
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
        || authority.chars().any(char::is_whitespace)
    {
        return None;
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        let port = rest.strip_prefix(':')?;
        (host.to_string(), port)
    } else {
        let (host, port) = authority.rsplit_once(':')?;
        if host.contains(':') {
            return None;
        }
        (host.to_string(), port)
    };
    if host.is_empty() || host.contains('[') || host.contains(']') {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    if port == 0 {
        return None;
    }
    Some((host, port))
}

fn path_and_query(url: &Url) -> String {
    let path = if url.path().is_empty() {
        "/"
    } else {
        url.path()
    };
    match url.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Compares without leaking where the first difference is, so a wrong secret
/// cannot be discovered byte by byte.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

fn random_secret() -> String {
    let mut bytes = [0u8; 32];
    if getrandom::getrandom(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        bytes[..16].copy_from_slice(&nanos.to_le_bytes());
        bytes[16..].copy_from_slice(&nanos.rotate_left(17).to_le_bytes());
    }
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    async fn read_response(stream: &mut TcpStream) -> String {
        let mut data = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match timeout(Duration::from_secs(5), stream.read(&mut chunk)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(read)) => {
                    data.extend_from_slice(&chunk[..read]);
                    if find(&data, b"\r\n\r\n").is_some() {
                        break;
                    }
                }
            }
        }
        String::from_utf8_lossy(&data).to_string()
    }

    async fn exchange(port: u16, head: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream.write_all(head.as_bytes()).await.unwrap();
        read_response(&mut stream).await
    }

    fn test_guard() -> JoinGuard {
        JoinGuard::for_test("s1")
    }

    fn authorization(proxy: &PoppyProxy) -> String {
        let (user, pass) = proxy.credentials();
        format!(
            "Proxy-Authorization: Basic {}\r\n",
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
        )
    }

    /// A listener that counts accepted connections and answers one request.
    async fn counting_server() -> (u16, Arc<AtomicUsize>) {
        counting_server_on("127.0.0.1").await
    }

    async fn counting_server_on(bind: &str) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind((bind, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 4096];
                let _ = timeout(Duration::from_secs(2), stream.read(&mut buf)).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
                let _ = stream.shutdown().await;
            }
        });
        (port, accepted)
    }

    async fn join_proxy(local: bool, guard: JoinGuard) -> PoppyProxy {
        let filter: Arc<RwLock<Option<DomainFilter>>> = Arc::new(RwLock::new(None));
        PoppyProxy::start(
            local,
            filter,
            guard,
            Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_missing_or_wrong_secret_gets_407() {
        let proxy = join_proxy(false, test_guard()).await;
        let port = proxy.port();
        let missing = exchange(
            port,
            "CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n",
        )
        .await;
        assert!(missing.starts_with("HTTP/1.1 407"), "{missing}");
        assert!(missing.contains("Proxy-Authenticate: Basic"), "{missing}");
        let wrong = exchange(
            port,
            "CONNECT example.com:443 HTTP/1.1\r\nProxy-Authorization: Basic cG9wcHk6d3Jvbmc=\r\n\r\n",
        )
        .await;
        assert!(wrong.starts_with("HTTP/1.1 407"), "{wrong}");
    }

    #[tokio::test]
    async fn a_loopback_address_is_refused_before_a_socket_opens() {
        let _hooks = crate::poppy::TEST_ADDRESS_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let guard = test_guard();
        let proxy = join_proxy(false, guard.clone()).await;
        let (target_port, accepted) = counting_server().await;
        let head = format!(
            "CONNECT 127.0.0.1:{target_port} HTTP/1.1\r\n{}\r\n",
            authorization(&proxy)
        );
        let response = exchange(proxy.port(), &head).await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(guard.blocked().is_some(), "the refusal fails the join");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 0, "no socket was opened");
    }

    #[tokio::test]
    async fn a_link_local_address_is_refused_even_for_a_local_join() {
        let _hooks = crate::poppy::TEST_ADDRESS_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let guard = test_guard();
        let proxy = join_proxy(true, guard.clone()).await;
        let head = format!(
            "CONNECT 169.254.169.254:80 HTTP/1.1\r\n{}\r\n",
            authorization(&proxy)
        );
        let response = exchange(proxy.port(), &head).await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(guard.blocked().is_some());
    }

    #[tokio::test]
    async fn a_rebound_address_is_refused_before_a_socket_opens() {
        let _hooks = crate::poppy::TEST_ADDRESS_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let guard = test_guard();
        let proxy = join_proxy(false, guard.clone()).await;
        let (target_port, accepted) = counting_server_on("::1").await;
        *crate::poppy::TEST_PUBLIC_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some("::1".parse().unwrap());
        crate::poppy::TEST_REBOUND.store(true, Ordering::SeqCst);
        let head = format!(
            "CONNECT [::1]:{target_port} HTTP/1.1\r\n{}\r\n",
            authorization(&proxy)
        );
        let response = exchange(proxy.port(), &head).await;
        crate::poppy::TEST_REBOUND.store(false, Ordering::SeqCst);
        *crate::poppy::TEST_PUBLIC_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;

        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(guard.blocked().is_some());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 0, "no socket was opened");
    }

    #[tokio::test]
    async fn a_disallowed_domain_is_refused_without_failing_the_join() {
        let guard = test_guard();
        let filter = Arc::new(RwLock::new(Some(DomainFilter::new("example.com"))));
        let proxy = PoppyProxy::start(
            false,
            filter,
            guard.clone(),
            Instant::now() + Duration::from_secs(30),
        )
        .await
        .unwrap();
        let head = format!(
            "CONNECT telemetry.other.com:443 HTTP/1.1\r\n{}\r\n",
            authorization(&proxy)
        );
        let response = exchange(proxy.port(), &head).await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(
            guard.blocked().is_none(),
            "Chrome's own traffic must not fail the join"
        );
    }

    #[tokio::test]
    async fn plain_http_is_refused_for_a_public_join() {
        let guard = test_guard();
        let proxy = join_proxy(false, guard.clone()).await;
        let head = format!(
            "GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\n{}\r\n",
            authorization(&proxy)
        );
        let response = exchange(proxy.port(), &head).await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(guard.blocked().is_some());
    }

    #[tokio::test]
    async fn a_local_http_request_is_forwarded_without_proxy_headers() {
        let _hooks = crate::poppy::TEST_ADDRESS_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let guard = test_guard();
        let proxy = join_proxy(true, guard.clone()).await;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let captured = seen.clone();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 4096];
            let read = timeout(Duration::from_secs(5), stream.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            *captured.lock().unwrap() = String::from_utf8_lossy(&buf[..read]).to_string();
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
                .await;
            let _ = stream.shutdown().await;
        });
        let head = format!(
            "GET http://127.0.0.1:{port}/hello?x=1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{}\r\n",
            authorization(&proxy)
        );
        let response = exchange(proxy.port(), &head).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("hello"), "{response}");

        let seen = seen.lock().unwrap().clone();
        assert!(
            seen.starts_with("GET /hello?x=1 HTTP/1.1\r\n"),
            "the request line is origin-form: {seen}"
        );
        assert!(
            seen.to_ascii_lowercase().contains("connection: close"),
            "{seen}"
        );
        assert!(
            !seen.to_ascii_lowercase().contains("proxy-authorization"),
            "{seen}"
        );
        assert!(
            !seen.to_ascii_lowercase().contains("proxy-connection"),
            "{seen}"
        );
    }

    #[tokio::test]
    async fn passthrough_still_requires_the_secret() {
        let guard = test_guard();
        let proxy = join_proxy(false, guard).await;
        let (target_port, accepted) = counting_server().await;
        proxy.switch_to_passthrough().await;

        let missing = exchange(
            proxy.port(),
            &format!("CONNECT 127.0.0.1:{target_port} HTTP/1.1\r\n\r\n"),
        )
        .await;
        assert!(missing.starts_with("HTTP/1.1 407"), "{missing}");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 0);

        let allowed = exchange(
            proxy.port(),
            &format!(
                "CONNECT 127.0.0.1:{target_port} HTTP/1.1\r\n{}\r\n",
                authorization(&proxy)
            ),
        )
        .await;
        assert!(allowed.starts_with("HTTP/1.1 200"), "{allowed}");
    }

    #[test]
    fn authorities_and_paths_are_parsed_strictly() {
        assert_eq!(
            parse_authority("example.com:443"),
            Some(("example.com".to_string(), 443))
        );
        assert_eq!(parse_authority("[::1]:443"), Some(("::1".to_string(), 443)));
        for rejected in [
            "example.com",
            "example.com:0",
            "user@example.com:443",
            "example.com:443/path",
            "example.com:443?x",
            "example.com:443#f",
            "example.com:44 3",
            "::1:443",
            "[]:443",
            ":443",
        ] {
            assert_eq!(parse_authority(rejected), None, "{rejected}");
        }
        assert_eq!(
            path_and_query(&Url::parse("http://a.b/c?d=1").unwrap()),
            "/c?d=1"
        );
        assert_eq!(path_and_query(&Url::parse("http://a.b").unwrap()), "/");
    }
}
