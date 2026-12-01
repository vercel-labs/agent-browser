//! HTTP authentication challenges (Basic, Digest, NTLM) for `set credentials`.
//!
//! Scoped credentials are answered through `Fetch.authRequired` only when the
//! server challenges a request whose origin matches. Nothing here talks to the
//! browser; the pure helpers are shared by the Fetch handler, navigation error
//! reporting, and the command parser.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

/// Stable prefix of the error for a server challenge no credential answered.
pub const AUTH_REQUIRED_PREFIX: &str = "HTTP authentication required:";
/// Stable prefix of the error for credentials that the server refused.
pub const AUTH_REJECTED_PREFIX: &str = "HTTP authentication failed:";
/// Stable prefix of the error for a challenge the engine cannot answer.
pub const AUTH_UNSUPPORTED_PREFIX: &str = "HTTP authentication unsupported:";

/// Obscura's navigation error for a 401 document with an empty body.
pub const EMPTY_401_FAILURE: &str = "ERR_HTTP_RESPONSE_CODE_FAILURE: HTTP 401";

/// Chrome's net error for a server challenge that was cancelled or unanswered.
pub const INVALID_AUTH_CREDENTIALS: &str = "net::ERR_INVALID_AUTH_CREDENTIALS";
/// Chrome's net error for a client certificate request the browser cannot answer.
pub const SSL_CLIENT_AUTH_CERT_NEEDED: &str = "net::ERR_SSL_CLIENT_AUTH_CERT_NEEDED";
/// Chrome's net error for a proxy that asked for credentials and got none.
pub const PROXY_AUTH_REQUESTED: &str = "net::ERR_PROXY_AUTH_REQUESTED";

/// Requests the daemon answers with credentials before a second challenge
/// for the same request is treated as a refusal.
const ANSWERED_REQUEST_LIMIT: usize = 512;

/// A credential for server challenges. `origin: None` answers any origin.
/// The password is never printed, so this type does not implement `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpCredential {
    pub origin: Option<String>,
    pub username: String,
    pub password: String,
}

/// One scheme from a `WWW-Authenticate` header, with its realm when given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthChallenge {
    pub scheme: String,
    pub realm: Option<String>,
}

/// The last server challenge seen for one page session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerChallenge {
    /// Normalized origin of the challenged request, when it has one.
    pub origin: Option<String>,
    pub scheme: Option<String>,
    pub realm: Option<String>,
    pub url: String,
    /// The daemon sent credentials for this challenge.
    pub answered: bool,
    /// The daemon sent credentials and the server challenged the same request again.
    pub rejected: bool,
}

/// Shared record of server challenges, keyed by page session id.
#[derive(Clone, Default)]
pub struct ChallengeLog(Arc<Mutex<HashMap<String, ServerChallenge>>>);

impl ChallengeLog {
    pub fn record(&self, session_id: &str, challenge: ServerChallenge) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_string(), challenge);
    }

    pub fn clear(&self, session_id: &str) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    pub fn get(&self, session_id: &str) -> Option<ServerChallenge> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }
}

/// Normalizes a URL to `scheme://host[:port]` with default ports removed.
/// Only http and https are accepted.
pub fn normalize_origin(raw: &str) -> Result<String, String> {
    let parsed = url::Url::parse(raw.trim())
        .map_err(|error| format!("Invalid origin '{}': {}", raw, error))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "Origin must be an http or https URL, got '{}': {}",
                other, raw
            ));
        }
    }
    Ok(parsed.origin().ascii_serialization())
}

/// The origin of a URL, or `None` for URLs without a tuple origin (about:, data:).
pub fn origin_of_url(raw: &str) -> Option<String> {
    normalize_origin(raw).ok()
}

/// Picks the credential for a challenge origin. A scoped entry for that origin
/// wins over the any-origin entry.
pub fn select_credential<'a>(
    creds: &'a [HttpCredential],
    challenge_origin: Option<&str>,
) -> Option<&'a HttpCredential> {
    challenge_origin
        .and_then(|origin| {
            creds
                .iter()
                .find(|cred| cred.origin.as_deref() == Some(origin))
        })
        .or_else(|| creds.iter().find(|cred| cred.origin.is_none()))
}

