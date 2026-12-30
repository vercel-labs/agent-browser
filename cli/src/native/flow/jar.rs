//! The cookies one run collects from its own HTTP answers.
//!
//! The jar lives in memory for one run: it is never saved with a flow, and
//! never written back to an attached browser, so a run cannot change a user's
//! profile or their other tabs.

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use url::{Host, Url};

use super::HostPolicy;

/// Cookies a run keeps at most, and the bytes one `Set-Cookie` may carry.
const MAX_COOKIES: usize = 256;
const MAX_COOKIE_BYTES: usize = 4096;
/// Ten years, the cap for a `Max-Age` that asks for longer.
const MAX_AGE_CAP_SECS: i64 = 315_360_000;

#[derive(Clone, Debug)]
struct Cookie {
    name: String,
    value: String,
    /// Lowercase, with no leading or trailing dot.
    domain: String,
    /// The response host set the cookie without a `Domain` attribute.
    host_only: bool,
    path: String,
    secure: bool,
    /// The answer that set it came from an https, or loopback, origin.
    from_secure_origin: bool,
    /// `None` lives as long as the run's jar.
    expires: Option<DateTime<Utc>>,
}

impl Cookie {
    fn matches_host(&self, host: &str) -> bool {
        matches_domain(self.host_only, &self.domain, host)
    }
}

/// A cookie an answer deleted, keyed the way the cookie would be, so a browser
/// cookie of that name cannot bring it back for the rest of the run.
#[derive(Clone, Debug)]
struct Tombstone {
    name: String,
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
    /// The answer that deleted it came from an https, or loopback, origin.
    from_secure_origin: bool,
}

/// The cookies set by the answers this run has read so far, and the ones those
/// answers deleted.
#[derive(Default)]
pub struct CookieJar {
    cookies: Vec<Cookie>,
    deletions: Vec<Tombstone>,
}

impl CookieJar {
    /// Read one `Set-Cookie` value from a response to `response_url`. A value
    /// the policy does not allow, or that names no usable cookie, is ignored.
    pub fn absorb_set_cookie(
        &mut self,
        response_url: &Url,
        header_value: &str,
        policy: &HostPolicy,
        now: DateTime<Utc>,
    ) {
        if !policy.allows_url(response_url.as_str()) || header_value.len() > MAX_COOKIE_BYTES {
            return;
        }
        if has_ctl(header_value) {
            return;
        }
        let Some(host) = request_host(response_url) else {
            return;
        };
        let mut parts = header_value.split(';');
        let Some((name, value)) = parts.next().and_then(|pair| pair.split_once('=')) else {
            return;
        };
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() || has_ctl(name) || has_ctl(value) {
            return;
        }
        let mut domain_attr = None;
        let mut path_attr = None;
        let mut max_age = None;
        let mut expires_attr = None;
        let mut secure = false;
        for attr in parts {
            let (key, val) = match attr.split_once('=') {
                Some((key, val)) => (key.trim().to_ascii_lowercase(), Some(val.trim())),
                None => (attr.trim().to_ascii_lowercase(), None),
            };
            match (key.as_str(), val) {
                ("secure", _) => secure = true,
                // Browsers treat an empty `Domain=` as if it were absent.
                ("domain", Some(val)) => domain_attr = Some(val.to_string()),
                ("path", Some(val)) => path_attr = Some(val.to_string()),
                ("max-age", Some(val)) => max_age = val.parse::<i64>().ok(),
                ("expires", Some(val)) => expires_attr = parse_cookie_date(val),
                _ => {}
            }
        }
        let ip_host = matches!(response_url.host(), Some(Host::Ipv4(_) | Host::Ipv6(_)));
        let (domain, host_only) = match domain_attr {
            // RFC 6265 5.3: only a cookie without `Domain=` is host-only.
            None => (host.clone(), true),
            Some(raw) => {
                let domain = raw
                    .trim_start_matches('.')
                    .trim_end_matches('.')
                    .to_ascii_lowercase();
                if domain.is_empty() {
                    (host.clone(), true)
                } else if !domain_matches(&host, &domain) {
                    return;
                } else if ip_host {
                    // An IP literal never takes a domain.
                    if domain != host {
                        return;
                    }
                    (host.clone(), true)
                } else {
                    // A public suffix or an unknown name is only a cookie
                    // domain when it names the response host itself.
                    if psl::domain_str(&domain).is_none() && domain != host {
                        return;
                    }
                    if domain != host && !policy.allows_host(&domain) {
                        return;
                    }
                    (domain, false)
                }
            }
        };
        let explicit_path = path_attr.as_deref();
        let path = path_attr
            .as_ref()
            .filter(|path| path.starts_with('/'))
            .cloned()
            .unwrap_or_else(|| default_path(response_url.path()));
        let secure_origin = is_secure_origin(response_url);
        // RFC 6265bis cookie name prefixes.
        if has_prefix(name, "__Secure-") && !(secure && secure_origin) {
            return;
        }
        if has_prefix(name, "__Host-")
            && !(secure && secure_origin && host_only && explicit_path == Some("/"))
        {
            return;
        }
        // A non-secure answer can neither set a Secure cookie nor overwrite or
        // delete one already in the jar.
        let overwrites_secure = self
            .cookies
            .iter()
            .any(|c| c.secure && c.name == name && c.domain == domain && c.path == path);
        if !secure_origin && (secure || overwrites_secure) {
            return;
        }
        // RFC 6265 5.3: Max-Age wins over Expires.
        let expires = match max_age {
            Some(secs) => {
                Some(now + Duration::seconds(secs.clamp(-MAX_AGE_CAP_SECS, MAX_AGE_CAP_SECS)))
            }
            None => expires_attr,
        };
        if expires.is_some_and(|at| at <= now) {
            self.remove(name, &domain, &path);
            self.bury(Tombstone {
                name: name.to_string(),
                domain,
                host_only,
                path,
                secure,
                from_secure_origin: secure_origin,
            });
            return;
        }
        self.store(
            Cookie {
                name: name.to_string(),
                value: value.to_string(),
                domain,
                host_only,
                path,
                secure,
                from_secure_origin: secure_origin,
                expires,
            },
            now,
        );
    }

