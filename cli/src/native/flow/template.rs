//! Placeholders in a saved request: `{{name}}` is a param and `{{@id.path}}`
//! a value from an earlier response.
//!
//! A template is parsed once into parts. Binding walks those parts and
//! appends each value as data, encoded for the slot it lands in, so text that
//! was inserted is never read as a placeholder again.

use super::*;

/// Where a value lands, which decides how it is encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// A URL query component or path segment.
    Url,
    /// An `application/x-www-form-urlencoded` body.
    Form,
    /// A string inside a JSON body; serialization escapes it.
    Json,
    /// Literal text: a header value or a body that is neither JSON nor a form.
    Raw,
    /// A multipart body, where a value must not end a part.
    Multipart,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Lit(String),
    Param(String),
    Ref { from: String, path: String },
}

pub fn parse(text: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut lit = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        let Some(len) = rest[start..].find("}}") else {
            break;
        };
        lit.push_str(&rest[..start]);
        let inner = &rest[start + 2..start + len];
        if !lit.is_empty() {
            parts.push(Part::Lit(std::mem::take(&mut lit)));
        }
        parts.push(match inner.strip_prefix('@') {
            Some(reference) => match reference.split_once('.') {
                Some((from, path)) => Part::Ref {
                    from: from.to_string(),
                    path: path.to_string(),
                },
                None => Part::Ref {
                    from: reference.to_string(),
                    path: String::new(),
                },
            },
            None => Part::Param(inner.to_string()),
        });
        rest = &rest[start + len + 2..];
    }
    lit.push_str(rest);
    if !lit.is_empty() {
        parts.push(Part::Lit(lit));
    }
    parts
}

fn encode(value: &str, slot: Slot) -> String {
    match slot {
        Slot::Url | Slot::Form => urlencoding::encode(value).into_owned(),
        Slot::Json | Slot::Raw | Slot::Multipart => value.to_string(),
    }
}

/// A value that could change the structure of a part it is written into as
/// is: a line break in a header, plain text or multipart body, or the
/// boundary of a multipart body.
fn breaks_structure(value: &str, slot: Slot, boundary: Option<&str>) -> Option<&'static str> {
    if !matches!(slot, Slot::Raw | Slot::Multipart) {
        return None;
    }
    if value.contains(['\r', '\n']) {
        return Some("a line break");
    }
    if boundary.is_some_and(|b| !b.is_empty() && value.contains(b)) {
        return Some("the multipart boundary");
    }
    None
}

fn refuse(what: &str, found: &str) -> String {
    format!(
        "{} has {}, which could break the structure of the request; nothing was sent",
        what, found
    )
}

/// Fill the params. Each value becomes literal data; references stay.
pub fn bind_params(
    parts: &[Part],
    slot: Slot,
    boundary: Option<&str>,
    params: &HashMap<String, String>,
) -> Result<Vec<Part>, String> {
    parts
        .iter()
        .map(|part| match part {
            Part::Param(name) => {
                let value = params
                    .get(name)
                    .ok_or_else(|| format!("missing --param {}", name))?;
                if let Some(found) = breaks_structure(value, slot, boundary) {
                    return Err(refuse(&format!("param {}", name), found));
                }
                Ok(Part::Lit(encode(value, slot)))
            }
            other => Ok(other.clone()),
        })
        .collect()
}

/// Fill the references from the responses received so far.
pub fn bind_refs(
    parts: &[Part],
    slot: Slot,
    boundary: Option<&str>,
    bodies: &HashMap<String, Value>,
) -> Result<String, String> {
    let mut out = String::new();
    for part in parts {
        match part {
            Part::Lit(text) => out.push_str(text),
            Part::Param(name) => out.push_str(&format!("{{{{{}}}}}", name)),
            Part::Ref { from, path } => {
                if path.is_empty() {
                    return Err(format!("bad reference {}", from));
                }
                let body = bodies
                    .get(from)
                    .ok_or(format!("reference to {} before it ran", from))?;
                let value = lookup(body, path)
                    .map(as_text)
                    .ok_or(format!("{} no longer has '{}'", from, path))?;
                if let Some(found) = breaks_structure(&value, slot, boundary) {
                    return Err(refuse(&format!("the value of {}.{}", from, path), found));
                }
                out.push_str(&encode(&value, slot));
            }
        }
    }
    Ok(out)
}