/// Stores a credential, replacing any earlier entry for the same origin.
pub fn upsert_credential(creds: &mut Vec<HttpCredential>, credential: HttpCredential) {
    creds.retain(|existing| existing.origin != credential.origin);
    creds.push(credential);
}

/// Everything the daemon knows about HTTP credentials, shared by the Fetch
/// handler, the pattern builders and the `set credentials` command.
#[derive(Default)]
pub struct HttpAuthStore {
    pub credentials: Vec<HttpCredential>,
    /// Origins whose answer the browser may replay from its own HTTP auth cache:
    /// Basic answers on Chrome, any answer on Firefox.
    pub basic_answered: HashSet<String>,
    /// Origins cleared with `--clear` whose Basic answer Chrome may still cache.
    /// Their requests are continued with an empty `Authorization` header, which
    /// stops the cache from answering, and the server challenge is cancelled.
    pub cleared: HashSet<String>,
}

impl HttpAuthStore {
    /// Stores a credential. Setting credentials for an origin lifts its cleared
    /// mark: Chrome does not answer a challenge for a request that already carries
    /// an `Authorization` header, so the guard would block the new credential.
    ///
    /// Returns the origin when the browser may replay a cached answer there from
    /// a different or cleared credential. It does so while the server accepts
    /// it, and no protocol call clears that cache.
    pub fn set(&mut self, credential: HttpCredential) -> Option<String> {
        let mut stale = None;
        if let Some(origin) = credential.origin.as_deref() {
            let was_cleared = self.cleared.remove(origin);
            if was_cleared {
                // The browser still holds the cleared answer.
                self.basic_answered.insert(origin.to_string());
            }
            let changed = self
                .credentials
                .iter()
                .find(|cred| cred.origin.as_deref() == Some(origin))
                .is_some_and(|cred| cred != &credential);
            if was_cleared || (changed && self.basic_answered.contains(origin)) {
                stale = Some(origin.to_string());
            }
        }
        upsert_credential(&mut self.credentials, credential);
        stale
    }

    /// Records an answer the browser now caches for an origin.
    pub fn note_basic_answer(&mut self, origin: &str) {
        self.basic_answered.insert(origin.to_string());
    }

    /// The `Authorization` value to add to a request the page sent without one:
    /// an empty value for a guarded origin, and on an engine that cannot answer
    /// challenges (`preemptive_basic`) the Basic header of the credential scoped
    /// to exactly this origin. The any-origin credential is never sent this way.
    pub fn request_authorization(&self, url: &str, preemptive_basic: bool) -> Option<String> {
        let origin = origin_of_url(url)?;
        if self.cleared.contains(&origin) {
            return Some(String::new());
        }
        if !preemptive_basic {
            return None;
        }
        let credential = self
            .credentials
            .iter()
            .find(|cred| cred.origin.as_deref() == Some(origin.as_str()))?;
        let encoded = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            format!("{}:{}", credential.username, credential.password),
        );
        Some(format!("Basic {encoded}"))
    }

    /// Removes one origin's credential. The origin is marked cleared when Chrome
    /// may hold a cached Basic answer for it.
    /// Returns whether the browser may hold a cached Basic answer for it.
    pub fn clear_origin(&mut self, origin: &str) -> bool {
        self.credentials
            .retain(|cred| cred.origin.as_deref() != Some(origin));
        let cached = self.basic_answered.remove(origin);
        if cached {
            self.cleared.insert(origin.to_string());
        }
        cached
    }

    /// Removes every credential and marks each origin Chrome may have cached.
    /// Returns those origins, sorted.
    pub fn clear_all(&mut self) -> Vec<String> {
        self.credentials.clear();
        let mut cached: Vec<String> = self.basic_answered.drain().collect();
        cached.sort();
        self.cleared.extend(cached.iter().cloned());
        cached
    }

    /// Whether any HTTP credential needs the Fetch domain to answer or guard requests.
    pub fn needs_interception(&self) -> bool {
        !self.credentials.is_empty() || !self.cleared.is_empty()
    }
}

