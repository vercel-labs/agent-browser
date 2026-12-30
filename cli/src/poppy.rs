//! `poppy join` (experimental): reading a Company's `poppy.json`.
//!
//! The daemon (`native::poppy`) runs discovery after policy and domain checks,
//! then the browser steps and the authorizer, so the one-time code never
//! reaches the CLI process.

use std::net::{IpAddr, SocketAddr};

use futures_util::StreamExt;
use reqwest::{redirect::Policy, Client};
use serde_json::Value;
use url::Url;

use crate::native::flow::net::{is_link_local_or_metadata, is_non_public};
use crate::tls::TrustOptions;

const WELL_KNOWN: &str = "/.well-known/poppy.json";
/// Discovery documents are small, so a larger body is refused instead of read.
const BODY_LIMIT: usize = 2 * 1024 * 1024;

/// A failed join with a machine-readable code.
#[derive(Debug, PartialEq, Eq)]
pub struct JoinError {
    pub code: &'static str,
    pub message: String,
}

fn discovery_failed(message: impl Into<String>) -> JoinError {
    JoinError {
        code: "discovery_failed",
        message: message.into(),
    }
}

/// Where a Company publishes `poppy.json`, before any request is made.
#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    pub origin: String,
    pub host: String,
    /// The one URL discovery requests.
    pub well_known: String,
}

/// What discovery learned about a Company.
#[derive(Debug, PartialEq, Eq)]
pub struct Discovery {
    pub origin: String,
    pub endpoint: String,
    /// Whether discovery started on this machine, which admits plain HTTP to
    /// loopback hosts and non-public addresses for local testing.
    pub local: bool,
}

/// `host` plus `:port` when the port is explicit and not the scheme default.
fn host_with_port(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    Some(match url.port() {
        Some(port) => format!("{}:{}", host, port),
        None => host,
    })
}

#[cfg(test)]
pub(crate) static TEST_PUBLIC_ADDRESS: std::sync::Mutex<Option<IpAddr>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) static TEST_REBOUND: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// An address that only counts as public while it is not the rebound one, so a
/// test can model a name whose public address now points into loopback without
/// marking every other loopback address as public.
#[cfg(test)]
pub(crate) static TEST_REBOUND_ADDRESS: std::sync::Mutex<Option<IpAddr>> =
    std::sync::Mutex::new(None);

/// Serializes the tests that read or write the address test hooks above, since
/// they are process-wide.
#[cfg(test)]
pub(crate) static TEST_ADDRESS_HOOKS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
fn public_for_test(ip: IpAddr) -> bool {
    *TEST_PUBLIC_ADDRESS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        == Some(ip)
        || *TEST_REBOUND_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            == Some(ip)
}

#[cfg(not(test))]
fn public_for_test(_ip: IpAddr) -> bool {
    false
}

/// Whether a test marked this address as public but then rebound it, which the
/// egress check must treat as non-public again.
#[cfg(test)]
fn is_rebound_for_test(ip: IpAddr) -> bool {
    TEST_REBOUND.load(std::sync::atomic::Ordering::SeqCst)
        || *TEST_REBOUND_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            == Some(ip)
}

#[cfg(not(test))]
fn is_rebound_for_test(_ip: IpAddr) -> bool {
    false
}

fn non_public(ip: IpAddr) -> bool {
    is_non_public(ip) && !public_for_test(ip)
}

fn redacted(url: &Url) -> String {
    match host_with_port(url) {
        Some(host) => format!("{}://{}", url.scheme(), host),
        None => format!("a {} URL", url.scheme()),
    }
}

/// The scheme and host of `raw`, never its path or query, so a URL the page
/// carried the one-time code in is safe to report.
pub fn redacted_url(raw: &str) -> String {
    Url::parse(raw)
        .map(|url| redacted(&url))
        .unwrap_or_else(|_| "a URL".to_string())
}

fn host_ip(url: &Url) -> Option<IpAddr> {
    match url.host()? {
        url::Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
        url::Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
        url::Host::Domain(_) => None,
    }
}

/// Whether `host` is a loopback name or address, so a local join may use plain
/// HTTP to it: `localhost`, any `*.localhost` name, or an address in
/// `127.0.0.0/8` or `::1`. An IPv6 bracket pair and a trailing dot are
/// stripped first.
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let lower = host.to_ascii_lowercase();
    if lower.ends_with(".localhost") {
        return true;
    }
    lower
        .parse::<IpAddr>()
        .is_ok_and(|ip: IpAddr| ip.is_loopback())
}

