use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::PathBuf;

/// The action categories documented in the security guide
/// (`docs/content/docs/security.mdx`), with the protocol actions each one
/// covers. A policy entry or confirmation entry matches an action name or any
/// category that covers it, so `allow: ["click"]` also allows `dblclick` and
/// `tap`. An action that no category covers matches its exact name only.
///
/// A command with subcommands that mean different things carries one action
/// name per variant, and [`ACTION_FAMILIES`] maps the command's own name to
/// both, so a `keyboard` entry keeps covering every `keyboard` variant.
pub const ACTION_CATEGORIES: &[(&str, &[&str])] = &[
    (
        "navigate",
        &[
            "navigate",
            "back",
            "forward",
            "reload",
            "tab_new",
            "pushstate",
        ],
    ),
    ("click", &["click", "dblclick", "tap"]),
    (
        "fill",
        &[
            "fill",
            "type",
            "keyboard_type",
            "select",
            "check",
            "uncheck",
            "setvalue",
            "inserttext",
            "multiselect",
            "clear",
            "selectall",
        ],
    ),
    (
        "eval",
        &[
            "evaluate",
            "evalhandle",
            "addscript",
            "addinitscript",
            "removeinitscript",
            "addstyle",
            "expose",
            "setcontent",
        ],
    ),
    ("download", &["download", "waitfordownload"]),
    ("upload", &["upload"]),
    (
        "snapshot",
        &[
            "snapshot",
            "screenshot",
            "pdf",
            "diff_snapshot",
            "diff_url",
            "diff_screenshot",
        ],
    ),
    ("scroll", &["scroll", "scrollintoview"]),
    (
        "wait",
        &["wait", "waitforurl", "waitforloadstate", "waitforfunction"],
    ),
    ("read", &["read"]),
    (
        "get",
        &[
            "gettext",
            "innertext",
            "innerhtml",
            "inputvalue",
            "getattribute",
            "url",
            "title",
            "count",
            "isvisible",
            "isenabled",
            "ischecked",
            "getbyrole",
            "getbytext",
            "getbylabel",
            "getbyplaceholder",
            "getbyalttext",
            "getbytitle",
            "getbytestid",
            "nth",
            "boundingbox",
            "styles",
            "content",
        ],
    ),
    (
        "interact",
        &[
            "hover",
            "focus",
            "drag",
            "press",
            "keydown",
            "keyup",
            "keyboard_key",
            "mousemove",
            "mousedown",
            "mouseup",
            "mouse",
            "input_mouse",
            "input_keyboard",
            "input_touch",
            "dispatch",
            "swipe",
            "wheel",
        ],
    ),
    (
        "network",
        &[
            "route",
            "unroute",
            "requests",
            "request_detail",
            "responsebody",
            "har_start",
            "har_stop",
            "offline",
            "headers",
            "credentials",
        ],
    ),
    (
        "state",
        &[
            "state_save",
            "state_load",
            "state_list",
            "state_show",
            "state_clear",
            "state_clean",
            "state_rename",
            "cookies_set",
            "cookies_get",
            "cookies_clear",
            "storage_set",
            "storage_get",
            "storage_clear",
        ],
    ),
];

/// Subcommand actions that a policy entry may also name by their command: a
/// `keyboard` entry covers `keyboard_type` and `keyboard_key`, so a policy that
/// names `keyboard` gates both variants.
pub const ACTION_FAMILIES: &[(&str, &[&str])] = &[("keyboard", &["keyboard_type", "keyboard_key"])];

/// The category an action belongs to, if the docs place it in one. Actions
/// outside every category (session control, tab management, auth vault,
/// recording and profiling, say) are matched by exact name only.
pub fn action_category(action: &str) -> Option<&'static str> {
    ACTION_CATEGORIES
        .iter()
        .find(|(_, actions)| actions.iter().any(|name| name.eq_ignore_ascii_case(action)))
        .map(|(category, _)| *category)
}

/// The command a subcommand action belongs to, for [`ACTION_FAMILIES`].
fn action_family(action: &str) -> Option<&'static str> {
    ACTION_FAMILIES
        .iter()
        .find(|(_, actions)| actions.iter().any(|name| name.eq_ignore_ascii_case(action)))
        .map(|(command, _)| *command)
}

/// Whether a policy or confirmation entry names `action`: the exact action
/// name, the category that covers it, or the command a subcommand action
/// belongs to. Names compare without regard to ASCII case, as `default` does.
fn entry_matches(entry: &str, action: &str) -> bool {
    entry.eq_ignore_ascii_case(action)
        || action_category(action).is_some_and(|category| entry.eq_ignore_ascii_case(category))
        || action_family(action).is_some_and(|command| entry.eq_ignore_ascii_case(command))
}

/// Whether any entry in `list` matches `action`, including through its category or command family.
pub(crate) fn rule_matches_action(list: Option<&[String]>, action: &str) -> bool {
    list.is_some_and(|entries| entries.iter().any(|e| entry_matches(e, action)))
}

/// Result of a policy check for an action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyResult {
    /// Action is allowed.
    Allow,
    /// Action is blocked with the given reason.
    Deny(String),
    /// Action requires confirmation before proceeding.
    RequiresConfirmation,
}

fn reject_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// Per-origin allow, deny, and confirm overrides inside an action policy's `origins` map.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OriginRule {
    pub allow: Option<Vec<String>>,
    pub deny: Option<Vec<String>>,
    pub confirm: Option<Vec<String>>,
}

impl<'de> Deserialize<'de> for OriginRule {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RuleVisitor;
        impl<'de> Visitor<'de> for RuleVisitor {
            type Value = OriginRule;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an origins rule object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let (mut allow, mut deny, mut confirm) = (None, None, None);
                while let Some(key) = map.next_key::<String>()? {
                    let slot = match key.as_str() {
                        "allow" => &mut allow,
                        "deny" => &mut deny,
                        "confirm" => &mut confirm,
                        other => {
                            return Err(de::Error::unknown_field(
                                other,
                                &["allow", "deny", "confirm"],
                            ))
                        }
                    };
                    if slot.is_some() {
                        return Err(de::Error::custom(format!("duplicate field `{}`", key)));
                    }
                    *slot = Some(map.next_value::<Vec<String>>()?);
                }
                Ok(OriginRule {
                    allow,
                    deny,
                    confirm,
                })
            }
        }
        deserializer.deserialize_map(RuleVisitor)
    }
}