/// Splits a header value at commas that are outside quoted strings.
fn split_top_level(header: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (index, ch) in header.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == ',' {
            parts.push(&header[start..index]);
            start = index + 1;
        }
    }
    parts.push(&header[start..]);
    parts
}

fn unquote(value: &str) -> String {
    let inner = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(value);
    let mut out = String::with_capacity(inner.len());
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else {
            out.push(ch);
        }
    }
    out
}

/// Splits `Scheme rest` when the part starts a new challenge. A parameter such
/// as `realm="x"` or `qop = "auth"` returns `None`.
fn split_scheme(part: &str) -> Option<(&str, &str)> {
    let end = part
        .find(|ch: char| ch.is_ascii_whitespace() || ch == '=')
        .unwrap_or(part.len());
    let (token, after) = part.split_at(end);
    if token.is_empty() || after.trim_start().starts_with('=') {
        return None;
    }
    Some((token, after.trim_start()))
}

fn apply_param(challenge: &mut AuthChallenge, param: &str) {
    let Some((key, value)) = param.split_once('=') else {
        return;
    };
    if key.trim().eq_ignore_ascii_case("realm") && challenge.realm.is_none() {
        challenge.realm = Some(unquote(value.trim()));
    }
}

/// Parses every challenge in a `WWW-Authenticate` value. Handles several
/// challenges in one header, commas inside quoted realms, and token68 forms
/// such as `NTLM <base64>`.
pub fn parse_www_authenticate(header: &str) -> Vec<AuthChallenge> {
    let mut challenges: Vec<AuthChallenge> = Vec::new();
    for part in split_top_level(header) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((scheme, rest)) = split_scheme(part) {
            let mut challenge = AuthChallenge {
                scheme: scheme.to_string(),
                realm: None,
            };
            apply_param(&mut challenge, rest);
            challenges.push(challenge);
        } else if let Some(last) = challenges.last_mut() {
            apply_param(last, part);
        }
    }
    challenges
}

/// The challenge to describe in an error. Digest and NTLM are stronger than
/// Basic, so they win when a server offers several schemes.
pub fn preferred_challenge(challenges: &[AuthChallenge]) -> Option<&AuthChallenge> {
    const ORDER: [&str; 3] = ["digest", "ntlm", "basic"];
    ORDER
        .iter()
        .find_map(|wanted| {
            challenges
                .iter()
                .find(|challenge| challenge.scheme.eq_ignore_ascii_case(wanted))
        })
        .or_else(|| challenges.first())
}

/// Requests already answered with credentials. A second challenge for the same
/// request means the credentials were refused, so it is cancelled.
#[derive(Default)]
pub struct AnsweredRequests {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

impl AnsweredRequests {
    pub fn contains(&self, request_id: &str) -> bool {
        self.ids.contains(request_id)
    }

