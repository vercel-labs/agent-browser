use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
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
    list.is_some_and(|entries| entries.iter().any(|entry| entry_matches(entry, action)))
}

/// Per-origin overrides from the policy file's `origins` table.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct OriginRule {
    pub allow: Option<Vec<String>>,
    pub deny: Option<Vec<String>>,
    pub confirm: Option<Vec<String>>,
}

const ORIGIN_RULE_FIELDS: &[&str] = &["allow", "deny", "confirm"];

impl<'de> Deserialize<'de> for OriginRule {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OriginRuleVisitor;

        impl<'de> Visitor<'de> for OriginRuleVisitor {
            type Value = OriginRule;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an origins rule object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut allow: Option<Option<Vec<String>>> = None;
                let mut deny: Option<Option<Vec<String>>> = None;
                let mut confirm: Option<Option<Vec<String>>> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "allow" => {
                            if allow.is_some() {
                                return Err(de::Error::duplicate_field("allow"));
                            }
                            allow = Some(map.next_value()?);
                        }
                        "deny" => {
                            if deny.is_some() {
                                return Err(de::Error::duplicate_field("deny"));
                            }
                            deny = Some(map.next_value()?);
                        }
                        "confirm" => {
                            if confirm.is_some() {
                                return Err(de::Error::duplicate_field("confirm"));
                            }
                            confirm = Some(map.next_value()?);
                        }
                        other => {
                            return Err(de::Error::unknown_field(other, ORIGIN_RULE_FIELDS));
                        }
                    }
                }
                Ok(OriginRule {
                    allow: allow.flatten(),
                    deny: deny.flatten(),
                    confirm: confirm.flatten(),
                })
            }
        }

        deserializer.deserialize_map(OriginRuleVisitor)
    }
}

/// A parsed key of the policy file's `origins` table, matched against page origins.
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

enum ParsedOrigin {
    File,
    Tuple {
        scheme: String,
        host: String,
        port: Option<u16>,
    },
}

impl OriginPattern {
    /// Parses an origin pattern, rejecting paths, queries, fragments, credentials, and malformed hosts or ports.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("origin pattern is empty".to_string());
        }
        if raw.chars().any(char::is_whitespace) {
            return Err("origin pattern contains whitespace".to_string());
        }
        if raw == "*" {
            return Ok(Self {
                raw: raw.to_string(),
                kind: OriginKind::Any,
            });
        }
        if raw == "file://" {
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
                if rest.is_empty() {
                    return Err("origin pattern has an empty host".to_string());
                }
                reject_authority_extras(rest)?;
                let (host, port) = split_authority(rest)?;
                let port = match port {
                    None => PortPattern::Default,
                    Some(port) => parse_port_pattern(port)?,
                };
                OriginKind::Scheme {
                    scheme: scheme.to_ascii_lowercase(),
                    host: parse_host_pattern(host)?,
                    port,
                }
            }
            None => {
                reject_authority_extras(raw)?;
                let (host, port) = split_authority(raw)?;
                let port = match port {
                    None => PortPattern::Any,
                    Some(port) => parse_port_pattern(port)?,
                };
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
        match &self.kind {
            OriginKind::Any => parse_origin(origin).is_some(),
            OriginKind::File => origin == "file://",
            OriginKind::Scheme { scheme, host, port } => match parse_origin(origin) {
                Some(ParsedOrigin::Tuple {
                    scheme: origin_scheme,
                    host: origin_host,
                    port: origin_port,
                }) => {
                    origin_scheme == *scheme
                        && host_matches(host, &origin_host)
                        && scheme_port_matches(scheme, *port, origin_port)
                }
                _ => false,
            },
            OriginKind::Host { host, port } => match parse_origin(origin) {
                Some(ParsedOrigin::Tuple {
                    scheme: origin_scheme,
                    host: origin_host,
                    port: origin_port,
                }) => {
                    host_matches(host, &origin_host)
                        && host_port_matches(&origin_scheme, *port, origin_port)
                }
                _ => false,
            },
        }
    }

    /// The pattern text as it appeared in the policy file.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// A serializable view of this pattern for isolated-world bootstrap scripts.
    pub(crate) fn to_spec(&self) -> OriginPatternSpec {
        let mut spec = OriginPatternSpec {
            any: false,
            file: false,
            scheme: None,
            host_exact: None,
            host_suffix: None,
            host_any: false,
            port_any: false,
            port_exact: None,
            port_default: false,
        };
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
            HostPattern::Any => spec.host_any = true,
            HostPattern::Suffix(suffix) => spec.host_suffix = Some(suffix.clone()),
            HostPattern::Exact(exact) => spec.host_exact = Some(exact.clone()),
        }
        match port {
            PortPattern::Any => spec.port_any = true,
            PortPattern::Default => spec.port_default = true,
            PortPattern::Exact(port) => spec.port_exact = Some(*port),
        }
        spec
    }
}

/// Serializable representation of a parsed origin pattern for isolated-world bootstrap scripts.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OriginPatternSpec {
    pub(crate) any: bool,
    pub(crate) file: bool,
    pub(crate) scheme: Option<String>,
    pub(crate) host_exact: Option<String>,
    pub(crate) host_suffix: Option<String>,
    pub(crate) host_any: bool,
    pub(crate) port_any: bool,
    pub(crate) port_exact: Option<u16>,
    pub(crate) port_default: bool,
}