/// A parsed origin pattern key from a policy's `origins` map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginPattern {
    raw: String,
    kind: OriginKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OriginKind {
    Any,
    File,
    Scheme {
        scheme: String,
        host: HostPattern,
        port: PortPattern,
    },
    Host {
        host: HostPattern,
        port: PortPattern,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostPattern {
    Any,
    Suffix(String),
    Exact(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortPattern {
    Any,
    Default,
    Exact(u16),
}

impl OriginPattern {
    /// Parses an origin pattern, rejecting paths, queries, fragments, credentials, and malformed hosts or ports.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() || raw.chars().any(char::is_whitespace) {
            return Err("origin pattern is empty or contains whitespace".to_string());
        }
        if raw == "*" {
            return Ok(Self {
                raw: raw.to_string(),
                kind: OriginKind::Any,
            });
        }
        if raw.eq_ignore_ascii_case("file://") {
            return Ok(Self {
                raw: raw.to_string(),
                kind: OriginKind::File,
            });
        }
        let kind = match raw.split_once("://") {
            Some((scheme, rest)) => {
                if !valid_scheme(scheme) {
                    return Err(format!("invalid scheme '{}'", scheme));
                }
                if scheme.eq_ignore_ascii_case("file") {
                    return Err("file:// origin pattern must not carry a host or port".to_string());
                }
                let (host, port) = split_authority(rest)?;
                let port = port.map_or(Ok(PortPattern::Default), parse_port_pattern)?;
                OriginKind::Scheme {
                    scheme: scheme.to_ascii_lowercase(),
                    host: parse_host_pattern(host)?,
                    port,
                }
            }
            None => {
                let (host, port) = split_authority(raw)?;
                let port = port.map_or(Ok(PortPattern::Any), parse_port_pattern)?;
                OriginKind::Host {
                    host: parse_host_pattern(host)?,
                    port,
                }
            }
        };
        Ok(Self {
            raw: raw.to_string(),
            kind,
        })
    }

    /// Whether `origin` matches this pattern, with default ports normalized.
    pub fn matches_origin(&self, origin: &str) -> bool {
        let Some(parsed) = parse_origin(origin) else {
            return false;
        };
        match (&self.kind, parsed) {
            (OriginKind::Any, _) => true,
            (OriginKind::File, None) => true,
            (OriginKind::Scheme { scheme, host, port }, Some((os, oh, op))) => {
                os == *scheme
                    && host_matches(host, &oh)
                    && match *port {
                        PortPattern::Any => true,
                        PortPattern::Default => op.is_none(),
                        PortPattern::Exact(p) => normalize_port(scheme, Some(p)) == op,
                    }
            }
            (OriginKind::Host { host, port }, Some((os, oh, op))) => {
                host_matches(host, &oh)
                    && match *port {
                        PortPattern::Any | PortPattern::Default => true,
                        PortPattern::Exact(p) => {
                            op == Some(p) || (op.is_none() && default_port(&os) == Some(p))
                        }
                    }
            }
            _ => false,
        }
    }

    /// The pattern text as it appeared in the policy file.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Serializable view of this pattern for isolated-world bootstrap scripts.
    pub(crate) fn to_spec(&self) -> OriginPatternSpec {
        let mut spec = OriginPatternSpec::default();
        let (host, port) = match &self.kind {
            OriginKind::Any => {
                spec.any = true;
                return spec;
            }
            OriginKind::File => {
                spec.file = true;
                return spec;
            }
            OriginKind::Scheme { scheme, host, port } => {
                spec.scheme = Some(scheme.clone());
                (host, port)
            }
            OriginKind::Host { host, port } => (host, port),
        };
        match host {
            HostPattern::Any => {}
            HostPattern::Suffix(s) => spec.host_suffix = Some(s.clone()),
            HostPattern::Exact(e) => spec.host_exact = Some(e.clone()),
        }
        match port {
            PortPattern::Any => spec.port_any = true,
            PortPattern::Default => spec.port_default = true,
            PortPattern::Exact(p) => spec.port_exact = Some(*p),
        }
        spec
    }

    fn matches_cookie_host(&self, host: &str, schemes: &[&str]) -> bool {
        match &self.kind {
            OriginKind::Any => true,
            OriginKind::File => false,
            OriginKind::Scheme {
                scheme,
                host: pattern,
                ..
            } => schemes.contains(&scheme.as_str()) && host_matches(pattern, host),
            OriginKind::Host { host: pattern, .. } => host_matches(pattern, host),
        }
    }

    fn matches_cookie_domain_for_restriction(&self, cookie_host: &str, schemes: &[&str]) -> bool {
        if self.matches_cookie_host(cookie_host, schemes) {
            return true;
        }
        let host_covers_subdomain = |pattern: &HostPattern| match pattern {
            HostPattern::Any => true,
            HostPattern::Exact(h) => h == cookie_host || h.ends_with(&format!(".{cookie_host}")),
            HostPattern::Suffix(base) => {
                base == cookie_host
                    || base.ends_with(&format!(".{cookie_host}"))
                    || cookie_host.ends_with(&format!(".{base}"))
            }
        };
        match &self.kind {
            OriginKind::Any => true,
            OriginKind::File => false,
            OriginKind::Scheme { scheme, host, .. } => {
                schemes.contains(&scheme.as_str()) && host_covers_subdomain(host)
            }
            OriginKind::Host { host, .. } => host_covers_subdomain(host),
        }
    }

    fn port_unrestricted(&self) -> bool {
        match &self.kind {
            OriginKind::Scheme { port, .. } | OriginKind::Host { port, .. } => {
                !matches!(*port, PortPattern::Exact(_))
            }
            OriginKind::Any | OriginKind::File => true,
        }
    }
}

/// Serializable pattern spec for `ab_guard` preload scripts.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OriginPatternSpec {
    pub(crate) any: bool,
    pub(crate) file: bool,
    pub(crate) scheme: Option<String>,
    pub(crate) host_exact: Option<String>,
    pub(crate) host_suffix: Option<String>,
    pub(crate) port_any: bool,
    pub(crate) port_exact: Option<u16>,
    pub(crate) port_default: bool,
}

fn valid_scheme(s: &str) -> bool {
    let mut c = s.chars();
    c.next().is_some_and(|ch| ch.is_ascii_alphabetic())
        && c.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

fn split_authority(authority: &str) -> Result<(&str, Option<&str>), String> {
    if authority.is_empty() || authority.contains(['/', '?', '#', '@']) {
        return Err("origin pattern must be scheme://host[:port] or host[:port] without path/query/credentials".to_string());
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or("unterminated IPv6 address")?;
        let port = if after.is_empty() {
            None
        } else {
            let p = after
                .strip_prefix(':')
                .filter(|p| !p.is_empty())
                .ok_or("invalid IPv6 port")?;
            Some(p)
        };
        return Ok((&authority[..host.len() + 2], port));
    }
    if authority.matches(':').count() > 1 {
        return Err("IPv6 addresses must be bracketed".to_string());
    }
    match authority.split_once(':') {
        Some((h, p)) if !h.is_empty() && !p.is_empty() => Ok((h, Some(p))),
        Some(_) => Err("origin pattern has an empty host or port".to_string()),
        None => Ok((authority, None)),
    }
}

fn parse_host_pattern(host: &str) -> Result<HostPattern, String> {
    if host == "*" {
        return Ok(HostPattern::Any);
    }
    if let Some(suffix) = host.strip_prefix("*.") {
        if suffix.is_empty()
            || suffix.contains('*')
            || suffix.starts_with('.')
            || suffix.ends_with('.')
        {
            return Err(format!("invalid wildcard host '{}'", host));
        }
        return match url::Host::parse(suffix) {
            Ok(url::Host::Domain(d))
                if !d.is_empty()
                    && !d.contains('*')
                    && !d.starts_with('.')
                    && !d.ends_with('.') =>
            {
                Ok(HostPattern::Suffix(d))
            }
            _ => Err(format!("wildcard host '{}' must name a domain", host)),
        };
    }
    if host.contains('*') {
        return Err(format!("malformed wildcard in host '{}'", host));
    }
    url::Host::parse(host)
        .map(|h| HostPattern::Exact(h.to_string()))
        .map_err(|_| format!("invalid host '{}'", host))
}

fn parse_port_pattern(port: &str) -> Result<PortPattern, String> {
    if port == "*" {
        return Ok(PortPattern::Any);
    }
    if !port.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("invalid port '{}'", port));
    }
    port.parse::<u16>()
        .map(PortPattern::Exact)
        .map_err(|_| format!("invalid port '{}'", port))
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        "ftp" => Some(21),
        _ => None,
    }
}