    /// The `Cookie` header for a request, or `None` when nothing matches.
    pub fn cookie_header(
        &self,
        request_url: &Url,
        policy: &HostPolicy,
        now: DateTime<Utc>,
    ) -> Option<String> {
        if !policy.allows_url(request_url.as_str()) {
            return None;
        }
        let matching = self.matching_cookies(request_url, now);
        if matching.is_empty() {
            return None;
        }
        Some(join_pairs(&matching))
    }

    /// The browser's cookies, with this run's own answers taking precedence by
    /// name, so a session the site rotated mid-run sticks, and with the cookies
    /// this run deleted left out. On an https request, only a cookie an https
    /// answer set may stand in for, or hide, the browser's own.
    pub fn merge_with_browser_header(
        &self,
        browser_cookie_header: Option<&str>,
        request_url: &Url,
        policy: &HostPolicy,
        now: DateTime<Utc>,
    ) -> Option<String> {
        if !policy.allows_url(request_url.as_str()) {
            return None;
        }
        let host = request_host(request_url)?;
        let path = request_path(request_url);
        let secure_ok = is_secure_origin(request_url);
        let https = request_url.scheme() == "https";
        let matching = self.matching_cookies(request_url, now);
        let mut names: Vec<String> = Vec::new();
        let mut pairs: Vec<String> = Vec::new();
        // A cookie an http answer set is still sent on https, but only when
        // the browser offers nothing for the name.
        let mut deferred: Vec<&Cookie> = Vec::new();
        for cookie in matching {
            if https && !cookie.from_secure_origin {
                deferred.push(cookie);
                continue;
            }
            names.push(cookie.name.clone());
            pairs.push(format!("{}={}", cookie.name, cookie.value));
        }
        // Only a cookie the run's own answers set displaces a browser cookie
        // of the same name. Same-name browser cookies on other paths are
        // distinct cookies and go out as they came in.
        let jar_names = names.len();
        for pair in browser_cookie_header.unwrap_or("").split(';') {
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            let (name, value) = (name.trim(), value.trim());
            let buried = self.deletions.iter().any(|grave| {
                (!https || grave.from_secure_origin)
                    && grave.name == name
                    && matches_domain(grave.host_only, &grave.domain, &host)
                    && path_matches(&path, &grave.path)
                    && (!grave.secure || secure_ok)
            });
            if buried
                || name.is_empty()
                || has_ctl(name)
                || has_ctl(value)
                || names[..jar_names].iter().any(|n| n == name)
            {
                continue;
            }
            names.push(name.to_string());
            pairs.push(format!("{}={}", name, value));
        }
        for cookie in deferred {
            if names.iter().any(|name| name == &cookie.name) {
                continue;
            }
            names.push(cookie.name.clone());
            pairs.push(format!("{}={}", cookie.name, cookie.value));
        }
        (!pairs.is_empty()).then(|| pairs.join("; "))
    }