/// HTTPS, or plain HTTP to a loopback host when the join started on this
/// machine, for local testing.
fn check_scheme(url: &Url, local: bool) -> Result<(), JoinError> {
    let loopback = url.host_str().is_some_and(is_loopback_host);
    let test_public = host_ip(url).is_some_and(public_for_test);
    match url.scheme() {
        "https" => Ok(()),
        "http" if (loopback && local) || test_public => Ok(()),
        _ => Err(discovery_failed(format!(
            "{} is not an HTTPS URL",
            redacted(url)
        ))),
    }
}

/// Whether discovery began at a target on this machine, whose hops are not
/// third-party requests.
fn started_locally(start: &Url) -> bool {
    match start.host() {
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost" || name.ends_with(".localhost")
        }
        Some(url::Host::Ipv4(ip)) => non_public(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => non_public(IpAddr::V6(ip)),
        None => false,
    }
}

/// A hop reaches public addresses only, unless discovery started locally, and
/// never a link-local or cloud metadata address.
fn admitted(ip: IpAddr, local: bool) -> bool {
    !is_link_local_or_metadata(ip) && (local || !non_public(ip))
}

fn check_address(host: &str, ip: IpAddr, local: bool) -> Result<(), JoinError> {
    if admitted(ip, local) {
        return Ok(());
    }
    let ip = ip.to_canonical();
    Err(discovery_failed(if is_link_local_or_metadata(ip) {
        format!(
            "{} resolves to the link-local or cloud metadata address {}",
            host, ip
        )
    } else {
        format!("{} resolves to the non-public address {}", host, ip)
    }))
}

/// Resolves `host` once, within `deadline`.
async fn resolve(
    host: &str,
    port: u16,
    deadline: tokio::time::Instant,
) -> Result<Vec<SocketAddr>, JoinError> {
    let lookup = tokio::time::timeout_at(deadline, tokio::net::lookup_host((host, port)));
    let addrs: Vec<SocketAddr> = lookup
        .await
        .map_err(|_| discovery_failed(format!("Resolving {} timed out", host)))?
        .map_err(|e| discovery_failed(format!("Could not resolve {}: {}", host, e)))?
        .collect();
    if addrs.is_empty() {
        return Err(discovery_failed(format!(
            "{} did not resolve to any address",
            host
        )));
    }
    Ok(addrs)
}

/// A client for one hop, pinned to the addresses that were checked, so the
/// address that passed `check_address` is the address that is used.
async fn client_for(
    url: &Url,
    local: bool,
    trust: &TrustOptions,
    deadline: tokio::time::Instant,
) -> Result<Client, JoinError> {
    let host = url
        .host_str()
        .ok_or_else(|| discovery_failed(format!("{} has no host", url)))?;
    let mut builder = crate::tls::apply_to_reqwest(Client::builder(), trust)
        .map_err(discovery_failed)?
        .redirect(Policy::none());
    match url.host() {
        Some(url::Host::Ipv4(ip)) => check_address(host, IpAddr::V4(ip), local)?,
        Some(url::Host::Ipv6(ip)) => check_address(host, IpAddr::V6(ip), local)?,
        _ => {
            let port = url.port_or_known_default().unwrap_or(443);
            let addrs = resolve(host, port, deadline).await?;
            for addr in &addrs {
                check_address(host, addr.ip(), local)?;
            }
            builder = builder.resolve_to_addrs(host, &addrs);
        }
    }
    builder
        .build()
        .map_err(|e| discovery_failed(format!("Failed to create HTTP client: {}", e)))
}

fn parse_endpoint(endpoint: &str) -> Result<Url, JoinError> {
    Url::parse(endpoint)
        .map_err(|e| discovery_failed(format!("Invalid browser_session_endpoint: {}", e)))
}

/// The endpoint is a page this browser loads, so it reaches only the addresses
/// a discovery hop may: public ones unless the join started locally, and never
/// link-local or cloud metadata.
async fn check_endpoint(
    url: &Url,
    local: bool,
    deadline: tokio::time::Instant,
) -> Result<(), JoinError> {
    check_scheme(url, local)?;
    let host = url
        .host_str()
        .ok_or_else(|| discovery_failed(format!("{} has no host", redacted(url))))?;
    match url.host() {
        Some(url::Host::Ipv4(ip)) => check_address(host, IpAddr::V4(ip), local),
        Some(url::Host::Ipv6(ip)) => check_address(host, IpAddr::V6(ip), local),
        _ => {
            let port = url.port_or_known_default().unwrap_or(443);
            for addr in resolve(host, port, deadline).await? {
                check_address(host, addr.ip(), local)?;
            }
            Ok(())
        }
    }
}