fn normalize_port(scheme: &str, port: Option<u16>) -> Option<u16> {
    port.filter(|&p| default_port(scheme) != Some(p))
}

fn parse_origin(origin: &str) -> Option<Option<(String, String, Option<u16>)>> {
    if origin.is_empty()
        || origin.eq_ignore_ascii_case("null")
        || origin.chars().any(char::is_whitespace)
    {
        return None;
    }
    if origin.eq_ignore_ascii_case("file://") {
        return Some(None);
    }
    let (scheme, rest) = origin.split_once("://")?;
    if !valid_scheme(scheme) || scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let (host, port) = split_authority(rest).ok()?;
    if host.contains('*') {
        return None;
    }
    let host = url::Host::parse(host).ok()?.to_string();
    let port = match port {
        Some(p) if p.chars().all(|c| c.is_ascii_digit()) => Some(p.parse::<u16>().ok()?),
        Some(_) => return None,
        None => None,
    };
    let scheme = scheme.to_ascii_lowercase();
    Some(Some((scheme.clone(), host, normalize_port(&scheme, port))))
}

fn host_matches(pattern: &HostPattern, host: &str) -> bool {
    match pattern {
        HostPattern::Any => true,
        HostPattern::Exact(e) => host == e,
        HostPattern::Suffix(s) => host == s || host.ends_with(&format!(".{}", s)),
    }
}

fn deserialize_origins<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<(OriginPattern, OriginRule)>, D::Error> {
    struct OriginsVisitor;
    impl<'de> Visitor<'de> for OriginsVisitor {
        type Value = Vec<(OriginPattern, OriginRule)>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("an origins map")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let (mut seen, mut out) = (HashSet::new(), Vec::new());
            while let Some((key, rule)) = map.next_entry::<String, OriginRule>()? {
                if !seen.insert(key.clone()) {
                    return Err(de::Error::custom(format!(
                        "duplicate origin pattern '{}'",
                        key
                    )));
                }
                let parsed = OriginPattern::parse(&key).map_err(|e| {
                    de::Error::custom(format!("invalid origin pattern '{}': {}", key, e))
                })?;
                out.push((parsed, rule));
            }
            Ok(out)
        }
    }
    deserializer.deserialize_map(OriginsVisitor)
}

/// Policy configuration loaded from a JSON file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionPolicy {
    #[serde(skip)]
    path: PathBuf,
    #[serde(skip)]
    load_error: Option<String>,
    #[serde(default, deserialize_with = "reject_null")]
    default: Option<String>,
    #[serde(default, deserialize_with = "reject_null")]
    pub(crate) allow: Option<Vec<String>>,
    #[serde(default, deserialize_with = "reject_null")]
    pub(crate) deny: Option<Vec<String>>,
    #[serde(default, deserialize_with = "reject_null")]
    pub(crate) confirm: Option<Vec<String>>,
    #[serde(default, rename = "origins", deserialize_with = "deserialize_origins")]
    parsed_origins: Vec<(OriginPattern, OriginRule)>,
}

/// Confirmation categories parsed from the confirm-actions setting.
#[derive(Debug, Clone)]
pub struct ConfirmActions {
    pub categories: HashSet<String>,
}

impl ConfirmActions {
    pub fn parse(val: &str) -> Option<Self> {
        if val.is_empty() {
            return None;
        }
        let categories: HashSet<String> = val
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if categories.is_empty() {
            None
        } else {
            Some(Self { categories })
        }
    }

    /// Whether the action, the category that covers it, or the command a
    /// subcommand action belongs to, asks for confirmation. Both sides fold the
    /// same way, as `parse` does.
    pub fn requires_confirmation(&self, action: &str) -> bool {
        let action = action.to_lowercase();
        self.categories.contains(&action)
            || action_category(&action).is_some_and(|category| self.categories.contains(category))
            || action_family(&action).is_some_and(|command| self.categories.contains(command))
    }
}

impl ActionPolicy {
    /// Parse policy JSON directly with strict key, value, and origin-pattern validation.
    pub(crate) fn from_json_str(contents: &str) -> Result<Self, String> {
        if !contents.trim_start().starts_with('{') {
            return Err("Invalid policy JSON: expected a JSON object".to_string());
        }
        let policy: ActionPolicy =
            serde_json::from_str(contents).map_err(|e| format!("Invalid policy JSON: {}", e))?;
        if let Some(ref default) = policy.default {
            if !default.eq_ignore_ascii_case("allow") && !default.eq_ignore_ascii_case("deny") {
                return Err(format!(
                    "Invalid policy default '{}': expected 'allow' or 'deny'",
                    default
                ));
            }
        }
        Ok(policy)
    }

    /// Load policy from a JSON file at the given path.
    pub fn load(path: &str) -> Result<Self, String> {
        let path_buf = PathBuf::from(path);
        let contents = fs::read_to_string(&path_buf)
            .map_err(|e| format!("Failed to read policy file: {}", e))?;
        let mut policy = Self::from_json_str(&contents)?;
        policy.path = path_buf;
        Ok(policy)
    }