fn valid_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

fn reject_authority_extras(authority: &str) -> Result<(), String> {
    for (ch, label) in [
        ('/', "path"),
        ('?', "query"),
        ('#', "fragment"),
        ('@', "credentials"),
    ] {
        if authority.contains(ch) {
            return Err(format!("origin pattern must not carry a {}", label));
        }
    }
    Ok(())
}

fn split_authority(authority: &str) -> Result<(&str, Option<&str>), String> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((host, after)) = rest.split_once(']') else {
            return Err("unterminated IPv6 address".to_string());
        };
        let port = if after.is_empty() {
            None
        } else if let Some(port) = after.strip_prefix(':') {
            if port.is_empty() {
                return Err("origin pattern has an empty port".to_string());
            }
            Some(port)
        } else {
            return Err("unexpected characters after IPv6 address".to_string());
        };
        return Ok((&authority[..host.len() + 2], port));
    }
    if authority.matches(':').count() > 1 {
        return Err("IPv6 addresses must be bracketed".to_string());
    }
    if let Some((host, port)) = authority.split_once(':') {
        if host.is_empty() {
            return Err("origin pattern has an empty host".to_string());
        }
        if port.is_empty() {
            return Err("origin pattern has an empty port".to_string());
        }
        return Ok((host, Some(port)));
    }
    if authority.is_empty() {
        return Err("origin pattern has an empty host".to_string());
    }
    Ok((authority, None))
}

fn parse_host_pattern(host: &str) -> Result<HostPattern, String> {
    if host == "*" {
        return Ok(HostPattern::Any);
    }
    if let Some(suffix) = host.strip_prefix("*.") {
        if suffix.is_empty() {
            return Err("wildcard host has an empty suffix".to_string());
        }
        if suffix.contains('*') {
            return Err("wildcard host has more than one '*'".to_string());
        }
        if suffix.starts_with('.') || suffix.ends_with('.') {
            return Err("wildcard host suffix has a leading or trailing dot".to_string());
        }
        let canonical = match url::Host::parse(suffix) {
            Ok(url::Host::Domain(domain)) => domain,
            _ => return Err(format!("wildcard host '{}' must name a domain", host)),
        };
        return Ok(HostPattern::Suffix(canonical));
    }
    if host.contains('*') {
        return Err(format!("malformed wildcard in host '{}'", host));
    }
    Ok(HostPattern::Exact(canonical_host(host)?))
}

fn canonical_host(host: &str) -> Result<String, String> {
    url::Host::parse(host)
        .map(|host| host.to_string())
        .map_err(|_| format!("invalid host '{}'", host))
}

fn parse_port_pattern(port: &str) -> Result<PortPattern, String> {
    if port == "*" {
        return Ok(PortPattern::Any);
    }
    Ok(PortPattern::Exact(parse_port_number(port)?))
}

fn parse_port_number(port: &str) -> Result<u16, String> {
    if port.is_empty() || !port.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(format!("invalid port '{}'", port));
    }
    port.parse::<u16>()
        .map_err(|_| format!("invalid port '{}'", port))
}

fn parse_origin(origin: &str) -> Option<ParsedOrigin> {
    if origin.is_empty() || origin.eq_ignore_ascii_case("null") || origin == "://" {
        return None;
    }
    if origin.chars().any(char::is_whitespace) {
        return None;
    }
    if origin == "file://" {
        return Some(ParsedOrigin::File);
    }
    let (scheme, rest) = origin.split_once("://")?;
    if !valid_scheme(scheme) || rest.is_empty() {
        return None;
    }
    reject_authority_extras(rest).ok()?;
    let (host, port) = split_authority(rest).ok()?;
    if host.contains('*') {
        return None;
    }
    let host = canonical_host(host).ok()?;
    let port = match port {
        Some(port) => {
            if port == "*" {
                return None;
            }
            Some(parse_port_number(port).ok()?)
        }
        None => None,
    };
    let scheme = scheme.to_ascii_lowercase();
    let port = normalize_default_port(&scheme, port);
    Some(ParsedOrigin::Tuple { scheme, host, port })
}

fn default_scheme_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        "ftp" => Some(21),
        _ => None,
    }
}

fn normalize_default_port(scheme: &str, port: Option<u16>) -> Option<u16> {
    match port {
        Some(port) if default_scheme_port(scheme) == Some(port) => None,
        other => other,
    }
}

fn host_matches(pattern: &HostPattern, host: &str) -> bool {
    match pattern {
        HostPattern::Any => true,
        HostPattern::Exact(expected) => host == expected,
        HostPattern::Suffix(suffix) => host == suffix || host.ends_with(&format!(".{}", suffix)),
    }
}

fn scheme_port_matches(scheme: &str, pattern: PortPattern, origin_port: Option<u16>) -> bool {
    match pattern {
        PortPattern::Any => true,
        PortPattern::Default => origin_port.is_none(),
        PortPattern::Exact(port) => normalize_default_port(scheme, Some(port)) == origin_port,
    }
}