/// Bind what is known in one pass. A param with no value and a reference
/// stay in the text as placeholders.
pub fn bind_known(parts: &[Part], slot: Slot, values: &HashMap<String, String>) -> String {
    parts
        .iter()
        .map(|part| match part {
            Part::Lit(text) => text.clone(),
            Part::Param(name) => values
                .get(name)
                .map(|v| encode(v, slot))
                .unwrap_or_else(|| format!("{{{{{}}}}}", name)),
            other => show(std::slice::from_ref(other)),
        })
        .collect()
}

/// The template as text, with what is still unbound shown as placeholders.
pub fn show(parts: &[Part]) -> String {
    parts
        .iter()
        .map(|part| match part {
            Part::Lit(text) => text.clone(),
            Part::Param(name) => format!("{{{{{}}}}}", name),
            Part::Ref { from, path } => format!("{{{{@{}.{}}}}}", from, path),
        })
        .collect()
}

const BARE_PREFIX: &str = "\u{0}{{";

pub fn parse_json(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok().or_else(|| {
        serde_json::from_str::<Value>(&quote_bare_placeholders(text))
            .ok()
            .filter(|value| value.is_object() || value.is_array())
    })
}

fn quote_bare_placeholders(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut in_string = false;
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        let bare = rest.strip_prefix("{{").filter(|_| !in_string);
        if let Some(end) = bare.and_then(|inner| inner.find("}}")) {
            let len = end + 4;
            out.push_str(&json!(format!("\u{0}{}", &rest[..len])).to_string());
            at += len;
            continue;
        }
        let mut chars = rest.chars();
        let c = chars.next().unwrap_or_default();
        let mut len = c.len_utf8();
        if in_string && c == '\\' {
            len += chars.next().map_or(0, char::len_utf8);
        } else if c == '"' {
            in_string = !in_string;
        }
        out.push_str(&rest[..len]);
        at += len;
    }
    out
}

fn bare_value(text: String) -> Value {
    match serde_json::from_str(&text) {
        Ok(value @ (Value::Number(_) | Value::Bool(_) | Value::Null)) => value,
        _ => Value::String(text),
    }
}

/// A JSON body whose strings, and placeholders outside quotes, are templates.
#[derive(Clone, Debug)]
pub enum JsonTpl {
    Str(Vec<Part>),
    Bare(Vec<Part>),
    Arr(Vec<JsonTpl>),
    Obj(Vec<(String, JsonTpl)>),
    Other(Value),
}

impl JsonTpl {
    fn of(value: &Value) -> JsonTpl {
        match value {
            Value::String(s) if s.starts_with(BARE_PREFIX) => JsonTpl::Bare(parse(&s[1..])),
            Value::String(s) => JsonTpl::Str(parse(s)),
            Value::Array(items) => JsonTpl::Arr(items.iter().map(JsonTpl::of).collect()),
            Value::Object(map) => JsonTpl::Obj(
                map.iter()
                    .map(|(k, v)| (k.clone(), JsonTpl::of(v)))
                    .collect(),
            ),
            other => JsonTpl::Other(other.clone()),
        }
    }

    fn map(&self, f: &dyn Fn(&[Part]) -> Result<Value, String>) -> Result<Value, String> {
        Ok(match self {
            JsonTpl::Str(parts) => f(parts)?,
            JsonTpl::Bare(parts) => match f(parts)? {
                Value::String(text) => bare_value(text),
                value => value,
            },
            JsonTpl::Arr(items) => {
                Value::Array(items.iter().map(|i| i.map(f)).collect::<Result<_, _>>()?)
            }
            JsonTpl::Obj(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), v.map(f)?)))
                    .collect::<Result<_, String>>()?,
            ),
            JsonTpl::Other(v) => v.clone(),
        })
    }

    fn bind(&self, params: &HashMap<String, String>) -> Result<JsonTpl, String> {
        Ok(match self {
            JsonTpl::Str(parts) => JsonTpl::Str(bind_params(parts, Slot::Json, None, params)?),
            JsonTpl::Bare(parts) => JsonTpl::Bare(bind_params(parts, Slot::Json, None, params)?),
            JsonTpl::Arr(items) => JsonTpl::Arr(
                items
                    .iter()
                    .map(|i| i.bind(params))
                    .collect::<Result<_, _>>()?,
            ),
            JsonTpl::Obj(fields) => JsonTpl::Obj(
                fields
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), v.bind(params)?)))
                    .collect::<Result<_, String>>()?,
            ),
            JsonTpl::Other(v) => JsonTpl::Other(v.clone()),
        })
    }
}