    pub fn insert(&mut self, request_id: &str) {
        if !self.ids.insert(request_id.to_string()) {
            return;
        }
        self.order.push_back(request_id.to_string());
        while self.order.len() > ANSWERED_REQUEST_LIMIT {
            if let Some(old) = self.order.pop_front() {
                self.ids.remove(&old);
            }
        }
    }
}

/// The scheme as people write it. Chrome reports it in lower case.
pub fn scheme_name(scheme: &str) -> String {
    match scheme.to_ascii_lowercase().as_str() {
        "basic" => "Basic".to_string(),
        "digest" => "Digest".to_string(),
        "ntlm" => "NTLM".to_string(),
        "negotiate" => "Negotiate".to_string(),
        _ => scheme.to_string(),
    }
}

fn scheme_phrase(challenge: Option<&AuthChallenge>) -> String {
    match challenge {
        Some(challenge) => match challenge.realm.as_deref() {
            Some(realm) => format!(
                "{} credentials (realm \"{}\")",
                scheme_name(&challenge.scheme),
                realm
            ),
            None => format!("{} credentials", scheme_name(&challenge.scheme)),
        },
        None => "credentials".to_string(),
    }
}

/// The fix as a command. The password goes on stdin so it stays out of argv
/// and shell history. The argv form is also accepted.
fn set_credentials_command(origin: &str) -> String {
    format!(
        "printf '%s' \"$PASSWORD\" | agent-browser set credentials --origin {} --password-stdin <username>",
        origin
    )
}

fn refused_detail(challenge: Option<&AuthChallenge>) -> String {
    match challenge {
        Some(challenge) => match challenge.realm.as_deref() {
            Some(realm) => format!(
                "the credentials for realm \"{}\" ({})",
                realm,
                scheme_name(&challenge.scheme)
            ),
            None => format!("the credentials ({})", scheme_name(&challenge.scheme)),
        },
        None => "the credentials".to_string(),
    }
}

/// Error for a server that asked for credentials and has none that match.
pub fn required_message(origin: &str, challenge: Option<&AuthChallenge>) -> String {
    format!(
        "{} {} asked for {}. Run {}, then open the page again.",
        AUTH_REQUIRED_PREFIX,
        origin,
        scheme_phrase(challenge),
        set_credentials_command(origin)
    )
}

/// Error for a server that refused the credentials the daemon sent.
pub fn rejected_message(origin: &str, challenge: Option<&AuthChallenge>) -> String {
    format!(
        "{} {} rejected {}. Check them with {}.",
        AUTH_REJECTED_PREFIX,
        origin,
        refused_detail(challenge),
        set_credentials_command(origin)
    )
}

/// Error for a non-Basic challenge refused while the global Basic header from
/// `set credentials` without `--origin` is still sent. That header replays on
/// the Digest or NTLM retry, so the server refuses the retry.
pub fn legacy_header_rejected_message(origin: &str, challenge: Option<&AuthChallenge>) -> String {
    format!(
        "{} {} rejected {}. The global Basic header from set credentials without --origin breaks Digest and NTLM. Use {} instead.",
        AUTH_REJECTED_PREFIX,
        origin,
        refused_detail(challenge),
        set_credentials_command(origin)
    )
}

/// Whether an engine can answer a challenge of this scheme at all. Lightpanda
/// answers Basic through Fetch.authRequired, but it re-challenges a Digest or
/// NTLM retry under a new request id, so those cannot succeed there. Obscura has
/// no challenge events, so Basic is sent as a header (see `preemptive_basic`).
pub fn engine_can_answer(engine: &str, scheme: &str) -> bool {
    !matches!(engine, "lightpanda" | "obscura") || scheme.eq_ignore_ascii_case("basic")
}

/// Whether an engine keeps its own cache of Basic answers per origin that it
/// replays without a new challenge (Chrome, Firefox). Lightpanda does not.
pub fn caches_basic_answers(engine: &str) -> bool {
    !matches!(engine, "lightpanda" | "obscura")
}

/// Engines without challenge events, where `set credentials --origin` sends
/// `Authorization: Basic` to that exact origin instead.
pub fn preemptive_basic(engine: &str) -> bool {
    engine == "obscura"
}

/// Error for a challenge the current engine cannot answer.
pub fn unsupported_engine_message(
    engine: &str,
    origin: &str,
    challenge: Option<&AuthChallenge>,
) -> String {
    let scheme = challenge
        .map(|c| scheme_name(&c.scheme))
        .unwrap_or_default();
    format!(
        "{} {} asked for {}, and the {} engine cannot answer {} challenges. Use --engine chrome or --engine firefox for this site.",
        AUTH_UNSUPPORTED_PREFIX,
        origin,
        scheme_phrase(challenge),
        engine,
        scheme
    )
}

/// Warning for a credential change the browser's own HTTP auth cache can outlast.
/// `cleared` is true for `--clear`, false for a new credential on the same origin.
pub fn cached_auth_warning(browser: &str, origin: &str, cleared: bool) -> String {
    let effect = if cleared {
        "the cleared credential"
    } else {
        "the previous credential"
    };
    format!(
        "{browser} cached the HTTP auth answer it sent to {origin} and keeps sending {effect} while the server accepts it. Close the browser to drop it."
    )
}

/// Error for a navigation that the proxy refused for lack of credentials.
pub fn proxy_auth_message() -> String {
    "Navigation failed: net::ERR_PROXY_AUTH_REQUESTED. The proxy requires credentials. Start the browser with --proxy that includes a username and password, for example http://user:pass@host:port.".to_string()
}

/// Error for a site that asks for a TLS client certificate.
pub fn client_certificate_message() -> String {
    "The site requires a TLS client certificate, which agent-browser cannot supply.".to_string()
}

/// Stable machine-readable code for an HTTP authentication error message.
pub fn error_code(error: &str) -> Option<&'static str> {
    if error.starts_with(AUTH_REQUIRED_PREFIX) {
        Some("http_auth_required")
    } else if error.starts_with(AUTH_REJECTED_PREFIX) {
        Some("http_auth_rejected")
    } else if error.starts_with(AUTH_UNSUPPORTED_PREFIX) {
        Some("http_auth_unsupported")
    } else {
        None
    }
}