    /// The cookies a request carries, longest path first (RFC 6265 5.4).
    fn matching_cookies(&self, request_url: &Url, now: DateTime<Utc>) -> Vec<&Cookie> {
        let Some(host) = request_host(request_url) else {
            return Vec::new();
        };
        let path = request_path(request_url);
        let secure_ok = is_secure_origin(request_url);
        let mut matching: Vec<&Cookie> = self
            .cookies
            .iter()
            .filter(|c| c.expires.is_none_or(|at| at > now))
            .filter(|c| c.matches_host(&host))
            .filter(|c| path_matches(&path, &c.path))
            .filter(|c| !c.secure || secure_ok)
            .collect();
        matching.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
        matching
    }

    fn store(&mut self, cookie: Cookie, now: DateTime<Utc>) {
        self.purge_expired(now);
        // A live cookie lifts the deletion of the same name, domain, and path.
        self.deletions.retain(|grave| {
            !(grave.name == cookie.name
                && grave.domain == cookie.domain
                && grave.path == cookie.path)
        });
        let existing = self
            .cookies
            .iter_mut()
            .find(|c| c.name == cookie.name && c.domain == cookie.domain && c.path == cookie.path);
        if let Some(existing) = existing {
            *existing = cookie;
            return;
        }
        if self.cookies.len() >= MAX_COOKIES {
            let evict = self
                .cookies
                .iter()
                .enumerate()
                .min_by_key(|(_, c)| (c.expires.is_none(), c.expires))
                .map_or(0, |(index, _)| index);
            self.cookies.remove(evict);
        }
        self.cookies.push(cookie);
    }

    fn remove(&mut self, name: &str, domain: &str, path: &str) {
        self.cookies
            .retain(|c| !(c.name == name && c.domain == domain && c.path == path));
    }

    /// Remember a deletion, keeping the tombstones within the jar's cap.
    fn bury(&mut self, grave: Tombstone) {
        self.deletions.retain(|old| {
            !(old.name == grave.name
                && old.domain == grave.domain
                && old.path == grave.path
                && old.host_only == grave.host_only)
        });
        if self.deletions.len() >= MAX_COOKIES {
            self.deletions.remove(0);
        }
        self.deletions.push(grave);
    }

    fn purge_expired(&mut self, now: DateTime<Utc>) {
        self.cookies.retain(|c| c.expires.is_none_or(|at| at > now));
    }
}

fn join_pairs(cookies: &[&Cookie]) -> String {
    cookies
        .iter()
        .map(|c| format!("{}={}", c.name, c.value))
        .collect::<Vec<_>>()
        .join("; ")
}

fn request_host(url: &Url) -> Option<String> {
    url.host_str()
        .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
}

fn request_path(url: &Url) -> String {
    match url.path() {
        "" => "/".to_string(),
        path => path.to_string(),
    }
}

fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{}", domain))
}

fn matches_domain(host_only: bool, domain: &str, host: &str) -> bool {
    if host_only {
        host == domain
    } else {
        domain_matches(host, domain)
    }
}

fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    if !request_path.starts_with(cookie_path) {
        return false;
    }
    cookie_path.ends_with('/') || request_path.as_bytes().get(cookie_path.len()) == Some(&b'/')
}

/// Loopback is `localhost` itself, `127.0.0.1`, or `::1`, never a name that
/// merely ends in `localhost`.
fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// HTTPS, or a loopback address the browser treats as trustworthy.
fn is_secure_origin(url: &Url) -> bool {
    url.scheme() == "https" || is_loopback(url)
}