/// A request body as a template.
#[derive(Clone, Debug)]
pub enum Body {
    Json(JsonTpl),
    /// Text with the slot it is written in and, for multipart, its boundary.
    Text(Vec<Part>, Slot, Option<String>),
}

/// How a body that is not JSON is written: a form by its content type or by
/// its shape, multipart by its content type or its shape, otherwise as text.
pub fn text_slot(text: &str, headers: &[(String, String)]) -> (Slot, Option<String>) {
    let content_type = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let lower = content_type.to_ascii_lowercase();
    let boundary_of_header = || {
        let at = lower.find("boundary=")?;
        let raw = content_type[at + 9..].split(';').next()?.trim();
        Some(raw.trim_matches('"').to_string())
    };
    let first_line = text.lines().next().unwrap_or("");
    let looks_multipart = first_line.starts_with("--")
        && text.contains("\r\n")
        && text.contains("Content-Disposition");
    if lower.contains("multipart/") || looks_multipart {
        let boundary = boundary_of_header().or_else(|| {
            looks_multipart.then(|| first_line.trim_start_matches('-').trim().to_string())
        });
        return (Slot::Multipart, boundary);
    }
    if lower.contains("application/x-www-form-urlencoded") || looks_like_form(text) {
        return (Slot::Form, None);
    }
    (Slot::Raw, None)
}

/// `k=v(&k=v)*` on one line, however the request labels it.
fn looks_like_form(text: &str) -> bool {
    !text.is_empty()
        && !text.contains(['\r', '\n'])
        && text
            .split('&')
            .all(|pair| pair.split_once('=').is_some_and(|(k, _)| !k.is_empty()))
}

impl Body {
    pub fn parse(text: &str, headers: &[(String, String)]) -> Body {
        match parse_json(text) {
            Some(value) => Body::Json(JsonTpl::of(&value)),
            None => {
                let (slot, boundary) = text_slot(text, headers);
                Body::Text(parse(text), slot, boundary)
            }
        }
    }

    pub fn bind_params(&self, params: &HashMap<String, String>) -> Result<Body, String> {
        Ok(match self {
            Body::Json(tpl) => Body::Json(tpl.bind(params)?),
            Body::Text(parts, slot, boundary) => Body::Text(
                bind_params(parts, *slot, boundary.as_deref(), params)?,
                *slot,
                boundary.clone(),
            ),
        })
    }

    pub fn bind_refs(&self, bodies: &HashMap<String, Value>) -> Result<String, String> {
        match self {
            Body::Json(tpl) => {
                let value = tpl
                    .map(&|parts| Ok(Value::String(bind_refs(parts, Slot::Json, None, bodies)?)))?;
                serde_json::to_string(&value).map_err(|e| e.to_string())
            }
            Body::Text(parts, slot, boundary) => {
                bind_refs(parts, *slot, boundary.as_deref(), bodies)
            }
        }
    }

    /// The body as text, with references still shown as placeholders.
    pub fn show(&self) -> String {
        match self {
            Body::Json(tpl) => tpl
                .map(&|parts| Ok(Value::String(show(parts))))
                .and_then(|v| serde_json::to_string(&v).map_err(|e| e.to_string()))
                .unwrap_or_default(),
            Body::Text(parts, _, _) => show(parts),
        }
    }
}

/// The templates of a request's URL, headers and body.
#[derive(Clone, Debug)]
pub struct Parts {
    pub url: Vec<Part>,
    pub body: Option<Body>,
}

