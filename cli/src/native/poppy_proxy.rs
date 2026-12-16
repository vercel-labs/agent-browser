//! A local authenticated egress proxy that pins every connection the join tab
//! makes to an address that was validated before the socket opened.

use std::io;
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, RwLock, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::{timeout, timeout_at, Instant};
use url::Url;

use super::network::DomainFilter;
use super::poppy::JoinGuard;

/// Concurrent connections the proxy serves before it stops accepting.
const MAX_CONNECTIONS: usize = 128;
/// Largest request head the proxy reads, so a client cannot grow it unbounded.
const MAX_HEAD_BYTES: usize = 32 * 1024;
/// Largest single chunk-size or trailer line of a chunked body.
const MAX_CHUNK_LINE_BYTES: usize = 8 * 1024;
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

/// How the proxy treats a connection. Both modes pin every address; a finished
/// join only stops a refusal from failing a guard that no longer exists.
#[derive(Clone)]
enum ProxyMode {
    /// A join is running: a refusal also fails the join.
    Join {
        local: bool,
        guard: JoinGuard,
        deadline: Instant,
    },
    /// The join finished: addresses are still validated before every socket,
    /// but a refusal is only an error for this connection.
    PostJoin { local: bool },
}

impl ProxyMode {
    fn local(&self) -> bool {
        match self {
            ProxyMode::Join { local, .. } | ProxyMode::PostJoin { local } => *local,
        }
    }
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

/// A running egress proxy. Dropping it stops the listener and every open
/// connection.
pub(super) struct PoppyProxy {
    shared: Arc<Shared>,
    port: u16,
    credentials: (String, String),
    listener: Option<JoinHandle<()>>,
    shutdown: watch::Sender<bool>,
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
        let secret = generate_proxy_secret()?;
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
        let (shutdown, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(serve(listener, shared.clone(), shutdown_rx));
        Ok(Self {
            shared,
            port,
            credentials,
            listener: Some(task),
            shutdown,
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

    /// Keeps the proxy alive after a successful join. Addresses are still
    /// resolved and validated before every socket, and the filter still
    /// applies; a refusal no longer fails a join that has ended.
    pub(super) async fn switch_to_post_join(&self, local: bool) {
        *self.shared.mode.write().await = ProxyMode::PostJoin { local };
    }

    /// Stops the listener and every open connection, tunnels included.
    pub(super) fn stop(&mut self) {
        let _ = self.shutdown.send(true);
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

/// Waits until the proxy stops. A dropped sender counts as a stop, so no
/// connection outlives its proxy.
async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow_and_update() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

async fn serve(listener: TcpListener, shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    loop {
        // The permit is taken before a socket is accepted, so live connections
        // are capped at `MAX_CONNECTIONS` sockets as well as tasks.
        let permit = tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown) => return,
            permit = shared.permits.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => return,
            },
        };
        let accepted = tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown) => return,
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, _)) = accepted else {
            return;
        };
        let shared = shared.clone();
        let mut connection_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = handle_connection(shared, stream, &mut connection_shutdown).await;
        });
    }
}

async fn handle_connection(
    shared: Arc<Shared>,
    mut stream: TcpStream,
    shutdown: &mut watch::Receiver<bool>,
) -> io::Result<()> {
    // Every stage of a connection is cancelled when the proxy stops: the head
    // read, the upstream connect, the request forwarding, and a tunnel that is
    // already copying.
    tokio::select! {
        biased;
        _ = wait_shutdown(shutdown) => Ok(()),
        result = handle_request(&shared, &mut stream) => result,
    }
}