/// Reads a `/.well-known/poppy.json` response for the Company at `host`.
fn interpret(host: &str, status: u16, body: &str, local: bool) -> Result<String, JoinError> {
    if status == 404 || status == 410 {
        return Err(JoinError {
            code: "not_supported",
            message: format!("{} does not publish poppy.json", host),
        });
    }
    if status != 200 {
        return Err(discovery_failed(format!(
            "poppy.json returned status {}",
            status
        )));
    }
    let doc: Value =
        serde_json::from_str(body).map_err(|_| discovery_failed("poppy.json is not valid JSON"))?;
    let version = doc
        .get("protocol_version")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let compatible = version.split_once('.').is_some_and(|(major, minor)| {
        major == "1" && !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit())
    });
    if !compatible {
        return Err(discovery_failed(format!(
            "Unsupported protocol_version '{}'",
            version
        )));
    }
    let domain = doc
        .pointer("/organization/domain")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !domain.eq_ignore_ascii_case(host) {
        return Err(discovery_failed(format!(
            "organization.domain '{}' does not match {}",
            domain, host
        )));
    }
    if doc.pointer("/web/disabled").and_then(Value::as_bool) == Some(true) {
        return Err(JoinError {
            code: "web_disabled",
            message: "The Company asks Personal Agents not to browse its website".to_string(),
        });
    }
    let endpoint = doc
        .pointer("/web/browser_session_endpoint")
        .and_then(Value::as_str)
        .ok_or_else(|| JoinError {
            code: "no_browser_session_endpoint",
            message: "The Company does not list web.browser_session_endpoint".to_string(),
        })?;
    let url = parse_endpoint(endpoint)?;
    // A join that started on a public host gets an HTTPS endpoint, so a remote
    // document cannot name a plain-HTTP service on this machine.
    check_scheme(&url, local)?;
    Ok(endpoint.to_string())
}

/// Resolves the discovery URL for `raw_url` without touching the network.
pub fn target(raw_url: &str) -> Result<Target, JoinError> {
    let url = crate::read::normalize_url(raw_url).map_err(discovery_failed)?;
    check_scheme(&url, started_locally(&url))?;
    let host =
        host_with_port(&url).ok_or_else(|| discovery_failed(format!("{} has no host", raw_url)))?;
    let origin = format!("{}://{}", url.scheme(), host);
    let well_known = format!("{}{}", origin, WELL_KNOWN);
    Ok(Target {
        origin,
        host,
        well_known,
    })
}

/// Redirect statuses that carry a `Location` to follow.
fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Fetches the Company's `poppy.json`, following redirects one hop at a time.
///
/// `check` runs on every URL, the endpoint the document names included, before
/// that URL is requested or resolved, so a refused host is never looked up. The
/// address checks then run before any connection. A hop fetches only the
/// well-known path with no query, so a file uploaded elsewhere on a host cannot
/// speak for it. The document's `organization.domain` must match the host that
/// finally serves it, and the endpoint it names is held to the same address
/// rules as a hop, so a remote document cannot aim the browser at a service on
/// this machine. Everything stops at `deadline`.
pub async fn fetch(
    target: Target,
    deadline: tokio::time::Instant,
    trust: &TrustOptions,
    check: impl Fn(&Url) -> Result<(), JoinError>,
) -> Result<Discovery, JoinError> {
    let mut url = Url::parse(&target.well_known)
        .map_err(|e| discovery_failed(format!("Invalid discovery URL: {}", e)))?;
    let local = started_locally(&url);
    let mut seen: Vec<Url> = Vec::new();
    let (response, host, origin) = loop {
        check_scheme(&url, local)?;
        // Only the well-known path speaks for a host; an upload elsewhere on it must not.
        if url.path() != WELL_KNOWN || url.query().is_some() {
            return Err(discovery_failed(format!(
                "Discovery would request {}, not {}",
                url, WELL_KNOWN
            )));
        }
        check(&url)?;
        if seen.contains(&url) {
            return Err(discovery_failed(format!("Redirect loop at {}", url)));
        }
        seen.push(url.clone());
        let client = client_for(&url, local, trust, deadline).await?;
        let request = client
            .get(url.clone())
            .header(reqwest::header::ACCEPT, "application/json")
            .send();
        let response = tokio::time::timeout_at(deadline, request)
            .await
            .map_err(|_| discovery_failed(format!("Request to {} timed out", url)))?
            .map_err(|e| discovery_failed(format!("Request to {} failed: {}", url, e)))?;
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok());
        if let (true, Some(location)) = (is_redirect(status), location) {
            url = url
                .join(location)
                .map_err(|e| discovery_failed(format!("Invalid redirect Location: {}", e)))?;
            continue;
        }
        let host =
            host_with_port(&url).ok_or_else(|| discovery_failed(format!("{} has no host", url)))?;
        let origin = format!("{}://{}", url.scheme(), host);
        break (response, host, origin);
    };
    let status = response.status().as_u16();
    if status == 404 || status == 410 {
        return Err(interpret(&host, status, "", local).unwrap_err());
    }
    let body = read_body(response, &url, deadline).await?;
    let endpoint = interpret(&host, status, &body, local)?;
    let endpoint_url = parse_endpoint(&endpoint)?;
    // The caller's guard runs before the address check resolves the name.
    check(&endpoint_url)?;
    check_endpoint(&endpoint_url, local, deadline).await?;
    Ok(Discovery {
        origin,
        endpoint,
        local,
    })
}

