//! The direct-HTTP tier: the saved request sent with the session's cookies.

use std::sync::{Arc, Mutex};

use chrono::Utc;

use super::jar::CookieJar;
use super::net::{client_proxies, refusal_in, Reach, ReachResolver};
use super::*;

/// How long a request, or the lookup of a proxy's address, may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// The most hops a read follows, as browsers and reqwest do.
const MAX_REDIRECTS: usize = 10;

/// A session route (`network route`) that matches the request answers it on
/// the HTTP tier too, so mocks apply to the whole session.
pub struct RoutedResponse {
    pub abort: bool,
    pub status: u16,
    pub body: String,
}

/// Tier 1: send the request directly, with cookies from the live session.
pub async fn run_http(
    clients: &HttpClients,
    req: &PreparedRequest,
    cookie_header: Option<&str>,
    routed: Option<RoutedResponse>,
    deadline: Instant,
) -> TierResult {
    let started = Instant::now();
    if let Some(r) = routed {
        let outcome = if r.abort {
            Err(Failure::new(
                false,
                None,
                "request aborted by a session route".to_string(),
            ))
        } else {
            Ok((r.status, r.body))
        };
        return tier_result_of(req, Tier::Http, started, outcome, false);
    }
    let method = match reqwest::Method::from_bytes(req.method.as_bytes()) {
        Ok(m) => m,
        Err(_) => {
            return tier_result(
                req,
                Tier::Http,
                started,
                Err(Failure::new(
                    true,
                    None,
                    format!("unsupported method {}", req.method),
                )),
            )
        }
    };
    // Reads follow their redirects here, hop by hop, so each hop reads and
    // writes cookies: a scoped `Set-Cookie` on a 302 applies to the next hop.
    let follow = !(req.write || is_write(&req.method, req.body.as_deref()));
    let mut url = req.url.clone();
    let mut method = method;
    let mut body = req.body.clone();
    let mut headers = req.headers.clone();
    // The browser answered for the first request's origin only; a hop to
    // another scheme or port gets this run's own cookies alone.
    let origin = url::Url::parse(&url).ok().map(|url| url.origin());
    let mut retry_after = None;
    let mut hops = 0;
    let outcome: Result<(u16, String), Failure> = loop {
        // The request gets no more than the run has left.
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Err(Failure::unavailable("the run's time is up".to_string()));
        }
        let parsed = url::Url::parse(&url).ok();
        // The browser's cookies and this run's own answers share one view; the
        // jar wins for a name it holds, so a session the site rotates mid-run
        // sticks.
        let browser = parsed
            .as_ref()
            .and_then(|hop| browser_header_for_hop(hop, origin.as_ref(), cookie_header));
        let cookie = match parsed.as_ref() {
            Some(hop) => clients.cookie_header_for(hop, browser),
            None => browser.map(String::from),
        };
        let mut builder = clients
            .for_request(req)
            .request(method.clone(), &url)
            .timeout(left.min(REQUEST_TIMEOUT));
        for (k, v) in &headers {
            builder = builder.header(k, v);
        }
        if let Some(cookie) = cookie.filter(|c| !c.is_empty()) {
            builder = builder.header("cookie", cookie);
        }
        // Browsers send Origin on every write; sites check it against CSRF.
        let has_origin = headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("origin"));
        if is_write(&req.method, req.body.as_deref()) && !has_origin {
            if let Some(origin) = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
                .and_then(|(_, v)| url::Url::parse(v).ok())
                .map(|u| u.origin().ascii_serialization())
            {
                builder = builder.header("origin", origin);
            }
        }
        if let Some(body) = &body {
            builder = builder.body(body.clone());
        }
        let resp = match builder.send().await {
            Ok(resp) => resp,
            Err(e) => {
                break match refusal_in(&e) {
                    // The resolver refused the destination before any connection.
                    Some(reason) => Err(Failure::refused(reason)),
                    // A write that left the machine may have been applied.
                    None if req.write && !e.is_connect() => Err(Failure::unknown_outcome(format!(
                        "the write was sent but no response came back: {}",
                        e
                    ))),
                    None => Err(Failure::transport(format!("request failed: {}", e))),
                };
            }
        };
        let status = resp.status().as_u16();
        retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        // Every answer, a 3xx or a 4xx included, may set cookies for the rest
        // of the run, and the next hop reads them.
        let answer_url = resp.url().clone();
        let set_cookies: Vec<String> = resp
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(String::from)
            .collect();
        if !set_cookies.is_empty() {
            let now = Utc::now();
            let mut jar = clients.jar();
            for value in &set_cookies {
                jar.absorb_set_cookie(&answer_url, value, &clients.policy, now);
            }
        }
        if follow && resp.status().is_redirection() {
            let next = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|to| answer_url.join(to).ok());
            if let Some(next) = next
                .filter(|_| hops < MAX_REDIRECTS)
                .filter(|next| clients.admits(next))
            {
                hops += 1;
                // Strip request credentials and host-bound headers before any
                // hop that leaves the original origin (scheme, host, or port),
                // matching reqwest's built-in redirect policy.
                if origin.as_ref() != Some(&next.origin()) {
                    strip_cross_origin_headers(&mut headers);
                }
                // 303, and a 301 or 302 answered to a POST, become a GET.
                if status == 303 || (matches!(status, 301 | 302) && method == reqwest::Method::POST)
                {
                    method = reqwest::Method::GET;
                    body = None;
                    headers.retain(|(name, _)| {
                        !matches!(
                            name.to_ascii_lowercase().as_str(),
                            "content-length" | "content-type" | "content-encoding"
                        )
                    });
                }
                url = next.to_string();
                continue;
            }
        }
        if resp.status().is_redirection() {
            let to = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            break Err(Failure {
                status: Some(status),
                reason: format!("HTTP {}: the redirect to {} was not followed", status, to),
                drift: false,
                shape_changed: false,
                stop: None,
                transport: false,
                skipped: false,
            });
        }
        break resp.text().await.map(|t| (status, t)).map_err(|e| {
            // A body cut short by the run's clock says nothing about the site.
            let late = e.is_timeout() || Instant::now() >= deadline;
            if late && req.write {
                Failure::unknown_outcome(format!("the write's answer did not arrive: {}", e))
            } else if late {
                Failure::transport(format!("the answer did not arrive in time: {}", e))
            } else if req.write {
                // The site answered the write, so it may have applied it.
                Failure::unknown_outcome(format!("the write's answer could not be read: {}", e))
            } else {
                Failure::transport(format!("could not read body: {}", e))
            }
        });
    };
    with_retry_after(tier_result(req, Tier::Http, started, outcome), retry_after)
}