impl Parts {
    /// Templates read from a request's text, for a request that was not
    /// built from a flow file.
    pub fn of_text(url: &str, body: Option<&str>, headers: &[(String, String)]) -> Parts {
        Parts {
            url: parse(url),
            body: body.map(|b| Body::parse(b, headers)),
        }
    }
}

// ---------------------------------------------------------------------------
// Save: find a recorded value in its slot and put the placeholder back.
// ---------------------------------------------------------------------------

fn placeholder(name: &str) -> String {
    format!("{{{{{}}}}}", name)
}

/// Replace each recorded param value in `text` with its placeholder, in the
/// slot it was recorded in. A value only ever goes back where it stood whole,
/// so `--param page=1` cannot rewrite a host, a version path or a codename.
pub fn templatize(text: &str, params: &[(String, String)], slot: Slot) -> String {
    match slot {
        Slot::Url => templatize_url(text, params),
        Slot::Form => templatize_form(text, params),
        Slot::Json => templatize_json(text, params),
        Slot::Raw | Slot::Multipart => templatize_raw(text, params),
    }
}

/// A char that keeps a value from standing alone: part of a longer word, an
/// address or a codename. `-` and `.` count, so `alice` never splits
/// `alice-smith` or `v1.2`.
fn word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '%' | '+' | '@' | '#')
}

/// A char a short value can stand next to: a separator of fields, segments or
/// tokens. `1` is only swapped between these, never inside `127.0.0.1`, `v1`
/// or `14011`.
fn separator(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '=' | '&'
                | '?'
                | '/'
                | ';'
                | ','
                | ':'
                | '"'
                | '\''
                | '['
                | ']'
                | '{'
                | '}'
                | '('
                | ')'
                | '<'
                | '>'
                | '|'
                | '\\'
                | '^'
                | '*'
                | '!'
        )
}

/// Whether the text between `at` and `at + len` stands alone.
fn stands_alone(text: &str, at: usize, len: usize, short: bool) -> bool {
    let fits = |c: Option<char>| match c {
        None => true,
        Some(c) if short => separator(c),
        Some(c) => !word(c),
    };
    fits(text[..at].chars().next_back()) && fits(text[at + len..].chars().next())
}

/// Length in bytes of an existing `{{...}}` placeholder starting at `rest`,
/// when `rest` opens a valid placeholder token (`{{name}}` or `{{@id.path}}`).
fn existing_placeholder_len(rest: &str) -> Option<usize> {
    let inner_start = rest.strip_prefix("{{")?;
    let end = inner_start.find("}}")?;
    let inner = &inner_start[..end];
    if inner.is_empty()
        || inner
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '{' | '}'))
    {
        return None;
    }
    Some(end + 4)
}

/// Plain text: a header value, a locator, a command field or a raw body. The
/// slot binds the value as it stands, so the recorded value itself is the
/// only thing searched for, never a URL-encoded form of it. Existing
/// `{{...}}` placeholders are copied verbatim so an example whose text equals
/// a placeholder name (such as `q=q` against `{{q}}`) never rewrites them.
pub fn templatize_raw(text: &str, params: &[(String, String)]) -> String {
    let mut candidates: Vec<(&str, &str)> = params
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| (value.as_str(), name.as_str()))
        .collect();
    candidates.sort_by_key(|(n, _)| std::cmp::Reverse(n.len()));
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        if let Some(len) = existing_placeholder_len(rest) {
            out.push_str(&rest[..len]);
            at += len;
            continue;
        }
        let hit = candidates.iter().find(|(n, _)| {
            rest.starts_with(*n) && stands_alone(text, at, n.len(), n.chars().count() < 3)
        });
        match hit {
            Some((n, name)) => {
                out.push_str(&placeholder(name));
                at += n.len();
            }
            None => {
                let c = rest.chars().next().unwrap_or_default();
                out.push(c);
                at += c.len_utf8().max(1);
            }
        }
    }
    out
}

/// Percent-decoding of one path segment or query value, keeping the text as it
/// stands when it does not decode.
fn decode(raw: &str, plus_is_space: bool) -> String {
    let text = if plus_is_space {
        raw.replace('+', " ")
    } else {
        raw.to_string()
    };
    let decoded: Option<String> = urlencoding::decode(&text).ok().map(|d| d.into_owned());
    decoded.unwrap_or(text)
}