fn request_blocked(message: String) -> JoinError {
    JoinError {
        code: "request_blocked",
        message,
    }
}

/// Holds an HTTP request the browser makes during the join to the rules the
/// endpoint passed in discovery, before it is sent: HTTPS to public addresses
/// unless the join started locally, and never a link-local or cloud metadata
/// address. Schemes that make no HTTP request are not checked here.
pub async fn check_request(
    raw: &str,
    local: bool,
    deadline: tokio::time::Instant,
) -> Result<(), JoinError> {
    let url = Url::parse(raw).map_err(|e| {
        request_blocked(format!(
            "The join would request a URL that is not valid: {}",
            e
        ))
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Ok(());
    }
    let shown = redacted(&url);
    check_endpoint(&url, local, deadline)
        .await
        .map_err(|e| request_blocked(format!("The join would request {}: {}", shown, e.message)))
}

/// Holds a WebSocket URL the browser attempts during the join to the same
/// address rules as an HTTP request: WSS to public addresses unless the join
/// started locally, and never a link-local or cloud metadata address.
pub async fn check_websocket_request(
    raw: &str,
    local: bool,
    deadline: tokio::time::Instant,
) -> Result<(), JoinError> {
    let mut url = Url::parse(raw).map_err(|e| {
        request_blocked(format!(
            "The join would open a WebSocket to a URL that is not valid: {}",
            e
        ))
    })?;
    let shown = redacted(&url);
    let http_scheme = match url.scheme() {
        "ws" | "http" => "http",
        "wss" | "https" => "https",
        _ => {
            return Err(request_blocked(format!(
                "The join would open a WebSocket to {}",
                shown
            )))
        }
    };
    url.set_scheme(http_scheme)
        .map_err(|_| request_blocked(format!("The join would open a WebSocket to {}", shown)))?;
    check_endpoint(&url, local, deadline).await.map_err(|e| {
        request_blocked(format!(
            "The join would open a WebSocket to {}: {}",
            shown, e.message
        ))
    })
}

#[cfg(test)]
fn browser_address_trusted_for_test() -> bool {
    TEST_PUBLIC_ADDRESS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
        && !TEST_REBOUND.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(test))]
fn browser_address_trusted_for_test() -> bool {
    false
}

pub fn check_address_space(space: &str, local: bool) -> Result<(), JoinError> {
    if local || browser_address_trusted_for_test() {
        return Ok(());
    }
    match space {
        "Loopback" | "Local" | "Private" => Err(request_blocked(format!(
            "The browser connected to a non-public address ({}) during the join",
            space
        ))),
        _ => Ok(()),
    }
}

/// Refuses an address the join must not open a socket to. Link-local and cloud
/// metadata addresses are refused even for a local join, and a join that did
/// not start locally also refuses every non-public address.
fn check_egress_address(host: &str, ip: IpAddr, local: bool) -> Result<(), JoinError> {
    let ip = ip.to_canonical();
    if is_link_local_or_metadata(ip) {
        return Err(request_blocked(format!(
            "{} resolves to the link-local or cloud metadata address {}",
            host, ip
        )));
    }
    if !local && is_non_public(ip) && !(public_for_test(ip) && !is_rebound_for_test(ip)) {
        return Err(request_blocked(format!(
            "{} resolves to the non-public address {}",
            host, ip
        )));
    }
    Ok(())
}

/// Resolves `host` once and validates every address it reaches, returning the
/// exact addresses to connect to. The caller connects to these addresses, so
/// the check and the connection cannot disagree, and a rebound name is refused
/// before any socket is opened.
pub async fn resolve_and_validate_egress_host(
    host: &str,
    port: u16,
    local: bool,
    deadline: tokio::time::Instant,
) -> Result<Vec<SocketAddr>, JoinError> {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let addrs = match bare.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => resolve(bare, port, deadline).await?,
    };
    for addr in &addrs {
        check_egress_address(host, addr.ip(), local)?;
    }
    Ok(addrs)
}

/// Refuses a plain-HTTP egress URL unless the join may use it.
pub fn check_egress_scheme(url: &Url, local: bool) -> Result<(), JoinError> {
    check_scheme(url, local)
}

/// Refuses a connection whose address a public join must not reach. Returns the
/// address when it is link-local, cloud metadata, or non-public for a join that
/// did not start locally, and `None` when the address is allowed.
pub fn connected_address_refused(remote: &str, local: bool) -> Option<IpAddr> {
    if local || browser_address_trusted_for_test() {
        return None;
    }
    let ip = remote
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .ok()?
        .to_canonical();
    (is_link_local_or_metadata(ip) || non_public(ip)).then_some(ip)
}