/// The clients of a run: reads follow same-site redirects hop by hop, writes
/// never follow any.
pub struct HttpClients {
    reads: reqwest::Client,
    writes: reqwest::Client,
    /// The cookies this run's answers set. Run-local and in memory only.
    jar: Mutex<CookieJar>,
    /// The hosts this run may reach; no cookie goes outside them.
    policy: HostPolicy,
    /// A session's own domain filter, checked on every redirect hop.
    filter: Option<crate::native::network::DomainFilter>,
}

impl HttpClients {
    fn for_request(&self, req: &PreparedRequest) -> &reqwest::Client {
        if req.write || is_write(&req.method, req.body.as_deref()) {
            &self.writes
        } else {
            &self.reads
        }
    }

    /// Whether a redirect hop may be followed: the flow's hosts and the
    /// session's domain filter both have to allow it.
    fn admits(&self, url: &url::Url) -> bool {
        self.policy.check(url.as_str()).is_ok()
            && self
                .filter
                .as_ref()
                .is_none_or(|filter| filter.check_url(url.as_str()).is_ok())
    }

    fn jar(&self) -> std::sync::MutexGuard<'_, CookieJar> {
        self.jar.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cookie_header_for(&self, url: &url::Url, browser: Option<&str>) -> Option<String> {
        self.jar()
            .merge_with_browser_header(browser, url, &self.policy, Utc::now())
    }
}