/// Whether a recorded field holds the param's value, as it stands or decoded.
fn holds(expected: &str, raw: &str, decoded: &str) -> bool {
    !expected.is_empty() && (expected == raw || expected == decoded)
}

/// The param a path segment fills. A value that repeats takes the next param
/// that shares it, so `/route/NYC/NYC` fills `from` and then `to`, and a value
/// only one param holds fills every segment it stands in whole.
fn segment_param<'a>(
    raw: &str,
    params: &'a [(String, String)],
    seen: &mut HashMap<String, usize>,
) -> Option<&'a str> {
    if raw.is_empty() {
        return None;
    }
    let decoded = decode(raw, false);
    let matches: Vec<&'a str> = params
        .iter()
        .filter(|(_, value)| holds(value, raw, &decoded))
        .map(|(name, _)| name.as_str())
        .collect();
    let at = seen.entry(decoded).or_insert(0);
    let name = *matches.get(*at).or_else(|| matches.first())?;
    *at += 1;
    Some(name)
}

/// The params a query string or a form body names by a key and its value. Such
/// a param fills its own field only, never a field that happens to hold its
/// value: `?qty=1&page=1` with `qty=1` leaves `page=1` alone.
fn claimed_by<'a>(fields: &[(&str, &str)], params: &'a [(String, String)]) -> Vec<&'a str> {
    params
        .iter()
        .filter(|(name, expected)| {
            fields.iter().any(|(key, value)| {
                name.eq_ignore_ascii_case(key) && holds(expected, value, &decode(value, true))
            })
        })
        .map(|(name, _)| name.as_str())
        .collect()
}

/// The param a `key=value` field holds: its own when the key names it and the
/// value is its own, otherwise the one whose whole value it is, as long as no
/// key names that param.
fn field_param<'a>(
    key: &str,
    value: &str,
    params: &'a [(String, String)],
    claimed: &[&str],
) -> Option<&'a str> {
    let decoded = decode(value, true);
    match params
        .iter()
        .find(|(name, expected)| name.eq_ignore_ascii_case(key) && holds(expected, value, &decoded))
    {
        Some((name, _)) => Some(name.as_str()),
        None => params
            .iter()
            .filter(|(name, _)| !claimed.contains(&name.as_str()))
            .find(|(_, expected)| holds(expected, value, &decoded))
            .map(|(name, _)| name.as_str()),
    }
}

/// The end of the authority (scheme, credentials, host and port), if the text
/// has one. A relative URL starts in its path.
fn authority_end(text: &str) -> Option<usize> {
    if let Some((scheme, _)) = text.split_once("://") {
        let plausible = !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        return plausible.then_some(scheme.len() + 3);
    }
    text.starts_with("//").then_some(2)
}

/// The parts of a URL a value can stand in. `head` holds the authority, which
/// is never rewritten.
struct UrlSlots<'a> {
    head: &'a str,
    path: &'a str,
    query: Option<&'a str>,
    fragment: Option<&'a str>,
}

fn url_slots(text: &str) -> UrlSlots<'_> {
    // An opaque URL (`about:blank`, `data:...`) has no path to fill.
    let opaque = matches!(url::Url::parse(text), Ok(u) if u.cannot_be_a_base());
    let path_start = if opaque {
        text.len()
    } else {
        match authority_end(text) {
            Some(start) => {
                start
                    + text[start..]
                        .find(['/', '?', '#'])
                        .unwrap_or(text.len() - start)
            }
            None => 0,
        }
    };
    let rest = &text[path_start..];
    let (rest, fragment) = match rest.split_once('#') {
        Some((before, after)) => (before, Some(after)),
        None => (rest, None),
    };
    let (path, query) = match rest.split_once('?') {
        Some((before, after)) => (before, Some(after)),
        None => (rest, None),
    };
    UrlSlots {
        head: &text[..path_start],
        path,
        query,
        fragment,
    }
}