/// Whether a Chrome net error text is one this module explains.
pub fn is_auth_net_error(error_text: &str) -> bool {
    matches!(
        error_text,
        INVALID_AUTH_CREDENTIALS | SSL_CLIENT_AUTH_CERT_NEEDED | PROXY_AUTH_REQUESTED
    )
}

/// Structured fields for `--json` error data and MCP clients.
pub fn error_data(origin: Option<&str>, challenge: Option<&AuthChallenge>) -> serde_json::Value {
    serde_json::json!({
        "origin": origin,
        "scheme": challenge.map(|c| scheme_name(&c.scheme)),
        "realm": challenge.and_then(|c| c.realm.as_deref()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cred(origin: Option<&str>, user: &str) -> HttpCredential {
        HttpCredential {
            origin: origin.map(String::from),
            username: user.to_string(),
            password: "pw".to_string(),
        }
    }

    #[test]
    fn origin_normalization_drops_default_ports_and_keeps_others() {
        assert_eq!(
            normalize_origin("http://127.0.0.1:80/a?b#c").unwrap(),
            "http://127.0.0.1"
        );
        assert_eq!(
            normalize_origin("https://example.com:443/login").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            normalize_origin("http://127.0.0.1:18431/x").unwrap(),
            "http://127.0.0.1:18431"
        );
        assert_eq!(
            normalize_origin("HTTPS://Example.COM/").unwrap(),
            "https://example.com"
        );
    }

    #[test]
    fn origin_normalization_rejects_non_http_schemes_and_garbage() {
        assert!(normalize_origin("ftp://example.com").is_err());
        assert!(normalize_origin("file:///etc/passwd").is_err());
        assert!(normalize_origin("javascript:alert(1)").is_err());
        assert!(normalize_origin("not a url").is_err());
        assert_eq!(origin_of_url("about:blank"), None);
    }

    #[test]
    fn scoped_credential_beats_any_origin_and_unknown_origins_fall_back() {
        let creds = vec![
            cred(None, "any"),
            cred(Some("http://127.0.0.1:18431"), "scoped"),
        ];
        let hit = select_credential(&creds, Some("http://127.0.0.1:18431")).unwrap();
        assert_eq!(hit.username, "scoped");
        let other = select_credential(&creds, Some("http://127.0.0.1:18432")).unwrap();
        assert_eq!(other.username, "any");
        let only_a = [cred(Some("http://a"), "a")];
        assert!(select_credential(&only_a, Some("http://b")).is_none());
        assert!(select_credential(&creds, None).is_some());
    }

    #[test]
    fn a_later_credential_for_the_same_origin_replaces_the_earlier_one() {
        let mut creds = vec![cred(Some("http://a"), "old"), cred(None, "any")];
        upsert_credential(&mut creds, cred(Some("http://a"), "new"));
        assert_eq!(creds.len(), 2);
        assert_eq!(
            select_credential(&creds, Some("http://a"))
                .unwrap()
                .username,
            "new"
        );
        upsert_credential(&mut creds, cred(None, "any2"));
        assert_eq!(creds.len(), 2);
        assert_eq!(select_credential(&creds, None).unwrap().username, "any2");
    }

    #[test]
    fn parses_basic_with_realm() {
        let parsed = parse_www_authenticate(r#"Basic realm="lab""#);
        assert_eq!(
            parsed,
            vec![AuthChallenge {
                scheme: "Basic".into(),
                realm: Some("lab".into())
            }]
        );
    }

    #[test]
    fn parses_digest_with_commas_inside_quoted_values() {
        let header = r#"Digest realm="my, lab", qop="auth,auth-int", nonce="abc", algorithm=MD5"#;
        let parsed = parse_www_authenticate(header);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].scheme, "Digest");
        assert_eq!(parsed[0].realm.as_deref(), Some("my, lab"));
    }

    #[test]
    fn parses_escaped_quotes_in_realm() {
        let parsed = parse_www_authenticate(r#"Basic realm="a\"b""#);
        assert_eq!(parsed[0].realm.as_deref(), Some("a\"b"));
    }

    #[test]
    fn parses_ntlm_with_and_without_token68() {
        let bare = parse_www_authenticate("NTLM");
        assert_eq!(
            bare,
            vec![AuthChallenge {
                scheme: "NTLM".into(),
                realm: None
            }]
        );
        let with_token = parse_www_authenticate("NTLM TlRMTVNTUAACAAAAAAAAAA==");
        assert_eq!(with_token.len(), 1);
        assert_eq!(with_token[0].scheme, "NTLM");
        assert_eq!(with_token[0].realm, None);
    }

    #[test]
    fn parses_multiple_challenges_in_one_header() {
        let header = r#"Basic realm="one", Digest realm="two", qop="auth", NTLM"#;
        let parsed = parse_www_authenticate(header);
        let schemes: Vec<_> = parsed.iter().map(|c| c.scheme.as_str()).collect();
        assert_eq!(schemes, vec!["Basic", "Digest", "NTLM"]);
        assert_eq!(parsed[0].realm.as_deref(), Some("one"));
        assert_eq!(parsed[1].realm.as_deref(), Some("two"));
        assert_eq!(parsed[2].realm, None);
        assert_eq!(
            preferred_challenge(&parsed).map(|c| c.scheme.as_str()),
            Some("Digest")
        );
    }

    #[test]
    fn parse_is_empty_for_empty_or_unusable_headers() {
        assert!(parse_www_authenticate("").is_empty());
        assert!(parse_www_authenticate(" , ").is_empty());
        assert!(parse_www_authenticate(r#"realm="orphan""#).is_empty());
    }

    #[test]
    fn a_second_challenge_for_an_answered_request_is_detected() {
        let mut answered = AnsweredRequests::default();
        assert!(!answered.contains("req-1"));
        answered.insert("req-1");
        assert!(answered.contains("req-1"));
        assert!(!answered.contains("req-2"));
    }

    #[test]
    fn answered_requests_stay_bounded() {
        let mut answered = AnsweredRequests::default();
        for i in 0..(ANSWERED_REQUEST_LIMIT + 10) {
            answered.insert(&format!("req-{i}"));
        }
        assert_eq!(answered.ids.len(), ANSWERED_REQUEST_LIMIT);
        assert!(!answered.contains("req-0"));
        assert!(answered.contains(&format!("req-{}", ANSWERED_REQUEST_LIMIT + 9)));
    }

    #[test]
    fn required_and_rejected_messages_name_cause_and_fix() {
        let basic = AuthChallenge {
            scheme: "Basic".into(),
            realm: Some("lab".into()),
        };
        assert_eq!(
            required_message("http://127.0.0.1:18431", Some(&basic)),
            "HTTP authentication required: http://127.0.0.1:18431 asked for Basic credentials (realm \"lab\"). Run printf '%s' \"$PASSWORD\" | agent-browser set credentials --origin http://127.0.0.1:18431 --password-stdin <username>, then open the page again."
        );
        let digest = AuthChallenge {
            scheme: "Digest".into(),
            realm: Some("lab".into()),
        };
        assert_eq!(
            rejected_message("http://127.0.0.1:18431", Some(&digest)),
            "HTTP authentication failed: http://127.0.0.1:18431 rejected the credentials for realm \"lab\" (Digest). Check them with printf '%s' \"$PASSWORD\" | agent-browser set credentials --origin http://127.0.0.1:18431 --password-stdin <username>."
        );
        assert_eq!(
            legacy_header_rejected_message("http://127.0.0.1:18431", Some(&digest)),
            "HTTP authentication failed: http://127.0.0.1:18431 rejected the credentials for realm \"lab\" (Digest). The global Basic header from set credentials without --origin breaks Digest and NTLM. Use printf '%s' \"$PASSWORD\" | agent-browser set credentials --origin http://127.0.0.1:18431 --password-stdin <username> instead."
        );
        let unknown = required_message("http://example.test", None);
        assert!(unknown.starts_with(AUTH_REQUIRED_PREFIX));
        assert!(unknown.contains("asked for credentials."));
        let no_realm = AuthChallenge {
            scheme: "NTLM".into(),
            realm: None,
        };
        assert!(
            required_message("http://a", Some(&no_realm)).contains("asked for NTLM credentials.")
        );
    }

    #[test]
    fn error_codes_follow_the_message_prefixes() {
        assert_eq!(
            error_code(&required_message("http://a", None)),
            Some("http_auth_required")
        );
        assert_eq!(
            error_code(&rejected_message("http://a", None)),
            Some("http_auth_rejected")
        );
        assert_eq!(error_code("Navigation failed: net::ERR_FAILED"), None);
    }

    #[test]
    fn error_data_carries_origin_scheme_and_realm() {
        let basic = AuthChallenge {
            scheme: "Basic".into(),
            realm: Some("lab".into()),
        };
        let data = error_data(Some("http://127.0.0.1:1"), Some(&basic));
        assert_eq!(data["origin"], "http://127.0.0.1:1");
        assert_eq!(data["scheme"], "Basic");
        assert_eq!(data["realm"], "lab");
    }

    #[test]
    fn clearing_an_origin_guards_only_origins_chrome_may_have_cached() {
        let mut store = HttpAuthStore::default();
        store.set(cred(Some("http://a"), "alice"));
        store.set(cred(Some("http://b"), "bob"));
        store.basic_answered.insert("http://a".to_string());
        store.clear_origin("http://a");
        assert!(store.cleared.contains("http://a"));
        assert!(!store.basic_answered.contains("http://a"));
        assert!(store
            .credentials
            .iter()
            .all(|c| c.origin.as_deref() != Some("http://a")));
        // B was never answered with Basic, so Chrome holds nothing for it.
        store.clear_origin("http://b");
        assert!(!store.cleared.contains("http://b"));
        assert_eq!(store.credentials.len(), 0);
        assert!(store.needs_interception());
    }

    #[test]
    fn clear_all_guards_every_origin_that_was_answered_with_basic() {
        let mut store = HttpAuthStore::default();
        store.set(cred(None, "legacy"));
        store.set(cred(Some("http://a"), "alice"));
        store.basic_answered.insert("http://a".to_string());
        store.basic_answered.insert("http://c".to_string());
        store.clear_all();
        assert!(store.credentials.is_empty());
        assert!(store.basic_answered.is_empty());
        assert_eq!(
            store.cleared,
            HashSet::from(["http://a".to_string(), "http://c".to_string()])
        );
    }

    #[test]
    fn setting_credentials_again_lifts_the_cleared_mark() {
        let mut store = HttpAuthStore::default();
        store.set(cred(Some("http://a"), "alice"));
        store.basic_answered.insert("http://a".to_string());
        store.clear_origin("http://a");
        assert!(store.needs_interception());
        store.set(cred(Some("http://a"), "alice"));
        assert!(!store.cleared.contains("http://a"));
        assert_eq!(store.credentials.len(), 1);
    }

    #[test]
    fn preemptive_basic_goes_only_to_the_exact_scoped_origin() {
        let mut store = HttpAuthStore::default();
        store.set(cred(Some("http://127.0.0.1:18431"), "alice"));
        store.set(cred(None, "legacy"));
        let expected = format!(
            "Basic {}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "alice:pw",)
        );
        assert_eq!(
            store.request_authorization("http://127.0.0.1:18431/a?b", true),
            Some(expected)
        );
        for other in [
            "http://127.0.0.1:18432/",
            "https://127.0.0.1:18431/",
            "http://localhost:18431/",
            "about:blank",
        ] {
            assert_eq!(store.request_authorization(other, true), None, "{other}");
        }
        // Engines that answer challenges never get a preemptive header.
        assert_eq!(
            store.request_authorization("http://127.0.0.1:18431/", false),
            None
        );
    }

    #[test]
    fn a_cleared_origin_gets_an_empty_header_until_credentials_return() {
        let mut store = HttpAuthStore::default();
        store.set(cred(Some("http://a"), "alice"));
        store.note_basic_answer("http://a");
        assert!(store.clear_origin("http://a"));
        assert_eq!(
            store.request_authorization("http://a/x", false),
            Some(String::new())
        );
        assert_eq!(store.request_authorization("http://b/x", false), None);
        store.set(cred(Some("http://a"), "alice"));
        assert_eq!(store.request_authorization("http://a/x", false), None);
    }

    #[test]
    fn a_changed_credential_for_a_cached_origin_is_reported_stale() {
        let mut store = HttpAuthStore::default();
        assert_eq!(store.set(cred(Some("http://a"), "alice")), None);
        assert_eq!(store.set(cred(Some("http://a"), "bob")), None);
        store.note_basic_answer("http://a");
        assert_eq!(store.set(cred(Some("http://a"), "bob")), None);
        assert_eq!(
            store.set(cred(Some("http://a"), "carol")).as_deref(),
            Some("http://a")
        );
        // A cleared answer stays cached, so any credential set after it warns.
        assert!(store.clear_origin("http://a"));
        assert_eq!(
            store.set(cred(Some("http://a"), "dave")).as_deref(),
            Some("http://a")
        );
        assert!(store.basic_answered.contains("http://a"));
    }

    #[test]
    fn engines_report_what_they_can_answer() {
        assert!(engine_can_answer("chrome", "ntlm"));
        assert!(engine_can_answer("firefox", "Digest"));
        assert!(engine_can_answer("lightpanda", "basic"));
        assert!(!engine_can_answer("lightpanda", "digest"));
        assert!(engine_can_answer("obscura", "Basic"));
        assert!(!engine_can_answer("obscura", "ntlm"));
        assert!(preemptive_basic("obscura") && !preemptive_basic("chrome"));
        assert!(caches_basic_answers("chrome") && !caches_basic_answers("lightpanda"));
        assert_eq!(
            error_code(&unsupported_engine_message("lightpanda", "http://a", None)),
            Some("http_auth_unsupported")
        );
    }

    #[test]
    fn an_empty_store_needs_no_interception() {
        assert!(!HttpAuthStore::default().needs_interception());
    }

    #[test]
    fn challenge_log_keeps_the_last_challenge_per_session() {
        let log = ChallengeLog::default();
        assert!(log.get("s1").is_none());
        let first = ServerChallenge {
            origin: Some("http://a".into()),
            scheme: Some("Basic".into()),
            realm: Some("lab".into()),
            url: "http://a/".into(),
            answered: false,
            rejected: false,
        };
        log.record("s1", first.clone());
        let mut second = first.clone();
        second.rejected = true;
        log.record("s1", second.clone());
        assert_eq!(log.get("s1"), Some(second));
        assert!(log.get("s2").is_none());
    }
}