async fn handle_request(shared: &Arc<Shared>, stream: &mut TcpStream) -> io::Result<()> {
    let head = match timeout(HEAD_TIMEOUT, read_head(stream)).await {
        Ok(Ok(head)) => head,
        Ok(Err(_)) | Err(_) => return Ok(()),
    };
    let Ok(request) = Request::parse(&head.head) else {
        return respond(stream, BAD_REQUEST).await;
    };
    let presented = match request.proxy_authorization() {
        Ok(presented) => presented,
        // A duplicate credential header is ambiguous, so it is refused rather
        // than resolved to one of the values.
        Err(()) => return respond(stream, BAD_REQUEST).await,
    };
    if !shared.authorized(presented) {
        return respond(stream, AUTH_REQUIRED).await;
    }
    let mode = shared.mode().await;
    if request.method.eq_ignore_ascii_case("CONNECT") {
        handle_connect(shared, &mode, stream, &request, head.rest).await
    } else {
        handle_http(shared, &mode, stream, &request, head.rest).await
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
    let deadline = match mode {
        ProxyMode::Join { deadline, .. } => (*deadline).min(Instant::now() + CONNECT_TIMEOUT),
        ProxyMode::PostJoin { .. } => Instant::now() + CONNECT_TIMEOUT,
    };
    let resolved = timeout_at(
        deadline,
        crate::poppy::resolve_and_validate_egress_host(host, port, mode.local(), deadline),
    )
    .await;
    let addrs: Vec<SocketAddr> = match resolved {
        Ok(Ok(addrs)) => addrs,
        Ok(Err(error)) => {
            if let ProxyMode::Join { guard, .. } = mode {
                guard.block(error.message);
            }
            return Err(ConnectError::Blocked);
        }
        Err(_) => {
            if let ProxyMode::Join { guard, .. } = mode {
                guard.block(format!(
                    "Resolving {host} for the join timed out before an address could be checked"
                ));
            }
            return Err(ConnectError::Blocked);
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
    if url.scheme() != "http" {
        return respond(stream, FORBIDDEN).await;
    }
    let Some(host) = url.host_str().map(str::to_string) else {
        return respond(stream, BAD_REQUEST).await;
    };
    let port = url.port_or_known_default().unwrap_or(80);
    if !shared.host_allowed(&host).await {
        return respond(stream, FORBIDDEN).await;
    }
    if let ProxyMode::Join { local, guard, .. } = mode {
        if let Err(error) = crate::poppy::check_egress_scheme(&url, *local) {
            guard.block(error.message);
            return respond(stream, FORBIDDEN).await;
        }
    }
    let Ok(framing) = message_framing(request) else {
        return respond(stream, BAD_REQUEST).await;
    };
    // A proxy carries one framed request per connection, so an upgrade cannot
    // be expressed and is refused instead of half-forwarded.
    if request.has("upgrade") {
        return respond(stream, BAD_REQUEST).await;
    }
    let Some(canonical_host) = canonical_host(&url) else {
        return respond(stream, BAD_REQUEST).await;
    };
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
    let connection_named = request.connection_named_headers();
    for (name, value) in &request.headers {
        let lower = name.to_ascii_lowercase();
        if hop_by_hop(&lower) || connection_named.iter().any(|named| named == &lower) {
            continue;
        }
        head.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    // The origin sees only the host the proxy validated, never one the client
    // supplied, and only the framing the proxy itself checked.
    head.extend_from_slice(format!("Host: {canonical_host}\r\n").as_bytes());
    match framing {
        Framing::None => {}
        Framing::Length(length) => {
            head.extend_from_slice(format!("Content-Length: {length}\r\n").as_bytes());
        }
        Framing::Chunked => head.extend_from_slice(b"Transfer-Encoding: chunked\r\n"),
    }
    head.extend_from_slice(b"Connection: close\r\n\r\n");
    upstream.write_all(&head).await?;
    let mut client = BufferedClient::new(stream, rest);
    forward_body(&mut client, &mut upstream, framing).await?;
    // Half-close the request side so the origin answers and closes, and
    // anything the client sent past its one framed request is never forwarded.
    let _ = upstream.shutdown().await;
    let _ = tokio::io::copy(&mut upstream, client.stream).await;
    Ok(())
}

/// The framing of the one request this connection carries.
#[derive(Clone, Copy)]
enum Framing {
    None,
    Length(u64),
    Chunked,
}

/// Reads only the exact request the client framed. A message with both framing
/// headers, a repeated `Content-Length`, an invalid length, or a coding other
/// than a single `chunked` is refused.
fn message_framing(request: &Request) -> Result<Framing, ()> {
    let lengths = request.values("content-length");
    let codings = request.values("transfer-encoding");
    if !lengths.is_empty() && !codings.is_empty() {
        return Err(());
    }
    if lengths.len() > 1 || codings.len() > 1 {
        return Err(());
    }
    if let Some(coding) = codings.first() {
        if !coding.trim().eq_ignore_ascii_case("chunked") {
            return Err(());
        }
        return Ok(Framing::Chunked);
    }
    if let Some(value) = lengths.first() {
        let value = value.trim();
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(());
        }
        let length: u64 = value.parse().map_err(|_| ())?;
        return Ok(Framing::Length(length));
    }
    Ok(Framing::None)
}

/// Headers a proxy never forwards. `Connection` may also name more of them.
fn hop_by_hop(lower: &str) -> bool {
    matches!(
        lower,
        "proxy-authorization"
            | "proxy-connection"
            | "connection"
            | "keep-alive"
            | "te"
            | "trailer"
            | "upgrade"
            | "transfer-encoding"
            | "content-length"
            | "host"
    ) || lower.starts_with("proxy-")
}

/// Forwards the exact framed body, and nothing past it.
async fn forward_body(
    client: &mut BufferedClient<'_>,
    upstream: &mut TcpStream,
    framing: Framing,
) -> io::Result<()> {
    match framing {
        Framing::None => Ok(()),
        Framing::Length(length) => client.copy_exact(length, upstream).await,
        Framing::Chunked => loop {
            let line = client.read_line(MAX_CHUNK_LINE_BYTES).await?;
            upstream.write_all(&line).await?;
            upstream.write_all(b"\r\n").await?;
            let size = chunk_size(&line).ok_or_else(|| invalid("bad chunk size"))?;
            if size == 0 {
                loop {
                    let trailer = client.read_line(MAX_CHUNK_LINE_BYTES).await?;
                    upstream.write_all(&trailer).await?;
                    upstream.write_all(b"\r\n").await?;
                    if trailer.is_empty() {
                        return Ok(());
                    }
                }
            }
            client.copy_exact(size, upstream).await?;
            let terminator = client.read_bytes(2).await?;
            if terminator != b"\r\n" {
                return Err(invalid("bad chunk terminator"));
            }
            upstream.write_all(&terminator).await?;
        },
    }
}

fn chunk_size(line: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(line).ok()?;
    let digits = text.split(';').next()?.trim();
    if digits.is_empty() {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}

/// The client stream with any bytes already read past the head.
struct BufferedClient<'a> {
    stream: &'a mut TcpStream,
    buffer: Vec<u8>,
    start: usize,
}

impl<'a> BufferedClient<'a> {
    fn new(stream: &'a mut TcpStream, buffered: Vec<u8>) -> Self {
        Self {
            stream,
            buffer: buffered,
            start: 0,
        }
    }

    async fn fill(&mut self) -> io::Result<usize> {
        if self.start == self.buffer.len() {
            self.buffer.clear();
            self.start = 0;
        }
        let mut chunk = [0u8; 8192];
        let read = self.stream.read(&mut chunk).await?;
        if read > 0 {
            self.buffer.extend_from_slice(&chunk[..read]);
        }
        Ok(read)
    }

    async fn read_line(&mut self, max: usize) -> io::Result<Vec<u8>> {
        loop {
            if let Some(end) = find(&self.buffer[self.start..], b"\r\n") {
                let line = self.buffer[self.start..self.start + end].to_vec();
                self.start += end + 2;
                return Ok(line);
            }
            if self.buffer.len() - self.start > max {
                return Err(invalid("line too long"));
            }
            if self.fill().await? == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"));
            }
        }
    }

    async fn read_bytes(&mut self, count: usize) -> io::Result<Vec<u8>> {
        while self.buffer.len() - self.start < count {
            if self.fill().await? == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"));
            }
        }
        let bytes = self.buffer[self.start..self.start + count].to_vec();
        self.start += count;
        Ok(bytes)
    }

    async fn copy_exact(&mut self, mut remaining: u64, out: &mut TcpStream) -> io::Result<()> {
        while remaining > 0 {
            if self.start == self.buffer.len() && self.fill().await? == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"));
            }
            let take = (self.buffer.len() - self.start).min(remaining as usize);
            out.write_all(&self.buffer[self.start..self.start + take])
                .await?;
            self.start += take;
            remaining -= take as u64;
        }
        Ok(())
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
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
    fn parse(head: &[u8]) -> Result<Self, ()> {
        let text = String::from_utf8_lossy(head);
        let mut lines = text.split("\r\n");
        let line = lines.next().ok_or(())?;
        // Exactly three single-space-separated tokens, and only an HTTP/1
        // version this proxy frames.
        let tokens: Vec<&str> = line.split(' ').collect();
        if tokens.len() != 3 || tokens[0].is_empty() || tokens[1].is_empty() {
            return Err(());
        }
        if !matches!(tokens[2], "HTTP/1.1" | "HTTP/1.0") {
            return Err(());
        }
        let mut headers = Vec::new();
        for line in lines {
            if line.is_empty() {
                break;
            }
            // No obs-fold: a header line starts with its name.
            if line.starts_with(' ') || line.starts_with('\t') {
                return Err(());
            }
            let (name, value) = line.split_once(':').ok_or(())?;
            if name.is_empty() {
                return Err(());
            }
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
        Ok(Self {
            method: tokens[0].to_string(),
            target: tokens[1].to_string(),
            version: tokens[2].to_string(),
            headers,
        })
    }

    fn values(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }

    fn has(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(header, _)| header.eq_ignore_ascii_case(name))
    }

    /// The one `Proxy-Authorization` value, `Ok(None)` when absent, and `Err`
    /// when the client sent more than one.
    fn proxy_authorization(&self) -> Result<Option<&str>, ()> {
        let values = self.values("proxy-authorization");
        match values.len() {
            0 => Ok(None),
            1 => Ok(Some(values[0])),
            _ => Err(()),
        }
    }

    /// Hop-by-hop header names the client listed on its `Connection` header.
    fn connection_named_headers(&self) -> Vec<String> {
        self.values("connection")
            .iter()
            .flat_map(|value| value.split(','))
            .map(|name| name.trim().to_ascii_lowercase())
            .filter(|name| !name.is_empty())
            .collect()
    }
}

/// Parses a `CONNECT` authority as `host:port`. A bracketed host must be a
/// strict IPv6 literal, and nothing a URL parser would treat as more than an
/// authority is accepted.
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
        // A bracketed authority has to be a literal IPv6 address.
        host.parse::<Ipv6Addr>().ok()?;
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

/// The `Host` header for the validated URL, so the origin never sees the one
/// the client supplied.
fn canonical_host(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    match url.port() {
        Some(port) => Some(format!("{host}:{port}")),
        None => Some(host),
    }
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

fn generate_proxy_secret() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| format!("Failed to generate proxy secret: {error}"))?;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    fn lock_hooks() -> std::sync::MutexGuard<'static, ()> {
        crate::poppy::TEST_ADDRESS_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// A server that records the raw request it received and answers once.
    async fn recording_server() -> (u16, Arc<std::sync::Mutex<String>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let captured = seen.clone();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 8192];
            let read = timeout(Duration::from_millis(400), stream.read(&mut buf))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(0);
            *captured.lock().unwrap() = String::from_utf8_lossy(&buf[..read]).to_string();
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await;
            let _ = stream.shutdown().await;
        });
        (port, seen)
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
        *crate::poppy::TEST_REBOUND_ADDRESS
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
            "GET http://127.0.0.1:{port}/hello?x=1 HTTP/1.1\r\nHost: spoofed.example\r\n{}\r\n",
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
            seen.to_ascii_lowercase()
                .contains(&format!("host: 127.0.0.1:{port}")),
            "the Host header comes from the validated URL: {seen}"
        );
        assert!(
            !seen.to_ascii_lowercase().contains("spoofed.example"),
            "{seen}"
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
    async fn a_post_join_proxy_still_pins_addresses() {
        let _hooks = lock_hooks();
        let guard = test_guard();
        let proxy = join_proxy(false, guard.clone()).await;
        proxy.switch_to_post_join(false).await;
        let (target_port, accepted) = counting_server().await;
        let head = format!(
            "CONNECT 127.0.0.1:{target_port} HTTP/1.1\r\n{}\r\n",
            authorization(&proxy)
        );
        let response = exchange(proxy.port(), &head).await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(
            guard.blocked().is_none(),
            "a post-join refusal has no join to fail"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 0, "no socket was opened");
    }

    #[tokio::test]
    async fn a_post_join_proxy_still_requires_the_secret() {
        let _hooks = lock_hooks();
        let guard = test_guard();
        let proxy = join_proxy(true, guard).await;
        proxy.switch_to_post_join(true).await;
        let (target_port, accepted) = counting_server().await;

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

    #[tokio::test]
    async fn stopping_the_proxy_closes_an_open_tunnel() {
        let _hooks = lock_hooks();
        let mut proxy = join_proxy(true, test_guard()).await;
        let (target_port, _accepted) = counting_server().await;
        let mut stream = TcpStream::connect(("127.0.0.1", proxy.port()))
            .await
            .unwrap();
        let head = format!(
            "CONNECT 127.0.0.1:{target_port} HTTP/1.1\r\n{}\r\n",
            authorization(&proxy)
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        let established = read_response(&mut stream).await;
        assert!(established.starts_with("HTTP/1.1 200"), "{established}");

        proxy.stop();

        let mut buf = [0u8; 64];
        let closed = timeout(Duration::from_secs(2), stream.read(&mut buf)).await;
        assert!(
            matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
            "the tunnel is closed at once: {closed:?}"
        );
    }

    #[tokio::test]
    async fn a_duplicate_authorization_header_is_refused() {
        let proxy = join_proxy(false, test_guard()).await;
        let head = format!(
            "CONNECT example.com:443 HTTP/1.1\r\n{}{}\r\n",
            authorization(&proxy),
            authorization(&proxy)
        );
        let response = exchange(proxy.port(), &head).await;
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    }

    #[tokio::test]
    async fn conflicting_framing_is_refused() {
        let _hooks = lock_hooks();
        let proxy = join_proxy(true, test_guard()).await;
        let auth = authorization(&proxy);
        for (name, extra) in [
            (
                "conflicting content lengths",
                "Content-Length: 5\r\nContent-Length: 6\r\n",
            ),
            (
                "length and coding",
                "Content-Length: 5\r\nTransfer-Encoding: chunked\r\n",
            ),
            ("invalid length", "Content-Length: 5x\r\n"),
            ("split coding", "Transfer-Encoding: gzip\r\n"),
            ("upgrade", "Upgrade: websocket\r\n"),
        ] {
            let head = format!(
                "POST http://127.0.0.1:9/x HTTP/1.1\r\nHost: 127.0.0.1:9\r\n{extra}{auth}\r\nHELLO"
            );
            let response = exchange(proxy.port(), &head).await;
            assert!(
                response.starts_with("HTTP/1.1 400"),
                "{name} was accepted: {response}"
            );
        }
    }

    #[tokio::test]
    async fn trailing_request_bytes_never_reach_the_origin() {
        let _hooks = lock_hooks();
        let proxy = join_proxy(true, test_guard()).await;
        let (port, seen) = recording_server().await;
        let head = format!(
            "POST http://127.0.0.1:{port}/upload HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 5\r\n{}\r\nHELLOGET /smuggled HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n",
            authorization(&proxy)
        );
        let response = exchange(proxy.port(), &head).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let seen = seen.lock().unwrap().clone();
        assert!(seen.contains("HELLO"), "{seen}");
        assert!(
            !seen.contains("/smuggled"),
            "a trailing request reached the origin: {seen}"
        );
    }

    #[test]
    fn request_lines_are_parsed_strictly() {
        let parse = |line: &str| Request::parse(format!("{line}\r\nHost: a\r\n\r\n").as_bytes());
        assert!(parse("GET http://a.b/ HTTP/1.1").is_ok());
        assert!(parse("GET http://a.b/ HTTP/1.0").is_ok());
        for rejected in [
            "GET  http://a.b/ HTTP/1.1",
            "GET http://a.b/",
            "GET http://a.b/ HTTP/1.1 extra",
            "GET http://a.b/ HTTP/2",
            "GET http://a.b/ http/1.1",
        ] {
            assert!(parse(rejected).is_err(), "{rejected}");
        }
        assert!(Request::parse(b"GET http://a.b/ HTTP/1.1\r\n folded: x\r\n\r\n").is_err());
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
            // A bracketed host has to be a literal IPv6 address.
            "[example.com]:443",
            "[::1]",
            "[::1]:0",
        ] {
            assert_eq!(parse_authority(rejected), None, "{rejected}");
        }
        assert_eq!(
            path_and_query(&Url::parse("http://a.b/c?d=1").unwrap()),
            "/c?d=1"
        );
        assert_eq!(path_and_query(&Url::parse("http://a.b").unwrap()), "/");
        assert_eq!(
            canonical_host(&Url::parse("http://[::1]:8080/a").unwrap()).as_deref(),
            Some("[::1]:8080")
        );
        assert_eq!(
            canonical_host(&Url::parse("http://[::1]/a").unwrap()).as_deref(),
            Some("[::1]")
        );
        assert_eq!(
            canonical_host(&Url::parse("http://example.com:8080/a").unwrap()).as_deref(),
            Some("example.com:8080")
        );
    }
}