/// Refuses a response the browser received from a link-local or cloud metadata
/// address. Other non-public addresses are not refused here, because a proxy
/// the browser uses can be on one.
pub fn check_connected_address(url: &str, remote: &str) -> Result<(), JoinError> {
    let Ok(ip) = remote
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    else {
        return Ok(());
    };
    if is_link_local_or_metadata(ip) {
        let shown = Url::parse(url)
            .map(|u| redacted(&u))
            .unwrap_or_else(|_| "a page".to_string());
        return Err(request_blocked(format!(
            "The browser connected to the link-local or cloud metadata address {} for {}",
            ip.to_canonical(),
            shown
        )));
    }
    Ok(())
}

/// Reads the document, refusing one larger than `BODY_LIMIT`.
async fn read_body(
    response: reqwest::Response,
    url: &Url,
    deadline: tokio::time::Instant,
) -> Result<String, JoinError> {
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let chunk = tokio::time::timeout_at(deadline, stream.next())
            .await
            .map_err(|_| discovery_failed(format!("Reading {} timed out", url)))?;
        let Some(chunk) = chunk else {
            break;
        };
        let chunk =
            chunk.map_err(|e| discovery_failed(format!("Could not read {}: {}", url, e)))?;
        if bytes.len() + chunk.len() > BODY_LIMIT {
            return Err(discovery_failed(format!(
                "{} is larger than {} bytes",
                url, BODY_LIMIT
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    fn doc(extra: Value) -> String {
        let mut doc = json!({
            "protocol_version": "1.0",
            "organization": { "domain": "example.com" },
            "web": { "browser_session_endpoint": "https://example.com/join" },
        });
        for (key, value) in extra.as_object().unwrap() {
            doc[key] = value.clone();
        }
        doc.to_string()
    }

    fn code(status: u16, body: &str) -> &'static str {
        interpret("example.com", status, body, false)
            .unwrap_err()
            .code
    }

    #[test]
    fn a_valid_document_yields_the_endpoint() {
        assert_eq!(
            interpret("example.com", 200, &doc(json!({})), false).unwrap(),
            "https://example.com/join"
        );
        let minor = doc(json!({ "protocol_version": "1.7" }));
        assert!(interpret("example.com", 200, &minor, false).is_ok());
    }

    #[test]
    fn missing_documents_are_not_supported() {
        assert_eq!(code(404, ""), "not_supported");
        assert_eq!(code(410, ""), "not_supported");
    }

    #[test]
    fn other_failures_are_discovery_failed() {
        assert_eq!(code(500, ""), "discovery_failed");
        assert_eq!(code(200, "not json"), "discovery_failed");
        for version in ["2.0", "1.invalid", "1", "1.", "1.+7"] {
            assert_eq!(
                code(200, &doc(json!({ "protocol_version": version }))),
                "discovery_failed",
                "{version}"
            );
        }
        assert_eq!(
            code(
                200,
                &doc(json!({ "organization": { "domain": "other.example" } }))
            ),
            "discovery_failed"
        );
        let plain = doc(json!({ "web": { "browser_session_endpoint": "http://example.com/j" } }));
        assert_eq!(code(200, &plain), "discovery_failed");
    }

    #[test]
    fn web_settings_are_reported() {
        assert_eq!(
            code(200, &doc(json!({ "web": { "disabled": true } }))),
            "web_disabled"
        );
        assert_eq!(
            code(200, &doc(json!({ "web": {} }))),
            "no_browser_session_endpoint"
        );
    }

    #[test]
    fn a_remote_document_cannot_name_an_endpoint_on_this_machine() {
        let loopback =
            doc(json!({ "web": { "browser_session_endpoint": "http://127.0.0.1:8080/" } }));
        assert_eq!(code(200, &loopback), "discovery_failed");

        let local = json!({
            "protocol_version": "1.0",
            "organization": { "domain": "127.0.0.1:8080" },
            "web": { "browser_session_endpoint": "http://127.0.0.1:8080/join" },
        })
        .to_string();
        assert!(interpret("127.0.0.1:8080", 200, &local, false).is_err());
        assert_eq!(
            interpret("127.0.0.1:8080", 200, &local, true).unwrap(),
            "http://127.0.0.1:8080/join"
        );
    }

    #[tokio::test]
    async fn a_remote_document_cannot_name_a_non_public_endpoint_address() {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        for endpoint in [
            "https://127.0.0.1:8080/",
            "https://[::1]/",
            "https://10.0.0.7/",
            "https://169.254.169.254/",
        ] {
            let url = parse_endpoint(endpoint).unwrap();
            let err = check_endpoint(&url, false, deadline).await.unwrap_err();
            assert_eq!(err.code, "discovery_failed", "{endpoint}");
        }
        let local = parse_endpoint("https://127.0.0.1:8080/").unwrap();
        assert!(check_endpoint(&local, true, deadline).await.is_ok());
    }

    /// A guard that refuses a host must refuse it before that host is looked
    /// up, so a document cannot turn a name into a DNS query.
    #[tokio::test]
    async fn the_endpoint_passes_the_caller_check_before_it_is_resolved() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await;
            let body = json!({
                "protocol_version": "1.0",
                "organization": { "domain": format!("127.0.0.1:{}", port) },
                "web": { "browser_session_endpoint": "https://unresolvable.invalid/join" },
            })
            .to_string();
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(body.as_bytes()).await;
        });

        let target = target(&format!("http://127.0.0.1:{}/", port)).unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let err = fetch(
            target,
            deadline,
            &TrustOptions::default(),
            |url| match url.host_str() {
                Some("unresolvable.invalid") => Err(JoinError {
                    code: "domain_not_allowed",
                    message: "not in the allowlist".to_string(),
                }),
                _ => Ok(()),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "domain_not_allowed", "{err:?}");
    }

    #[test]
    fn the_target_is_the_well_known_url_of_the_origin() {
        let target = target("http://127.0.0.1:3000/some/page").unwrap();
        assert_eq!(target.origin, "http://127.0.0.1:3000");
        assert_eq!(
            target.well_known,
            "http://127.0.0.1:3000/.well-known/poppy.json"
        );
        assert_eq!(target.host, "127.0.0.1:3000");
        assert!(super::target("http://example.com/").is_err());
    }

    #[tokio::test]
    async fn egress_checks_refuse_addresses_that_must_not_be_reached() {
        let _hooks = super::TEST_ADDRESS_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        // Loopback is not a public join's egress, and needs no socket to refuse.
        assert!(
            resolve_and_validate_egress_host("127.0.0.1", 443, false, deadline)
                .await
                .is_err()
        );
        assert!(
            resolve_and_validate_egress_host("127.0.0.1", 443, true, deadline)
                .await
                .is_ok()
        );
        // Link-local and metadata addresses are refused even for a local join.
        for host in ["169.254.169.254", "[169.254.169.254]"] {
            assert!(
                resolve_and_validate_egress_host(host, 80, true, deadline)
                    .await
                    .is_err(),
                "{host} is link-local"
            );
        }
        // An IPv6 literal is validated without a lookup.
        assert!(
            resolve_and_validate_egress_host("[::1]", 443, true, deadline)
                .await
                .is_ok()
        );
        assert!(
            check_egress_scheme(&Url::parse("http://127.0.0.1/").unwrap(), false).is_err(),
            "plain HTTP needs a local start"
        );
        assert!(check_egress_scheme(&Url::parse("https://example.com/").unwrap(), false).is_ok());
    }

    #[tokio::test]
    async fn a_rebound_test_address_never_passes_the_egress_check() {
        let _hooks = super::TEST_ADDRESS_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        *TEST_PUBLIC_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some("::1".parse().unwrap());
        let allowed = resolve_and_validate_egress_host("::1", 443, false, deadline).await;
        TEST_REBOUND.store(true, std::sync::atomic::Ordering::SeqCst);
        let rebound = resolve_and_validate_egress_host("::1", 443, false, deadline).await;
        TEST_REBOUND.store(false, std::sync::atomic::Ordering::SeqCst);
        *TEST_PUBLIC_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;

        assert!(
            allowed.is_ok(),
            "the test address is public until it is rebound"
        );
        assert!(rebound.is_err(), "a rebound address never reaches a socket");
    }

    /// A name whose public address rebounded into loopback passes the request
    /// precheck that only sees the URL, and is refused once the address is
    /// resolved for egress.
    #[tokio::test]
    async fn a_rebound_only_address_passes_the_precheck_and_fails_egress() {
        let _hooks = super::TEST_ADDRESS_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dl = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let public: IpAddr = "::1".parse().unwrap();
        *TEST_PUBLIC_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(public);
        *TEST_REBOUND_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(loopback);

        let precheck = check_request("http://127.0.0.1:9/x", false, dl).await;
        let egress = resolve_and_validate_egress_host("127.0.0.1", 9, false, dl).await;
        let public_precheck = check_request("http://[::1]:9/x", false, dl).await;
        let public_egress = resolve_and_validate_egress_host("::1", 9, false, dl).await;

        *TEST_REBOUND_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *TEST_PUBLIC_ADDRESS
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;

        assert!(precheck.is_ok(), "{precheck:?}");
        let err = egress.expect_err("a rebound address never reaches a socket");
        assert_eq!(err.code, "request_blocked");
        assert!(public_precheck.is_ok(), "{public_precheck:?}");
        assert!(public_egress.is_ok(), "{public_egress:?}");
    }

    #[test]
    fn a_public_join_refuses_a_non_public_connected_address() {
        let _hooks = super::TEST_ADDRESS_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(super::connected_address_refused("127.0.0.1", true).is_none());
        assert_eq!(
            super::connected_address_refused("127.0.0.1", false).map(|ip| ip.to_string()),
            Some("127.0.0.1".to_string())
        );
        assert!(super::connected_address_refused("[::1]", false).is_some());
        assert!(super::connected_address_refused("169.254.169.254", false).is_some());
        assert!(super::connected_address_refused("93.184.216.34", false).is_none());
        assert!(super::connected_address_refused("", false).is_none());
        assert!(super::connected_address_refused("not-an-address", false).is_none());
    }

    #[test]
    fn plain_http_is_only_for_a_local_join_on_a_loopback_host() {
        let _hooks = super::TEST_ADDRESS_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(check_scheme(&Url::parse("http://127.0.0.1:3000/").unwrap(), true).is_ok());
        assert!(check_scheme(&Url::parse("http://localhost/").unwrap(), true).is_ok());

        // Every loopback form a local start can use gets plain HTTP.
        for allowed in [
            "http://[::1]:8080/",
            "http://127.0.0.2:8080/",
            "http://app.localhost:8080/",
            "http://localhost.:8080/",
            "http://app.localhost.:8080/",
        ] {
            assert!(
                check_scheme(&Url::parse(allowed).unwrap(), true).is_ok(),
                "{allowed} is loopback"
            );
            assert!(
                check_scheme(&Url::parse(allowed).unwrap(), false).is_err(),
                "{allowed} needs a local start for plain HTTP"
            );
        }
        assert!(
            check_scheme(&Url::parse("http://evil-localhost.com/").unwrap(), true).is_err(),
            "a name that only looks like localhost is not loopback"
        );
        for loopback in [
            "localhost",
            "localhost.",
            "app.localhost",
            "app.localhost.",
            "[::1]",
            "::1",
            "[::1].",
            "127.0.0.2",
            "127.255.255.254",
        ] {
            assert!(is_loopback_host(loopback), "{loopback} is loopback");
        }
        for other in [
            "evil-localhost.com",
            "evil-localhost.com.",
            "localhost.example",
            "10.0.0.1",
            "93.184.216.34",
        ] {
            assert!(!is_loopback_host(other), "{other} is not loopback");
        }
        assert!(check_scheme(&Url::parse("http://example.com/").unwrap(), true).is_err());
        assert!(check_scheme(&Url::parse("https://example.com/").unwrap(), false).is_ok());
        // A join that started on a public host gets an HTTPS endpoint only.
        assert!(check_scheme(&Url::parse("http://127.0.0.1:8080/").unwrap(), false).is_err());
    }

    #[test]
    fn a_public_start_reaches_public_addresses_only() {
        assert!(super::started_locally(
            &Url::parse("http://127.0.0.1:3000/").unwrap()
        ));
        assert!(super::started_locally(
            &Url::parse("http://localhost:3000/").unwrap()
        ));
        assert!(super::started_locally(
            &Url::parse("https://[::1]/").unwrap()
        ));
        assert!(!super::started_locally(
            &Url::parse("https://example.com/").unwrap()
        ));

        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let private: IpAddr = "10.0.0.7".parse().unwrap();
        let public: IpAddr = "93.184.216.34".parse().unwrap();
        let metadata: IpAddr = "169.254.169.254".parse().unwrap();
        assert!(admitted(public, false));
        assert!(!admitted(loopback, false));
        assert!(!admitted(private, false));
        assert!(!admitted(metadata, false));
        assert!(admitted(loopback, true));
        assert!(admitted(private, true));
        // A link-local address is never reached, local target or not.
        assert!(!admitted(metadata, true));
    }

    #[test]
    fn a_refused_hop_says_which_address_it_reached() {
        let err = check_address("evil.example", "10.0.0.7".parse().unwrap(), false).unwrap_err();
        assert_eq!(err.code, "discovery_failed");
        assert!(
            err.message.contains("non-public address 10.0.0.7"),
            "{err:?}"
        );
        let err =
            check_address("evil.example", "169.254.169.254".parse().unwrap(), true).unwrap_err();
        assert!(err.message.contains("link-local"), "{err:?}");
    }

    #[tokio::test]
    async fn a_document_larger_than_the_limit_is_refused() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await;
            let body = format!("{{\"padding\":\"{}\"}}", "x".repeat(BODY_LIMIT));
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(body.as_bytes()).await;
        });

        let target = target(&format!("http://127.0.0.1:{}/", port)).unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let err = fetch(target, deadline, &TrustOptions::default(), |_| Ok(()))
            .await
            .unwrap_err();
        assert_eq!(err.code, "discovery_failed");
        assert!(err.message.contains("larger than"), "{err:?}");
    }

    #[tokio::test]
    async fn a_join_request_is_held_to_the_endpoint_rules() {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        for (url, local) in [
            ("http://127.0.0.1:8080/steal", false),
            ("http://93.184.216.34/", false),
            ("https://10.0.0.1/", false),
            ("https://169.254.169.254/latest/meta-data", false),
            ("https://169.254.169.254/latest/meta-data", true),
            ("http://192.168.1.10/", true),
            ("not a url", false),
        ] {
            let err = check_request(url, local, deadline).await.unwrap_err();
            assert_eq!(err.code, "request_blocked", "{url}");
            assert!(err.message.contains("The join would request"), "{url}");
        }
        for (url, local) in [
            ("https://93.184.216.34/join", false),
            ("http://127.0.0.1:8080/after", true),
            ("https://10.0.0.1/", true),
            ("data:text/html,hi", false),
            ("blob:https://example.com/1", false),
        ] {
            assert_eq!(check_request(url, local, deadline).await, Ok(()), "{url}");
        }
    }

    #[tokio::test]
    async fn a_join_websocket_is_held_to_the_endpoint_rules() {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        for (url, local) in [
            ("ws://127.0.0.1:9222/devtools", false),
            ("wss://127.0.0.1:8080/ws", false),
            ("wss://[::1]/ws", false),
            ("wss://10.0.0.1/internal", false),
            ("ws://169.254.169.254/latest/meta-data", false),
            ("ws://169.254.169.254/latest/meta-data", true),
            ("wss://[fe80::1]/ws", false),
            ("wss://[fe80::1]/ws", true),
            ("wss://[fd00:ec2::254]/ws", false),
            ("wss://100.100.100.200/ws", true),
            ("ws://93.184.216.34/ws", false),
            ("not a url", false),
        ] {
            let err = check_websocket_request(url, local, deadline)
                .await
                .unwrap_err();
            assert_eq!(err.code, "request_blocked", "{url}");
            assert!(
                err.message.contains("The join would open a WebSocket"),
                "{url}"
            );
        }
        for (url, local) in [
            ("wss://93.184.216.34/socket", false),
            ("ws://127.0.0.1:8080/socket", true),
            ("wss://10.0.0.1/socket", true),
        ] {
            assert_eq!(
                check_websocket_request(url, local, deadline).await,
                Ok(()),
                "{url}"
            );
        }
    }

    #[tokio::test]
    async fn a_refused_join_request_does_not_repeat_its_url() {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        for (url, local) in [
            (
                "http://127.0.0.1:8080/steal/bc_secret?c=bc_secret#bc_secret",
                false,
            ),
            ("https://169.254.169.254/bc_secret?c=bc_secret", true),
            ("bc_secret not a url", false),
        ] {
            let err = check_request(url, local, deadline).await.unwrap_err();
            assert_eq!(err.code, "request_blocked", "{url}");
            assert!(!err.message.contains("bc_secret"), "{url}: {err:?}");
        }
        let err = check_websocket_request(
            "ws://user:bc_secret@127.0.0.1:9222/bc_secret?c=bc_secret#bc_secret",
            false,
            deadline,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "request_blocked");
        assert!(!err.message.contains("bc_secret"), "{err:?}");
        let err = check_connected_address(
            "https://example.com/bc_secret?c=bc_secret",
            "169.254.169.254",
        )
        .unwrap_err();
        assert!(!err.message.contains("bc_secret"), "{err:?}");
    }

    #[test]
    fn a_direct_response_from_a_non_public_address_space_is_refused() {
        for space in ["Loopback", "Local", "Private"] {
            let err = check_address_space(space, false).unwrap_err();
            assert_eq!(err.code, "request_blocked", "{space}");
            assert_eq!(check_address_space(space, true), Ok(()), "{space}");
        }
        for space in ["Public", "Unknown", ""] {
            assert_eq!(check_address_space(space, false), Ok(()), "{space}");
        }
    }

    #[test]
    fn a_response_from_a_metadata_address_is_refused() {
        for remote in ["169.254.169.254", "[fe80::1]", "100.100.100.200"] {
            let err = check_connected_address("https://example.com/", remote).unwrap_err();
            assert_eq!(err.code, "request_blocked", "{remote}");
        }
        for remote in ["93.184.216.34", "127.0.0.1", "10.0.0.5", "[::1]", ""] {
            assert_eq!(
                check_connected_address("https://example.com/", remote),
                Ok(()),
                "{remote}"
            );
        }
    }
}