pub async fn http_client(
    filter: Option<crate::native::network::DomainFilter>,
    flow: &Flow,
) -> Result<HttpClients, String> {
    let env = |k: &str| std::env::var(k).ok();
    let (proxies, names) = client_proxies(env, reqwest::NoProxy::from_env())?;
    let mut resolver = ReachResolver::system(Reach::of_flow(flow));
    resolver.trusted = names.trusted;
    resolver.stand_ins = names.stand_ins;
    resolver.no_recorded_reach = flow.reach.is_none();
    http_client_with(filter, flow, Arc::new(resolver), proxies)
}

/// `http_client` with the resolver and proxies given. The environment's
/// proxies are read by `http_client` only, so a test's client has none
/// unless it passes them.
pub(crate) fn http_client_with<R: reqwest::dns::Resolve + 'static>(
    filter: Option<crate::native::network::DomainFilter>,
    flow: &Flow,
    resolver: Arc<R>,
    proxies: Vec<reqwest::Proxy>,
) -> Result<HttpClients, String> {
    let build = |policy| {
        let mut builder = reqwest::Client::builder().no_proxy();
        for p in &proxies {
            builder = builder.proxy(p.clone());
        }
        builder
            .redirect(policy)
            .dns_resolver(resolver.clone())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("Failed to build HTTP client: {}", e))
    };
    Ok(HttpClients {
        // Both clients hand every 3xx back, so the loop above can read each
        // hop's cookies and send the next hop only what it may receive.
        reads: build(reqwest::redirect::Policy::none())?,
        // The 3xx comes back as the answer, so a write that was sent is
        // not sent again by a 307 or 308.
        writes: build(reqwest::redirect::Policy::none())?,
        jar: Mutex::new(CookieJar::default()),
        policy: HostPolicy::of(flow),
        filter,
    })
}

/// Drops credentials and origin-bound headers before a redirect hop to a
/// different origin (scheme, host, or port).
fn strip_cross_origin_headers(headers: &mut Vec<(String, String)>) {
    headers.retain(|(name, _)| !is_sensitive_redirect_header(name));
}

fn is_sensitive_redirect_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "www-authenticate"
            | "x-api-key"
            | "host"
    ) || matches!(classify_header(&lower), HeaderClass::Credential)
}

/// The browser's cookie header answers a hop only on the origin it was read
/// for: a redirect that changes scheme or port gets the run's own cookies
/// alone, so an `https` header never follows a hop down to `http`.
fn browser_header_for_hop<'a>(
    hop: &url::Url,
    origin: Option<&url::Origin>,
    browser_cookie_header: Option<&'a str>,
) -> Option<&'a str> {
    if origin == Some(&hop.origin()) {
        browser_cookie_header
    } else {
        None
    }
}