    /// Load the policy at `path`. A file that cannot be loaded yields a policy
    /// that denies every action except `close`.
    pub fn from_path(path: &str) -> Self {
        let mut policy = Self {
            path: PathBuf::from(path),
            ..Self::default()
        };
        policy.reload();
        policy
    }

    /// Check whether an action is allowed, denied, or requires confirmation.
    ///
    /// Every list matches an action name or the category that covers it, and
    /// `deny` always wins over `allow`, whichever list names the action.
    pub fn check(&self, action: &str) -> PolicyResult {
        self.check_for_origin(action, None)
    }

    /// Check an action against global rules and any `origins` rules matching `origin`.
    pub fn check_for_origin(&self, action: &str, origin: Option<&str>) -> PolicyResult {
        if let Some(err) = &self.load_error {
            return if action == "close" {
                PolicyResult::Allow
            } else {
                PolicyResult::Deny(format!("action policy failed to load: {}", err))
            };
        }
        if rule_matches_action(self.deny.as_deref(), action) {
            return PolicyResult::Deny(format!("Action '{}' is denied by policy", action));
        }
        let matching: Vec<_> = origin.map_or_else(Vec::new, |o| {
            self.parsed_origins
                .iter()
                .filter(|(p, _)| p.matches_origin(o))
                .collect()
        });
        if let Some((p, _)) = matching
            .iter()
            .find(|(_, r)| rule_matches_action(r.deny.as_deref(), action))
        {
            return PolicyResult::Deny(format!(
                "Action '{}' is denied by policy for origin '{}' (matched '{}')",
                action,
                origin.unwrap_or_default(),
                p.raw()
            ));
        }
        let default_deny = self.is_default_deny();
        if !default_deny {
            let mut confirm = rule_matches_action(self.confirm.as_deref(), action);
            for (p, r) in &matching {
                if let Some(allow) = r.allow.as_ref().filter(|a| !a.is_empty()) {
                    if !rule_matches_action(Some(allow), action) {
                        return PolicyResult::Deny(format!(
                            "Action '{}' is not in the allow list for origin '{}' (matched '{}')",
                            action,
                            origin.unwrap_or_default(),
                            p.raw()
                        ));
                    }
                }
                confirm |= rule_matches_action(r.confirm.as_deref(), action);
            }
            return if confirm {
                PolicyResult::RequiresConfirmation
            } else {
                PolicyResult::Allow
            };
        }
        if rule_matches_action(self.confirm.as_deref(), action)
            || matching
                .iter()
                .any(|(_, r)| rule_matches_action(r.confirm.as_deref(), action))
        {
            return PolicyResult::RequiresConfirmation;
        }
        if rule_matches_action(self.allow.as_deref(), action)
            || matching
                .iter()
                .any(|(_, r)| rule_matches_action(r.allow.as_deref(), action))
        {
            return PolicyResult::Allow;
        }
        let reason = if self.allow.as_ref().is_some_and(|a| !a.is_empty()) {
            "is not in the allow list"
        } else {
            "denied: default policy is deny"
        };
        PolicyResult::Deny(match origin {
            Some(o) => format!("Action '{}' {} for origin '{}'", action, reason, o),
            None => format!("Action '{}' {}", action, reason),
        })
    }

    /// Decide an action for a cookie scoped to `domain`, ignoring the port
    /// while keeping exact-port rules effective.
    pub(crate) fn cookie_domain_decision(
        &self,
        action: &str,
        domain: &str,
        secure: bool,
        confirmed: &HashSet<String>,
    ) -> PolicyResult {
        if let Some(err) = &self.load_error {
            return PolicyResult::Deny(err.clone());
        }
        let raw = domain.trim_start_matches('.').to_ascii_lowercase();
        if raw.is_empty() {
            return PolicyResult::Deny(format!(
                "Action '{}' is denied by policy: cookie domain is empty",
                action
            ));
        }
        let host = if raw.matches(':').count() > 1 && !raw.starts_with('[') {
            format!("[{}]", raw)
        } else {
            raw
        };
        let host = match url::Host::parse(&host) {
            Ok(h) => h.to_string(),
            Err(_) => host,
        };
        let schemes: &[&str] = if secure {
            &["https"]
        } else {
            &["http", "https"]
        };
        let matching: Vec<_> = self
            .parsed_origins
            .iter()
            .filter(|(p, _)| p.matches_cookie_domain_for_restriction(&host, schemes))
            .collect();
        if rule_matches_action(self.deny.as_deref(), action) {
            return PolicyResult::Deny(format!("Action '{}' is denied by policy", action));
        }
        if let Some((p, _)) = matching
            .iter()
            .find(|(_, r)| rule_matches_action(r.deny.as_deref(), action))
        {
            return PolicyResult::Deny(format!(
                "Action '{}' is denied by policy for cookie domain '{}' (matched '{}')",
                action,
                host,
                p.raw()
            ));
        }
        if let Some((p, _)) = matching.iter().find(|(_, r)| {
            r.allow
                .as_ref()
                .is_some_and(|a| !a.is_empty() && !rule_matches_action(Some(a.as_slice()), action))
        }) {
            return PolicyResult::Deny(format!(
                "Action '{}' is not in the allow list for cookie domain '{}' (matched '{}')",
                action,
                host,
                p.raw()
            ));
        }
        let origin_confirm = matching
            .iter()
            .any(|(_, r)| rule_matches_action(r.confirm.as_deref(), action));
        if self.is_default_deny() {
            let allowed = !origin_confirm
                && schemes.iter().all(|scheme| {
                    rule_matches_action(self.allow.as_deref(), action)
                        || self.parsed_origins.iter().any(|(p, r)| {
                            p.matches_cookie_host(&host, &[*scheme])
                                && p.port_unrestricted()
                                && rule_matches_action(r.allow.as_deref(), action)
                        })
                });
            if !allowed {
                return PolicyResult::Deny(format!(
                    "Action '{}' is denied by policy for cookie domain '{}'",
                    action, host
                ));
            }
        }
        if (rule_matches_action(self.confirm.as_deref(), action) || origin_confirm)
            && !confirmed.contains(action)
            && !schemes
                .iter()
                .any(|scheme| confirmed.contains(&format!("{action}@{scheme}://{host}")))
        {
            return PolicyResult::RequiresConfirmation;
        }
        PolicyResult::Allow
    }