fn host_port_matches(scheme: &str, pattern: PortPattern, origin_port: Option<u16>) -> bool {
    match pattern {
        PortPattern::Any | PortPattern::Default => true,
        PortPattern::Exact(port) => {
            origin_port == Some(port)
                || (origin_port.is_none() && default_scheme_port(scheme) == Some(port))
        }
    }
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

fn serialize_origins<S>(
    origins: &[(OriginPattern, OriginRule)],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeMap;

    let mut map = serializer.serialize_map(Some(origins.len()))?;
    for (pattern, rule) in origins {
        map.serialize_entry(pattern.raw(), rule)?;
    }
    map.end()
}

fn deserialize_origins<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<(String, OriginRule)>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OriginsVisitor;

    impl<'de> Visitor<'de> for OriginsVisitor {
        type Value = Option<Vec<(String, OriginRule)>>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("an origins object")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut seen = HashSet::new();
            let mut origins = Vec::new();
            while let Some((key, rule)) = map.next_entry::<String, OriginRule>()? {
                if !seen.insert(key.clone()) {
                    return Err(de::Error::custom(format!(
                        "duplicate origin pattern '{}'",
                        key
                    )));
                }
                origins.push((key, rule));
            }
            Ok(Some(origins))
        }
    }

    deserializer.deserialize_map(OriginsVisitor)
}

/// Policy configuration loaded from a JSON file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(try_from = "RawActionPolicy")]
pub struct ActionPolicy {
    #[serde(skip)]
    path: PathBuf,
    #[serde(skip)]
    load_error: Option<String>,
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    allow: Option<Vec<String>>,
    #[serde(default)]
    deny: Option<Vec<String>>,
    #[serde(default)]
    confirm: Option<Vec<String>>,
    #[serde(
        rename = "origins",
        serialize_with = "serialize_origins",
        skip_serializing_if = "Vec::is_empty"
    )]
    parsed_origins: Vec<(OriginPattern, OriginRule)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawActionPolicy {
    #[serde(default)]
    default: Option<String>,
    #[serde(default)]
    allow: Option<Vec<String>>,
    #[serde(default)]
    deny: Option<Vec<String>>,
    #[serde(default)]
    confirm: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_origins")]
    origins: Option<Vec<(String, OriginRule)>>,
}

impl TryFrom<RawActionPolicy> for ActionPolicy {
    type Error = String;