/// RFC 6265 5.1.4: the request path up to its rightmost `/`.
fn default_path(uri_path: &str) -> String {
    if !uri_path.starts_with('/') {
        return "/".to_string();
    }
    match uri_path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(end) => uri_path[..end].to_string(),
    }
}

fn has_ctl(s: &str) -> bool {
    s.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
}

/// RFC 6265bis name prefixes match without regard to ASCII case.
fn has_prefix(name: &str, prefix: &str) -> bool {
    name.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// RFC 6265 5.1.1: a two-digit year 00..=69 means 2000..=2069, and 70..=99
/// means 1970..=1999.
fn cookie_year(year: u32) -> i32 {
    match year {
        0..=69 => 2000 + year as i32,
        _ => 1900 + year as i32,
    }
}

fn month_number(month: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let month = month.to_ascii_lowercase();
    let index = MONTHS.iter().position(|name| *name == month)?;
    Some(index as u32 + 1)
}

fn parse_cookie_date(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    // `Wed, 01-Jan-30 00:00:00 GMT` and `Wed, 01 Jan 69 00:00:00 GMT`.
    // Only use chrono's RFC 2822 fast path for four-digit years: chrono maps
    // two-digit years 50..=99 to 19xx, whereas RFC 6265 §5.1.1 maps 00..=69 to
    // 2000..=2069 and 70..=99 to 1970..=1999.
    let rest = value.split_once(", ").map_or(value, |(_, rest)| rest);
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    let (day, month, year, time) = match tokens.as_slice() {
        [date, time, _zone] => {
            let mut parts = date.split('-');
            (parts.next()?, parts.next()?, parts.next()?, *time)
        }
        [day, month, year, time, _zone] => (*day, *month, *year, *time),
        _ => {
            return DateTime::parse_from_rfc2822(value)
                .ok()
                .map(|date| date.with_timezone(&Utc));
        }
    };
    if year.len() == 4 {
        if let Ok(date) = DateTime::parse_from_rfc2822(value) {
            return Some(date.with_timezone(&Utc));
        }
    }
    let year = match year.len() {
        2 => cookie_year(year.parse().ok()?),
        4 => year.parse().ok()?,
        _ => return None,
    };
    let date = NaiveDate::from_ymd_opt(year, month_number(month)?, day.parse().ok()?)?;
    let time = NaiveTime::parse_from_str(time, "%H:%M:%S").ok()?;
    Some(date.and_time(time).and_utc())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-10T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn url(value: &str) -> Url {
        Url::parse(value).unwrap()
    }

    fn header(jar: &CookieJar, at: &str, policy: &HostPolicy) -> Option<String> {
        jar.cookie_header(&url(at), policy, now())
    }

    #[test]
    fn a_host_only_cookie_is_sent_to_its_own_host_only() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/login"),
            "sid=1; Path=/",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://app.example.com/cart", &policy).as_deref(),
            Some("sid=1")
        );
        assert_eq!(
            header(&jar, "https://sub.app.example.com/cart", &policy),
            None
        );
    }

    #[test]
    fn a_domain_cookie_is_sent_to_the_domain_and_its_subdomains() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=1; Domain=.example.com; Path=/",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://example.com/x", &policy).as_deref(),
            Some("sid=1")
        );
        assert_eq!(
            header(&jar, "https://sub.example.com/x", &policy).as_deref(),
            Some("sid=1")
        );
    }

    #[test]
    fn a_public_suffix_is_never_a_cookie_domain() {
        let policy = HostPolicy::from_start("https://foo.co.uk/");
        let mut jar = CookieJar::default();
        for value in ["sid=1; Domain=co.uk; Path=/", "sid=1; Domain=uk; Path=/"] {
            jar.absorb_set_cookie(&url("https://foo.co.uk/"), value, &policy, now());
        }
        assert!(jar.cookies.is_empty());
        assert_eq!(header(&jar, "https://foo.co.uk/x", &policy), None);
    }

    #[test]
    fn a_domain_off_the_response_host_is_dropped() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=1; Domain=evil.test; Path=/",
            &policy,
            now(),
        );
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=1; Domain=other.example.com; Path=/",
            &policy,
            now(),
        );
        assert!(jar.cookies.is_empty());
        assert_eq!(header(&jar, "https://app.example.com/x", &policy), None);
        assert_eq!(header(&jar, "https://other.example.com/x", &policy), None);
    }

    #[test]
    fn a_set_cookie_outside_the_policy_is_ignored() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(&url("https://evil.test/"), "sid=1; Path=/", &policy, now());
        assert!(jar.cookies.is_empty());
        assert_eq!(
            header(&jar, "https://evil.test/x", &policy),
            None,
            "cookies are never offered outside the policy"
        );
    }

    #[test]
    fn a_path_scopes_the_cookie() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=1; Path=/api",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://app.example.com/api", &policy).as_deref(),
            Some("sid=1")
        );
        assert_eq!(
            header(&jar, "https://app.example.com/api/order", &policy).as_deref(),
            Some("sid=1")
        );
        assert_eq!(header(&jar, "https://app.example.com/apiv2", &policy), None);
        assert_eq!(header(&jar, "https://app.example.com/", &policy), None);
    }

    #[test]
    fn the_longest_path_comes_first() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "site=1; Path=/",
            &policy,
            now(),
        );
        jar.absorb_set_cookie(
            &url("https://app.example.com/api/login"),
            "api=2; Path=/api",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://app.example.com/api/order", &policy).as_deref(),
            Some("api=2; site=1")
        );
    }

    #[test]
    fn a_missing_path_defaults_from_the_response_path() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/api/login?x=1"),
            "sid=1",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://app.example.com/api/order", &policy).as_deref(),
            Some("sid=1")
        );
        assert_eq!(header(&jar, "https://app.example.com/other", &policy), None);
    }

    #[test]
    fn max_age_zero_and_negative_delete_the_cookie() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        for gone in ["0", "-5"] {
            let mut jar = CookieJar::default();
            jar.absorb_set_cookie(
                &url("https://app.example.com/"),
                "sid=1; Path=/",
                &policy,
                now(),
            );
            jar.absorb_set_cookie(
                &url("https://app.example.com/"),
                &format!("sid=gone; Max-Age={}; Path=/", gone),
                &policy,
                now(),
            );
            assert!(jar.cookies.is_empty(), "Max-Age={}", gone);
            assert_eq!(header(&jar, "https://app.example.com/x", &policy), None);
        }
    }

    #[test]
    fn max_age_takes_precedence_over_expires() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=1; Max-Age=-1; Expires=Fri, 01 Jan 2100 00:00:00 GMT; Path=/",
            &policy,
            now(),
        );
        assert!(jar.cookies.is_empty(), "Max-Age=-1 deletes the cookie");
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=2; Max-Age=3600; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://app.example.com/x", &policy).as_deref(),
            Some("sid=2")
        );
    }

    #[test]
    fn a_past_expires_deletes_the_cookie() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=1; Path=/",
            &policy,
            now(),
        );
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=gone; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/",
            &policy,
            now(),
        );
        assert!(jar.cookies.is_empty());
    }

    #[test]
    fn a_secure_cookie_skips_plain_http_but_not_loopback() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=1; Secure; Path=/",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://app.example.com/x", &policy).as_deref(),
            Some("sid=1")
        );
        assert_eq!(header(&jar, "http://app.example.com/x", &policy), None);

        let loopback = HostPolicy::from_start("http://127.0.0.1:8080/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("http://127.0.0.1:8080/"),
            "sid=1; Secure; Path=/",
            &loopback,
            now(),
        );
        assert_eq!(
            header(&jar, "http://127.0.0.1:8080/x", &loopback).as_deref(),
            Some("sid=1")
        );
    }

    #[test]
    fn the_jar_wins_over_the_browser_for_the_same_name() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=run; Path=/",
            &policy,
            now(),
        );
        let merged = jar.merge_with_browser_header(
            Some("sid=browser; sid=other; other=keep"),
            &url("https://app.example.com/x"),
            &policy,
            now(),
        );
        assert_eq!(merged.as_deref(), Some("sid=run; other=keep"));
    }

    #[test]
    fn browser_cookies_pass_through_with_an_empty_jar() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let jar = CookieJar::default();
        let merged = jar.merge_with_browser_header(
            Some("a=1; b=2"),
            &url("https://app.example.com/x"),
            &policy,
            now(),
        );
        assert_eq!(merged.as_deref(), Some("a=1; b=2"));
        assert_eq!(
            jar.merge_with_browser_header(Some("a=1"), &url("https://evil.test/x"), &policy, now()),
            None,
            "no cookie goes outside the policy"
        );
    }

    #[test]
    fn same_name_browser_cookies_are_kept_with_an_empty_jar() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let jar = CookieJar::default();
        let merged = jar.merge_with_browser_header(
            Some("sid=a; sid=b"),
            &url("https://app.example.com/x"),
            &policy,
            now(),
        );
        // Cookies of one name but different paths are distinct, so the header
        // goes out as the browser sent it.
        assert_eq!(merged.as_deref(), Some("sid=a; sid=b"));
    }

    #[test]
    fn control_characters_are_dropped() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=1\r\nx-evil: 1; Path=/",
            &policy,
            now(),
        );
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "si\nd=1; Path=/",
            &policy,
            now(),
        );
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "=1; Path=/",
            &policy,
            now(),
        );
        assert!(jar.cookies.is_empty());
    }

    #[test]
    fn an_explicit_domain_of_the_response_host_is_not_host_only() {
        let policy = HostPolicy::from_start("https://example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://example.com/"),
            "sid=1; Domain=example.com; Path=/",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://api.example.com/x", &policy).as_deref(),
            Some("sid=1")
        );
    }

    #[test]
    fn an_empty_domain_is_host_only() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=1; Domain=; Path=/",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://app.example.com/x", &policy).as_deref(),
            Some("sid=1")
        );
        assert_eq!(header(&jar, "https://sub.app.example.com/x", &policy), None);
    }

    #[test]
    fn a_deletion_hides_the_browsers_cookie() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=; Max-Age=0; Path=/",
            &policy,
            now(),
        );
        let merged = jar.merge_with_browser_header(
            Some("sid=old; theme=dark"),
            &url("https://app.example.com/x"),
            &policy,
            now(),
        );
        assert_eq!(merged.as_deref(), Some("theme=dark"));
    }

    #[test]
    fn a_live_cookie_lifts_its_deletion() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=; Max-Age=0; Path=/",
            &policy,
            now(),
        );
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=new; Path=/",
            &policy,
            now(),
        );
        let merged = jar.merge_with_browser_header(
            Some("sid=old"),
            &url("https://app.example.com/x"),
            &policy,
            now(),
        );
        assert_eq!(merged.as_deref(), Some("sid=new"));
    }

    #[test]
    fn a_non_secure_answer_cannot_touch_a_secure_cookie() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=1; Secure; Path=/",
            &policy,
            now(),
        );
        for value in ["sid=2; Path=/", "sid=gone; Max-Age=0; Path=/"] {
            jar.absorb_set_cookie(&url("http://app.example.com/"), value, &policy, now());
        }
        assert_eq!(
            header(&jar, "https://app.example.com/x", &policy).as_deref(),
            Some("sid=1")
        );
    }

    #[test]
    fn a_secure_cookie_is_never_set_over_plain_http() {
        let policy = HostPolicy::from_start("http://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("http://app.example.com/"),
            "sid=1; Secure; Path=/",
            &policy,
            now(),
        );
        assert!(jar.cookies.is_empty());
    }

    #[test]
    fn a_secure_prefix_needs_https_and_the_secure_attribute() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        for (origin, value) in [
            ("https://app.example.com/", "__Secure-id=1; Path=/"),
            ("http://app.example.com/", "__Secure-id=1; Secure; Path=/"),
        ] {
            jar.absorb_set_cookie(&url(origin), value, &policy, now());
        }
        assert!(jar.cookies.is_empty());
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "__Secure-id=1; Secure; Path=/",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://app.example.com/x", &policy).as_deref(),
            Some("__Secure-id=1")
        );
    }

    #[test]
    fn a_host_prefix_needs_https_secure_and_no_domain() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        for value in [
            "__Host-id=1; Path=/",
            "__Host-id=1; Secure; Path=/api",
            "__Host-id=1; Secure; Domain=app.example.com; Path=/",
        ] {
            jar.absorb_set_cookie(&url("https://app.example.com/"), value, &policy, now());
        }
        assert!(jar.cookies.is_empty());
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "__Host-id=1; Secure; Path=/",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://app.example.com/x", &policy).as_deref(),
            Some("__Host-id=1")
        );
    }

    #[test]
    fn a_two_digit_expires_year_means_the_2000s() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=1; Expires=Wed, 01-Jan-30 00:00:00 GMT; Path=/",
            &policy,
            now(),
        );
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "yr69=2; Expires=Wed, 01 Jan 69 00:00:00 GMT; Path=/",
            &policy,
            now(),
        );
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "yr50=3; Expires=Wed, 01 Jan 50 00:00:00 GMT; Path=/",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://app.example.com/x", &policy).as_deref(),
            Some("sid=1; yr69=2; yr50=3")
        );
        // A two-digit year past the cut-over stays in the 1900s.
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "sid=2; Expires=Wed, 01-Jan-99 00:00:00 GMT; Path=/",
            &policy,
            now(),
        );
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "yr69=x; Expires=Thu, 01 Jan 70 00:00:00 GMT; Path=/",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://app.example.com/x", &policy).as_deref(),
            Some("yr50=3")
        );
    }

    #[test]
    fn the_jar_stays_within_its_caps() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        for i in 0..(MAX_COOKIES + 1) {
            jar.absorb_set_cookie(
                &url("https://app.example.com/"),
                &format!("c{}=1; Path=/", i),
                &policy,
                now(),
            );
        }
        assert_eq!(jar.cookies.len(), MAX_COOKIES);
        for i in 0..(MAX_COOKIES + 1) {
            jar.absorb_set_cookie(
                &url("https://app.example.com/"),
                &format!("gone{}=x; Max-Age=0; Path=/", i),
                &policy,
                now(),
            );
        }
        assert_eq!(jar.deletions.len(), MAX_COOKIES);
    }

    #[test]
    fn an_insecure_answer_cannot_shadow_the_browsers_cookie() {
        let policy = HostPolicy::from_start("https://example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("http://example.com/"),
            "sid=evil; Path=/",
            &policy,
            now(),
        );
        let merged = jar.merge_with_browser_header(
            Some("sid=real"),
            &url("https://example.com/x"),
            &policy,
            now(),
        );
        assert_eq!(merged.as_deref(), Some("sid=real"));
        // The run's own cookie still goes out on https when the browser has
        // nothing for the name.
        assert_eq!(
            jar.cookie_header(&url("https://example.com/x"), &policy, now())
                .as_deref(),
            Some("sid=evil")
        );
        assert_eq!(
            jar.merge_with_browser_header(None, &url("https://example.com/x"), &policy, now())
                .as_deref(),
            Some("sid=evil")
        );
    }

    #[test]
    fn an_insecure_deletion_cannot_hide_the_browsers_cookie() {
        let policy = HostPolicy::from_start("https://example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("http://example.com/"),
            "sid=; Max-Age=0; Path=/",
            &policy,
            now(),
        );
        let merged = jar.merge_with_browser_header(
            Some("sid=real"),
            &url("https://example.com/x"),
            &policy,
            now(),
        );
        assert_eq!(merged.as_deref(), Some("sid=real"));
        // A deletion an https answer made still hides it.
        let mut secure = CookieJar::default();
        secure.absorb_set_cookie(
            &url("https://example.com/"),
            "sid=; Max-Age=0; Path=/",
            &policy,
            now(),
        );
        assert_eq!(
            secure.merge_with_browser_header(
                Some("sid=real"),
                &url("https://example.com/x"),
                &policy,
                now()
            ),
            None
        );
    }

    #[test]
    fn a_host_prefix_matches_without_regard_to_case() {
        let policy = HostPolicy::from_start("https://app.example.com/");
        let mut jar = CookieJar::default();
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "__HOST-id=1; Secure; Path=/api",
            &policy,
            now(),
        );
        assert!(jar.cookies.is_empty());
        jar.absorb_set_cookie(
            &url("https://app.example.com/"),
            "__HOST-id=1; Secure; Path=/",
            &policy,
            now(),
        );
        assert_eq!(
            header(&jar, "https://app.example.com/x", &policy).as_deref(),
            Some("__HOST-id=1")
        );
    }
}