/// A URL: a path segment or a query value is swapped only when the whole
/// segment or value is the param's, and the scheme, credentials, host, port,
/// query keys and fragment are left as they were.
pub fn templatize_url(text: &str, params: &[(String, String)]) -> String {
    let slots = url_slots(text);
    let mut out = String::with_capacity(text.len() + 8);
    out.push_str(slots.head);
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (i, segment) in slots.path.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        match segment_param(segment, params, &mut seen) {
            Some(name) => out.push_str(&placeholder(name)),
            None => out.push_str(segment),
        }
    }
    if let Some(query) = slots.query {
        let fields: Vec<(&str, &str)> = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .collect();
        let claimed = claimed_by(&fields, params);
        out.push('?');
        for (i, pair) in query.split('&').enumerate() {
            if i > 0 {
                out.push('&');
            }
            match pair.split_once('=') {
                Some((key, value)) => {
                    out.push_str(key);
                    out.push('=');
                    match field_param(key, value, params, &claimed) {
                        Some(name) => out.push_str(&placeholder(name)),
                        None => out.push_str(value),
                    }
                }
                None => out.push_str(pair),
            }
        }
    }
    if let Some(fragment) = slots.fragment {
        out.push('#');
        out.push_str(fragment);
    }
    out
}

/// An `application/x-www-form-urlencoded` body: a field value is swapped only
/// when the whole value is the param's; keys are never touched.
pub fn templatize_form(text: &str, params: &[(String, String)]) -> String {
    let fields: Vec<(&str, &str)> = text
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .collect();
    let claimed = claimed_by(&fields, params);
    let mut out = String::with_capacity(text.len() + 8);
    for (i, pair) in text.split('&').enumerate() {
        if i > 0 {
            out.push('&');
        }
        match pair.split_once('=') {
            Some((key, value)) => {
                out.push_str(key);
                out.push('=');
                match field_param(key, value, params, &claimed) {
                    Some(name) => out.push_str(&placeholder(name)),
                    None => out.push_str(value),
                }
            }
            None => out.push_str(pair),
        }
    }
    out
}

/// One JSON string value: swapped only when the whole string is the param's,
/// so `"1"` becomes a placeholder while `"v1"` and `"item-1"` never do.
pub fn templatize_json(text: &str, params: &[(String, String)]) -> String {
    params
        .iter()
        .find(|(_, value)| !value.is_empty() && value == text)
        .map(|(name, _)| placeholder(name))
        .unwrap_or_else(|| text.to_string())
}