    /// Whether a load failure, a deny default, or any origin rule can restrict `action`.
    pub(crate) fn any_origin_restricts(&self, action: &str) -> bool {
        self.load_error.is_some()
            || self.is_default_deny()
            || self.parsed_origins.iter().any(|(_, r)| {
                rule_matches_action(r.deny.as_deref(), action)
                    || rule_matches_action(r.confirm.as_deref(), action)
                    || r.allow.as_ref().is_some_and(|a| {
                        !a.is_empty() && !rule_matches_action(Some(a.as_slice()), action)
                    })
            })
    }

    pub(crate) fn is_default_deny(&self) -> bool {
        self.default
            .as_deref()
            .is_some_and(|d| d.eq_ignore_ascii_case("deny"))
            || (self.default.is_none() && self.allow.as_ref().is_some_and(|a| !a.is_empty()))
    }

    pub fn has_origins(&self) -> bool {
        !self.parsed_origins.is_empty()
    }

    pub fn has_load_error(&self) -> bool {
        self.load_error.is_some()
    }

    pub fn is_globally_denied(&self, action: &str) -> bool {
        rule_matches_action(self.deny.as_deref(), action)
    }

    pub fn could_be_restricted_by_origin(&self, action: &str) -> bool {
        self.check(action) != PolicyResult::Allow
            || self.parsed_origins.iter().any(|(_, r)| {
                rule_matches_action(r.deny.as_deref(), action)
                    || rule_matches_action(r.confirm.as_deref(), action)
                    || r.allow.as_ref().is_some_and(|a| {
                        !a.is_empty() && !rule_matches_action(Some(a.as_slice()), action)
                    })
            })
    }

    pub fn could_be_allowed_or_confirmed(&self, action: &str) -> bool {
        if self.load_error.is_some() {
            return action == "close";
        }
        if self.is_globally_denied(action) {
            return false;
        }
        !matches!(self.check(action), PolicyResult::Deny(_))
            || self.parsed_origins.iter().any(|(_, r)| {
                rule_matches_action(r.allow.as_deref(), action)
                    || rule_matches_action(r.confirm.as_deref(), action)
            })
    }

    pub(crate) fn origin_rules(&self) -> &[(OriginPattern, OriginRule)] {
        &self.parsed_origins
    }