    fn try_from(raw: RawActionPolicy) -> Result<Self, Self::Error> {
        if let Some(default) = raw.default.as_deref() {
            if !default.eq_ignore_ascii_case("allow") && !default.eq_ignore_ascii_case("deny") {
                return Err(format!(
                    "invalid 'default' value '{}': expected 'allow' or 'deny'",
                    default
                ));
            }
        }
        let mut parsed_origins = Vec::new();
        if let Some(origins) = &raw.origins {
            for (pattern, rule) in origins {
                let parsed = OriginPattern::parse(pattern)
                    .map_err(|error| format!("invalid origin pattern '{}': {}", pattern, error))?;
                parsed_origins.push((parsed, rule.clone()));
            }
        }
        Ok(ActionPolicy {
            path: PathBuf::new(),
            load_error: None,
            default: raw.default,
            allow: raw.allow,
            deny: raw.deny,
            confirm: raw.confirm,
            parsed_origins,
        })
    }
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
    /// Load policy from a JSON file at the given path.
    pub fn load(path: &str) -> Result<Self, String> {
        let path_buf = PathBuf::from(path);
        let contents = fs::read_to_string(&path_buf)
            .map_err(|e| format!("Failed to read policy file: {}", e))?;
        let mut policy: ActionPolicy =
            serde_json::from_str(&contents).map_err(|e| format!("Invalid policy JSON: {}", e))?;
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

    /// Check an action against the global policy and any origin rules matching `origin`.
    pub fn check_for_origin(&self, action: &str, origin: Option<&str>) -> PolicyResult {
        if let Some(err) = &self.load_error {
            if action == "close" {
                return PolicyResult::Allow;
            }
            return PolicyResult::Deny(format!("action policy failed to load: {}", err));
        }

        if self.is_globally_denied(action) {
            return PolicyResult::Deny(format!("Action '{}' is denied by policy", action));
        }

        let matching: Vec<(&OriginPattern, &OriginRule)> = match origin {
            Some(origin) => self
                .parsed_origins
                .iter()
                .filter(|(pattern, _)| pattern.matches_origin(origin))
                .map(|(pattern, rule)| (pattern, rule))
                .collect(),
            None => Vec::new(),
        };

        if let Some(origin) = origin {
            if let Some((pattern, _)) = matching.iter().find(|(_, rule)| {
                rule.deny
                    .as_ref()
                    .is_some_and(|deny| deny.iter().any(|entry| entry_matches(entry, action)))
            }) {
                return PolicyResult::Deny(format!(
                    "Action '{}' is denied by policy for origin '{}' (matched '{}')",
                    action,
                    origin,
                    pattern.raw()
                ));
            }
        }

        let globally_confirmed = self
            .confirm
            .as_ref()
            .is_some_and(|confirm| confirm.iter().any(|entry| entry_matches(entry, action)));

        if !self.is_default_deny() {
            let mut confirmation = false;
            for (pattern, rule) in &matching {
                if rule
                    .confirm
                    .as_ref()
                    .is_some_and(|confirm| confirm.iter().any(|entry| entry_matches(entry, action)))
                {
                    confirmation = true;
                    continue;
                }
                if let Some(allow) = &rule.allow {
                    if !allow.is_empty() && !allow.iter().any(|entry| entry_matches(entry, action))
                    {
                        return PolicyResult::Deny(format!(
                            "Action '{}' is not in the allow list for origin '{}' (matched '{}')",
                            action,
                            origin.unwrap_or_default(),
                            pattern.raw()
                        ));
                    }
                }
            }
            if confirmation || globally_confirmed {
                return PolicyResult::RequiresConfirmation;
            }
            return PolicyResult::Allow;
        }

        let origin_confirmed = matching.iter().any(|(_, rule)| {
            rule.confirm
                .as_ref()
                .is_some_and(|confirm| confirm.iter().any(|entry| entry_matches(entry, action)))
        });
        if globally_confirmed || origin_confirmed {
            return PolicyResult::RequiresConfirmation;
        }
        let globally_allowed = self
            .allow
            .as_ref()
            .is_some_and(|allow| allow.iter().any(|entry| entry_matches(entry, action)));
        let origin_allowed = matching.iter().any(|(_, rule)| {
            rule.allow
                .as_ref()
                .is_some_and(|allow| allow.iter().any(|entry| entry_matches(entry, action)))
        });
        if globally_allowed || origin_allowed {
            return PolicyResult::Allow;
        }

        PolicyResult::Deny(match origin {
            Some(origin) => {
                if self.allow.as_ref().is_some_and(|allow| !allow.is_empty()) {
                    format!(
                        "Action '{}' is not in the allow list for origin '{}'",
                        action, origin
                    )
                } else {
                    format!(
                        "Action '{}' denied: default policy is deny for origin '{}'",
                        action, origin
                    )
                }
            }
            None => {
                if self.allow.as_ref().is_some_and(|allow| !allow.is_empty()) {
                    format!("Action '{}' is not in the allow list", action)
                } else {
                    format!("Action '{}' denied: default policy is deny", action)
                }
            }
        })
    }

    /// Whether the policy carries any per-origin rules.
    pub fn has_origins(&self) -> bool {
        !self.parsed_origins.is_empty()
    }

    /// Whether the policy file failed to load and every action except `close` is denied.
    pub fn has_load_error(&self) -> bool {
        self.load_error.is_some()
    }

    /// Whether the global deny list covers `action`, which no origin rule can override.
    pub fn is_globally_denied(&self, action: &str) -> bool {
        self.deny
            .as_ref()
            .is_some_and(|deny| deny.iter().any(|entry| entry_matches(entry, action)))
    }

    /// Whether the policy can deny or require confirmation for `action` on some origin.
    pub fn could_be_restricted_by_origin(&self, action: &str) -> bool {
        if self.check(action) != PolicyResult::Allow {
            return true;
        }
        self.parsed_origins.iter().any(|(_, rule)| {
            rule.deny
                .as_ref()
                .is_some_and(|deny| deny.iter().any(|entry| entry_matches(entry, action)))
                || rule
                    .confirm
                    .as_ref()
                    .is_some_and(|confirm| confirm.iter().any(|entry| entry_matches(entry, action)))
                || rule.allow.as_ref().is_some_and(|allow| {
                    !allow.is_empty() && !allow.iter().any(|entry| entry_matches(entry, action))
                })
        })
    }

    /// Whether `action` can be allowed or confirmed on some origin or globally.
    pub fn could_be_allowed_or_confirmed(&self, action: &str) -> bool {
        if self.load_error.is_some() {
            return action == "close";
        }
        if self.is_globally_denied(action) {
            return false;
        }
        if !matches!(self.check(action), PolicyResult::Deny(_)) {
            return true;
        }
        let covers = |entries: &Option<Vec<String>>| {
            entries
                .as_ref()
                .is_some_and(|list| list.iter().any(|entry| entry_matches(entry, action)))
        };
        self.parsed_origins
            .iter()
            .any(|(_, rule)| covers(&rule.allow) || covers(&rule.confirm))
    }

    /// The parsed origin patterns with their rules in policy file order.
    pub(crate) fn origin_rules(&self) -> &[(OriginPattern, OriginRule)] {
        &self.parsed_origins
    }

    /// Whether the policy denies actions not explicitly allowed.
    pub(crate) fn is_default_deny(&self) -> bool {
        self.default
            .as_deref()
            .map(|d| d.eq_ignore_ascii_case("deny"))
            .unwrap_or(false)
            || (self.default.is_none() && self.allow.as_ref().is_some_and(|a| !a.is_empty()))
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
    fn every_mapped_action_belongs_to_its_category() {
        let mut seen = HashSet::new();
        for (category, actions) in ACTION_CATEGORIES {
            for action in *actions {
                assert!(
                    seen.insert(*action),
                    "{action} is mapped in more than one category"
                );
                assert_eq!(
                    action_category(action),
                    Some(*category),
                    "{action} does not resolve to {category}"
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
                assert_eq!(action_family(action), Some(*command));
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
    fn test_policy_deny() {
        let json = r#"{"allow": [], "deny": ["delete"], "confirm": []}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert!(matches!(policy.check("delete"), PolicyResult::Deny(_)));
    }

    #[test]
    fn test_policy_confirm() {
        let json = r#"{"allow": [], "deny": [], "confirm": ["submit"]}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("submit"), PolicyResult::RequiresConfirmation);
    }

    #[test]
    fn test_policy_deny_takes_precedence() {
        let json = r#"{"allow": ["danger"], "deny": ["danger"], "confirm": []}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert!(matches!(policy.check("danger"), PolicyResult::Deny(_)));
    }

    #[test]
    fn test_policy_confirm_takes_precedence_over_allow() {
        let json = r#"{"allow": ["submit"], "deny": [], "confirm": ["submit"]}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("submit"), PolicyResult::RequiresConfirmation);
    }

    #[test]
    fn test_policy_empty_allow_allows_all() {
        let json = r#"{"allow": [], "deny": [], "confirm": []}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("anything"), PolicyResult::Allow);
    }

    #[test]
    fn test_policy_missing_allow_allows_all() {
        let json = r#"{"deny": []}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("anything"), PolicyResult::Allow);
    }

    #[test]
    fn test_policy_default_allow() {
        let json = r#"{"default": "allow", "deny": ["navigate"]}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("click"), PolicyResult::Allow);
        assert!(matches!(policy.check("navigate"), PolicyResult::Deny(_)));
    }

    #[test]
    fn test_policy_default_deny() {
        let json = r#"{"default": "deny", "allow": ["click"]}"#;
        let policy: ActionPolicy = serde_json::from_str(json).unwrap();
        assert_eq!(policy.check("click"), PolicyResult::Allow);
        assert!(matches!(policy.check("navigate"), PolicyResult::Deny(_)));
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
    fn test_confirm_actions_parse() {
        let ca = ConfirmActions::parse("navigate,click,fill").unwrap();
        assert!(ca.requires_confirmation("navigate"));
        assert!(ca.requires_confirmation("click"));
        assert!(ca.requires_confirmation("fill"));
        assert!(!ca.requires_confirmation("screenshot"));
    }

    fn policy_from_value(value: serde_json::Value) -> Result<ActionPolicy, String> {
        serde_json::from_value(value).map_err(|error| error.to_string())
    }

    fn policy_with_origins(origins: serde_json::Value, body: serde_json::Value) -> ActionPolicy {
        let mut value = body;
        value["origins"] = origins;
        policy_from_value(value).unwrap()
    }

    fn pattern(raw: &str) -> OriginPattern {
        OriginPattern::parse(raw).unwrap()
    }

    #[test]
    fn unknown_top_level_key_is_rejected() {
        let error = policy_from_value(serde_json::json!({
            "default": "allow",
            "unknown": ["click"]
        }))
        .unwrap_err();
        assert!(error.contains("unknown"), "{error}");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let path = path.to_string_lossy().to_string();
        fs::write(&path, r#"{"default":"allow","unknown":["click"]}"#).unwrap();
        let error = ActionPolicy::load(&path).unwrap_err();
        assert!(error.contains("unknown"), "{error}");
        let policy = ActionPolicy::from_path(&path);
        assert!(policy.load_error.is_some());
        assert_eq!(policy.check("close"), PolicyResult::Allow);
        assert!(matches!(policy.check("click"), PolicyResult::Deny(_)));
    }

    #[test]
    fn unknown_origin_rule_key_is_rejected() {
        let error = policy_from_value(serde_json::json!({
            "origins": { "https://pay.example": { "allow": ["click"], "permit": ["fill"] } }
        }))
        .unwrap_err();
        assert!(error.contains("permit"), "{error}");
    }

    #[test]
    fn duplicate_origin_pattern_is_rejected() {
        let json = r#"{"origins":{"https://pay.example":{"deny":["click"]},"https://pay.example":{"allow":["click"]}}}"#;
        let error = serde_json::from_str::<ActionPolicy>(json)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("duplicate origin pattern 'https://pay.example'"),
            "{error}"
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        fs::write(&path, json).unwrap();
        let path = path.to_string_lossy().to_string();
        let error = ActionPolicy::load(&path).unwrap_err();
        assert!(error.contains("duplicate origin pattern"), "{error}");
        let policy = ActionPolicy::from_path(&path);
        assert_eq!(policy.check("close"), PolicyResult::Allow);
        assert!(matches!(policy.check("click"), PolicyResult::Deny(_)));
    }

    #[test]
    fn origins_array_and_duplicate_rule_fields_are_rejected() {
        for json in [
            r#"{"origins":[]}"#,
            r#"{"origins":{"https://pay.example":[]}}"#,
            r#"{"origins":{"https://pay.example":{"deny":["click"],"deny":["fill"]}}}"#,
        ] {
            assert!(
                serde_json::from_str::<ActionPolicy>(json).is_err(),
                "{json} should be rejected"
            );
        }
        let error =
            serde_json::from_str::<ActionPolicy>(r#"{"origins":{"https://pay.example":[]}}"#)
                .unwrap_err()
                .to_string();
        assert!(error.contains("invalid type: sequence"), "{error}");
        let error = serde_json::from_str::<ActionPolicy>(
            r#"{"origins":{"https://pay.example":{"deny":["click"],"deny":["fill"]}}}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("duplicate field `deny`"), "{error}");
    }

    #[test]
    fn load_accepts_valid_origins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        fs::write(
            &path,
            r#"{"origins":{"https://pay.example":{"deny":["click"]}}}"#,
        )
        .unwrap();
        let path = path.to_string_lossy().to_string();
        let policy = ActionPolicy::load(&path).unwrap();
        assert_eq!(policy.check("close"), PolicyResult::Allow);
        assert_eq!(policy.check("click"), PolicyResult::Allow);
        assert!(matches!(
            policy.check_for_origin("click", Some("https://pay.example")),
            PolicyResult::Deny(_)
        ));
    }

    #[test]
    fn invalid_default_value_is_rejected() {
        let error = policy_from_value(serde_json::json!({ "default": "maybe" })).unwrap_err();
        assert!(error.contains("default"), "{error}");
        for valid in ["allow", "deny", "ALLOW", "Deny"] {
            assert!(policy_from_value(serde_json::json!({ "default": valid })).is_ok());
        }
    }

    #[test]
    fn invalid_origin_patterns_are_rejected() {
        for raw in [
            "",
            "https://",
            "https://pay.example/path",
            "https://pay.example?query=1",
            "https://pay.example#fragment",
            "https://user@pay.example",
            "https://pay.example:99999",
            "https://pay.example:",
            "https://pay.example :80",
            "https://*.pay.example/path",
            "https://*pay.example",
            "https://*.",
            "*.pay.example.",
            "pay.example:abc",
            "[::1",
            "http://[::1]junk",
            "a:://b",
        ] {
            assert!(OriginPattern::parse(raw).is_err(), "{raw}");
            let mut origins = serde_json::Map::new();
            origins.insert(raw.to_string(), serde_json::json!({ "deny": ["click"] }));
            let error = policy_from_value(serde_json::json!({ "origins": origins })).unwrap_err();
            assert!(error.contains("origin pattern"), "{raw}: {error}");
        }
    }

    #[test]
    fn origin_patterns_match_origins() {
        assert!(pattern("*").matches_origin("https://pay.example"));
        assert!(pattern("*").matches_origin("file://"));
        assert!(!pattern("*").matches_origin(""));

        let file = pattern("file://");
        assert!(file.matches_origin("file://"));
        assert!(!file.matches_origin("https://pay.example"));

        let exact = pattern("https://pay.example");
        assert!(exact.matches_origin("https://pay.example"));
        assert!(exact.matches_origin("https://pay.example:443"));
        assert!(exact.matches_origin("HTTPS://PAY.EXAMPLE"));
        assert!(!exact.matches_origin("https://pay.example:8443"));
        assert!(!exact.matches_origin("http://pay.example"));
        assert!(!exact.matches_origin("https://other.example"));
        assert!(!exact.matches_origin("https://pay.example/path"));
        assert!(!exact.matches_origin("null"));
        assert!(!exact.matches_origin(""));

        let https_port = pattern("https://pay.example:443");
        assert!(https_port.matches_origin("https://pay.example"));
        assert!(https_port.matches_origin("https://pay.example:443"));
        assert!(!https_port.matches_origin("https://pay.example:8443"));

        let distinct_port = pattern("https://pay.example:8443");
        assert!(distinct_port.matches_origin("https://pay.example:8443"));
        assert!(!distinct_port.matches_origin("https://pay.example"));
        assert!(!distinct_port.matches_origin("http://pay.example:8443"));

        let any_port = pattern("https://pay.example:*");
        assert!(any_port.matches_origin("https://pay.example"));
        assert!(any_port.matches_origin("https://pay.example:8443"));
        assert!(!any_port.matches_origin("http://pay.example:8443"));

        let subdomain = pattern("https://*.pay.example");
        assert!(subdomain.matches_origin("https://pay.example"));
        assert!(subdomain.matches_origin("https://api.pay.example"));
        assert!(subdomain.matches_origin("https://deep.api.pay.example"));
        assert!(!subdomain.matches_origin("https://evilpay.example"));
        assert!(!subdomain.matches_origin("http://api.pay.example"));

        let any_host = pattern("https://*");
        assert!(any_host.matches_origin("https://anything.example"));
        assert!(!any_host.matches_origin("https://anything.example:8443"));

        let host = pattern("pay.example");
        assert!(host.matches_origin("http://pay.example"));
        assert!(host.matches_origin("https://pay.example"));
        assert!(host.matches_origin("http://pay.example:8080"));
        assert!(!host.matches_origin("http://other.example"));
        assert!(!host.matches_origin("file://"));

        let host_port = pattern("pay.example:8080");
        assert!(host_port.matches_origin("http://pay.example:8080"));
        assert!(!host_port.matches_origin("http://pay.example"));
        assert!(!host_port.matches_origin("http://pay.example:9090"));

        let host_default_port = pattern("pay.example:443");
        assert!(host_default_port.matches_origin("https://pay.example"));
        assert!(!host_default_port.matches_origin("http://pay.example"));

        let host_wildcard = pattern("*.pay.example");
        assert!(host_wildcard.matches_origin("http://api.pay.example"));
        assert!(host_wildcard.matches_origin("https://pay.example"));
        assert!(!host_wildcard.matches_origin("https://evilpay.example"));

        let host_any_port = pattern("pay.example:*");
        assert!(host_any_port.matches_origin("https://pay.example:8443"));
        assert!(host_any_port.matches_origin("http://pay.example"));

        let v6 = pattern("http://[::1]:8080");
        assert!(v6.matches_origin("http://[::1]:8080"));
        assert!(!v6.matches_origin("http://[::1]"));
        assert!(!v6.matches_origin("http://[::1]:9090"));

        let v6_default = pattern("http://[::1]");
        assert!(v6_default.matches_origin("http://[::1]"));
        assert!(v6_default.matches_origin("http://[::1]:80"));
        assert!(!v6_default.matches_origin("http://[::1]:8080"));

        let v6_any_port = pattern("[::1]:*");
        assert!(v6_any_port.matches_origin("https://[::1]:9443"));
        assert!(!v6_any_port.matches_origin("https://[::2]:9443"));

        let loopback = pattern("http://127.0.0.1");
        assert!(loopback.matches_origin("http://127.0.0.1"));
        assert!(loopback.matches_origin("http://127.0.0.1:80"));
        assert!(!loopback.matches_origin("http://127.0.0.1:8080"));

        let loopback_port = pattern("http://127.0.0.1:8080");
        assert!(loopback_port.matches_origin("http://127.0.0.1:8080"));
        assert!(!loopback_port.matches_origin("http://127.0.0.1"));
    }

    #[test]
    fn global_deny_overrides_origin_allow() {
        let policy = policy_with_origins(
            serde_json::json!({ "https://pay.example": { "allow": ["click"] } }),
            serde_json::json!({ "default": "allow", "deny": ["click"] }),
        );
        assert!(matches!(
            policy.check_for_origin("click", Some("https://pay.example")),
            PolicyResult::Deny(_)
        ));
    }

    #[test]
    fn origin_deny_overrides_global_allow() {
        let policy = policy_with_origins(
            serde_json::json!({ "https://pay.example": { "deny": ["click"] } }),
            serde_json::json!({ "default": "allow", "allow": ["click"] }),
        );
        match policy.check_for_origin("click", Some("https://pay.example")) {
            PolicyResult::Deny(reason) => {
                assert!(reason.contains("denied by policy for origin"), "{reason}");
                assert!(reason.contains("matched 'https://pay.example'"), "{reason}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
        assert_eq!(
            policy.check_for_origin("click", Some("https://other.example")),
            PolicyResult::Allow
        );
    }

    #[test]
    fn origin_confirm_asks_for_confirmation() {
        let policy = policy_with_origins(
            serde_json::json!({ "https://pay.example": { "confirm": ["click"] } }),
            serde_json::json!({ "default": "allow" }),
        );
        assert_eq!(
            policy.check_for_origin("click", Some("https://pay.example")),
            PolicyResult::RequiresConfirmation
        );
        assert_eq!(
            policy.check_for_origin("click", Some("https://other.example")),
            PolicyResult::Allow
        );
    }

    #[test]
    fn origin_allow_list_restricts_a_permissive_default() {
        let policy = policy_with_origins(
            serde_json::json!({ "https://pay.example": { "allow": ["snapshot", "get"] } }),
            serde_json::json!({ "default": "allow", "allow": ["snapshot", "get"] }),
        );
        assert_eq!(
            policy.check_for_origin("snapshot", Some("https://pay.example")),
            PolicyResult::Allow
        );
        assert_eq!(
            policy.check_for_origin("gettext", Some("https://pay.example")),
            PolicyResult::Allow
        );
        match policy.check_for_origin("fill", Some("https://pay.example")) {
            PolicyResult::Deny(reason) => {
                assert!(
                    reason.contains("not in the allow list for origin"),
                    "{reason}"
                );
                assert!(reason.contains("https://pay.example"), "{reason}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
        assert_eq!(
            policy.check_for_origin("fill", Some("https://other.example")),
            PolicyResult::Allow
        );
    }

    #[test]
    fn origin_allow_grant_overrides_a_default_deny() {
        let policy = policy_with_origins(
            serde_json::json!({ "https://pay.example": { "allow": ["click"] } }),
            serde_json::json!({ "default": "deny", "allow": ["snapshot"] }),
        );
        assert_eq!(
            policy.check_for_origin("click", Some("https://pay.example")),
            PolicyResult::Allow
        );
        match policy.check_for_origin("click", Some("https://other.example")) {
            PolicyResult::Deny(reason) => {
                assert!(reason.contains("not in the allow list"), "{reason}");
                assert!(reason.contains("other.example"), "{reason}");
            }
            other => panic!("expected deny, got {other:?}"),
        }
        assert_eq!(
            policy.check_for_origin("snapshot", Some("https://other.example")),
            PolicyResult::Allow
        );
    }

    #[test]
    fn check_without_origin_ignores_origin_rules() {
        let policy = policy_with_origins(
            serde_json::json!({ "https://pay.example": { "deny": ["click"] } }),
            serde_json::json!({ "default": "allow" }),
        );
        assert_eq!(policy.check("click"), PolicyResult::Allow);
        assert!(matches!(
            policy.check_for_origin("click", Some("https://pay.example")),
            PolicyResult::Deny(_)
        ));
    }

    #[test]
    fn multiple_matching_origin_patterns_take_the_strictest_rule() {
        let policy = policy_with_origins(
            serde_json::json!({
                "https://*.example.com": { "allow": ["click", "fill"], "confirm": ["hover"] },
                "https://pay.example.com": { "deny": ["click"], "confirm": ["fill", "hover"] }
            }),
            serde_json::json!({ "default": "allow" }),
        );
        assert!(matches!(
            policy.check_for_origin("click", Some("https://pay.example.com")),
            PolicyResult::Deny(_)
        ));
        assert_eq!(
            policy.check_for_origin("fill", Some("https://pay.example.com")),
            PolicyResult::RequiresConfirmation
        );
        assert_eq!(
            policy.check_for_origin("hover", Some("https://api.example.com")),
            PolicyResult::RequiresConfirmation
        );
        assert_eq!(
            policy.check_for_origin("fill", Some("https://api.example.com")),
            PolicyResult::Allow
        );

        let policy = policy_with_origins(
            serde_json::json!({
                "https://*.example.com": { "allow": ["click", "fill"] },
                "https://pay.example.com": { "allow": ["click"] }
            }),
            serde_json::json!({ "default": "allow" }),
        );
        assert!(matches!(
            policy.check_for_origin("fill", Some("https://pay.example.com")),
            PolicyResult::Deny(_)
        ));
        assert_eq!(
            policy.check_for_origin("click", Some("https://pay.example.com")),
            PolicyResult::Allow
        );

        let policy = policy_with_origins(
            serde_json::json!({
                "https://*.example.com": { "allow": ["click"] },
                "https://pay.example.com": { "allow": ["fill"] }
            }),
            serde_json::json!({ "default": "deny" }),
        );
        assert_eq!(
            policy.check_for_origin("fill", Some("https://pay.example.com")),
            PolicyResult::Allow
        );
        assert_eq!(
            policy.check_for_origin("click", Some("https://pay.example.com")),
            PolicyResult::Allow
        );
        assert!(matches!(
            policy.check_for_origin("fill", Some("https://api.example.com")),
            PolicyResult::Deny(_)
        ));
    }

    #[test]
    fn port_zero_matches_wildcard_ports() {
        assert!(pattern("*").matches_origin("http://localhost:0"));
        assert!(pattern("http://localhost:*").matches_origin("http://localhost:0"));
        assert!(pattern("http://localhost:0").matches_origin("http://localhost:0"));
        assert!(!pattern("http://localhost:0").matches_origin("http://localhost"));
    }

    #[test]
    fn ftp_default_port_matches() {
        assert!(pattern("ftp://files.example").matches_origin("ftp://files.example:21"));
        assert!(pattern("ftp://files.example").matches_origin("ftp://files.example"));
        assert!(pattern("ftp://files.example:21").matches_origin("ftp://files.example"));
        assert!(pattern("files.example:21").matches_origin("ftp://files.example"));
        assert!(!pattern("ftp://files.example").matches_origin("ftp://files.example:2121"));
    }

    #[test]
    fn ipv4_mapped_ipv6_matches_whatwg_canonical_form() {
        assert!(pattern("http://[::ffff:192.0.2.1]").matches_origin("http://[::ffff:c000:201]"));
        assert!(pattern("http://[::ffff:c000:201]").matches_origin("http://[::ffff:192.0.2.1]"));
        assert!(!pattern("http://[::ffff:192.0.2.1]").matches_origin("http://[::ffff:192.0.2.2]"));
    }

    #[test]
    fn origin_rule_confirm_takes_precedence_over_its_allow_list() {
        let policy = policy_with_origins(
            serde_json::json!({
                "https://pay.example": { "allow": ["snapshot"], "confirm": ["click"] }
            }),
            serde_json::json!({ "default": "allow" }),
        );
        assert_eq!(
            policy.check_for_origin("click", Some("https://pay.example")),
            PolicyResult::RequiresConfirmation
        );
        assert!(matches!(
            policy.check_for_origin("fill", Some("https://pay.example")),
            PolicyResult::Deny(_)
        ));
    }

    #[test]
    fn origin_rules_any_deny_beats_any_confirmation() {
        let policy = policy_with_origins(
            serde_json::json!({
                "https://*.example.com": { "confirm": ["click"] },
                "https://pay.example.com": { "allow": ["snapshot"] }
            }),
            serde_json::json!({ "default": "allow" }),
        );
        assert!(matches!(
            policy.check_for_origin("click", Some("https://pay.example.com")),
            PolicyResult::Deny(_)
        ));
        assert_eq!(
            policy.check_for_origin("click", Some("https://api.example.com")),
            PolicyResult::RequiresConfirmation
        );
    }

    #[test]
    fn global_confirm_does_not_override_origin_allow_denial() {
        let policy = policy_with_origins(
            serde_json::json!({
                "https://pay.example": { "allow": ["snapshot"] }
            }),
            serde_json::json!({ "default": "allow", "confirm": ["click"] }),
        );
        assert!(matches!(
            policy.check_for_origin("click", Some("https://pay.example")),
            PolicyResult::Deny(_)
        ));
        assert_eq!(
            policy.check_for_origin("click", Some("https://other.example")),
            PolicyResult::RequiresConfirmation
        );
    }

    #[test]
    fn empty_origin_allow_list_does_not_deny_under_a_permissive_default() {
        let policy = policy_with_origins(
            serde_json::json!({
                "https://pay.example": { "allow": [] }
            }),
            serde_json::json!({ "default": "allow" }),
        );
        assert_eq!(
            policy.check_for_origin("click", Some("https://pay.example")),
            PolicyResult::Allow
        );
    }

    #[test]
    fn action_policy_serializes_origins_from_parsed_rules() {
        let policy = policy_with_origins(
            serde_json::json!({
                "https://pay.example": { "deny": ["click"] }
            }),
            serde_json::json!({ "default": "allow" }),
        );
        let serialized = serde_json::to_value(&policy).unwrap();
        assert_eq!(
            serialized["origins"]["https://pay.example"]["deny"],
            serde_json::json!(["click"])
        );
        assert!(serialized.get("parsed_origins").is_none());
    }
}