/// Templatize a request body in its own slot. The text of a GraphQL
/// operation stays literal, so a param fills `variables` and other fields
/// but never the operation itself.
pub fn templatize_body(
    body: &str,
    params: &[(String, String)],
    headers: &[(String, String)],
) -> String {
    let Ok(mut parsed) = serde_json::from_str::<Value>(body) else {
        return templatize(body, params, text_slot(body, headers).0);
    };
    let is_op = |v: &Value| v.get("query").is_some_and(|q| q.is_string());
    let graphql = match &parsed {
        Value::Array(items) => !items.is_empty() && items.iter().all(is_op),
        other => is_op(other),
    };
    let before = parsed.clone();
    let strings = |v: &mut Value| {
        let _ = map_strings(v, &|t| Ok(templatize(t, params, Slot::Json)));
    };
    if graphql {
        let ops: Vec<&mut Value> = match &mut parsed {
            Value::Array(items) => items.iter_mut().collect(),
            other => vec![other],
        };
        for op in ops {
            if let Some(map) = op.as_object_mut() {
                for (key, value) in map.iter_mut() {
                    if key != "query" {
                        strings(value);
                    }
                }
            }
        }
    } else {
        strings(&mut parsed);
    }
    if parsed == before {
        return body.to_string();
    }
    serde_json::to_string(&parsed).unwrap_or_else(|_| body.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_query_value_is_swapped_but_never_the_origin() {
        let qty = params(&[("qty", "1")]);
        assert_eq!(
            templatize_url("http://127.0.0.1:43613/api/v1/items?qty=1&page=1", &qty),
            "http://127.0.0.1:43613/api/v1/items?qty={{qty}}&page=1"
        );
        let page = params(&[("page", "1")]);
        assert_eq!(
            templatize_url("http://127.0.0.1:43613/api/v1/items?qty=1&page=1", &page),
            "http://127.0.0.1:43613/api/v1/items?qty=1&page={{page}}"
        );
    }

    #[test]
    fn a_path_segment_is_swapped_whole_and_a_query_value_too() {
        let user = params(&[("user", "alice")]);
        assert_eq!(
            templatize_url("https://app.example/users/alice/orders?q=alice", &user),
            "https://app.example/users/{{user}}/orders?q={{user}}"
        );
        assert_eq!(
            templatize_url("https://app.example/users/alice-smith?q=malice", &user),
            "https://app.example/users/alice-smith?q=malice"
        );
        let page = params(&[("page", "1")]);
        assert_eq!(
            templatize_url("https://app.example/api/v1/items?page=1", &page),
            "https://app.example/api/v1/items?page={{page}}"
        );
    }

    #[test]
    fn an_encoded_segment_or_query_value_is_swapped_after_decoding() {
        let tea = params(&[("q", "\"tea\"")]);
        assert_eq!(
            templatize_url("https://a.test/s?q=%22tea%22", &tea),
            "https://a.test/s?q={{q}}"
        );
        let spaced = params(&[("q", "hello world")]);
        assert_eq!(
            templatize_url("https://a.test/s/hello%20world?q=hello+world", &spaced),
            "https://a.test/s/{{q}}?q={{q}}"
        );
        assert_eq!(
            templatize_url("https://a.test/s?q=hello%20world", &spaced),
            "https://a.test/s?q={{q}}"
        );
    }

    #[test]
    fn a_relative_or_opaque_url_keeps_its_shape() {
        let page = params(&[("page", "1")]);
        assert_eq!(
            templatize_url("/api/v1/items?page=1", &page),
            "/api/v1/items?page={{page}}"
        );
        assert_eq!(
            templatize_url("https://*.example.com/api/v1?page=1", &page),
            "https://*.example.com/api/v1?page={{page}}"
        );
        assert_eq!(templatize_url("about:blank", &page), "about:blank");
        assert_eq!(
            templatize_url("https://a.test/s?page=1#page=1", &page),
            "https://a.test/s?page={{page}}#page=1"
        );
    }

    #[test]
    fn only_a_whole_json_string_is_swapped() {
        let page = params(&[("page", "1")]);
        let body = r#"{"version":"v1","page":"1","id":"item-1","label":"v1 item-1"}"#;
        assert_eq!(
            templatize_body(body, &page, &[]),
            r#"{"id":"item-1","label":"v1 item-1","page":"{{page}}","version":"v1"}"#
        );
        let text = r#"{"version":"v1","page":1,"id":"item-1"}"#;
        assert_eq!(templatize_body(text, &page, &[]), text);
    }

    #[test]
    fn only_a_whole_form_value_is_swapped() {
        let page = params(&[("page", "1")]);
        assert_eq!(
            templatize("page=1&r=14011&s=1x&t=1", &page, Slot::Form),
            "page={{page}}&r=14011&s=1x&t=1"
        );
        let spaced = params(&[("q", "hello world")]);
        assert_eq!(
            templatize("q=hello+world&r=1", &spaced, Slot::Form),
            "q={{q}}&r=1"
        );
        // A field that only holds the value of another field's param stays.
        let both = params(&[("qty", "1")]);
        assert_eq!(
            templatize("qty=1&page=1", &both, Slot::Form),
            "qty={{qty}}&page=1"
        );
    }

    #[test]
    fn a_short_plain_value_stays_inside_a_longer_token() {
        let page = params(&[("page", "1")]);
        assert_eq!(
            templatize("http://127.0.0.1:43613/api/v1?page=1", &page, Slot::Raw),
            "http://127.0.0.1:43613/api/v1?page={{page}}"
        );
        assert_eq!(
            templatize("x-version: v1", &page, Slot::Raw),
            "x-version: v1"
        );
        assert_eq!(templatize("14011", &page, Slot::Raw), "14011");
        let token = params(&[("token", "abc123")]);
        assert_eq!(
            templatize("Bearer abc123", &token, Slot::Raw),
            "Bearer {{token}}"
        );
        assert_eq!(
            templatize("Bearer abc1234", &token, Slot::Raw),
            "Bearer abc1234"
        );
        // A reference is left byte for byte: its `id` is not a value.
        assert_eq!(
            templatize("{{@s1r1.id}}", &params(&[("id", "1")]), Slot::Raw),
            "{{@s1r1.id}}"
        );
    }

    #[test]
    fn a_key_claims_a_param_only_when_the_value_is_its_own() {
        let id = params(&[("id", "42")]);
        assert_eq!(
            templatize_url("https://a.test/s?id=abc&item=42", &id),
            "https://a.test/s?id=abc&item={{id}}"
        );
        assert_eq!(
            templatize_url("https://a.test/s?id=42&item=42", &id),
            "https://a.test/s?id={{id}}&item=42"
        );
        assert_eq!(
            templatize("id=abc&item=42", &id, Slot::Form),
            "id=abc&item={{id}}"
        );
    }

    #[test]
    fn a_repeating_segment_takes_the_next_param_that_shares_it() {
        let route = params(&[("from", "NYC"), ("to", "NYC")]);
        assert_eq!(
            templatize_url("https://a.test/route/NYC/NYC", &route),
            "https://a.test/route/{{from}}/{{to}}"
        );
        let id = params(&[("id", "42")]);
        assert_eq!(
            templatize_url("https://a.test/a/42/b/42", &id),
            "https://a.test/a/{{id}}/b/{{id}}"
        );
    }

    #[test]
    fn a_plain_slot_never_matches_the_encoded_form_of_a_value() {
        let spaced = params(&[("q", "hello world")]);
        assert_eq!(
            templatize("https://a.test/s?q=hello%20world", &spaced, Slot::Raw),
            "https://a.test/s?q=hello%20world"
        );
        assert_eq!(
            templatize_url("https://a.test/s?q=hello%20world", &spaced),
            "https://a.test/s?q={{q}}"
        );
        assert_eq!(
            templatize_url("https://a.test/s/hello%20world", &spaced),
            "https://a.test/s/{{q}}"
        );
    }

    fn send(body: &Body, params: &[(&str, &str)], answer: Value) -> String {
        let values = params
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        body.bind_params(&values)
            .unwrap()
            .bind_refs(&HashMap::from([("s1r1".to_string(), answer)]))
            .unwrap()
    }

    #[test]
    fn a_placeholder_outside_quotes_keeps_the_body_json() {
        let body = Body::parse(
            r#"{"ids":[{{id}}],"note":"{{note}}","user":{{@s1r1.user.id}},"back":"/orders?size=12\"&id={{id}}"}"#,
            &[],
        );
        for note in ["leave at door", "say \"hi\" & go\nback\\slash"] {
            let text = send(
                &body,
                &[("note", note), ("id", "90412")],
                json!({ "user": { "id": 4829103 } }),
            );
            assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap(),
                json!({
                    "ids": [90412],
                    "note": note,
                    "user": 4829103,
                    "back": "/orders?size=12\"&id=90412",
                })
            );
        }
    }

    #[test]
    fn a_value_that_is_not_a_number_is_a_string_outside_quotes() {
        let body = Body::parse(r#"{"id":{{id}},"user":{{@s1r1.id}}}"#, &[]);
        let text = send(
            &body,
            &[("id", r#"1,"admin":true"#)],
            json!({ "id": "a\"b" }),
        );
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({ "id": "1,\"admin\":true", "user": "a\"b" })
        );
    }

    #[test]
    fn a_body_that_is_one_placeholder_is_plain_text() {
        let body = Body::parse("{{msg}}", &[]);
        assert_eq!(send(&body, &[("msg", "hello")], json!({})), "hello");
    }

    #[test]
    fn existing_placeholders_are_not_rewritten_by_matching_param_examples() {
        let same = params(&[("q", "q")]);
        assert_eq!(templatize("{{q}}", &same, Slot::Raw), "{{q}}");
        assert_eq!(
            templatize("search {{q}} and q", &same, Slot::Raw),
            "search {{q}} and {{q}}"
        );
        let mut values = HashMap::new();
        values.insert("q".to_string(), "coffee".to_string());
        let templated = templatize("{{q}}", &same, Slot::Raw);
        assert_eq!(bind_known(&parse(&templated), Slot::Raw, &values), "coffee");
    }
}