pub fn cookie_header(cookies: &[crate::native::cookies::Cookie]) -> String {
    cookies
        .iter()
        .map(|c| format!("{}={}", c.name, c.value))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The HTTP tier over a browser session's cookies and routes.
pub async fn send(
    client: &HttpClients,
    browser: &mut dyn Browser,
    req: &PreparedRequest,
    deadline: Instant,
) -> TierResult {
    let started = Instant::now();
    let Ok((cookie, routed)) = tokio::time::timeout_at(deadline.into(), async {
        let cookie = browser.cookie_header(&req.url).await;
        let routed = browser.routed_response(&req.url).await;
        (cookie, routed)
    })
    .await
    else {
        return TierResult::fail(
            req,
            Tier::Http,
            started,
            Failure::unavailable("the run's time is up".to_string()),
        );
    };
    // A route mock answers for the page, not the session, so its answer says
    // nothing about whether a signed-in session was open.
    let routed_some = routed.is_some();
    let result = run_http(client, req, cookie.as_deref(), routed, deadline).await;
    if routed_some || !matches!(result.status, Some(401 | 403)) {
        return result;
    }
    require_session(
        result,
        browser.session_kind(),
        browser.launch_identity(),
        browser.launched_by_run(),
    )
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};
    use std::sync::mpsc::{channel, Receiver};
    use std::time::{Duration, Instant};

    use super::{browser_header_for_hop, http_client, run_http};

    use crate::native::flow::{flow_of, HostPolicy, PreparedRequest};

    /// A loopback answer that sets a session cookie.
    const WITH_COOKIE: &str = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nset-cookie: sid=s9; Path=/; HttpOnly\r\nconnection: close\r\ncontent-length: 11\r\n\r\n{\"ok\":true}";
    const PLAIN: &str = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: 11\r\n\r\n{\"ok\":true}";
    /// A write is answered with the redirect itself; writes never follow.
    const REDIRECT: &str = "HTTP/1.1 302 Found\r\nlocation: /api/next\r\nset-cookie: sid=s9; Path=/api\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";
    /// A read is redirected after the hop sets a path-scoped cookie.
    const REDIRECT_TO_API: &str = "HTTP/1.1 302 Found\r\nlocation: /api/me\r\nset-cookie: sid=hop; Path=/api\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";
    const REDIRECT_TO_OTHER: &str = "HTTP/1.1 302 Found\r\nlocation: /other\r\nset-cookie: sid=hop; Path=/api\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";

    fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    fn request(url: &str, method: &str, write: bool) -> PreparedRequest {
        PreparedRequest {
            id: "s1r1".to_string(),
            step: 1,
            method: method.to_string(),
            url: url.to_string(),
            headers: Vec::new(),
            body: None,
            expect: serde_json::from_value(serde_json::json!({
                "signature": crate::native::flow::signature(&serde_json::json!({ "ok": true })),
            }))
            .unwrap(),
            write,
            parts: None,
            repeated_headers: Vec::new(),
        }
    }

    /// A loopback server: one scripted answer per connection, with the request
    /// each connection delivered sent back on the channel, lowercased.
    fn serve(answers: &[&'static str]) -> (String, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let script: Vec<&'static str> = answers.to_vec();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for answer in script {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut head = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&chunk[..n]),
                    }
                    if head.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&head).to_ascii_lowercase());
                let _ = stream.write_all(answer.as_bytes());
                let _ = stream.shutdown(Shutdown::Write);
            }
        });
        (base, rx)
    }

    fn seen(requests: &Receiver<String>) -> String {
        requests.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    #[test]
    fn a_cookie_from_one_answer_is_sent_on_the_next_request() {
        let (base, requests) = serve(&[WITH_COOKIE, PLAIN]);
        let flow = flow_of(serde_json::json!({ "startUrl": format!("{}/", base) }));
        let client = block_on(http_client(None, &flow)).unwrap();
        let cart = request(&format!("{}/api/cart", base), "POST", true);
        let result = block_on(run_http(&client, &cart, None, None, deadline()));
        assert!(result.ok, "{:?}", result.reason);
        let order = request(&format!("{}/api/order", base), "POST", true);
        let result = block_on(run_http(&client, &order, None, None, deadline()));
        assert!(result.ok, "{:?}", result.reason);
        let cart = seen(&requests);
        let order = seen(&requests);
        assert!(!cart.contains("cookie:"), "{}", cart);
        assert!(order.contains("cookie: sid=s9"), "{}", order);
    }

    #[test]
    fn a_redirect_answer_sets_cookies_for_the_run() {
        let (base, requests) = serve(&[REDIRECT]);
        let flow = flow_of(serde_json::json!({ "startUrl": format!("{}/", base) }));
        let client = block_on(http_client(None, &flow)).unwrap();
        let login = request(&format!("{}/api/login", base), "POST", true);
        let result = block_on(run_http(&client, &login, None, None, deadline()));
        assert_eq!(result.status, Some(302), "{:?}", result.reason);
        let _ = seen(&requests);
        let policy = HostPolicy::of(&flow);
        let jar = client.jar();
        let scoped = url::Url::parse(&format!("{}/api/order", base)).unwrap();
        assert_eq!(
            jar.cookie_header(&scoped, &policy, chrono::Utc::now())
                .as_deref(),
            Some("sid=s9")
        );
        let elsewhere = url::Url::parse(&format!("{}/other", base)).unwrap();
        assert_eq!(
            jar.cookie_header(&elsewhere, &policy, chrono::Utc::now()),
            None
        );
    }

    #[test]
    fn a_redirect_hop_reads_and_sends_its_cookies() {
        let (base, requests) = serve(&[REDIRECT_TO_API, PLAIN]);
        let flow = flow_of(serde_json::json!({ "startUrl": format!("{}/", base) }));
        let client = block_on(http_client(None, &flow)).unwrap();
        let login = request(&format!("{}/login", base), "GET", false);
        let result = block_on(run_http(&client, &login, None, None, deadline()));
        assert!(result.ok, "{:?}", result.reason);
        let login = seen(&requests);
        let next = seen(&requests);
        assert!(!login.contains("cookie:"), "{}", login);
        assert!(next.contains("cookie: sid=hop"), "{}", next);
    }

    #[test]
    fn a_redirect_outside_the_cookie_path_sends_no_cookie() {
        let (base, requests) = serve(&[REDIRECT_TO_OTHER, PLAIN]);
        let flow = flow_of(serde_json::json!({ "startUrl": format!("{}/", base) }));
        let client = block_on(http_client(None, &flow)).unwrap();
        let login = request(&format!("{}/login", base), "GET", false);
        let result = block_on(run_http(&client, &login, None, None, deadline()));
        assert!(result.ok, "{:?}", result.reason);
        let _login = seen(&requests);
        let next = seen(&requests);
        assert!(!next.contains("cookie:"), "{}", next);
    }

    #[test]
    fn a_browser_header_is_reused_only_on_the_original_origin() {
        let initial = url::Url::parse("https://example.com/a").unwrap();
        let origin = initial.origin();
        let browser = Some("sid=real");
        let same = url::Url::parse("https://example.com/b").unwrap();
        assert_eq!(
            browser_header_for_hop(&same, Some(&origin), browser),
            browser
        );
        for hop in [
            "http://example.com/b",
            "https://example.com:8443/b",
            "https://api.example.com/b",
        ] {
            let hop = url::Url::parse(hop).unwrap();
            assert_eq!(
                browser_header_for_hop(&hop, Some(&origin), browser),
                None,
                "{}",
                hop
            );
        }
    }

    #[test]
    fn a_cross_origin_redirect_drops_explicit_credentials() {
        let (target_base, target_requests) = serve(&[PLAIN]);
        let redirect_to_other_port: &'static str = Box::leak(
            format!(
                "HTTP/1.1 302 Found\r\nlocation: {}/dest\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                target_base
            )
            .into_boxed_str(),
        );
        let (origin_base, origin_requests) = serve(&[redirect_to_other_port]);
        let flow = flow_of(serde_json::json!({ "startUrl": format!("{}/", origin_base) }));
        let client = block_on(http_client(None, &flow)).unwrap();
        let mut req = request(&format!("{}/start", origin_base), "GET", false);
        req.headers = vec![
            ("Authorization".to_string(), "Bearer top-secret".to_string()),
            (
                "Proxy-Authorization".to_string(),
                "Basic secret".to_string(),
            ),
            ("Cookie".to_string(), "manual=secret".to_string()),
            ("X-Api-Key".to_string(), "key-123".to_string()),
            ("X-CSRF-Token".to_string(), "csrf-123".to_string()),
            ("Accept".to_string(), "application/json".to_string()),
        ];
        let result = block_on(run_http(&client, &req, None, None, deadline()));
        assert!(result.ok, "{:?}", result.reason);
        let first = seen(&origin_requests);
        let second = seen(&target_requests);
        assert!(
            first.contains("authorization: bearer top-secret"),
            "{}",
            first
        );
        assert!(second.contains("accept: application/json"), "{}", second);
        for forbidden in [
            "authorization:",
            "proxy-authorization:",
            "cookie:",
            "x-api-key:",
            "x-csrf-token:",
            "top-secret",
        ] {
            assert!(!second.contains(forbidden), "{forbidden} leaked:\n{second}");
        }
    }
}