    /// Re-read the policy file. A file that cannot be read or parsed leaves a policy that denies every action except `close`.
    pub fn reload(&mut self) {
        let path = self.path.clone();
        *self = Self::load(&path.to_string_lossy()).unwrap_or_else(|e| Self {
            load_error: Some(format!("{} ({})", e, path.display())),
            path,
            ..Self::default()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The categories the security guide documents, in its order.
    const DOCUMENTED_CATEGORIES: &[&str] = &[
        "navigate", "click", "fill", "eval", "download", "upload", "snapshot", "scroll", "wait",
        "read", "get", "interact", "network", "state",
    ];

    /// Protocol actions that no documented category covers. They match an
    /// exact name only, so a `default: "deny"` policy denies them unless it
    /// names them. `keyboard` is here because its variants carry the category
    /// and the command name reaches them through `ACTION_FAMILIES`. Mirrors the
    /// dispatch in `actions.rs`.
    const UNCATEGORIZED_ACTIONS: &[&str] = &[
        "a11y",
        "auth_delete",
        "auth_list",
        "auth_login",
        "auth_save",
        "auth_show",
        "bringtofront",
        "cdp_url",
        "clipboard",
        "close",
        "confirm",
        "console",
        "credentials_delete",
        "credentials_get",
        "credentials_list",
        "credentials_set",
        "deny",
        "device",
        "device_list",
        "dialog",
        "emulatemedia",
        "errors",
        "find",
        "flow_list",
        "flow_run",
        "flow_save",
        "flow_steps",
        "frame",
        "geolocation",
        "highlight",
        "inspect",
        "keyboard",
        "launch",
        "locale",
        "mainframe",
        "pause",
        "permissions",
        "poppy_join",
        "profiler_start",
        "profiler_stop",
        "react_inspect",
        "react_renders_start",
        "react_renders_stop",
        "react_suspense",
        "react_tree",
        "recording_restart",
        "recording_start",
        "recording_stop",
        "screencast_start",
        "screencast_stop",
        "session_info",
        "set_media",
        "stream_disable",
        "stream_enable",
        "stream_status",
        "tab_close",
        "tab_keep",
        "tab_list",
        "tab_switch",
        "timezone",
        "trace_start",
        "trace_stop",
        "user_agent",
        "useragent",
        "video_start",
        "video_stop",
        "viewport",
        "vitals",
        "webmcp_cancel",
        "webmcp_invoke",
        "webmcp_list",
        "webmcp_result",
        "window_new",
    ];

    fn parse_policy(json: &str) -> ActionPolicy {
        serde_json::from_str(json).unwrap()
    }

    /// The action names a command can dispatch: the `command_spec` table, which
    /// decides which shared command an action runs, plus the arms of each
    /// protocol dispatch match, so a new action cannot skip classification. The
    /// BiDi dispatch is a macro invocation, so its literal arms are read there.
    fn dispatched_actions() -> Vec<String> {
        let mut actions: Vec<String> = include_str!("command_spec.rs")
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("command!(\""))
            .filter_map(|rest| rest.split('"').next())
            .map(str::to_string)
            .collect();
        for (source, function, scrutinee) in [
            (
                include_str!("actions.rs"),
                "fn dispatch_cdp_action",
                "match action {",
            ),
            (
                include_str!("webdriver/actions.rs"),
                "fn execute(",
                "match action {",
            ),
        ] {
            let start = source
                .find(function)
                .unwrap_or_else(|| panic!("the {function} dispatch moved"));
            actions.extend(match_arm_patterns(source, start, scrutinee));
        }
        actions.extend(bidi_dispatch_actions(include_str!("bidi/actions.rs")));
        actions.sort();
        actions.dedup();
        actions
    }

    /// The action names a `firefox_actions! { ... }` invocation lists. Its macro
    /// body dispatches through `match $action`, which names no literals, so the
    /// invocation's literal arms are the BiDi dispatch table.
    fn bidi_dispatch_actions(source: &str) -> Vec<String> {
        let start = source
            .find("firefox_actions! {")
            .unwrap_or_else(|| panic!("the BiDi firefox_actions! dispatch moved"));
        let mut actions = Vec::new();
        let mut arm = String::new();
        let mut depth = 0usize;
        let mut previous = '\0';
        for ch in source[start..].chars() {
            match ch {
                '{' => {
                    depth += 1;
                    arm.clear();
                }
                '}' => {
                    if depth <= 1 {
                        break;
                    }
                    depth -= 1;
                    arm.clear();
                }
                ',' if depth == 1 => arm.clear(),
                '>' if previous == '=' && depth == 1 => {
                    actions.extend(arm.split('"').skip(1).step_by(2).map(str::to_string));
                    arm.clear();
                }
                _ => {
                    if depth == 1 {
                        arm.push(ch);
                    }
                }
            }
            previous = ch;
        }
        actions
    }

    /// The action names the dispatch `match` after `start` names in its arms,
    /// read at arm level so a nested `matches!` inside an arm body adds nothing.
    fn match_arm_patterns(source: &str, start: usize, scrutinee: &str) -> Vec<String> {
        let mut actions = Vec::new();
        let mut pattern = String::new();
        let mut depth = 0usize;
        let mut previous = '\0';
        let rest = &source[start..];
        let Some(open) = rest.find(scrutinee) else {
            panic!("the {scrutinee} dispatch moved");
        };
        for ch in rest[open..].chars() {
            match ch {
                '{' => {
                    depth += 1;
                    pattern.clear();
                }
                '}' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    pattern.clear();
                }
                ',' if depth == 1 => pattern.clear(),
                '>' if previous == '=' && depth == 1 => {
                    // An arm may guard its pattern; the guard is not a name.
                    let arm = pattern.split(" if ").next().unwrap_or_default();
                    actions.extend(arm.split('"').skip(1).step_by(2).map(str::to_string));
                    pattern.clear();
                }
                _ => {
                    if depth == 1 {
                        pattern.push(ch);
                    }
                }
            }
            previous = ch;
        }
        actions
    }

    #[test]
    fn documented_categories_are_each_mapped_once() {
        for category in DOCUMENTED_CATEGORIES {
            let entry = ACTION_CATEGORIES
                .iter()
                .find(|(name, _)| name == category)
                .unwrap_or_else(|| panic!("category {category} is not mapped"));
            assert!(!entry.1.is_empty(), "category {category} covers no action");
        }
        assert_eq!(
            ACTION_CATEGORIES.len(),
            DOCUMENTED_CATEGORIES.len(),
            "the table has a category the docs do not document"
        );
    }

    #[test]
    fn mapped_actions_are_unique() {
        let mut seen = HashSet::new();
        for (_, actions) in ACTION_CATEGORIES {
            for action in *actions {
                assert!(
                    seen.insert(*action),
                    "{action} is mapped in more than one category"
                );
            }
        }
    }

    #[test]
    fn bidi_dispatch_lists_its_actions() {
        let actions = bidi_dispatch_actions(include_str!("bidi/actions.rs"));
        assert!(
            actions.len() > 70,
            "only {} BiDi actions parsed from the invocation",
            actions.len()
        );
        for action in [
            "navigate",
            "evaluate",
            "snapshot",
            "waitfordownload",
            "useragent",
        ] {
            assert!(
                actions.iter().any(|name| name == action),
                "{action} missing from the BiDi dispatch"
            );
        }
    }

    #[test]
    fn every_dispatched_action_is_classified() {
        let dispatched = dispatched_actions();
        assert!(
            dispatched.len() > 150,
            "only {} actions parsed from the dispatch",
            dispatched.len()
        );
        for action in &dispatched {
            let categorized = action_category(action).is_some();
            let uncategorized = UNCATEGORIZED_ACTIONS.contains(&action.as_str());
            assert!(
                categorized || uncategorized,
                "{action} is neither in a category nor listed as uncategorized"
            );
            assert!(
                !(categorized && uncategorized),
                "{action} is in a category and listed as uncategorized"
            );
        }
        for action in UNCATEGORIZED_ACTIONS {
            assert!(
                dispatched.iter().any(|name| name == action),
                "{action} is listed as uncategorized but is not dispatched"
            );
        }
    }

    #[test]
    fn category_names_are_case_insensitive() {
        assert_eq!(action_category("DblClick"), Some("click"));
        assert_eq!(action_category("EVALHANDLE"), Some("eval"));
        assert_eq!(action_category("no-such-action"), None);
    }

    #[test]
    fn docs_restrictive_example_allows_the_documented_actions() {
        let policy = parse_policy(
            r#"{"default":"deny","allow":["navigate","snapshot","click","scroll","wait","get"]}"#,
        );
        for action in [
            "click",
            "dblclick",
            "tap",
            "reload",
            "back",
            "screenshot",
            "pdf",
            "diff_snapshot",
            "scrollintoview",
            "waitforurl",
            "title",
            "url",
            "count",
            "isvisible",
            "getbyrole",
        ] {
            assert_eq!(
                policy.check(action),
                PolicyResult::Allow,
                "{action} should be allowed by its category"
            );
        }
        for action in [
            "eval",
            "evaluate",
            "evalhandle",
            "addscript",
            "addinitscript",
            "setcontent",
            "fill",
            "cookies_set",
            "upload",
            "download",
            "route",
            "hover",
        ] {
            assert!(
                matches!(policy.check(action), PolicyResult::Deny(_)),
                "{action} is outside the allowed categories"
            );
        }
    }

    #[test]
    fn denying_a_category_denies_every_action_it_covers() {
        let policy = parse_policy(r#"{"default":"allow","deny":["eval"]}"#);
        for action in [
            "eval",
            "evaluate",
            "evalhandle",
            "addscript",
            "addinitscript",
            "removeinitscript",
            "addstyle",
            "expose",
            "setcontent",
        ] {
            assert!(
                matches!(policy.check(action), PolicyResult::Deny(_)),
                "{action} should be denied with the eval category"
            );
        }
        assert_eq!(policy.check("click"), PolicyResult::Allow);
    }

    #[test]
    fn a_specific_action_deny_overrides_a_category_allow() {
        let policy =
            parse_policy(r#"{"default":"deny","allow":["eval"],"deny":["addinitscript"]}"#);
        assert_eq!(policy.check("evaluate"), PolicyResult::Allow);
        assert_eq!(policy.check("evalhandle"), PolicyResult::Allow);
        assert!(matches!(
            policy.check("addinitscript"),
            PolicyResult::Deny(_)
        ));
    }

    #[test]
    fn a_specific_action_allow_does_not_override_a_category_deny() {
        let policy = parse_policy(
            r#"{"default":"deny","allow":["eval","evaluate","addinitscript"],"deny":["eval"]}"#,
        );
        assert!(matches!(policy.check("evaluate"), PolicyResult::Deny(_)));
        assert!(matches!(
            policy.check("addinitscript"),
            PolicyResult::Deny(_)
        ));
    }

    #[test]
    fn a_policy_file_confirmation_matches_categories() {
        let policy = parse_policy(r#"{"default":"allow","allow":["title"],"confirm":["get"]}"#);
        assert_eq!(policy.check("title"), PolicyResult::RequiresConfirmation);
        assert_eq!(policy.check("click"), PolicyResult::Allow);
    }

    #[test]
    fn unmapped_actions_fall_back_to_their_exact_name() {
        let policy = parse_policy(r#"{"default":"deny","allow":["navigate"]}"#);
        assert!(matches!(
            policy.check("flow_write:1"),
            PolicyResult::Deny(_)
        ));
        assert!(matches!(policy.check("auth_login"), PolicyResult::Deny(_)));

        let policy = parse_policy(r#"{"default":"deny","allow":["flow_write:1","auth_login"]}"#);
        assert_eq!(policy.check("flow_write:1"), PolicyResult::Allow);
        assert_eq!(policy.check("auth_login"), PolicyResult::Allow);
    }

    #[test]
    fn policy_entries_compare_without_regard_to_case() {
        let policy = parse_policy(r#"{"default":"deny","allow":["Navigate","GET"]}"#);
        assert_eq!(policy.check("BACK"), PolicyResult::Allow);
        assert_eq!(policy.check("Title"), PolicyResult::Allow);
        assert!(matches!(policy.check("click"), PolicyResult::Deny(_)));

        let policy = parse_policy(r#"{"default":"allow","deny":["Eval"]}"#);
        assert!(matches!(policy.check("evalhandle"), PolicyResult::Deny(_)));
    }

    #[test]
    fn confirm_actions_match_categories() {
        let confirm = ConfirmActions::parse("get").unwrap();
        for action in ["title", "url", "count", "isvisible", "getbyrole"] {
            assert!(confirm.requires_confirmation(action), "{action}");
        }
        assert!(!confirm.requires_confirmation("click"));

        let confirm = ConfirmActions::parse("eval").unwrap();
        for action in ["eval", "evalhandle", "addinitscript"] {
            assert!(confirm.requires_confirmation(action), "{action}");
        }
        assert!(!confirm.requires_confirmation("screenshot"));

        let confirm = ConfirmActions::parse("click,navigate").unwrap();
        for action in ["dblclick", "tap", "back", "reload"] {
            assert!(confirm.requires_confirmation(action), "{action}");
        }
    }

    #[test]
    fn confirm_actions_match_exact_names_without_a_category() {
        let confirm = ConfirmActions::parse("flow_write:1").unwrap();
        assert!(confirm.requires_confirmation("flow_write:1"));
        assert!(!confirm.requires_confirmation("flow_write:2"));
        assert!(!confirm.requires_confirmation("click"));
    }

    #[test]
    fn keyboard_variants_answer_to_their_command_and_category() {
        assert_eq!(action_category("keyboard_type"), Some("fill"));
        assert_eq!(action_category("keyboard_key"), Some("interact"));

        // A `keyboard` entry covers both variants.
        let policy = parse_policy(r#"{"default":"allow","deny":["keyboard"]}"#);
        for action in ["keyboard_type", "keyboard_key"] {
            assert!(
                matches!(policy.check(action), PolicyResult::Deny(_)),
                "{action} answers to its command"
            );
        }
        let policy = parse_policy(r#"{"default":"deny","allow":["keyboard"]}"#);
        for action in ["keyboard_type", "keyboard_key"] {
            assert_eq!(policy.check(action), PolicyResult::Allow, "{action}");
        }

        // The categories keep the typing and key-event variants apart.
        let policy = parse_policy(r#"{"default":"deny","allow":["fill"]}"#);
        assert_eq!(policy.check("keyboard_type"), PolicyResult::Allow);
        assert!(matches!(
            policy.check("keyboard_key"),
            PolicyResult::Deny(_)
        ));
        let policy = parse_policy(r#"{"default":"deny","allow":["interact"]}"#);
        assert_eq!(policy.check("keyboard_key"), PolicyResult::Allow);
        assert!(matches!(
            policy.check("keyboard_type"),
            PolicyResult::Deny(_)
        ));

        let confirm = ConfirmActions::parse("keyboard").unwrap();
        assert!(confirm.requires_confirmation("keyboard_type"));
        assert!(confirm.requires_confirmation("keyboard_key"));
        let confirm = ConfirmActions::parse("fill").unwrap();
        assert!(confirm.requires_confirmation("keyboard_type"));
        assert!(!confirm.requires_confirmation("keyboard_key"));
    }

    #[test]
    fn every_subcommand_family_names_categorized_actions() {
        for (command, subactions) in ACTION_FAMILIES {
            assert!(!subactions.is_empty(), "{command} covers no action");
            for action in *subactions {
                assert!(
                    action_category(action).is_some(),
                    "{action} is in no category"
                );
            }
        }
    }

    #[test]
    fn test_policy_allow_whitelist() {
        let json = r#"{"allow": ["click", "type"], "deny": [], "confirm": []}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("click"), PolicyResult::Allow);
        assert_eq!(policy.check("type"), PolicyResult::Allow);
        assert!(matches!(policy.check("navigate"), PolicyResult::Deny(_)));
    }

    #[test]
    fn test_policy_empty_allow_allows_all() {
        let json = r#"{"allow": [], "deny": [], "confirm": []}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("anything"), PolicyResult::Allow);
    }

    #[test]
    fn test_policy_default_deny_empty_allow_denies_all() {
        let json = r#"{"default": "deny", "allow": []}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert!(matches!(policy.check("click"), PolicyResult::Deny(_)));
    }

    #[test]
    fn test_policy_fails_closed_on_load_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("policy.json");
        let path = file.to_string_lossy().to_string();
        let mut policy = ActionPolicy::from_path(&path);
        assert!(matches!(policy.check("evaluate"), PolicyResult::Deny(_)));
        assert_eq!(policy.check("close"), PolicyResult::Allow);

        fs::write(&file, r#"{"default": "allow"}"#).unwrap();
        policy.reload();
        assert_eq!(policy.check("evaluate"), PolicyResult::Allow);

        fs::write(&file, "{bad").unwrap();
        policy.reload();
        match policy.check("evaluate") {
            PolicyResult::Deny(r) => assert!(r.contains(&path)),
            other => panic!("expected deny, got {:?}", other),
        }

        fs::write(&file, r#"{"default": "allow"}"#).unwrap();
        policy.reload();
        assert_eq!(policy.check("evaluate"), PolicyResult::Allow);
    }

    #[test]
    fn strict_policy_validation_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let path_str = path.to_str().unwrap();

        for (raw, expected) in [
            (r#"{"default":"allow","dney":["click"]}"#, "unknown field"),
            (r#"{"default":"allow","default":"deny"}"#, "duplicate field"),
            (r#"{"default":"warn"}"#, "expected 'allow' or 'deny'"),
            (r#"{"default":null}"#, "expected a string"),
            (r#"[]"#, "expected a JSON object"),
        ] {
            fs::write(&path, raw).unwrap();
            let err = ActionPolicy::load(path_str).unwrap_err();
            assert!(err.contains(expected), "raw={raw} err={err}");
            let loaded = ActionPolicy::from_path(path_str);
            assert!(matches!(loaded.check("click"), PolicyResult::Deny(_)));
            assert_eq!(loaded.check("close"), PolicyResult::Allow);
        }
    }

    #[test]
    fn origins_patterns_validation_and_precedence() {
        assert!(OriginPattern::parse("https://*.example.com")
            .unwrap()
            .matches_origin("https://pay.example.com:443"));
        assert!(OriginPattern::parse("https://*.example.com")
            .unwrap()
            .matches_origin("https://example.com"));
        assert!(!OriginPattern::parse("https://*.example.com")
            .unwrap()
            .matches_origin("https://evil-example.com"));
        assert!(OriginPattern::parse("http://[::ffff:192.0.2.1]:8080")
            .unwrap()
            .matches_origin("http://[::ffff:c000:201]:8080"));
        assert!(OriginPattern::parse("https://pay.example.com:*")
            .unwrap()
            .matches_origin("https://pay.example.com:8443"));
        assert!(OriginPattern::parse("FILE://")
            .unwrap()
            .matches_origin("file://"));
        assert!(!OriginPattern::parse("*").unwrap().matches_origin("null"));
        for bad in [
            "",
            "https://a.com/p",
            "https://u@a.com",
            "https://a.com:abc",
            "https://*.127.0.0.1",
            "https://a*.com",
            "https://*.%2eexample.test",
            "file://host:443",
        ] {
            assert!(
                OriginPattern::parse(bad).is_err(),
                "expected error for {bad}"
            );
        }
        for bad_json in [
            r#"{"origins":{"https://a.com":{"deny":["click"]},"https://a.com":{"allow":["click"]}}}"#,
            r#"{"origins":{"https://a.com":[]}}"#,
            r#"{"origins":{"https://a.com":{"dney":["click"]}}}"#,
            r#"{"origins":{"https://a.com":{"deny":null}}}"#,
            r#"{"origins":null}"#,
        ] {
            assert!(
                ActionPolicy::from_json_str(bad_json).is_err(),
                "expected error for {bad_json}"
            );
        }
        let allow_policy = ActionPolicy::from_json_str(
            r#"{
            "default":"allow",
            "origins":{
                "https://*.example.com":{"allow":["snapshot"],"confirm":["click"]},
                "https://pay.example.com":{"deny":["eval"],"confirm":["click"]}
            }
        }"#,
        )
        .unwrap();
        assert_eq!(
            allow_policy.check_for_origin("snapshot", Some("https://pay.example.com")),
            PolicyResult::Allow
        );
        assert!(matches!(
            allow_policy.check_for_origin("click", Some("https://pay.example.com")),
            PolicyResult::Deny(_)
        ));
        assert!(matches!(
            allow_policy.check_for_origin("eval", Some("https://pay.example.com")),
            PolicyResult::Deny(_)
        ));
        assert_eq!(
            allow_policy.check_for_origin("click", Some("https://other.test")),
            PolicyResult::Allow
        );

        let deny_policy = ActionPolicy::from_json_str(
            r#"{
            "default":"deny",
            "origins":{"https://app.example.com":{"allow":["click"],"confirm":["fill"]}}
        }"#,
        )
        .unwrap();
        assert_eq!(
            deny_policy.check_for_origin("click", Some("https://app.example.com")),
            PolicyResult::Allow
        );
        assert_eq!(
            deny_policy.check_for_origin("fill", Some("https://app.example.com")),
            PolicyResult::RequiresConfirmation
        );
        assert!(matches!(
            deny_policy.check_for_origin("eval", Some("https://app.example.com")),
            PolicyResult::Deny(_)
        ));

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("origins.json");
        fs::write(
            &file,
            r#"{"origins":{"https://a.test":{"deny":["click"],"confirm":["fill"]}}}"#,
        )
        .unwrap();
        let loaded = ActionPolicy::load(file.to_str().unwrap()).unwrap();
        assert!(loaded.has_origins());
        assert!(matches!(
            loaded.check_for_origin("click", Some("https://a.test")),
            PolicyResult::Deny(_)
        ));
        assert_eq!(
            loaded.check_for_origin("fill", Some("https://a.test")),
            PolicyResult::RequiresConfirmation
        );
        assert_eq!(
            loaded.check_for_origin("snapshot", Some("https://a.test")),
            PolicyResult::Allow
        );
        assert_eq!(loaded.check("click"), PolicyResult::Allow);

        assert!(!allow_policy.any_origin_restricts("snapshot"));
        assert!(allow_policy.any_origin_restricts("click"));
        assert!(deny_policy.any_origin_restricts("snapshot"));

        let port_deny = ActionPolicy::from_json_str(
            r#"{"default":"allow","origins":{"http://127.0.0.1:18202":{"deny":["cookies_set"]}}}"#,
        )
        .unwrap();
        assert!(matches!(
            port_deny.cookie_domain_decision("cookies_set", ".127.0.0.1", false, &HashSet::new()),
            PolicyResult::Deny(_)
        ));

        let port_allow = ActionPolicy::from_json_str(
            r#"{"default":"deny","origins":{"https://app.test:8443":{"allow":["cookies_set"]}}}"#,
        )
        .unwrap();
        assert!(matches!(
            port_allow.cookie_domain_decision("cookies_set", "app.test", true, &HashSet::new()),
            PolicyResult::Deny(_)
        ));
        let portless_allow = ActionPolicy::from_json_str(
            r#"{"default":"deny","origins":{"https://app.test":{"allow":["cookies_set"]}}}"#,
        )
        .unwrap();
        assert_eq!(
            portless_allow.cookie_domain_decision("cookies_set", "app.test", true, &HashSet::new()),
            PolicyResult::Allow
        );
        let subdomain_deny = ActionPolicy::from_json_str(
            r#"{"default":"allow","origins":{"https://b.example.com":{"deny":["cookies_set"]}}}"#,
        )
        .unwrap();
        assert!(matches!(
            subdomain_deny.cookie_domain_decision(
                "cookies_set",
                ".example.com",
                true,
                &HashSet::new()
            ),
            PolicyResult::Deny(_)
        ));
        let subdomain_allow = ActionPolicy::from_json_str(
            r#"{"default":"deny","origins":{"https://a.example.com":{"allow":["cookies_set"]}}}"#,
        )
        .unwrap();
        assert!(matches!(
            subdomain_allow.cookie_domain_decision(
                "cookies_set",
                ".example.com",
                true,
                &HashSet::new()
            ),
            PolicyResult::Deny(_)
        ));
    }
}
