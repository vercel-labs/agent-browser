//! Saved flows: record a task once in the browser, then replay its
//! first-party API requests directly over HTTP.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::actions::HarEntry;
use slots::Field;

mod auto;
mod hint;
mod hosts;
pub mod http;
mod jar;
#[cfg(test)]
mod memory;
mod model;
pub mod net;
mod outcome;
pub mod page;
mod recorder;
#[cfg(test)]
pub(crate) use recorder::stable_command;
pub mod replay;
mod send;
mod slots;
mod template;

pub use auto::{auto_candidate_starts, auto_save, AutoInput};
pub use hint::*;
pub use hosts::*;
pub use http::*;
pub use model::*;
pub use net::{is_local_by_name, is_non_public_ip, recorded_local_host, Reach, RecordedReach};
pub use outcome::*;
pub use recorder::*;
pub use replay::*;
pub use send::*;
pub use template::{Body, Parts, Slot};

// ---------------------------------------------------------------------------
// Request selection
// ---------------------------------------------------------------------------

/// Shortest typed value that is templated into a request. A shorter one is not
/// distinctive enough to replace safely (a bare digit turns up in paths, ids,
/// and unrelated fields), so it is no param at all: it stays literal in the
/// requests, and the recorded command keeps the value instead of its
/// placeholder.
const MIN_TEMPLATED_VALUE_CHARS: usize = 3;

const TELEMETRY_PATH_MARKERS: &[&str] = &[
    "/collect",
    "/track",
    "/beacon",
    "/analytics",
    "/pixel",
    "/telemetry",
    "/metrics",
    "/log",
    "/rum",
    "/sentry",
];

/// How a recorded request header is treated.
#[derive(Debug, PartialEq)]
enum HeaderClass {
    /// Carries a credential the session supplies at run time. Never saved; a
    /// request recorded with one may get a 401 or 403 over HTTP.
    Credential,
    /// Per-connection or session-owned. Never saved.
    Dropped,
    /// Set by the browser itself; saved, but not sent by an in-page fetch.
    BrowserSet,
    Kept,
}

/// The slot a header value is written in. A header that carries a URL holds
/// percent-encoded text, so its placeholders bind the way a URL's do.
fn header_slot(lower: &str) -> Slot {
    if matches!(lower, "referer" | "origin") {
        Slot::Url
    } else {
        Slot::Raw
    }
}

/// API-key headers a site hands every visitor, so a flow sends them as
/// recorded: Algolia's searchable key rides in a header the same way it rides
/// in a query, which is why `is_credential_param` leaves the name alone too.
/// Any other API-key header is treated as a credential, because a key a page
/// sends can be a secret and dropping it fails a run where leaking it does not.
pub(crate) const PUBLISHABLE_KEY_HEADERS: &[&str] = &["x-algolia-api-key"];

fn classify_header(name: &str) -> HeaderClass {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "authorization" | "proxy-authorization" => HeaderClass::Credential,
        // Kept in step with `is_credential_header` in `actions.rs`, which asks
        // the same question of the headers a command sets: a page that sends an
        // `X-Api-Key` on a first-party call carries a credential there too, and
        // a saved flow must not keep it.
        _ if lower.contains("token") || lower.contains("csrf") => HeaderClass::Credential,
        _ if (lower.contains("api-key") || lower.contains("apikey"))
            && !PUBLISHABLE_KEY_HEADERS.contains(&lower.as_str()) =>
        {
            HeaderClass::Credential
        }
        "cookie" | "host" | "content-length" | "connection" | "accept-encoding" => {
            HeaderClass::Dropped
        }
        "user-agent" | "referer" | "origin" | "accept-language" | "priority" | "dnt" => {
            HeaderClass::BrowserSet
        }
        _ if lower.starts_with("sec-") => HeaderClass::BrowserSet,
        // Per-request tracing and client identity: not part of what a flow replays.
        "x-client-ip" | "x-forwarded-for" | "x-real-ip" | "forwarded" | "traceparent"
        | "tracestate" | "x-request-id" | "request-id" | "x-amzn-trace-id" | "sentry-trace"
        | "baggage" | "cf-connecting-ip" | "true-client-ip" => HeaderClass::Dropped,
        _ => HeaderClass::Kept,
    }
}

fn is_telemetry(url: &str) -> bool {
    let path = url::Url::parse(url)
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_default();
    TELEMETRY_PATH_MARKERS
        .iter()
        .any(|m| path == *m || path.starts_with(&format!("{}/", m)) || path.ends_with(m))
}

fn is_api_entry(e: &HarEntry, policy: &HostPolicy) -> bool {
    matches!(e.resource_type.as_str(), "XHR" | "Fetch")
        && e.mime_type.contains("json")
        && e.status.map(|s| (200..300).contains(&s)).unwrap_or(false)
        && policy.allows_url(&e.url)
        && !is_telemetry(&e.url)
}

// ---------------------------------------------------------------------------
// Response signatures
// ---------------------------------------------------------------------------

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

const SIGNATURE_DEPTH: usize = 3;

/// Shape of a JSON body, a few levels deep: object keys with their types,
/// and the element shape for arrays.
pub fn signature(v: &Value) -> Value {
    signature_at(v, SIGNATURE_DEPTH)
}

fn signature_at(v: &Value, depth: usize) -> Value {
    match v {
        Value::Object(map) if depth > 0 => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sig = Map::new();
            for k in keys {
                sig.insert(k.clone(), signature_at(&map[k], depth - 1));
            }
            json!({ "object": sig })
        }
        Value::Array(items) if depth > 0 => match items.first() {
            Some(first) => json!({ "array": signature_at(first, depth - 1) }),
            None => json!({ "array": null }),
        },
        other => json!({ "scalar": type_name(other) }),
    }
}

/// The `ok`/`success` booleans a recorded body reports as `true` at its root.
/// A recorded `false` says the call failed, so it is never kept as an expected
/// value.
fn ok_flags(body: &Value) -> Vec<(String, bool)> {
    let Some(map) = body.as_object() else {
        return Vec::new();
    };
    ["ok", "success"]
        .iter()
        .filter(|key| map.get(**key).and_then(Value::as_bool) == Some(true))
        .map(|key| (key.to_string(), true))
        .collect()
}

fn signature_type(sig: &Value) -> &str {
    if sig.get("object").is_some() {
        "object"
    } else if sig.get("array").is_some() {
        "array"
    } else {
        sig.get("scalar")
            .and_then(|t| t.as_str())
            .unwrap_or("unknown")
    }
}

/// Every key the recording saw must still be there with the same type. New
/// keys are fine; a missing or retyped key means the contract moved.
pub fn signature_matches(recorded: &Value, current: &Value) -> Result<(), String> {
    matches_at(recorded, current, "", false)
}

/// Like `signature_matches`, but a recorded count may be missing: many APIs
/// drop the totals when a list is empty. A missing list is never accepted.
fn matches_without_counts(recorded: &Value, current: &Value) -> bool {
    matches_at(recorded, current, "", true).is_ok()
}

/// A non-empty list in `body` under a key the recording did not have, to name
/// as where a missing recorded list went. A list whose elements are the same
/// type as the missing one's comes first.
pub(crate) fn moved_list(recorded: &Value, body: &Value) -> Option<String> {
    let current = signature_at(body, 8);
    let mut lost = Vec::new();
    missing_lists(recorded, &current, "", &mut lost);
    let mut found = Vec::new();
    appeared_lists(recorded, &current, "", &mut found);
    let same_type = |elem: &Value| {
        lost.iter()
            .any(|l| signature_type(l) == signature_type(elem))
    };
    found
        .iter()
        .find(|(_, elem)| same_type(elem))
        .or(found.first())
        .map(|(p, _)| p.clone())
}

/// Element shapes of the recorded lists that `current` no longer has.
fn missing_lists(recorded: &Value, current: &Value, path: &str, out: &mut Vec<Value>) {
    let Some(rec) = recorded.get("object").and_then(|v| v.as_object()) else {
        return;
    };
    let cur = current.get("object").and_then(|v| v.as_object());
    for (key, sig) in rec {
        let child = if path.is_empty() {
            key.clone()
        } else {
            format!("{}.{}", path, key)
        };
        match cur.and_then(|c| c.get(key)) {
            Some(cur_sig) => missing_lists(sig, cur_sig, &child, out),
            None => lists_within(sig, &child, &mut |_, elem| out.push(elem.clone())),
        }
    }
}

/// Non-empty lists in `current` under keys the recording did not have, with their element shape.
fn appeared_lists(recorded: &Value, current: &Value, path: &str, out: &mut Vec<(String, Value)>) {
    let Some(cur) = current.get("object").and_then(|v| v.as_object()) else {
        return;
    };
    let rec = recorded.get("object").and_then(|v| v.as_object());
    for (key, sig) in cur {
        let child = if path.is_empty() {
            key.clone()
        } else {
            format!("{}.{}", path, key)
        };
        match rec.and_then(|r| r.get(key)) {
            None => lists_within(sig, &child, &mut |p, elem| {
                if !elem.is_null() {
                    out.push((p.to_string(), elem.clone()))
                }
            }),
            Some(rec_sig) => appeared_lists(rec_sig, sig, &child, out),
        }
    }
}

/// Calls `f` with the path and element shape of each list at or under `sig`.
/// A recorded list that was cut off by the signature depth has no element shape.
fn lists_within(sig: &Value, path: &str, f: &mut dyn FnMut(&str, &Value)) {
    if signature_type(sig) == "array" {
        f(path, sig.get("array").unwrap_or(&Value::Null));
    } else if let Some(map) = sig.get("object").and_then(|v| v.as_object()) {
        for (k, v) in map {
            let child = if path.is_empty() {
                k.clone()
            } else {
                format!("{}.{}", path, k)
            };
            lists_within(v, &child, f);
        }
    }
}

fn matches_at(
    recorded: &Value,
    current: &Value,
    path: &str,
    counts_optional: bool,
) -> Result<(), String> {
    let (rec_ty, cur_ty) = (signature_type(recorded), signature_type(current));
    if rec_ty == "null" || cur_ty == "null" {
        return Ok(());
    }
    if rec_ty != cur_ty {
        let at = if path.is_empty() {
            "response".to_string()
        } else {
            format!("'{}'", path)
        };
        return Err(format!("{} changed from {} to {}", at, rec_ty, cur_ty));
    }
    if let (Some(rec), Some(cur)) = (
        recorded.get("object").and_then(|v| v.as_object()),
        current.get("object").and_then(|v| v.as_object()),
    ) {
        for (key, sig) in rec {
            let child = if path.is_empty() {
                key.clone()
            } else {
                format!("{}.{}", path, key)
            };
            match cur.get(key) {
                // Counts and totals often go with an empty list.
                None if counts_optional && signature_type(sig) == "number" => {}
                None => return Err(format!("key '{}' is missing", child)),
                Some(cur_sig) => matches_at(sig, cur_sig, &child, counts_optional)?,
            }
        }
    }
    if let (Some(rec), Some(cur)) = (recorded.get("array"), current.get("array")) {
        if !rec.is_null() && !cur.is_null() {
            matches_at(rec, cur, &format!("{}[]", path), counts_optional)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Params
// ---------------------------------------------------------------------------

pub fn parse_params(cmd: &Value) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    if let Some(obj) = cmd.get("params").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let value = v
                .as_str()
                .ok_or(format!("param '{}' must be a string", k))?;
            out.push((k.clone(), value.to_string()));
        }
    }
    Ok(out)
}

fn map_strings(v: &mut Value, f: &dyn Fn(&str) -> Result<String, String>) -> Result<(), String> {
    match v {
        Value::String(s) => *s = f(s)?,
        Value::Array(items) => {
            for item in items {
                map_strings(item, f)?;
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                map_strings(item, f)?;
            }
        }
        _ => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Save
// ---------------------------------------------------------------------------

pub struct SaveInput<'a> {
    pub name: &'a str,
    pub recorder: &'a FlowRecorder,
    /// The recorded steps this flow covers.
    pub commands: &'a [(u64, Value)],
    pub description: Option<&'a str>,
    pub entries: &'a [HarEntry],
    pub params: &'a [(String, String)],
    pub output: Option<&'a str>,
    pub created_at: String,
    /// The page shows a password field at save time.
    pub login_wall: bool,
    /// Hosts the browser reached only at non-public addresses, which still
    /// resolve only to non-public addresses at save time.
    pub local_names: &'a [(String, net::Reach)],
}

/// `Local` for a start host named by a domain that the recording reached
/// only at non-public addresses; a host the URL already marks local, or a
/// public one, records nothing.
fn recorded_reach(start: &str, local_names: &[(String, net::Reach)]) -> Option<net::Reach> {
    let host = url::Url::parse(start)
        .ok()?
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if net::Reach::of_start(start) != net::Reach::Public {
        return None;
    }
    local_names
        .iter()
        .find(|(h, _)| *h == host)
        .map(|(_, reach)| *reach)
}

fn start_url(commands: &[(u64, Value)]) -> Option<String> {
    commands.iter().find_map(|(_, c)| {
        (c.get("action").and_then(|a| a.as_str()) == Some("navigate"))
            .then(|| c.get("url").and_then(|u| u.as_str()).map(String::from))
            .flatten()
    })
}

pub fn describe_command(cmd: &Value) -> String {
    let action = cmd.get("action").and_then(|a| a.as_str()).unwrap_or("?");
    let target = cmd
        .get("locator")
        .and_then(|l| l.get("name"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ["url", "selector", "name", "text", "value"]
                .iter()
                .find_map(|k| cmd.get(*k).and_then(|v| v.as_str()))
        });
    match target {
        Some(t) => format!("{} {}", action, t),
        None => action.to_string(),
    }
}

/// How a dropped request is named: its path without the query, with any
/// segment that holds a secret hidden. When the secret is unknown, only the host.
pub(super) fn dropped_name(e: &HarEntry, secrets: &[String], known: bool) -> String {
    let Ok(url) = url::Url::parse(&e.url) else {
        return format!("{} ?", e.method);
    };
    if !known {
        return format!("{} {}", e.method, url.host_str().unwrap_or("?"));
    }
    let path: Vec<String> = url
        .path()
        .split('/')
        .map(|seg| {
            let decoded = percent_decode_lossless(seg);
            let hit = secrets.iter().any(|s| {
                let escaped = serde_json::to_string(s).unwrap_or_default();
                seg.contains(s.as_str())
                    || seg.contains(urlencoding::encode(s).as_ref())
                    || seg.contains(escaped.trim_matches('"'))
                    || decoded.contains(s.as_str())
            });
            if hit { "<redacted>" } else { seg }.to_string()
        })
        .collect();
    let path = path.join("/");
    if holds_secret(&path, secrets) {
        return format!("{} {}", e.method, url.host_str().unwrap_or("?"));
    }
    format!("{} {}", e.method, path)
}

pub(super) fn carries_secret(e: &HarEntry, secrets: &[String]) -> bool {
    holds_secret(&e.url, secrets)
        || e.post_data
            .as_deref()
            .is_some_and(|t| holds_secret(t, secrets))
        || e.request_headers
            .iter()
            .any(|(_, v)| holds_secret(v, secrets))
}

/// Whether `text` holds a secret as is, form-encoded, percent-encoded or JSON-escaped.
fn holds_secret(text: &str, secrets: &[String]) -> bool {
    secrets.iter().any(|secret| {
        let encoded = urlencoding::encode(secret);
        let escaped = serde_json::to_string(secret).unwrap_or_default();
        let escaped = escaped.trim_matches('"');
        text.contains(secret.as_str())
            || text.contains(encoded.as_ref())
            || text.contains(escaped)
            || decoded_forms(text)
                .iter()
                .any(|d| d.contains(secret.as_str()))
    })
}

/// Percent decoding that never fails: an escape that does not form valid
/// UTF-8 stays exactly as written, so the rest of the text is still compared.
fn percent_decode_lossless(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::new();
    // Decoded bytes of a run of escapes, each with the source it came from.
    let mut run: Vec<(u8, &str)> = Vec::new();
    let flush = |run: &mut Vec<(u8, &str)>, out: &mut String| {
        let raw: Vec<u8> = run.iter().map(|(b, _)| *b).collect();
        let mut at = 0;
        while at < raw.len() {
            match std::str::from_utf8(&raw[at..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(e) => {
                    let good = at + e.valid_up_to();
                    out.push_str(std::str::from_utf8(&raw[at..good]).unwrap_or(""));
                    let end = good + e.error_len().unwrap_or(raw.len() - good);
                    for (_, src) in &run[good..end] {
                        out.push_str(src);
                    }
                    at = end;
                }
            }
        }
        run.clear();
    };
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                run.push(((h * 16 + l) as u8, &text[i..i + 3]));
                i += 3;
                continue;
            }
        }
        flush(&mut run, &mut out);
        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&text[i..i + ch_len]);
        i += ch_len;
    }
    flush(&mut run, &mut out);
    out
}

/// A request text as the server reads it: form encoding (`+` is a space),
/// percent encoding, and the strings inside a JSON body, whose escapes the
/// parser resolves.
fn decoded_forms(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    out.push(percent_decode_lossless(&text.replace('+', " ")));
    out.push(percent_decode_lossless(text));
    if let Ok(json) = serde_json::from_str::<Value>(text) {
        let mut strings = Vec::new();
        collect_scalars(&json, &mut strings);
        out.extend(strings);
    }
    out
}

/// Data a recorded request can answer with: the JSON body of an API call,
/// or each JSON block embedded in a first-party HTML document (Next.js
/// `__NEXT_DATA__`, JSON-LD, framework state), for sites that render on the
/// server.
fn candidates<'a>(
    tagged: &[&'a HarEntry],
    policy: &HostPolicy,
) -> Vec<(&'a HarEntry, Value, Option<Value>)> {
    let mut out = Vec::new();
    for e in tagged.iter().copied() {
        let Some(body) = e
            .response_body
            .as_deref()
            .filter(|_| !e.response_body_base64)
        else {
            continue;
        };
        if is_api_entry(e, policy) {
            if let Ok(parsed) = serde_json::from_str::<Value>(body) {
                out.push((e, parsed, None));
            }
        } else if is_document_entry(e, policy) {
            for (spec, parsed) in embedded_json(body) {
                out.push((e, parsed, Some(spec)));
            }
        }
    }
    out
}

fn is_document_entry(e: &HarEntry, policy: &HostPolicy) -> bool {
    e.resource_type == "Document"
        && e.method == "GET"
        && e.mime_type.contains("html")
        && e.status.map(|s| (200..300).contains(&s)).unwrap_or(false)
        && policy.allows_url(&e.url)
}

/// `<script>` blocks whose whole content is a JSON object or array, each with
/// a spec that finds it again: its `id` if it has one, else its position.
pub fn embedded_json(html: &str) -> Vec<(Value, Value)> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0;
    let mut index = 0;
    while let Some(start) = lower[pos..].find("<script") {
        let open = pos + start;
        let Some(tag_end) = lower[open..].find('>').map(|i| open + i) else {
            break;
        };
        let Some(close) = lower[tag_end..].find("</script").map(|i| tag_end + i) else {
            break;
        };
        let attrs = &html[open + 7..tag_end];
        let content = html[tag_end + 1..close].trim();
        pos = close + 8;
        let ty = attr(attrs, "type").unwrap_or_default().to_ascii_lowercase();
        if !(ty.is_empty() || ty.contains("json")) {
            continue;
        }
        let content = assigned_value(content).unwrap_or(content);
        if !(content.starts_with('{') || content.starts_with('[')) {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(content) else {
            continue;
        };
        let spec = match attr(attrs, "id") {
            Some(id) => json!({ "scriptId": id }),
            None => json!({ "scriptIndex": index }),
        };
        index += 1;
        out.push((spec, parsed));
    }
    out
}

/// The JSON in a script that only assigns it: `window.__context__ = {...};`.
fn assigned_value(content: &str) -> Option<&str> {
    let eq = content.find('=')?;
    let target = content[..eq].trim();
    let target = ["window.", "self.", "var ", "let ", "const "]
        .iter()
        .find_map(|p| target.strip_prefix(p))
        .unwrap_or(target)
        .trim();
    let simple = !target.is_empty()
        && target.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.' | '[' | ']' | '"' | '\'')
        });
    simple.then(|| content[eq + 1..].trim().trim_end_matches(';').trim())
}

fn attr(attrs: &str, name: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let at = lower.find(&format!("{}=", name))?;
    let rest = &attrs[at + name.len() + 1..];
    let (quote, rest) = match rest.chars().next()? {
        q @ ('"' | '\'') => (q, &rest[1..]),
        _ => (' ', rest),
    };
    let end = rest
        .find(|c: char| c == quote || (quote == ' ' && c == '>'))
        .unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

/// Pull the recorded JSON block back out of a document body.
pub fn extract_embedded(html: &str, spec: &Value) -> Option<String> {
    embedded_json(html)
        .into_iter()
        .find(|(s, _)| {
            (spec.get("scriptId").is_some() && s.get("scriptId") == spec.get("scriptId"))
                || (spec.get("scriptIndex").is_some()
                    && s.get("scriptIndex") == spec.get("scriptIndex"))
        })
        .map(|(_, v)| v.to_string())
}

/// Params the agent passed, plus query values of the start URL that the
/// recorded requests sent too (`?q=tea` -> param `q`), including the page
/// itself when its HTML embeds the data.
fn with_page_query_params(
    start: &str,
    policy: &HostPolicy,
    given: &[(String, String)],
    entries: &[HarEntry],
) -> Vec<(String, String)> {
    let mut out = given.to_vec();
    let Ok(url) = url::Url::parse(start) else {
        return out;
    };
    for (key, value) in url.query_pairs() {
        let (key, value) = (key.into_owned(), value.into_owned());
        if value.chars().count() < 3 || out.iter().any(|(k, v)| *k == key || *v == value) {
            continue;
        }
        let encoded = urlencoding::encode(&value).into_owned();
        let sent = entries.iter().any(|e| {
            (is_api_entry(e, policy)
                || (is_document_entry(e, policy)
                    && e.response_body
                        .as_deref()
                        .is_some_and(|b| !embedded_json(b).is_empty())))
                && (e.url.contains(&encoded)
                    || e.post_data.as_deref().is_some_and(|b| b.contains(&value)))
        });
        if sent {
            out.push((key, value));
        }
    }
    out
}

/// The first `--param` whose value never stood whole in a request the flow
/// sends, with the reason. Such a param fills nothing, so a run would send the
/// recorded value and the save refuses instead. Only the places a request
/// carries data count: its URL, its body, and a header that is not the
/// browser's `Referer` or `Origin`, which repeat a page rather than send a
/// field. A placeholder in a recorded command is no use either, since the
/// requests a run sends are what the param has to reach. What a value would
/// fill is read through `Field`, so a host, a field name, a placeholder and a
/// header the client formats hold no data and cannot count as a literal copy.
fn unreached_param(
    flow: &Flow,
    explicit: &[(String, String)],
    typed: &[(String, String)],
) -> Option<String> {
    let mut sent: Vec<Field> = Vec::new();
    let mut persisted: Vec<Field> = Vec::new();
    for request in flow.requests() {
        sent.push(Field::Url(request.url.clone()));
        persisted.push(Field::Url(request.url.clone()));
        for (k, v) in &request.headers {
            let page = matches!(k.to_ascii_lowercase().as_str(), "referer" | "origin");
            let field = if page {
                Field::Page(v.clone())
            } else {
                Field::Header {
                    name: k.to_ascii_lowercase(),
                    value: v.clone(),
                }
            };
            persisted.push(field);
            if !page {
                sent.push(Field::Header {
                    name: k.to_ascii_lowercase(),
                    value: v.clone(),
                });
            }
        }
        if let Some(body) = &request.body {
            sent.push(Field::Text(body.clone()));
            persisted.push(Field::Text(body.clone()));
        }
    }
    for write in &flow.writes {
        persisted.push(Field::Url(write.url.clone()));
    }
    for (name, value) in explicit {
        let placeholder = format!("{{{{{}}}}}", name);
        if sent.iter().any(|field| field.raw().contains(&placeholder)) {
            continue;
        }
        return Some(if sent.iter().any(|field| field.holds_loose(value)) {
            format!(
                "--param {} was only recorded inside a longer value, never as a whole path segment, query value, header or field, so it would fill nothing; nothing was saved",
                name
            )
        } else {
            format!(
                "--param {} was not recorded as a whole path segment, query value, header or field in any saved request, so it would fill nothing; nothing was saved",
                name
            )
        });
    }
    for (name, value) in typed {
        // A value shorter than [`MIN_TEMPLATED_VALUE_CHARS`] is never a param:
        // it is too common to replace inside a request, so its requests keep it
        // literal and the step keeps the recorded value. Nothing to check.
        if value.chars().count() < MIN_TEMPLATED_VALUE_CHARS {
            continue;
        }
        let placeholder = format!("{{{{{}}}}}", name);
        let reached = sent.iter().any(|field| field.raw().contains(&placeholder));
        let personal = is_pii_param_name(name) || contains_email(value);
        // A typed value that still sits literally inside any saved request URL,
        // header, body, or write URL would be persisted and sent verbatim even
        // when another request parameterized it. Personal values fail on any
        // raw/encoded match; all other typed values fail on any residual match
        // (keeping a path-segment word boundary only for pure ASCII-alphabetic
        // words that already reached a placeholder, so `/api/team` does not
        // collide with a parameterized `tea`).
        let leaked = if personal {
            persisted.iter().any(|field| field.holds_anywhere(value))
        } else {
            persisted
                .iter()
                .any(|field| field.holds_residual(value, reached))
        };
        if leaked {
            return Some(format!(
                "typed param {} was only recorded inside a longer value, never as a whole path segment, query value, header or field, so it would remain literal in the saved request; nothing was saved",
                name
            ));
        }
    }
    None
}

/// The page a saved range starts on: its first `open`, else the page the
/// first step ran on, else the page open when capture began.
pub(super) fn save_start_url(commands: &[(u64, Value)], recorder: &FlowRecorder) -> Option<String> {
    start_url(commands)
        .or_else(|| {
            commands
                .first()
                .and_then(|(seq, _)| recorder.meta.get(seq))
                .and_then(|m| m.from_url.clone())
                .filter(|u| u.starts_with("http"))
        })
        .or_else(|| recorder.page_url.clone().filter(|u| u.starts_with("http")))
}

/// An unfinished entry that could still become a flow request: it is
/// first-party, not telemetry, an XHR/Fetch or a document, and its response
/// (if the headers already arrived) is not a stream.
pub(super) fn may_become_candidate(e: &HarEntry, policy: &HostPolicy) -> bool {
    if !policy.allows_url(&e.url) || is_telemetry(&e.url) {
        return false;
    }
    let mime = e.mime_type.to_ascii_lowercase();
    match e.resource_type.as_str() {
        "XHR" | "Fetch" => mime.is_empty() || mime.contains("json"),
        "Document" => mime.is_empty() || mime.contains("html"),
        _ => false,
    }
}

/// Build the flow file and the save report from what was recorded.
pub fn build_flow(input: SaveInput<'_>) -> Result<(Flow, Value), String> {
    let start = save_start_url(input.commands, input.recorder)
        .ok_or("nothing to save: the flow has no `open <url>` command and no page was open")?;
    let host = host_of(&start).ok_or("the flow's start URL has no host")?;
    let base = base_domain(&host);
    let policy = HostPolicy::from_start(&start);
    // Values typed into ordinary fields are params: the step keeps a
    // placeholder, and a `--param` with the same value names it. `all_typed`
    // keeps every typed value in the saved range (even when `--param` also
    // names it) so residual-literal checks cover every typed input.
    //
    // A value shorter than [`MIN_TEMPLATED_VALUE_CHARS`] is not a param: it is
    // too common to replace inside a request, so the requests keep it literal,
    // and a param that fills nothing would let a run name a value the flow
    // keeps sending the recorded one for. Such a step keeps the recorded value
    // instead, which is what the request carries.
    let mut typed: Vec<(String, String)> = Vec::new();
    let mut all_typed: Vec<(String, String)> = Vec::new();
    let mut literal_typed: Vec<(String, String)> = Vec::new();
    let mut renames: Vec<(String, String)> = Vec::new();
    for (name, value, seq) in &input.recorder.typed {
        if !input.commands.iter().any(|(s, _)| s == seq) {
            continue;
        }
        let mut name = name.clone();
        if let Some((explicit, _)) = input.params.iter().find(|(_, v)| v == value) {
            if *explicit != name && !renames.iter().any(|(from, _)| *from == name) {
                renames.push((name, explicit.clone()));
            }
            if !all_typed.iter().any(|(n, v)| n == explicit && v == value) {
                all_typed.push((explicit.clone(), value.clone()));
            }
            continue;
        }
        if input.params.iter().any(|(n, _)| *n == name) {
            let renamed = format!("{}_typed", name);
            renames.push((name, renamed.clone()));
            name = renamed;
        }
        if value.chars().count() < MIN_TEMPLATED_VALUE_CHARS {
            if !literal_typed.iter().any(|(n, _)| *n == name) {
                literal_typed.push((name.clone(), value.clone()));
            }
        } else if !typed.iter().any(|(n, _)| *n == name) {
            typed.push((name.clone(), value.clone()));
        }
        if !all_typed.iter().any(|(n, v)| *n == name && v == value) {
            all_typed.push((name, value.clone()));
        }
    }
    let commands: Vec<(u64, Value)> = input
        .commands
        .iter()
        .map(|(seq, cmd)| {
            let mut cmd = cmd.clone();
            let _ = map_strings(&mut cmd, &|text| {
                let mut text = text.to_string();
                for (name, value) in &literal_typed {
                    text = text.replace(&format!("{{{{{}}}}}", name), value);
                }
                for (from, to) in &renames {
                    text = text.replace(&format!("{{{{{}}}}}", from), &format!("{{{{{}}}}}", to));
                }
                Ok(text)
            });
            (*seq, cmd)
        })
        .collect();
    let mut explicit_and_typed = input.params.to_vec();
    explicit_and_typed.extend(typed.iter().cloned());
    // The names the agent passed or typed itself, which name what a run is
    // asked for: a request that carries one of them is the flow's default
    // answer, ahead of a request that only carries a value read from a
    // response.
    let mut user_params: Vec<String> = input.params.iter().map(|(n, _)| n.clone()).collect();
    for (name, _) in &typed {
        if !user_params.contains(name) {
            user_params.push(name.clone());
        }
    }
    let mut given = with_page_query_params(&start, &policy, &explicit_and_typed, input.entries);

    let mut steps: Vec<Step> = Vec::new();
    let mut gaps = Vec::new();
    let mut dropped_headers: Vec<String> = Vec::new();
    let mut request_ids: Vec<String> = Vec::new();
    let mut bodies: Vec<(String, Value)> = Vec::new();
    let mut secret_requests: Vec<String> = Vec::new();
    let mut secret_dropped: Vec<String> = Vec::new();
    let mut har_ids: HashMap<String, String> = HashMap::new();
    // The id each request had in the capture (`s<seq>r<n>`), which `flow
    // steps` numbering gives, next to its id in the saved range.
    let mut capture_ids: Vec<(String, String)> = Vec::new();
    // Recorded Referer values, to restore if a page-query param turns out to
    // be carried by the Referer alone.
    let mut referers: Vec<(String, String, String)> = Vec::new();

    for (index, (seq, cmd)) in commands.iter().enumerate() {
        let tagged: Vec<&HarEntry> = input
            .entries
            .iter()
            .filter(|e| input.recorder.request_tags.get(&e.request_id) == Some(seq))
            .collect();
        let mut requests: Vec<Request> = Vec::new();
        let mut seen = Vec::new();
        for (e, parsed, extract) in candidates(&tagged, &policy) {
            let known = carries_secret(e, &input.recorder.secrets);
            if known || input.recorder.unknown_secret_seqs.contains(seq) {
                if !secret_requests.contains(&e.request_id) {
                    secret_requests.push(e.request_id.clone());
                    let what = dropped_name(e, &input.recorder.secrets, known);
                    let verb = if known { "carried" } else { "may carry" };
                    secret_dropped.push(format!("{} {}", what, verb));
                    gaps.push(json!({
                        "step": index + 1,
                        "command": describe_command(cmd),
                        "reason": format!(
                            "{} {} a value typed or pasted into a secret field, so it was not saved; fill a non-secret field or use a declared tool for a reusable flow",
                            what, verb
                        ),
                    }));
                }
                continue;
            }
            let key = format!(
                "{} {} {} {}",
                e.method,
                e.url,
                e.post_data.as_deref().unwrap_or(""),
                extract.as_ref().map(|x| x.to_string()).unwrap_or_default()
            );
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let body_len = serde_json::to_string(&parsed).map(|t| t.len()).unwrap_or(0);
            let mut headers = BTreeMap::new();
            let mut stripped_auth = false;
            for (k, v) in &e.request_headers {
                let lower = k.to_ascii_lowercase();
                if lower.starts_with(':') {
                    continue;
                }
                let class = classify_header(&lower);
                if matches!(class, HeaderClass::Credential | HeaderClass::Dropped) {
                    if class == HeaderClass::Credential {
                        stripped_auth = true;
                    }
                    if !dropped_headers.contains(&lower) && lower != "host" {
                        dropped_headers.push(lower);
                    }
                    continue;
                }
                if lower == "referer" {
                    referers.push((
                        format!("s{}r{}", index + 1, requests.len() + 1),
                        k.clone(),
                        v.clone(),
                    ));
                }
                // A header that repeats a page binds placeholders inside its
                // URL; any other header carries a param only as its whole
                // value, so a typed word that reads as a token inside a media
                // type or a list is left as recorded.
                headers.insert(
                    k.clone(),
                    match header_slot(&lower) {
                        Slot::Url => template::templatize(v, &given, Slot::Url),
                        _ => slots::templatize_header(&lower, v, &given),
                    },
                );
            }
            let item_fields = item_fields(&parsed);
            let id = format!("s{}r{}", index + 1, requests.len() + 1);
            // A write's response is not a source: the flow would have to send it.
            if !is_write(&e.method, e.post_data.as_deref()) {
                bodies.push((id.clone(), parsed.clone()));
            }
            request_ids.push(id.clone());
            capture_ids.push((format!("s{}r{}", seq, requests.len() + 1), id.clone()));
            har_ids.insert(id.clone(), e.request_id.clone());
            requests.push(Request {
                id,
                method: e.method.clone(),
                url: template::templatize(&e.url, &given, Slot::Url),
                headers,
                body: e
                    .post_data
                    .as_deref()
                    .map(|b| template::templatize_body(b, &given, &e.request_headers)),
                tier: None,
                expect: Expect {
                    status: e.status.map(|s| s as u16),
                    mime: e.mime_type.clone(),
                    signature: signature(&parsed),
                    bytes: body_len as u64,
                    item_fields,
                    extract,
                    ok_flags: ok_flags(&parsed),
                    // A key with a dot in it cannot be told from a nested path.
                    list: main_list(&parsed)
                        .and_then(|(path, _)| path)
                        .filter(|path| !list_gone(path, &parsed)),
                    stripped_auth,
                },
            });
        }
        let action = cmd.get("action").and_then(|a| a.as_str()).unwrap_or("");
        let interactive = matches!(
            action,
            "navigate"
                | "click"
                | "dblclick"
                | "fill"
                | "type"
                | "press"
                | "select"
                | "check"
                | "uncheck"
                | "submit"
                | "getbyrole"
        );
        if requests.is_empty() && interactive {
            let reason = if input.login_wall && index + 1 == input.commands.len() {
                "the page asked for a login; this step needs an account, and the flow stops before it"
            } else if tagged.is_empty() {
                "no network traffic while this command ran"
            } else if tagged.iter().any(|e| policy.allows_url(&e.url)) {
                "first-party traffic was documents or static files, not a JSON API"
            } else {
                "only third-party traffic"
            };
            // `kind` marks the reason a step with no request gets, so a save
            // can replace it; the save report does not carry it.
            let kind = if reason.starts_with("the page asked") {
                "login-wall"
            } else {
                "no-requests"
            };
            gaps.push(json!({
                "step": index + 1,
                "command": describe_command(cmd),
                "reason": reason,
                "kind": kind,
            }));
        }
        steps.push(Step {
            seq: *seq,
            ok: input.recorder.is_ok(*seq),
            command: cmd.clone(),
            requests,
        });
    }

    if request_ids.is_empty() && !secret_dropped.is_empty() {
        return Err(format!(
            "no first-party JSON requests could be saved for {}: {} a value typed into a secret field, so not saved. To make a reusable flow, fill a non-secret field or use a declared tool",
            base,
            secret_dropped.join(" and ")
        ));
    }
    if request_ids.is_empty() {
        return Err(format!(
            "no first-party JSON requests were recorded for {}; this flow has nothing to replay over HTTP",
            base
        ));
    }
    // A page-query value that only a Referer carries is the page's address,
    // not an input of the requests: keep the recorded Referer.
    let unused: Vec<String> = given
        .iter()
        .filter(|(k, _)| {
            !input.params.iter().any(|(n, _)| n == k) && !typed.iter().any(|(n, _)| n == k)
        })
        .map(|(k, _)| k.clone())
        .filter(|k| {
            let placeholder = format!("{{{{{}}}}}", k);
            let used = steps.iter().flat_map(|s| s.requests.iter()).any(|r| {
                r.url.contains(&placeholder)
                    || r.body.as_deref().is_some_and(|b| b.contains(&placeholder))
                    || r.headers.iter().any(|(h, v)| {
                        !h.eq_ignore_ascii_case("referer") && v.contains(&placeholder)
                    })
            });
            !used
        })
        .collect();
    if !unused.is_empty() {
        given.retain(|(k, _)| !unused.contains(k));
        for req in steps.iter_mut().flat_map(|s| s.requests.iter_mut()) {
            for (id, key, original) in &referers {
                if *id == req.id {
                    let kept = template::templatize(
                        original,
                        &given,
                        header_slot(&key.to_ascii_lowercase()),
                    );
                    req.headers.insert(key.clone(), kept);
                }
            }
        }
    }
    let page_segments: Vec<String> = url::Url::parse(&start)
        .ok()
        .and_then(|u| u.path_segments().map(|p| p.map(String::from).collect()))
        .unwrap_or_default();
    let links = link_requests(&mut steps, &bodies, &har_ids, &page_segments, &given);
    let mut params: Vec<Param> = given
        .iter()
        .map(|(k, v)| {
            if input.params.iter().any(|(n, _)| n == k) {
                Param {
                    name: k.clone(),
                    example: Some(v.clone()),
                    source: ParamSource::Typed,
                    from: None,
                }
            } else if typed.iter().any(|(n, _)| n == k) {
                Param {
                    name: k.clone(),
                    example: None,
                    source: ParamSource::Typed,
                    from: None,
                }
            } else {
                Param {
                    name: k.clone(),
                    example: Some(v.clone()),
                    source: ParamSource::Query,
                    from: Some(ParamFrom {
                        page_query: Some(k.clone()),
                        ..ParamFrom::default()
                    }),
                }
            }
        })
        .collect();
    for (name, _) in &typed {
        if !given.iter().any(|(n, _)| n == name) {
            params.push(Param {
                name: name.clone(),
                example: None,
                source: ParamSource::Typed,
                from: None,
            });
        }
    }
    params.extend(links.params);
    let output = match input.output {
        Some(id) if request_ids.iter().any(|r| r == id) => {
            let url_of = |saved: &str| {
                steps
                    .iter()
                    .flat_map(|s| s.requests.iter())
                    .find(|r| r.id == saved)
                    .map(|r| r.url.clone())
                    .unwrap_or_default()
            };
            match capture_ids.iter().find(|(c, saved)| c == id && saved != id) {
                Some((_, other)) => {
                    return Err(format!(
                        "{id} is ambiguous: saved {id} ({}) or capture {id}, saved as {other} ({}); \
                         use --output with one of them after renumbering the range, or save from step 1",
                        url_of(id),
                        url_of(other)
                    ));
                }
                None => id.to_string(),
            }
        }
        Some(id) => match capture_ids.iter().find(|(c, _)| c == id) {
            Some((_, saved)) => saved.clone(),
            None => {
                let mut valid: Vec<String> = request_ids.clone();
                for (c, s) in &capture_ids {
                    if c != s {
                        valid.push(c.clone());
                    }
                }
                return Err(format!(
                    "unknown request id '{}' for --output; valid ids: {}",
                    id,
                    valid.join(", ")
                ));
            }
        },
        None => default_output(&steps, &user_params),
    };

    let item_fields = steps
        .iter()
        .flat_map(|s| s.requests.iter())
        .find(|r| r.id == output)
        .map(|r| r.expect.item_fields.clone())
        .unwrap_or_default();
    // A recorded flag is part of the format a run checks, so a file that keeps
    // one says so in its version.
    let version = if steps
        .iter()
        .flat_map(|s| &s.requests)
        .any(|r| !r.expect.ok_flags.is_empty())
    {
        FLOW_VERSION_OK_FLAGS
    } else {
        FLOW_VERSION
    };
    let (writes, pinning_writes) = collect_writes(&input, &policy, &given, &har_ids);
    let flow = Flow {
        version,
        name: input.name.to_string(),
        origin: host.clone(),
        start_url: start.clone(),
        allowed_hosts: policy.hosts().to_vec(),
        reach: recorded_reach(&start, input.local_names),
        created_at: input.created_at.clone(),
        created_by: Some(CreatedBy {
            tool: "agent-browser".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }),
        description: input.description.map(String::from),
        redacted_steps: commands
            .iter()
            .enumerate()
            .filter(|(_, (_, c))| c["redacted"] == true)
            .map(|(i, _)| i + 1)
            .collect(),
        params,
        output: output.clone(),
        item_fields,
        provenance: "observed".to_string(),
        verified_at: None,
        last_failed_at: None,
        writes,
        steps,
    };
    let mut flow = flow;
    scrub(&mut flow, &input.recorder.secrets);
    // A `--param` that no saved request or replayed command can carry would be
    // dropped from the run, so the save refuses instead of writing a flow that
    // quietly sends the recorded value.
    if let Some(message) = unreached_param(&flow, input.params, &all_typed) {
        return Err(message);
    }

    // A write the flow does not keep as a request (a form post, a non-JSON
    // mutation) cannot be repeated over HTTP: its effect stays in the site's
    // session, so every request a run sends starts on the replay tier, which
    // repeats the recorded steps, and the report says why. Only a write the
    // site answered can change that session: a beacon still loading at save
    // (a `keepalive` fetch) or a one-way `navigator.sendBeacon` set no state a
    // later response reads. A write to another site changes nothing the flow
    // reads back, so it pins nothing.
    let output_step = flow
        .steps
        .iter()
        .position(|s| s.requests.iter().any(|r| r.id == output));
    let unkept: Vec<(usize, String, String)> = flow
        .writes
        .iter()
        .filter(|w| flow.request(&w.id).is_none() && policy.allows_url(&w.url))
        .filter(|w| pinning_writes.contains(&w.id))
        .filter(|w| output_step.is_some_and(|at| w.step <= at + 1))
        .map(|w| (w.step, w.method.clone(), w.url.clone()))
        .collect();
    if !unkept.is_empty() {
        // Pinning only the output would leave an earlier kept write on HTTP,
        // where it lands before the replay and makes the replay refuse.
        let sent = dependencies(&flow, &output);
        for req in flow.steps.iter_mut().flat_map(|s| s.requests.iter_mut()) {
            if sent.contains(&req.id) {
                req.tier = Some(Tier::Replay);
            }
        }
        for (step, method, url) in &unkept {
            let command = flow
                .steps
                .get(step.saturating_sub(1))
                .map(|s| describe_command(&s.command))
                .unwrap_or_default();
            gaps.push(json!({
                "step": step,
                "command": command,
                "reason": format!(
                    "step {} sent {} {}, which a run cannot repeat over HTTP: the site kept it in the session, so the flow answers {} from the replay tier, which repeats the recorded steps",
                    step, method, url, output
                ),
            }));
        }
    }

    let requests_report: Vec<Value> = flow
        .requests()
        .map(|r| {
            json!({
                "id": r.id,
                "method": r.method,
                "url": r.url,
                "bytes": r.expect.bytes,
            })
        })
        .collect();

    let mut report = json!({
        "name": input.name,
        "origin": host,
        "steps": input.commands.len(),
        "requests": requests_report,
        "output": output,
        "params": flow.params.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
        "detectedParams": flow.params.iter().filter(|p| p.from.is_some()).collect::<Vec<_>>(),
        "references": links.references,
        "writes": flow.writes,
        "gaps": gaps,
        "droppedHeaders": dropped_headers,
        "verified": false,
    });
    // The report names commands from the recording; they pass the same
    // scrub as the file.
    if let Some(gaps) = report["gaps"].as_array_mut() {
        for g in gaps {
            if let Some(text) = g["command"].as_str() {
                let clean = scrub_command_text(text, &input.recorder.secrets);
                g["command"] = json!(clean);
            }
        }
    }
    Ok((flow, report))
}

/// A `describe_command` line with its URL and any known secret scrubbed.
fn scrub_command_text(text: &str, secrets: &[String]) -> String {
    if holds_secret(text, secrets) {
        let action = text.split(' ').next().unwrap_or("");
        return format!("{action} {REDACTED}");
    }
    match text.split_once(' ') {
        Some((action, target)) => match scrub_url(target) {
            Some(clean) => format!("{action} {clean}"),
            None => text.to_string(),
        },
        None => text.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Params and references found in the recording
// ---------------------------------------------------------------------------

struct Links {
    /// Values that came from an item of an earlier list: the agent picks one.
    params: Vec<Param>,
    /// Values that came from a single field of an earlier response: filled in
    /// at run time from that response.
    references: Vec<Value>,
}

/// Values a request sends: query values, path segments and JSON body scalars.
fn sent_values(req: &Request) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(url) = url::Url::parse(&req.url) {
        out.extend(url.query_pairs().map(|(_, v)| v.into_owned()));
        if let Some(segs) = url.path_segments() {
            out.extend(segs.map(|s| {
                urlencoding::decode(s)
                    .map(|d| d.into_owned())
                    .unwrap_or_default()
            }));
        }
    }
    if let Some(body) = req
        .body
        .as_deref()
        .and_then(|b| serde_json::from_str::<Value>(b).ok())
    {
        collect_scalars(&body, &mut out);
    }
    // Short values (ids like "1", flags like "es") match unrelated fields by chance.
    out.retain(|v| v.chars().count() >= 3 && !v.contains("{{"));
    out.sort();
    out.dedup();
    out
}

fn collect_scalars(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => m.values().for_each(|c| collect_scalars(c, out)),
        Value::Array(a) => a.iter().for_each(|c| collect_scalars(c, out)),
        Value::String(s) => out.push(s.clone()),
        Value::Number(n) => out.push(n.to_string()),
        _ => {}
    }
}

fn looks_generated(v: &str) -> bool {
    let mixed_case =
        v.chars().any(|c| c.is_ascii_uppercase()) && v.chars().any(|c| c.is_ascii_lowercase());
    v.chars().count() >= 6 && (v.chars().any(|c| c.is_ascii_digit()) || mixed_case)
}

/// Replace a value, plain or URL-encoded, with a placeholder.
fn replace_value(text: &str, value: &str, placeholder: &str) -> String {
    let encoded = urlencoding::encode(value).into_owned();
    replace_token(
        &replace_token(text, &encoded, placeholder),
        value,
        placeholder,
    )
}

/// Replace `needle` only where it stands alone, not inside a longer word:
/// `401` in `theater=401`, never in `14011`.
fn replace_token(text: &str, needle: &str, with: &str) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find(needle) {
        let before = rest[..i].chars().next_back();
        let after = rest[i + needle.len()..].chars().next();
        let bounded = !before.is_some_and(word) && !after.is_some_and(word);
        out.push_str(&rest[..i]);
        out.push_str(if bounded { with } else { needle });
        rest = &rest[i + needle.len()..];
    }
    out.push_str(rest);
    out
}

/// Where `needle` sits in `body`, as a path like `token` or `data[].sessionId`,
/// and whether the path crosses a list.
fn find_value(body: &Value, needle: &str, path: &str) -> Option<(String, bool)> {
    match body {
        Value::Object(m) => m.iter().find_map(|(k, v)| {
            let child = if path.is_empty() {
                k.clone()
            } else {
                format!("{}.{}", path, k)
            };
            find_value(v, needle, &child)
        }),
        Value::Array(a) => a
            .iter()
            .find_map(|v| find_value(v, needle, &format!("{}[]", path)))
            .map(|(p, _)| (p, true)),
        Value::String(s) if s == needle => Some((path.to_string(), false)),
        Value::Number(n) if n.to_string() == needle => Some((path.to_string(), false)),
        _ => None,
    }
}

fn link_requests(
    steps: &mut [Step],
    bodies: &[(String, Value)],
    har_ids: &HashMap<String, String>,
    page_segments: &[String],
    given: &[(String, String)],
) -> Links {
    let mut links = Links {
        params: Vec::new(),
        references: Vec::new(),
    };
    let given_values: Vec<&str> = given.iter().map(|(_, v)| v.as_str()).collect();
    // Path segments of each request, to tell a response value that is the
    // site's own structure (`api`, `v10`) from one the run chooses.
    let segments: HashMap<String, Vec<String>> = steps
        .iter()
        .flat_map(|s| s.requests.iter())
        .map(|r| {
            let segs = url::Url::parse(&r.url)
                .ok()
                .and_then(|u| u.path_segments().map(|p| p.map(String::from).collect()))
                .unwrap_or_default();
            (r.id.clone(), segs)
        })
        .collect();
    // Position of every request, writes included, so a write can take a value
    // from any response that came before it.
    let rank: HashMap<String, usize> = steps
        .iter()
        .flat_map(|s| s.requests.iter())
        .enumerate()
        .map(|(i, r)| (r.id.clone(), i))
        .collect();
    for step in steps.iter_mut() {
        for req in step.requests.iter_mut() {
            let id = req.id.clone();
            let own = rank.get(&id).copied().unwrap_or(0);
            let earlier: Vec<(String, Value)> = bodies
                .iter()
                .filter(|(from, _)| rank.get(from).is_some_and(|r| *r < own))
                .cloned()
                .collect();
            for value in sent_values(req) {
                // The page's own path (owner, repo, section) is the site's
                // structure, not a choice the run makes.
                if given_values.contains(&value.as_str()) || page_segments.contains(&value) {
                    continue;
                }
                // Blocks of the same document are one response, not a chain.
                let same_response = |from: &str| {
                    har_ids.get(from).is_some() && har_ids.get(from) == har_ids.get(&id)
                };
                // The latest response that holds the value supplies it, except
                // an echo: a response whose own request path already has the
                // value just repeats it. A list is preferred over a single field.
                let sources: Vec<(String, String, bool)> = earlier
                    .iter()
                    .rev()
                    .filter(|(from, _)| !same_response(from))
                    .filter(|(from, _)| {
                        !segments.get(from).is_some_and(|segs| segs.contains(&value))
                    })
                    .filter_map(|(from, body)| {
                        find_value(body, &value, "").map(|(p, l)| (from.clone(), p, l))
                    })
                    .collect();
                let Some((from, path, in_list)) = sources
                    .iter()
                    .find(|(_, _, l)| *l)
                    .or(sources.first())
                    .cloned()
                else {
                    continue;
                };
                // A value in the path of a request sent before that response
                // could have supplied it, or of the request it came from, is
                // structure rather than data from that response.
                let own_rank = rank.get(&from).copied().unwrap_or(0);
                let structural = segments.iter().any(|(rid, segs)| {
                    rank.get(rid).is_some_and(|r| *r <= own_rank) && segs.contains(&value)
                });
                if structural {
                    continue;
                }
                // Words and codes like "es-AR" or "public" repeat across a site's
                // responses; only generated values (ids, keys) are worth chaining.
                if !in_list && !looks_generated(&value) {
                    continue;
                }
                let placeholder = if in_list {
                    let field = path
                        .rsplit(['.', ']'])
                        .next()
                        .map(|f| {
                            f.chars()
                                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                                .collect::<String>()
                        })
                        .filter(|f| !f.is_empty())
                        .unwrap_or_else(|| "value".to_string());
                    let name = match links
                        .params
                        .iter()
                        .find(|p| p.example.as_deref() == Some(value.as_str()))
                    {
                        Some(p) => p.name.clone(),
                        None => {
                            let mut name = field.clone();
                            let mut n = 2;
                            while links.params.iter().any(|p| p.name == name)
                                || given.iter().any(|(k, _)| *k == name)
                            {
                                name = format!("{}{}", field, n);
                                n += 1;
                            }
                            links.params.push(Param {
                                name: name.clone(),
                                example: Some(value.clone()),
                                source: ParamSource::Response,
                                from: Some(ParamFrom {
                                    request: Some(from.clone()),
                                    list: Some(path.clone()),
                                    ..ParamFrom::default()
                                }),
                            });
                            name
                        }
                    };
                    format!("{{{{{}}}}}", name)
                } else {
                    links
                        .references
                        .push(json!({ "request": id, "from": from, "path": path }));
                    format!("{{{{@{}.{}}}}}", from, path)
                };
                req.url = replace_value(&req.url, &value, &placeholder);
                req.body = req
                    .body
                    .as_deref()
                    .map(|b| replace_value(b, &value, &placeholder));
            }
        }
    }
    links
}

/// Request ids a request needs answers from, in run order.
pub fn dependencies(flow: &Flow, id: &str) -> Vec<String> {
    // A flow with no output answers with nothing in particular, so a run
    // sends every request and every write goes through the gate.
    if id.is_empty() {
        return flow.requests().map(|r| r.id.clone()).collect();
    }
    let refs_of = |rid: &str| -> Vec<String> {
        flow.request(rid)
            .map(|r| {
                let text = format!("{} {}", r.url, r.body.as_deref().unwrap_or(""));
                text.match_indices("{{@")
                    .filter_map(|(i, _)| text[i + 3..].split('.').next().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let expand = |needed: &mut Vec<String>| {
        let mut i = 0;
        while i < needed.len() {
            for dep in refs_of(&needed[i].clone()) {
                if !needed.contains(&dep) {
                    needed.push(dep);
                }
            }
            i += 1;
        }
    };
    let mut needed = vec![id.to_string()];
    // A site keeps what a write changed in its session, not only in a value a
    // later request reads back, so every kept write before the output request
    // is a prerequisite the run sends first. When a request this run needs,
    // the output's own dependencies included, already starts at replay, the
    // replay repeats the recorded steps and sends those writes itself: sending
    // an earlier unpinned write over HTTP first makes that replay refuse to
    // repeat it.
    if let Some(at) = flow.requests().position(|r| r.id == id) {
        let mut prereqs: Vec<String> = flow
            .requests()
            .take(at)
            .filter(|r| flow.write(&r.id).is_some())
            .map(|r| r.id.clone())
            .collect();
        loop {
            let mut candidate = needed.clone();
            candidate.extend(prereqs.iter().cloned());
            expand(&mut candidate);
            let replay_pins: Vec<String> = candidate
                .iter()
                .filter(|req| send::starts_at_replay(flow, req))
                .cloned()
                .collect();
            let kept: Vec<String> = prereqs
                .iter()
                .filter(|req| replay_pins.is_empty() || send::starts_at_replay(flow, req))
                .cloned()
                .collect();
            let mut next = needed.clone();
            for pin in &replay_pins {
                if !next.contains(pin) {
                    next.push(pin.clone());
                }
            }
            if kept.len() == prereqs.len() && next.len() == needed.len() {
                needed = candidate;
                break;
            }
            needed = next;
            prereqs = kept;
        }
    } else {
        expand(&mut needed);
    }
    flow.requests()
        .map(|r| r.id.clone())
        .filter(|r| needed.iter().any(|n| n == r))
        .collect()
}

/// Field names an agent can pass to `--where` and `--fields`: the keys of the
/// first item of the response's main list, with one level of dotted paths.
fn item_fields(body: &Value) -> Vec<String> {
    let Some((_, items)) = main_list(body) else {
        return Vec::new();
    };
    let Some(first) = items.first().and_then(|i| i.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (k, v) in first {
        match v.as_object() {
            Some(child) if !child.is_empty() => {
                out.extend(child.keys().map(|c| format!("{}.{}", k, c)))
            }
            _ => out.push(k.clone()),
        }
    }
    out
}

/// The request the flow answers with when the agent does not pick one: a
/// request that carries a param the agent passed or typed, else one that uses
/// any param, else the largest response. A value read from a response is not
/// what the run was asked for, so a step that only repeats them never wins
/// over a step that carries the agent's own.
fn default_output(steps: &[Step], user_params: &[String]) -> String {
    let requests: Vec<&Request> = steps.iter().flat_map(|s| s.requests.iter()).collect();
    let uses = |r: &Request, name: &str| {
        let slot = format!("{{{{{}}}}}", name);
        r.url.contains(&slot) || r.body.as_deref().is_some_and(|b| b.contains(&slot))
    };
    let own_params = |r: &Request| user_params.iter().filter(|n| uses(r, n)).count();
    let uses_param =
        |r: &&Request| r.url.contains("{{") || r.body.as_deref().is_some_and(|b| b.contains("{{"));
    let pool: Vec<&Request> = if requests.iter().any(|r| own_params(r) > 0) {
        requests
            .iter()
            .copied()
            .filter(|r| own_params(r) > 0)
            .collect()
    } else if requests.iter().any(uses_param) {
        requests.iter().copied().filter(uses_param).collect()
    } else {
        requests
    };
    pool.iter()
        .max_by_key(|r| (own_params(r), r.expect.bytes))
        .map(|r| r.id.clone())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Output shaping
// ---------------------------------------------------------------------------

/// `--where field=value` (case-insensitive substring), `--fields a,b.c`, `--limit n`.
#[derive(Default)]
pub struct Shape {
    pub filters: Vec<(String, String)>,
    pub fields: Vec<String>,
    pub limit: Option<usize>,
}

impl Shape {
    pub fn from_cmd(cmd: &Value) -> Shape {
        let filters = cmd
            .get("where")
            .and_then(|v| v.as_object())
            .map(|o| {
                o.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_lowercase()))
                    .collect()
            })
            .unwrap_or_default();
        let fields = cmd
            .get("fields")
            .and_then(|v| v.as_str())
            .map(|f| {
                f.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let limit = cmd
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize);
        Shape {
            filters,
            fields,
            limit,
        }
    }

    fn is_empty(&self) -> bool {
        self.filters.is_empty() && self.fields.is_empty() && self.limit.is_none()
    }
}

fn lookup<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(v, |cur, key| cur.get(key))
}

fn as_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The list the response is about: the body itself if it is an array, else
/// the heaviest list of objects anywhere in it (GraphQL nests it under `data`).
fn main_list(body: &Value) -> Option<(Option<String>, &Vec<Value>)> {
    if let Some(items) = body.as_array() {
        return Some((None, items));
    }
    let mut best: Option<(String, &Vec<Value>)> = None;
    collect_lists(body, "", &mut best);
    best.map(|(k, v)| (Some(k), v))
}

fn collect_lists<'a>(v: &'a Value, path: &str, best: &mut Option<(String, &'a Vec<Value>)>) {
    let Some(map) = v.as_object() else { return };
    for (k, child) in map {
        let here = if path.is_empty() {
            k.clone()
        } else {
            format!("{}.{}", path, k)
        };
        match child {
            Value::Array(items) if items.first().is_some_and(|i| i.is_object()) => {
                // The heaviest list, not the longest: GraphQL metadata (cache
                // hints, errors) can have more entries than the data.
                let weight =
                    |l: &Vec<Value>| serde_json::to_string(l).map(|t| t.len()).unwrap_or(0);
                if best.as_ref().is_none_or(|(_, b)| weight(items) > weight(b)) {
                    *best = Some((here, items));
                }
            }
            Value::Object(_) => collect_lists(child, &here, best),
            _ => {}
        }
    }
}

/// Whether the list at the recorded path in `body` is gone: absent or no
/// longer an array. A list that is present and empty is not gone.
pub(crate) fn list_gone(path: &str, body: &Value) -> bool {
    !lookup(body, path).is_some_and(|v| v.is_array())
}

/// Field names used in `--where` or `--fields` that no item has.
pub fn unknown_fields(body: &Value, shape: &Shape) -> Vec<String> {
    let Some((_, items)) = main_list(body) else {
        return Vec::new();
    };
    if items.is_empty() {
        return Vec::new();
    }
    shape
        .filters
        .iter()
        .map(|(f, _)| f)
        .chain(shape.fields.iter())
        .filter(|f| !items.iter().any(|item| lookup(item, f).is_some()))
        .cloned()
        .collect()
}

pub fn apply_shape(body: Value, shape: &Shape) -> Value {
    if shape.is_empty() {
        return body;
    }
    let Some((key, items)) = main_list(&body) else {
        return body;
    };
    let total = items.len();
    let mut matched = 0usize;
    let mut kept = Vec::new();
    for item in items.iter().filter(|item| {
        shape.filters.iter().all(|(path, needle)| {
            lookup(item, path)
                .map(|v| as_text(v).to_lowercase().contains(needle.as_str()))
                .unwrap_or(false)
        })
    }) {
        matched += 1;
        if shape.limit.is_some_and(|limit| kept.len() >= limit) {
            continue;
        }
        if shape.fields.is_empty() {
            kept.push(item.clone());
        } else {
            let mut out = Map::new();
            for f in &shape.fields {
                if let Some(v) = lookup(item, f) {
                    out.insert(f.clone(), v.clone());
                }
            }
            kept.push(Value::Object(out));
        }
    }
    json!({ "list": key, "total": total, "matched": matched, "items": kept })
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

pub fn flows_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("AGENT_BROWSER_FLOWS_DIR") {
        return PathBuf::from(dir);
    }
    std::env::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".agent-browser")
        .join("flows")
}

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "invalid flow name '{}': use letters, digits, '-' or '_'",
            name
        ));
    }
    Ok(())
}

pub fn flow_path(origin: &str, name: &str) -> Result<PathBuf, String> {
    validate_origin(origin)?;
    validate_name(name)?;
    Ok(flows_dir().join(origin).join(format!("{}.json", name)))
}

/// Flow files hold recorded URLs and form values, so only the owner can read
/// them, from the moment they are created.
#[cfg(unix)]
fn create_private_dirs(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    for d in [dir, flows_dir().as_path()] {
        if d.starts_with(flows_dir()) && d.exists() {
            // Strip group/other permissions without adding write bits back to
            // a directory the owner explicitly made read-only (e.g. 0o500).
            let current = std::fs::metadata(d)?.permissions().mode() & 0o777;
            let narrowed = current & 0o700;
            if narrowed != current {
                std::fs::set_permissions(d, std::fs::Permissions::from_mode(narrowed))?;
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn create_private_dirs(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Write the flow file in one atomic step: a private temporary file in the
/// same directory is written and synced, then renamed over `path`. A failed
/// write removes the temp file and leaves the previous flow file intact; a
/// crash before the rename can leave a `.flow-*.tmp` file, which loaders
/// ignore.
fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.is_file() && meta.permissions().readonly() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} is read-only", path.display()),
            ));
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let temp = tempfile::Builder::new()
        .prefix(".flow-")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    {
        let mut file = temp.as_file();
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    // Dropping the failed `NamedTempFile` in `PersistError` removes it.
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// The origin directories to work on, sorted by name. A filter picks the
/// directory whose host matches it exactly; only when no directory does, the
/// site's base domain decides, so `--origin a.example.com` never reaches
/// `b.example.com`. A symbolic link is not an origin directory.
fn origin_dirs(origin: Option<&str>) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(flows_dir()) else {
        return Vec::new();
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().to_string(),
                entry.path(),
            )
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    let Some(filter) = origin else {
        return dirs;
    };
    if dirs
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case(filter))
    {
        return dirs
            .into_iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(filter))
            .collect();
    }
    // Only a bare base domain stands for the sites under it. A full host
    // (`a.example.com`) narrowed to its base domain would reach a sibling
    // (`b.example.com`) once its own directory is gone, which the doc comment
    // above and the docs both rule out.
    let base = base_domain(filter);
    if !base.eq_ignore_ascii_case(filter) {
        return Vec::new();
    }
    dirs.into_iter()
        .filter(|(name, _)| base == base_domain(name))
        .collect()
}

/// A saved flow file by name, in each origin directory that holds one. A file
/// only counts when it really is the saved flow it is named for: a flows
/// directory can also hold other JSON, and that must never be deleted.
fn flow_files(name: &str, origin: Option<&str>) -> Vec<(String, PathBuf)> {
    let file_name = format!("{}.json", name);
    origin_dirs(origin)
        .into_iter()
        .filter_map(|(dir_origin, dir)| {
            let path = dir.join(&file_name);
            if !path.is_file() {
                return None;
            }
            let flow = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| serde_json::from_str::<Flow>(&text).ok())?;
            (flow.name == name).then_some((dir_origin, path))
        })
        .collect()
}

/// Remove an origin directory a delete left empty, so `flow list` and the
/// filesystem agree. The flows directory itself stays.
fn remove_empty_origin_dir(dir: &std::path::Path) {
    if dir == flows_dir() || !dir.starts_with(flows_dir()) {
        return;
    }
    // A symbolic link is never an origin directory of ours.
    if !std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    let empty = std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none());
    if empty {
        let _ = std::fs::remove_dir(dir);
    }
}

/// Remove one saved flow by name.
pub fn delete_flow(name: &str, origin: Option<&str>) -> Result<Value, String> {
    validate_name(name)?;
    let mut matches = flow_files(name, origin);
    match matches.len() {
        0 => Err(unreadable_flow(name, origin).unwrap_or_else(|| {
            format!(
                "no saved flow named '{}'. Run `flow list` to see saved flows",
                name
            )
        })),
        1 => {
            let (dir_origin, path) = matches.remove(0);
            std::fs::remove_file(&path)
                .map_err(|e| format!("Failed to delete {}: {}", path.display(), e))?;
            if let Some(dir) = path.parent() {
                remove_empty_origin_dir(dir);
            }
            Ok(json!({ "deleted": 1, "name": name, "origin": dir_origin }))
        }
        _ => {
            let sites: Vec<&str> = matches.iter().map(|(o, _)| o.as_str()).collect();
            Err(format!(
                "flow '{}' is saved for {} sites ({}); rerun with --origin <host> to pick one",
                name,
                sites.len(),
                sites.join(", ")
            ))
        }
    }
}

/// Remove every saved flow, or only the auto-recorded ones. A file that is not
/// a saved flow, or cannot be read, is kept: a flows directory can also hold
/// other JSON, and only agent-browser's own files are ever removed.
pub fn clear_flows(origin: Option<&str>, auto_only: bool) -> Result<Value, String> {
    let mut names = Vec::new();
    let mut skipped = 0usize;
    for (_, dir) in origin_dirs(origin) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<_> = entries.flatten().filter(is_flow_file).collect();
        files.sort_by_key(|f| f.file_name());
        for file in files {
            let path = file.path();
            let flow = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| serde_json::from_str::<Flow>(&text).ok());
            let Some(flow) = flow else {
                skipped += 1;
                continue;
            };
            if auto_only && flow.provenance != "auto" {
                skipped += 1;
                continue;
            }
            std::fs::remove_file(&path)
                .map_err(|e| format!("Failed to delete {}: {}", path.display(), e))?;
            names.push(flow.name);
        }
        remove_empty_origin_dir(&dir);
    }
    Ok(json!({ "deleted": names.len(), "names": names, "skipped": skipped }))
}

pub fn write_flow(flow: &Flow) -> Result<PathBuf, String> {
    // Whatever produced the flow, nothing sensitive reaches the file.
    let mut flow = flow.clone();
    scrub(&mut flow, &[]);
    // A stored failure time is an unknown field to a binary that only knows
    // the older formats, which would fail to decode the whole file and drop
    // it. Declaring the format that has the field turns that into the upgrade
    // message instead.
    if flow.last_failed_at.is_some() && flow.version < FLOW_VERSION_LAST_FAILED_AT {
        flow.version = FLOW_VERSION_LAST_FAILED_AT;
    }
    let flow = &flow;
    let path = flow_path(&flow.origin, &flow.name)?;
    if let Some(parent) = path.parent() {
        create_private_dirs(parent)
            .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
    }
    let text = serde_json::to_string_pretty(flow).map_err(|e| e.to_string())?;
    write_private(&path, &text)
        .map_err(|e| format!("Failed to write {}: {}", path.display(), e))?;
    Ok(path)
}

/// The one pass over everything a flow file stores, run before it is
/// written. A known secret, in any encoding, anywhere in a command, a
/// request or a write becomes `<redacted>`. Credential query parameters
/// (a token in a navigation's query) are redacted where the browser went,
/// not where the run must send: in commands, the start URL, the Referer and
/// Origin headers and the writes, never in a saved request's URL, which the
/// run sends as recorded. A param named like a credential keeps no recorded
/// value, so a run must pass it. A step whose command it touches is marked
/// redacted, so the command replay never sends it.
pub(super) fn scrub(flow: &mut Flow, secrets: &[String]) {
    flow.start_url = scrub_url(&flow.start_url).unwrap_or_else(|| flow.start_url.clone());
    for (index, step) in flow.steps.iter_mut().enumerate() {
        let hit = scrub_strings(&mut step.command, secrets);
        for r in &mut step.requests {
            if holds_secret(&r.url, secrets) {
                r.url = REDACTED.to_string();
            }
            if r.body.as_deref().is_some_and(|b| holds_secret(b, secrets)) {
                r.body = Some(REDACTED.to_string());
            }
            for (name, v) in r.headers.iter_mut() {
                if holds_secret(v, secrets) {
                    *v = REDACTED.to_string();
                } else if matches!(name.to_ascii_lowercase().as_str(), "referer" | "origin") {
                    // The page the browser was on, not something the run sends.
                    if let Some(clean) = scrub_url(v) {
                        *v = clean;
                    }
                }
            }
        }
        if hit {
            step.command["redacted"] = json!(true);
            if !flow.redacted_steps.contains(&(index + 1)) {
                flow.redacted_steps.push(index + 1);
            }
        }
    }
    flow.redacted_steps.sort_unstable();
    for w in &mut flow.writes {
        if holds_secret(&w.url, secrets) {
            w.url = REDACTED.to_string();
        } else if let Some(clean) = scrub_url(&w.url) {
            w.url = clean;
        }
    }
    for p in &mut flow.params {
        if p.example.as_deref().is_some_and(|e| e != REDACTED)
            && (is_credential_param(&p.name)
                || p.example
                    .as_deref()
                    .is_some_and(|e| holds_secret(e, secrets)))
        {
            p.example = None;
        }
    }
}

/// Whether a URL had a credential parameter redacted by the scrub.
pub(super) fn is_redacted_url(url: &str) -> bool {
    url.contains(REDACTED) || url.contains(urlencoding::encode(REDACTED).as_ref())
}

/// Replace every string under `v` that holds a secret; true if any did.
fn scrub_strings(v: &mut Value, secrets: &[String]) -> bool {
    match v {
        Value::String(s) if s != REDACTED && holds_secret(s, secrets) => {
            *s = REDACTED.to_string();
            true
        }
        Value::String(s) => match scrub_url(s) {
            Some(clean) => {
                *s = clean;
                true
            }
            None => false,
        },
        // Every item is visited: stopping at the first hit would leave the
        // rest unscrubbed.
        Value::Array(items) => {
            let mut hit = false;
            for item in items {
                hit |= scrub_strings(item, secrets);
            }
            hit
        }
        Value::Object(map) => {
            let mut hit = false;
            for item in map.values_mut() {
                hit |= scrub_strings(item, secrets);
            }
            hit
        }
        _ => false,
    }
}

/// The URL with credential parameter values redacted, if it had any, in
/// its query or in a fragment of `k=v` pairs (an OAuth implicit-grant
/// callback). Only those values change; the rest stays byte for byte, so a
/// template (`{{name}}`, `{{@s1r1.token}}`), which a run fills, is kept, and
/// so is a name with no value.
fn scrub_url(url: &str) -> Option<String> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return None;
    }
    let (before_fragment, fragment) = match url.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (url, None),
    };
    let (head, query) = match before_fragment.split_once('?') {
        Some((h, q)) => (h, Some(q)),
        None => (before_fragment, None),
    };
    let query = query.map(scrub_pairs);
    // A hash-router fragment (`#/callback?k=v`) carries its pairs after `?`.
    let fragment = fragment.map(|f| match f.split_once('?') {
        Some((route, pairs)) => {
            let (pairs, hit) = scrub_pairs(pairs);
            (format!("{route}?{pairs}"), hit)
        }
        None => scrub_pairs(f),
    });
    let changed = query.as_ref().is_some_and(|q| q.1) || fragment.as_ref().is_some_and(|f| f.1);
    changed.then(|| {
        let mut out = head.to_string();
        if let Some((q, _)) = query {
            out.push('?');
            out.push_str(&q);
        }
        if let Some((f, _)) = fragment {
            out.push('#');
            out.push_str(&f);
        }
        out
    })
}

/// `k=v&k=v` with credential values redacted, and whether any were.
fn scrub_pairs(pairs: &str) -> (String, bool) {
    let redacted = urlencoding::encode(REDACTED);
    let mut changed = false;
    let parts: Vec<String> = pairs
        .split('&')
        .map(|part| {
            let Some((k, v)) = part.split_once('=') else {
                return part.to_string();
            };
            let name = url::form_urlencoded::parse(k.as_bytes())
                .next()
                .map(|(k, _)| k.into_owned())
                .unwrap_or_default();
            let value = percent_decode_lossless(&v.replace('+', " "));
            if is_credential_param(&name)
                && !value.is_empty()
                && value != REDACTED
                && !value.contains("{{")
            {
                changed = true;
                format!("{k}={redacted}")
            } else {
                part.to_string()
            }
        })
        .collect();
    (parts.join("&"), changed)
}

/// A query parameter that carries a credential: named like a credential
/// header (`authorization`, anything with `token` or `csrf`) except a
/// pagination cursor (`pageToken`, `nextPageToken`, `continuation_token`), or
/// named like a secret field (`pass`, `secret`, `otp`, `pin`, `cvv`, `card`,
/// `password`, including compound and numbered spellings such as
/// `userPassword` and `password2`), or a common credential name (`auth`,
/// `apikey`, `signature`, `jwt`). Bare `key`, `sig` and `sid` are left out:
/// publishable keys (Algolia, Google) ride in the query. Short markers match a
/// whole word, so `passengers` and `shipping` are not secrets.
fn is_credential_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let squashed: String = lower
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let cursor = squashed.ends_with("pagetoken")
        || squashed.contains("continuation")
        || squashed.contains("cursor");
    if cursor {
        return false;
    }
    if classify_header(name) == HeaderClass::Credential {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| matches!(word, "auth" | "signature" | "jwt"))
        || recorder::has_secret_word(&lower)
}

/// A flow file on disk, with the directory it was found in.
struct StoredFlow {
    dir_origin: String,
    flow: Flow,
}

impl StoredFlow {
    /// The directory, the file's origin and its start URL must agree.
    fn is_consistent(&self) -> bool {
        self.flow.origin == self.dir_origin
            && host_of(&self.flow.start_url).as_deref() == Some(self.dir_origin.as_str())
    }
}

/// A saved flow is a visible `<name>.json` file. A temp file from a save that
/// is still running, or one a crash left behind, is not a flow.
fn is_flow_file(entry: &std::fs::DirEntry) -> bool {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    !name.starts_with('.') && entry.path().extension().and_then(|e| e.to_str()) == Some("json")
}

fn newer_version(name: &str, version: u64) -> String {
    format!(
        "flow '{}' has unsupported version {}: saved by a newer agent-browser, upgrade to run it",
        name, version
    )
}

/// Checks the declared `version` field before any strict schema decode, without
/// narrowing away high bits. A future version names the upgrade path; a
/// non-integer, zero, or out-of-range version fails closed instead of falling
/// through to another origin's flow.
fn check_declared_version(name: &str, value: &Value) -> Result<(), String> {
    let Some(raw) = value.get("version") else {
        return Err(format!("flow '{}' is missing a version; re-save it", name));
    };
    match raw.as_u64() {
        Some(v) if v > u64::from(FLOW_VERSION_LAST_FAILED_AT) => Err(newer_version(name, v)),
        Some(v)
            if (u64::from(FLOW_VERSION)..=u64::from(FLOW_VERSION_LAST_FAILED_AT)).contains(&v) =>
        {
            Ok(())
        }
        _ => Err(format!(
            "flow '{}' has unsupported version {}; re-save it",
            name, raw
        )),
    }
}

/// Whether any request's expectation lists `okFlags`, even an empty list that
/// decodes to nothing.
fn carries_flags(value: &Value) -> bool {
    let steps = value.get("steps").and_then(Value::as_array);
    steps.is_some_and(|steps| {
        steps.iter().any(|step| {
            let requests = step.get("requests").and_then(Value::as_array);
            requests.is_some_and(|requests| {
                requests.iter().any(|req| {
                    req.get("expect")
                        .and_then(Value::as_object)
                        .is_some_and(|expect| expect.contains_key("okFlags"))
                })
            })
        })
    })
}

/// A recorded flag must be one a run can check: `ok` or `success`, `true`, and
/// listed once per request. The first format has no flags at all.
fn validate_flags(name: &str, value: &Value, flow: &Flow) -> Result<(), String> {
    if flow.version == FLOW_VERSION && carries_flags(value) {
        return Err(format!(
            "flow '{}' is version {} but records okFlags; re-save it",
            name, FLOW_VERSION
        ));
    }
    for req in flow.requests() {
        let mut seen: Vec<&str> = Vec::new();
        for (key, value) in &req.expect.ok_flags {
            if !matches!(key.as_str(), "ok" | "success") || !value {
                return Err(format!(
                    "flow '{}' records an okFlags entry that is not ok=true or success=true; re-save it",
                    name
                ));
            }
            if seen.contains(&key.as_str()) {
                return Err(format!(
                    "flow '{}' records the same okFlags key twice for one request; re-save it",
                    name
                ));
            }
            seen.push(key.as_str());
        }
    }
    Ok(())
}

/// The saved flows named like `name`. A file is read once: its version is
/// checked before the strict decode, so a file from a newer release is named
/// instead of skipped in favor of another origin's flow.
/// A persisted failure time is part of the format, so a file that keeps one
/// must declare a version with room for it.
fn validate_last_failed(name: &str, flow: &Flow) -> Result<(), String> {
    if flow.version < FLOW_VERSION_LAST_FAILED_AT && flow.last_failed_at.is_some() {
        return Err(format!(
            "flow '{}' is version {} but records lastFailedAt; re-save it",
            name, flow.version
        ));
    }
    Ok(())
}

fn flow_candidates(name: &str, origin: Option<&str>) -> Result<Vec<StoredFlow>, String> {
    let mut out = Vec::new();
    let Ok(origins) = std::fs::read_dir(flows_dir()) else {
        return Ok(out);
    };
    let mut dirs: Vec<_> = origins.flatten().filter(|d| d.path().is_dir()).collect();
    dirs.sort_by_key(|d| d.file_name());
    let file_name = format!("{}.json", name);
    for dir in dirs {
        let dir_origin = dir.file_name().to_string_lossy().to_string();
        if let Some(o) = origin {
            if base_domain(o) != base_domain(&dir_origin) {
                continue;
            }
        }
        let Ok(files) = std::fs::read_dir(dir.path()) else {
            continue;
        };
        let mut files: Vec<_> = files.flatten().filter(is_flow_file).collect();
        files.sort_by_key(|f| f.file_name());
        for f in files {
            let Ok(text) = std::fs::read_to_string(f.path()) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let named = value.get("name").and_then(Value::as_str) == Some(name);
            // A file can say it is this flow by its JSON or by its name on disk.
            if !named && f.file_name().to_string_lossy() != file_name {
                continue;
            }
            check_declared_version(name, &value)?;
            if !named {
                continue;
            }
            let Ok(flow) = serde_json::from_value::<Flow>(value.clone()) else {
                continue;
            };
            validate_flags(name, &value, &flow)?;
            validate_last_failed(name, &flow)?;
            out.push(StoredFlow {
                dir_origin: dir_origin.clone(),
                flow,
            });
        }
    }
    Ok(out)
}

fn stored_flows(origin: Option<&str>) -> Vec<StoredFlow> {
    let mut out = Vec::new();
    let Ok(origins) = std::fs::read_dir(flows_dir()) else {
        return out;
    };
    let mut dirs: Vec<_> = origins.flatten().filter(|d| d.path().is_dir()).collect();
    dirs.sort_by_key(|d| d.file_name());
    for dir in dirs {
        let dir_origin = dir.file_name().to_string_lossy().to_string();
        if let Some(o) = origin {
            if base_domain(o) != base_domain(&dir_origin) {
                continue;
            }
        }
        let Ok(files) = std::fs::read_dir(dir.path()) else {
            continue;
        };
        let mut files: Vec<_> = files.flatten().filter(is_flow_file).collect();
        files.sort_by_key(|f| f.file_name());
        for f in files {
            let Ok(text) = std::fs::read_to_string(f.path()) else {
                continue;
            };
            let Ok(flow) = serde_json::from_str::<Flow>(&text) else {
                continue;
            };
            out.push(StoredFlow {
                dir_origin: dir_origin.clone(),
                flow,
            });
        }
    }
    out
}

/// Param names that hold personal data. Their recorded example stays in the
/// flow file, but hints, errors and schemas show a placeholder instead of
/// echoing the value into every model turn.
pub(crate) fn is_pii_param_name(name: &str) -> bool {
    const PII: &[&str] = &[
        "email",
        "e_mail",
        "mail",
        "phone",
        "phonenumber",
        "telephone",
        "telefono",
        "tel",
        "mobile",
        "name",
        "first_name",
        "last_name",
        "full_name",
        "firstname",
        "lastname",
        "fullname",
        "surname",
        "username",
        "nombre",
        "apellido",
        "address",
        "emailaddress",
        "direccion",
        "street",
        "postcode",
        "postal",
        "postalcode",
        "zip",
        "zipcode",
        "ssn",
        "dob",
        "birth",
        "birthday",
        "passport",
        "license",
        "correo",
    ];
    let tokens = param_name_tokens(name);
    if tokens.is_empty() {
        return false;
    }
    let joined = tokens.join("_");
    let compact = tokens.join("");
    PII.contains(&joined.as_str())
        || PII.contains(&compact.as_str())
        || tokens.iter().any(|t| PII.contains(&t.as_str()))
}

/// `first_name`, `firstName` and `first-name` all become `first`, `name`.
fn param_name_tokens(name: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut after_lower = false;
    for ch in name.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            after_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && after_lower {
            tokens.push(std::mem::take(&mut current));
        }
        after_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        current.push(ch.to_ascii_lowercase());
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Characters an address keeps, so surrounding punctuation or markup does not
/// stop it from being recognized inside a longer value.
fn is_email_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-' | '@')
}

/// Whether a word is shaped like an address: `user@host.tld`. The top-level
/// domain may hold hyphens, so a Punycode one such as `xn--p1ai` counts, and
/// a word with more than one `@` is judged by its last one. The check leans
/// toward matching: a value that only resembles an address is hidden rather
/// than an address shown.
fn is_email_token(token: &str) -> bool {
    let token = token.trim_matches(|c| matches!(c, '.' | '-'));
    let Some((user, host)) = token.rsplit_once('@') else {
        return false;
    };
    let Some((_, tld)) = host.rsplit_once('.') else {
        return false;
    };
    let user = user.trim_matches('@');
    !user.is_empty()
        && !host.starts_with('.')
        && tld.trim_matches('-').chars().count() >= 2
        && tld.chars().all(|c| c.is_alphanumeric() || c == '-')
}

/// Whether the text carries an email address anywhere in it, including inside
/// free text, a note, or a value with other words around the address.
fn contains_email(text: &str) -> bool {
    text.split(|c: char| !is_email_char(c)).any(is_email_token)
}

/// Whether a recorded key names a credential: a value a hint, an MCP response
/// or a model transcript must never carry, whatever the site called it. A
/// recorded body or query can hold a session or API token under a key the PII
/// list does not know, and reaching a hint is enough to leak it.
/// Token-based credential key match used for both presentation redaction and
/// URL route-key classification without substring false positives (such as
/// `"pin"` inside `"shopping"`).
fn is_credential_token_name(name: &str) -> bool {
    const CREDENTIAL: &[&str] = &[
        "token",
        "tokens",
        "secret",
        "clientsecret",
        "appsecret",
        "secretkey",
        "pass",
        "passcode",
        "password",
        "passwd",
        "pwd",
        "passphrase",
        "passkey",
        "contrasena",
        "contraseña",
        "cvv",
        "cvc",
        "card",
        "cardnumber",
        "creditcard",
        "apikey",
        "accesskey",
        "privatekey",
        "key",
        "keys",
        "auth",
        "authorization",
        "authorisation",
        "authentication",
        "authn",
        "authz",
        "bearer",
        "jwt",
        "oauth",
        "credential",
        "credentials",
        "session",
        "sessionid",
        "sid",
        "cookie",
        "csrf",
        "xsrf",
        "csrftoken",
        "nonce",
        "signature",
        "sig",
        "hmac",
        "otp",
        "totp",
        "hotp",
        "pin",
        "pincode",
        "mfa",
    ];
    let tokens = param_name_tokens(name);
    if tokens.is_empty() {
        return false;
    }
    let joined = tokens.join("_");
    let compact = tokens.join("");
    CREDENTIAL.contains(&joined.as_str())
        || CREDENTIAL.contains(&compact.as_str())
        || tokens
            .iter()
            .any(|t| CREDENTIAL.contains(&t.as_str()) || recorder::is_secret_word(t))
}

pub(crate) fn is_credential_param_name(name: &str) -> bool {
    recorder::has_secret_marker(name) || is_credential_token_name(name)
}

/// Natural-language hyphenated slugs (such as product URLs) are lowercase words
/// separated by hyphens, not opaque key material.
fn looks_like_kebab_slug(value: &str) -> bool {
    if !value
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return false;
    }
    let parts: Vec<&str> = value.split('-').collect();
    if parts.len() < 3 || parts.iter().any(|p| p.is_empty()) {
        return false;
    }
    // Never treat a UUID (8-4-4-4-12 hex) or any segment carrying a long opaque
    // token with digits as a benign slug.
    let is_uuid = parts.len() == 5
        && parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
        && parts
            .iter()
            .all(|p| p.chars().all(|c| c.is_ascii_hexdigit()));
    if is_uuid
        || parts
            .iter()
            .any(|p| p.len() >= 16 && p.chars().any(|c| c.is_ascii_digit()))
    {
        return false;
    }
    let word_segments = parts
        .iter()
        .filter(|p| {
            p.len() >= 3
                && p.chars().all(|c| c.is_ascii_lowercase())
                && !p.chars().all(|c| c.is_ascii_hexdigit())
        })
        .count();
    word_segments >= 2
}

/// A value shaped like a credential, whatever its key is called: an auth
/// scheme, a known token prefix, or a long opaque run of key material.
fn looks_like_credential(value: &str) -> bool {
    let trimmed = value.trim();
    let lower = trimmed.to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "bearer ",
        "basic ",
        "token ",
        "digest ",
        "apikey ",
        "api-key ",
        "sk_",
        "sk-",
        "rk_",
        "pk_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "akia",
        "asia",
        "eyj",
    ];
    if PREFIXES.iter().any(|prefix| lower.starts_with(prefix)) {
        return true;
    }
    // A short value with no key or URL punctuation is a word, not key material.
    let opaque = trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~' | '+' | '/' | '='));
    if trimmed.len() < 12 || !opaque {
        return false;
    }
    let digits = trimmed.chars().filter(char::is_ascii_digit).count();
    let upper = trimmed.chars().any(|c| c.is_ascii_uppercase());
    let alpha = trimmed.chars().any(|c| c.is_ascii_lowercase());
    // Long key material carries digits: an opaque id of 32 or more characters
    // (excluding natural-language kebab slugs), or a mixed-case secret of 20 or more.
    (trimmed.len() >= 32 && digits > 0 && !looks_like_kebab_slug(trimmed))
        || (trimmed.len() >= 20 && digits >= 4 && upper && alpha)
}

/// Whether a recorded key and value must not be shown: a personal or
/// credential-shaped key, or a value that carries an address, phone/SSN, or
/// key material, whatever the key is called.
pub(crate) fn hides_pair(name: &str, value: &str) -> bool {
    is_pii_param_name(name)
        || contains_email(value)
        || contains_phone_or_ssn(value)
        || is_credential_param_name(name)
        || looks_like_credential(value)
}

/// Whether a recorded example must not be shown for this param.
fn hides_example(name: &str, example: &str) -> bool {
    hides_pair(name, example)
}

/// The recorded example a hint or an error may show, if any.
pub(crate) fn hint_example(name: &str, example: Option<&str>) -> Option<String> {
    match example {
        Some(value) if !hides_example(name, value) => Some(value.to_string()),
        Some(_) => Some("<value>".to_string()),
        None => None,
    }
}

fn decode_url_component(text: &str) -> String {
    let mut current = text.to_string();
    for _ in 0..2 {
        match urlencoding::decode(&current) {
            Ok(decoded) if decoded != current => current = decoded.into_owned(),
            _ => break,
        }
    }
    current
}

/// Whether one run of digits and phone punctuation is a phone number or SSN.
fn is_phone_or_ssn_token(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    // US SSN: DDD-DD-DDDD
    let bytes = trimmed.as_bytes();
    if bytes.len() == 11
        && bytes[3] == b'-'
        && bytes[6] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 3 || i == 6 || b.is_ascii_digit())
    {
        return true;
    }
    // Phone number: only digits and phone punctuation, either leading '+' with
    // 7..=15 digits or at least two separators with 10..=15 digits (avoids ISO
    // dates like 2026-12-18 which have 8 digits).
    let valid_chars = trimmed
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | ' ' | '(' | ')'));
    if !valid_chars {
        return false;
    }
    let digits = trimmed.chars().filter(char::is_ascii_digit).count();
    let separators = trimmed
        .chars()
        .filter(|c| matches!(c, '-' | '.' | ' ' | '(' | ')'))
        .count();
    (trimmed.starts_with('+') && (7..=15).contains(&digits))
        || (separators >= 2 && (10..=15).contains(&digits))
}

/// Whether the text carries a phone number or SSN anywhere in it, including
/// inside free text such as a note or a delivery comment.
fn contains_phone_or_ssn(text: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | ' ' | '(' | ')')))
        .any(is_phone_or_ssn_token)
}

fn is_pure_placeholder(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with("{{")
        && trimmed.ends_with("}}")
        && !trimmed[2..trimmed.len() - 2].contains("{{")
        && !trimmed[2..trimmed.len() - 2].contains("}}")
}

fn decode_query_component(text: &str) -> String {
    decode_url_component(&text.replace('+', " "))
}

fn is_sensitive_path_key(seg: &str) -> bool {
    const IDENTITY_KEYS: &[&str] = &[
        "user",
        "users",
        "member",
        "members",
        "customer",
        "customers",
        "account",
        "accounts",
        "profile",
        "profiles",
        "person",
        "people",
        "contact",
        "contacts",
        "patient",
        "patients",
        "client",
        "clients",
        "subscriber",
        "subscribers",
        "owner",
        "owners",
        "recipient",
        "recipients",
        "author",
        "authors",
        "lead",
        "leads",
        "guest",
        "guests",
        "employee",
        "employees",
        "student",
        "students",
    ];
    // Identifiers with dots (e.g. `jane.cardwell`) are values, not route keys.
    if seg.contains('.') {
        return false;
    }
    let matches_key = |s: &str| is_pii_param_name(s) || is_credential_token_name(s);
    let lower = seg.to_ascii_lowercase();
    IDENTITY_KEYS.contains(&lower.as_str())
        || matches_key(seg)
        || seg.strip_suffix('s').is_some_and(matches_key)
        || seg.strip_suffix("es").is_some_and(matches_key)
}

fn is_static_route_word(seg: &str) -> bool {
    const STATIC_WORDS: &[&str] = &[
        "me",
        "self",
        "current",
        "active",
        "default",
        "all",
        "list",
        "index",
        "search",
        "query",
        "find",
        "lookup",
        "count",
        "stats",
        "summary",
        "new",
        "create",
        "add",
        "edit",
        "update",
        "delete",
        "remove",
        "cancel",
        "save",
        "submit",
        "confirm",
        "verify",
        "validate",
        "check",
        "status",
        "login",
        "logout",
        "signin",
        "signout",
        "signup",
        "register",
        "callback",
        "refresh",
        "revoke",
        "reset",
        "forgot",
        "recover",
        "invite",
        "join",
        "settings",
        "preferences",
        "config",
        "profile",
        "account",
        "avatar",
        "roles",
        "permissions",
        "sessions",
        "tokens",
        "keys",
        "notifications",
        "orders",
        "cart",
        "checkout",
        "items",
        "products",
        "invoices",
        "billing",
        "payments",
        "addresses",
        "contacts",
        "messages",
        "inbox",
        "export",
        "import",
        "batch",
        "bulk",
        "health",
        "ping",
        "version",
        "info",
        "help",
        "api",
        "v1",
        "v2",
        "v3",
        "v4",
        "public",
        "private",
        "internal",
        "admin",
    ];
    STATIC_WORDS.contains(&seg.to_ascii_lowercase().as_str())
}

fn mask_kv_pair(pair: &str, form_decode: bool) -> String {
    let decode = |s: &str| {
        if form_decode {
            decode_query_component(s)
        } else {
            decode_url_component(s)
        }
    };
    let Some((key, value)) = pair.split_once('=') else {
        let decoded = decode(pair);
        if is_pure_placeholder(&decoded) {
            return pair.to_string();
        }
        if contains_email(&decoded)
            || looks_like_credential(&decoded)
            || contains_phone_or_ssn(&decoded)
        {
            return "<value>".to_string();
        }
        return pair.to_string();
    };
    let decoded_key = decode(key);
    let decoded_value = decode(value);
    if is_pure_placeholder(&decoded_value) {
        return pair.to_string();
    }
    if hides_example(&decoded_key, &decoded_value)
        || contains_email(&decoded_value)
        || contains_phone_or_ssn(&decoded_value)
    {
        format!("{}=<value>", key)
    } else {
        pair.to_string()
    }
}

fn mask_path_segments(path: &str) -> String {
    let mut prev_sensitive = false;
    let masked: Vec<String> = path
        .split('/')
        .map(|seg| {
            if seg.is_empty() {
                prev_sensitive = false;
                return String::new();
            }
            // Handle matrix parameters (`/items;token=demo`) separately from the segment head.
            let mut parts = seg.split(';');
            let head = parts.next().unwrap_or("");
            let matrix: Vec<String> = parts.map(|p| mask_kv_pair(p, false)).collect();
            let masked_head = if head.is_empty() {
                prev_sensitive = false;
                String::new()
            } else if is_pure_placeholder(head) {
                prev_sensitive = false;
                head.to_string()
            } else {
                let decoded = decode_url_component(head);
                let stem = decoded
                    .strip_suffix(".json")
                    .or_else(|| decoded.strip_suffix(".xml"))
                    .or_else(|| decoded.strip_suffix(".html"))
                    .unwrap_or(&decoded);
                let key_segment = is_sensitive_path_key(&decoded);
                let value_is_personal = contains_email(&decoded)
                    || contains_email(stem)
                    || looks_like_credential(&decoded)
                    || looks_like_credential(stem)
                    || contains_phone_or_ssn(&decoded)
                    || contains_phone_or_ssn(stem);
                let after_sensitive_key = prev_sensitive && !is_static_route_word(stem);
                if value_is_personal || after_sensitive_key {
                    prev_sensitive = key_segment;
                    "<value>".to_string()
                } else {
                    prev_sensitive = key_segment;
                    head.to_string()
                }
            };
            if matrix.is_empty() {
                masked_head
            } else {
                format!("{};{}", masked_head, matrix.join(";"))
            }
        })
        .collect();
    masked.join("/")
}

fn mask_query_pairs(query: &str) -> String {
    query
        .split('&')
        .map(|pair| mask_kv_pair(pair, true))
        .collect::<Vec<_>>()
        .join("&")
}

/// A URL as a hint or refusal may show it: personal or credential values in
/// userinfo, path segments, query values, or fragments become `<value>`. The
/// flow keeps the real URL, since the run sends it.
pub(crate) fn mask_pii_query_in_url(url: &str) -> String {
    let (before_frag, fragment) = match url.split_once('#') {
        Some((before, frag)) => (before, Some(frag)),
        None => (url, None),
    };
    let (head, query) = match before_frag.split_once('?') {
        Some((head, q)) => (head, Some(q)),
        None => (before_frag, None),
    };
    let masked_head = if let Some((scheme, rest)) = head.split_once("://") {
        let (authority, path) = match rest.find('/') {
            Some(at) => (&rest[..at], Some(&rest[at..])),
            None => (rest, None),
        };
        let masked_authority = match authority.rsplit_once('@') {
            Some((_, host)) => format!("<value>@{}", host),
            None => authority.to_string(),
        };
        match path {
            Some(path) => format!(
                "{}://{}{}",
                scheme,
                masked_authority,
                mask_path_segments(path)
            ),
            None => format!("{}://{}", scheme, masked_authority),
        }
    } else {
        mask_path_segments(head)
    };
    let mut out = match query {
        Some(q) => format!("{}?{}", masked_head, mask_query_pairs(q)),
        None => masked_head,
    };
    if let Some(frag) = fragment {
        out.push('#');
        let (frag_head, frag_query) = match frag.split_once('?') {
            Some((fh, fq)) => (fh, Some(fq)),
            None => (frag, None),
        };
        let masked_frag_head = if frag_head.contains('/') {
            mask_path_segments(frag_head)
        } else if frag_head.contains('=') {
            mask_query_pairs(frag_head)
        } else {
            let decoded = decode_url_component(frag_head);
            if !is_pure_placeholder(&decoded)
                && (contains_email(&decoded)
                    || looks_like_credential(&decoded)
                    || contains_phone_or_ssn(&decoded))
            {
                "<value>".to_string()
            } else {
                frag_head.to_string()
            }
        };
        out.push_str(&masked_frag_head);
        if let Some(fq) = frag_query {
            out.push('?');
            out.push_str(&mask_query_pairs(fq));
        }
    }
    out
}

/// One saved flow as the summary `flow list`, the hint and WebMCP show.
fn flow_summary(stored: &StoredFlow) -> Value {
    let flow = &stored.flow;
    json!({
        "name": flow.name,
        "origin": stored.dir_origin,
        "valid": stored.is_consistent(),
        "params": flow.params.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
        "examples": flow.params.iter()
            .map(|p| (
                p.name.clone(),
                json!(hint_example(&p.name, p.example.as_deref()).unwrap_or_else(|| "<value>".to_string())),
            ))
            .collect::<Map<String, Value>>(),
        "paramLabels": flow.params.iter()
            .filter_map(|p| Some((p.name.clone(), json!(param_label(p)?))))
            .collect::<Map<String, Value>>(),
        "description": tool_description(flow),
        "inputSchema": input_schema(flow),
        "paramSources": flow.params.iter()
            .filter_map(|p| {
                let from = p.from.as_ref()?;
                Some((p.name.clone(), json!(format!("{} {}", from.request.as_ref()?, from.list.as_ref()?))))
            })
            .collect::<Map<String, Value>>(),
        "itemFields": flow.item_fields,
        "recordedOn": mask_pii_query_in_url(&flow.start_url),
        "provenance": flow.provenance,
        "verifiedAt": flow.verified_at,
        "lastFailedAt": flow.last_failed_at,
        "fixedInputs": flow
            .request(&flow.output)
            .filter(|r| !is_write(&r.method, r.body.as_deref()))
            .map(fixed_request_inputs)
            .unwrap_or_default(),
        "writes": hint_writes(flow).iter()
            .map(|w| {
                let fixed = flow
                    .request(&w.id)
                    .map(fixed_request_inputs)
                    .unwrap_or_default();
                json!({
                    "id": w.id,
                    "method": w.method,
                    "url": mask_pii_query_in_url(&w.url),
                    "fixedInputs": fixed,
                })
            })
            .collect::<Vec<_>>(),
    })
}

/// Non-placeholder, non-PII literal inputs baked into a recorded request's JSON
/// body or query string (such as `id=kettle`, `qty=1`, `method=standard`, or
/// `limit=20`), so an agent can verify what a saved flow sends without driving
/// the page or guessing blind.
fn fixed_request_inputs(req: &Request) -> Map<String, Value> {
    let mut out = Map::new();
    let mut push_pair = |k: &str, v: String| {
        if out.len() >= 6 || out.contains_key(k) {
            return;
        }
        if k.is_empty()
            || k.len() > 32
            || v.is_empty()
            || v.len() > 40
            || v.contains("{{")
            || hides_pair(k, &v)
        {
            return;
        }
        out.insert(k.to_string(), json!(v));
    };
    if let Some(body) = req.body.as_deref() {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(body) {
            for (k, v) in map {
                let shown = match v {
                    Value::String(s) => s,
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => continue,
                };
                push_pair(&k, shown);
            }
        }
    }
    if let Ok(parsed) = url::Url::parse(&req.url) {
        for (k, v) in parsed.query_pairs() {
            push_pair(k.as_ref(), v.into_owned());
        }
    }
    out
}

/// What a hint says about a param whose value it does not show.
fn param_label(param: &Param) -> Option<&'static str> {
    match param.example.as_deref() {
        None => Some("typed during the recording; pass a value"),
        Some(example) if hides_example(&param.name, example) => {
            Some("recorded value hidden; omit to reuse it or pass your own")
        }
        Some(_) => None,
    }
}

/// How a refusal lists the writes a run would send: method, URL with any
/// personal-data query value masked, and write id. The CLI refusal and the
/// replay refusal both use it, so neither echoes a value a hint hides.
pub(crate) fn listed_writes(writes: &[&Write]) -> String {
    writes
        .iter()
        .map(|w| format!("{} {} ({})", w.method, mask_pii_query_in_url(&w.url), w.id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The writes a default `flow run` needs `--allow-write` for, in run order. A
/// flow whose output request or any of its dependencies starts at the replay
/// repeats every recorded command, so every write it recorded is gated too.
fn hint_writes(flow: &Flow) -> Vec<&Write> {
    let needed = dependencies(flow, &flow.output);
    let replays = needed.iter().any(|id| send::starts_at_replay(flow, id));
    flow.writes
        .iter()
        .filter(|w| replays || needed.iter().any(|id| id == &w.id))
        .collect()
}

/// Saved flows as the summaries `flow list`, the hint and WebMCP show.
pub fn list_flows(origin: Option<&str>) -> Vec<Value> {
    stored_flows(origin).iter().map(flow_summary).collect()
}

/// How many saved flows a navigation hint lists.
pub const HINT_FLOW_LIMIT: usize = 5;

/// The flows a navigation hint lists: manual flows before auto-recorded ones,
/// newest first, and never more than [`HINT_FLOW_LIMIT`].
pub fn hint_flows(origin: Option<&str>) -> Vec<Value> {
    let mut stored = stored_flows(origin);
    stored.sort_by(|a, b| {
        let auto = |flow: &Flow| flow.provenance == "auto";
        auto(&a.flow)
            .cmp(&auto(&b.flow))
            .then_with(|| b.flow.created_at.cmp(&a.flow.created_at))
    });
    stored.truncate(HINT_FLOW_LIMIT);
    stored.iter().map(flow_summary).collect()
}

/// A one-line description in the shape of a WebMCP tool's.
fn tool_description(flow: &Flow) -> String {
    if let Some(text) = flow.description.as_deref().filter(|t| !t.trim().is_empty()) {
        return text.chars().take(300).collect();
    }
    let mut out = String::new();
    let params: Vec<&str> = flow.params.iter().map(|p| p.name.as_str()).collect();
    if !params.is_empty() {
        out.push_str(&params.join(", "));
        out.push_str(" -> ");
    }
    let target = flow
        .request(&flow.output)
        .or_else(|| flow.requests().last())
        .map(|r| format!("{} {}", r.method, url_path(&r.url)));
    match target {
        Some(target) => out.push_str(&target),
        None => out.push_str(&format!(
            "Runs the task recorded on {}",
            mask_pii_query_in_url(&flow.start_url)
        )),
    }
    if !flow.item_fields.is_empty() {
        let fields: Vec<&str> = flow
            .item_fields
            .iter()
            .take(6)
            .map(String::as_str)
            .collect();
        out.push_str(&format!("; returns items with {}", fields.join(", ")));
        if flow.item_fields.len() > fields.len() {
            out.push_str(", ...");
        }
    }
    out
}

/// The path of a saved URL, as a hint shows it: no query, no fragment, and
/// personal or credential segments masked, so no personal value reaches the
/// description.
fn url_path(url: &str) -> String {
    let sanitized = mask_pii_query_in_url(url);
    let without_frag = sanitized
        .split_once('#')
        .map_or(sanitized.as_str(), |(h, _)| h);
    let without_query = without_frag
        .split_once('?')
        .map_or(without_frag, |(h, _)| h);
    if let Some((_, rest)) = without_query.split_once("://") {
        if let Some(at) = rest.find('/') {
            let path = &rest[at..];
            if path.len() > 1 {
                return path.to_string();
            }
        }
    }
    without_query.to_string()
}

/// The flow's params as a JSON Schema, the same shape WebMCP tools declare.
/// A param with a recorded value is optional; a typed one must be passed.
pub fn input_schema(flow: &Flow) -> Value {
    let mut properties = Map::new();
    for p in &flow.params {
        let mut description = match p.example.as_deref() {
            Some(example) if hides_example(&p.name, example) => {
                "Recorded value hidden; omit to reuse it or pass your own".to_string()
            }
            Some(example) => format!("Recorded value: {}", example),
            None => "Typed during the recording; pass a value".to_string(),
        };
        if let Some(list) = p.from.as_ref().and_then(|f| f.list.as_deref()) {
            description.push_str(&format!(". One of the site's {} values", list));
        }
        properties.insert(
            p.name.clone(),
            json!({ "type": "string", "description": description }),
        );
    }
    json!({ "type": "object", "properties": properties, "additionalProperties": false })
}

/// Why a file named like the flow cannot be read, when one exists.
fn unreadable_flow(name: &str, origin: Option<&str>) -> Option<String> {
    let dirs = std::fs::read_dir(flows_dir()).ok()?;
    for dir in dirs.flatten().filter(|d| d.path().is_dir()) {
        let host = dir.file_name().to_string_lossy().to_string();
        if origin.is_some_and(|o| base_domain(o) != base_domain(&host)) {
            continue;
        }
        let path = dir.path().join(format!("{}.json", name));
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Err(e) = serde_json::from_str::<Flow>(&text) {
            return Some(format!("{} is not a valid flow: {}", path.display(), e));
        }
    }
    None
}

pub fn load_flow(name: &str, origin: Option<&str>) -> Result<Flow, String> {
    validate_name(name)?;
    let mut matches = flow_candidates(name, origin)?;
    match matches.len() {
        0 => Err(unreadable_flow(name, origin).unwrap_or_else(|| {
            format!(
                "no saved flow named '{}'. Run `flow list` to see saved flows",
                name
            )
        })),
        1 => {
            let stored = matches.remove(0);
            if !stored.is_consistent() {
                return Err(format!(
                    "flow '{}' does not match its origin directory {}; re-save it",
                    name, stored.dir_origin
                ));
            }
            if !(FLOW_VERSION..=FLOW_VERSION_LAST_FAILED_AT).contains(&stored.flow.version) {
                return Err(if stored.flow.version > FLOW_VERSION_LAST_FAILED_AT {
                    newer_version(name, u64::from(stored.flow.version))
                } else {
                    format!(
                        "flow '{}' has unsupported version {}",
                        name, stored.flow.version
                    )
                });
            }
            // A request that changes state must be listed as a write, or a run
            // would send it with no gate.
            if let Some(r) = stored.flow.requests().find(|r| {
                is_write(&r.method, r.body.as_deref()) && stored.flow.write(&r.id).is_none()
            }) {
                return Err(format!(
                    "flow '{}' sends {} {} without listing it as a write; re-save it",
                    name, r.method, r.url
                ));
            }
            Ok(stored.flow)
        }
        _ => Err(format!(
            "flow '{}' exists for several origins ({}); pass --origin",
            name,
            matches
                .iter()
                .map(|m| m.dir_origin.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

// ---------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct PreparedRequest {
    pub id: String,
    pub step: usize,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub expect: Expect,
    /// A run needs this request allowed before it sends it.
    pub write: bool,
    /// The templates the text above was bound from; references stay
    /// unbound until the run has the responses.
    pub parts: Option<Parts>,
    /// Headers (lowercase name, value) that the flow records identically on two
    /// or more requests: those do not change per request.
    pub repeated_headers: Vec<(String, String)>,
}

/// Requests to send for a run: the one the flow answers with, and the ones
/// whose responses it takes values from.
pub fn prepare(
    flow: &Flow,
    cmd_params: &[(String, String)],
) -> Result<Vec<PreparedRequest>, String> {
    let needed = dependencies(flow, &flow.output);
    Ok(prepare_all(flow, cmd_params)?
        .into_iter()
        .filter(|r| needed.contains(&r.id))
        .collect())
}

pub fn prepare_all(
    flow: &Flow,
    cmd_params: &[(String, String)],
) -> Result<Vec<PreparedRequest>, String> {
    let mut params: HashMap<String, String> = flow
        .params
        .iter()
        .filter_map(|p| Some((p.name.clone(), p.example.clone()?)))
        .collect();
    let known: Vec<String> = flow.params.iter().map(|p| p.name.clone()).collect();
    for (k, v) in cmd_params {
        if !known.contains(k) {
            return Err(format!(
                "flow '{}' has no param '{}' (params: {})",
                flow.name,
                k,
                if known.is_empty() {
                    "none".to_string()
                } else {
                    known.join(", ")
                }
            ));
        }
        params.insert(k.clone(), v.clone());
    }

    let mut seen: HashMap<(String, String), usize> = HashMap::new();
    for r in flow.requests() {
        for (k, v) in &r.headers {
            *seen.entry((k.to_ascii_lowercase(), v.clone())).or_default() += 1;
        }
    }
    let repeated: Vec<(String, String)> = seen
        .into_iter()
        .filter(|(_, n)| *n >= 2)
        .map(|(kv, _)| kv)
        .collect();

    let mut out = Vec::new();
    for (index, step) in flow.steps.iter().enumerate() {
        for r in &step.requests {
            let header_list: Vec<(String, String)> = r
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let headers = header_list
                .iter()
                .filter_map(|(k, v)| {
                    let slot = header_slot(&k.to_ascii_lowercase());
                    let bound = template::bind_params(&template::parse(v), slot, None, &params);
                    Some((k.clone(), template::show(&bound.ok()?)))
                })
                .collect();
            let url = template::bind_params(&template::parse(&r.url), Slot::Url, None, &params)?;
            let body = match &r.body {
                Some(b) => Some(Body::parse(b, &header_list).bind_params(&params)?),
                None => None,
            };
            let url_text = template::show(&url);
            let body_text = body.as_ref().map(|b| b.show());
            let write = flow.write(&r.id).is_some();
            if !write && becomes_write(&r.method, &url_text, body_text.as_deref()) {
                return Err(not_listed_as_write(&r.id));
            }
            out.push(PreparedRequest {
                id: r.id.clone(),
                step: index + 1,
                method: r.method.clone(),
                url: url_text,
                headers,
                body: body_text,
                expect: r.expect.clone(),
                write,
                parts: Some(Parts { url, body }),
                repeated_headers: repeated.clone(),
            });
        }
    }
    Ok(out)
}

impl PreparedRequest {
    /// Fill reference placeholders from the responses received so far.
    pub fn resolve(&self, bodies: &HashMap<String, Value>) -> Result<PreparedRequest, String> {
        let parts = self
            .parts
            .clone()
            .unwrap_or_else(|| Parts::of_text(&self.url, self.body.as_deref(), &self.headers));
        let mut out = self.clone();
        out.url = template::bind_refs(&parts.url, Slot::Url, None, bodies)?;
        if let Some(body) = &parts.body {
            out.body = Some(body.bind_refs(bodies)?);
        }
        if !out.write && becomes_write(&out.method, &out.url, out.body.as_deref()) {
            return Err(not_listed_as_write(&out.id));
        }
        Ok(out)
    }
}

/// A request that is a write, or a GET whose path names a state change.
fn becomes_write(method: &str, url: &str, body: Option<&str>) -> bool {
    is_write(method, body) || (method == "GET" && has_mutating_segment(url))
}

fn not_listed_as_write(id: &str) -> String {
    format!(
        "request {} is a write once its values are filled in, but the flow does not list it as one; it was not sent",
        id
    )
}

const MUTATING_SEGMENTS: &[&str] = &["logout", "signout", "unsubscribe", "delete", "remove"];

/// Whether a path has a whole segment that names a state change. Substrings
/// do not count: `/address` is not `/add`.
fn has_mutating_segment(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.path_segments().is_some_and(|mut segments| {
            segments.any(|s| MUTATING_SEGMENTS.contains(&s.to_ascii_lowercase().as_str()))
        })
    })
}

/// Whether a request is a write even though a passive recording keeps no
/// entry for it. Passive recording keeps only the first-party JSON calls a
/// flow replays, so a native form POST, a beacon, or a write to another
/// origin leaves no entry and no request behind. A flow built from the
/// session still has to list every non-telemetry mutating request regardless
/// of destination domain or resource type: replaying the recorded step sends
/// it again, and nothing else would ask for approval.
pub(crate) fn is_unkept_write(method: &str, url: &str, post_data: Option<&str>) -> bool {
    if is_telemetry(url) {
        return false;
    }
    is_write(method, post_data) || (method == "GET" && has_mutating_segment(url))
}

/// The writes a recording caused, kept as requests or not: each one is
/// sent again by a run (or by the command replay) and must be allowed.
/// `suspected` marks a GET whose path has a whole mutating segment. The ids
/// beside them are the writes that changed the site's session: the recorded
/// entry got a server response and is not a one-way beacon.
fn collect_writes(
    input: &SaveInput<'_>,
    policy: &HostPolicy,
    given: &[(String, String)],
    har_ids: &HashMap<String, String>,
) -> (Vec<Write>, Vec<String>) {
    let mut writes: Vec<Write> = Vec::new();
    let mut pinning: Vec<String> = Vec::new();
    let mut seen: Vec<(String, String)> = Vec::new();
    for (index, (seq, _)) in input.commands.iter().enumerate() {
        let mut extra = 0;
        for e in input
            .entries
            .iter()
            .filter(|e| input.recorder.request_tags.get(&e.request_id) == Some(seq))
        {
            if carries_secret(e, &input.recorder.secrets)
                || input.recorder.unknown_secret_seqs.contains(seq)
                || is_telemetry(&e.url)
            {
                continue;
            }
            let kept = har_ids
                .iter()
                .find(|(_, har)| **har == e.request_id)
                .map(|(id, _)| id.clone());
            let first_party = policy.allows_url(&e.url);
            let explicit = is_write(&e.method, e.post_data.as_deref());
            let suspected =
                !explicit && e.method == "GET" && first_party && has_mutating_segment(&e.url);
            if !explicit && !suspected {
                continue;
            }
            let key = format!(
                "{} {} {}",
                e.method,
                e.url,
                e.post_data.as_deref().unwrap_or("")
            );
            // A run treats an unkept write as a session-changing prerequisite
            // when the browser finished receiving a 2xx/3xx response from a
            // non-Ping request, or when a 2xx/3xx response carried `Set-Cookie`
            // (which arrives with headers via `Network.responseReceivedExtraInfo`
            // even if a `keepalive` fetch never emits `loadingFinished`, and
            // even for a one-way `Ping` beacon a site answers with a cookie).
            let sets_cookie = input.recorder.set_cookie_requests.contains(&e.request_id)
                || e.response_headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("set-cookie"));
            let answered = e.status.is_some_and(|s| (200..400).contains(&s));
            let pinning_entry = answered
                && ((e.resource_type != "Ping" && e.loading_finished_timestamp.is_some())
                    || sets_cookie);
            // A repeat that only the replay sends is listed once; a saved
            // request is always listed, or the flow would not load.
            if let Some((_, listed)) = seen.iter().find(|(k, _)| *k == key) {
                if kept.is_none() {
                    if pinning_entry && !pinning.contains(listed) {
                        pinning.push(listed.clone());
                    }
                    continue;
                }
            }
            let id = kept.unwrap_or_else(|| {
                extra += 1;
                format!("s{}w{}", index + 1, extra)
            });
            if pinning_entry && !pinning.contains(&id) {
                pinning.push(id.clone());
            }
            seen.push((key, id.clone()));
            writes.push(Write {
                id,
                method: e.method.clone(),
                url: template::templatize(&e.url, given, Slot::Url),
                kind: if explicit {
                    WriteKind::Explicit
                } else {
                    WriteKind::Suspected
                },
                step: index + 1,
            });
        }
        // A write the recording kept no request for has no entry of its own:
        // a form the step submitted, a beacon, a request to another origin.
        // Replaying the step sends it again, so the flow lists it too.
        for (_, method, url) in input
            .recorder
            .unkept_writes
            .iter()
            .filter(|(s, _, _)| s == seq)
        {
            let explicit = is_write(method, None);
            let suspected = !explicit && method == "GET" && has_mutating_segment(url);
            if !explicit && !suspected {
                continue;
            }
            let key = format!("{method} {url} ");
            if seen.iter().any(|(k, _)| *k == key) {
                continue;
            }
            extra += 1;
            let id = format!("s{}w{}", index + 1, extra);
            seen.push((key, id.clone()));
            writes.push(Write {
                id,
                method: method.clone(),
                url: template::templatize(url, given, Slot::Url),
                kind: if explicit {
                    WriteKind::Explicit
                } else {
                    WriteKind::Suspected
                },
                step: index + 1,
            });
        }
    }
    (writes, pinning)
}

impl Flow {
    /// The writes a run sends over HTTP or from the page: the ones among the
    /// requests the output needs, plus the kept writes before the output
    /// request. Each must be allowed or confirmed first.
    pub fn run_writes(&self) -> Vec<&Write> {
        let needed = dependencies(self, &self.output);
        self.writes
            .iter()
            .filter(|w| needed.contains(&w.id))
            .collect()
    }

    /// Writes the command replay would send beyond the ones a run sends itself.
    pub fn replay_only_writes(&self) -> Vec<&Write> {
        let own = self.run_writes();
        self.writes
            .iter()
            .filter(|w| !own.iter().any(|o| o.id == w.id))
            .collect()
    }
}

/// Which writes `--allow-write` covers: `all`, or a list of write ids.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct AllowWrite {
    pub all: bool,
    pub ids: Vec<String>,
}

impl AllowWrite {
    pub fn parse(value: Option<&Value>) -> Result<AllowWrite, String> {
        let usage = "--allow-write takes `all` or comma-separated write ids";
        let items: Vec<String> = match value {
            None | Some(Value::Null) | Some(Value::Bool(false)) => return Ok(AllowWrite::default()),
            Some(Value::String(text)) => text.split(',').map(|t| t.trim().to_string()).collect(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|i| i.as_str().map(|t| t.trim().to_string()).ok_or(usage))
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(usage.to_string()),
        };
        let items: Vec<String> = items.into_iter().filter(|i| !i.is_empty()).collect();
        if items.is_empty() {
            return Err(usage.to_string());
        }
        if items.iter().any(|i| i == "all") {
            return Ok(AllowWrite {
                all: true,
                ids: Vec::new(),
            });
        }
        Ok(AllowWrite {
            all: false,
            ids: items,
        })
    }

    pub fn covers(&self, id: &str) -> bool {
        self.all || self.ids.iter().any(|i| i == id)
    }

    /// Every id given must name a write of the flow.
    pub fn check(&self, flow: &Flow) -> Result<(), String> {
        for id in &self.ids {
            if flow.write(id).is_none() {
                let known: Vec<&str> = flow.writes.iter().map(|w| w.id.as_str()).collect();
                return Err(format!(
                    "--allow-write names '{}', which is not a write of this flow. Writes: {}",
                    id,
                    if known.is_empty() {
                        "none".to_string()
                    } else {
                        known.join(", ")
                    }
                ));
            }
        }
        Ok(())
    }
}

pub fn is_write(method: &str, body: Option<&str>) -> bool {
    !matches!(method, "GET" | "HEAD" | "OPTIONS") && !(method == "POST" && is_graphql_query(body))
}

/// A GraphQL POST that only runs queries reads data; mutations still count
/// as writes, and so does an operation with a placeholder in its text, since
/// a value could turn it into one.
fn is_graphql_query(body: Option<&str>) -> bool {
    let Some(parsed) = body.and_then(|b| serde_json::from_str::<Value>(b).ok()) else {
        return false;
    };
    let ops: Vec<&Value> = match &parsed {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    !ops.is_empty()
        && ops.iter().all(|op| {
            op["query"].as_str().is_some_and(|q| {
                let q = q.trim_start();
                (q.starts_with("query") || q.starts_with('{'))
                    && !q.contains("mutation")
                    && !q.contains("{{")
            })
        })
}

/// A flow from a partial fixture: the required fields are filled in.
#[cfg(test)]
pub(crate) fn flow_of(mut v: Value) -> Flow {
    let o = v.as_object_mut().unwrap();
    for (k, d) in [
        ("version", json!(FLOW_VERSION)),
        ("name", json!("f")),
        ("origin", json!("a.test")),
        ("startUrl", json!("https://a.test/")),
        ("steps", json!([])),
    ] {
        o.entry(k).or_insert(d);
    }
    serde_json::from_value(v).unwrap_or_else(|e| panic!("fixture is not a flow: {e}"))
}

#[cfg(test)]
mod tests {
    use super::page::*;
    use super::*;

    #[test]
    fn non_post_graphql_query_requests_remain_writes() {
        for body in [
            r#"{"query":"query Items { items { id } }"}"#,
            r#"[{"query":"{ items { id } }"}]"#,
        ] {
            assert!(!is_write("POST", Some(body)));
            for method in ["PUT", "PATCH", "DELETE", "CONNECT", "TRACE"] {
                assert!(is_write(method, Some(body)), "{method} must remain a write");
            }
        }
    }

    #[test]
    fn non_post_graphql_query_cannot_bypass_write_declaration() {
        for method in ["PUT", "PATCH", "DELETE"] {
            let mut flow = flow_of(json!({
                "output": "s1r1",
                "steps": [{ "requests": [{
                    "id": "s1r1", "method": method,
                    "url": "https://a.test/items",
                    "body": "{\"query\":\"query Items { items { id } }\"}"
                }] }]
            }));
            assert!(
                prepare(&flow, &[]).is_err(),
                "{method} needs a write declaration"
            );
            flow.writes.push(Write {
                id: "s1r1".to_string(),
                method: method.to_string(),
                url: "https://a.test/items".to_string(),
                kind: WriteKind::Explicit,
                step: 1,
            });
            let requests = prepare(&flow, &[]).unwrap();
            assert!(requests[0].write);
            assert!(!AllowWrite::parse(None).unwrap().covers("s1r1"));
        }
    }

    #[test]
    fn the_start_host_addresses_come_from_the_saved_range_only() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        let nav = |id: &str, url: &str| json!({ "id": id, "action": "navigate", "url": url });
        r.begin_command("navigate", &nav("1", "http://lvh.me:3000/"), None, None);
        r.tag_now("before");
        r.begin_command("navigate", &nav("2", "http://LVH.me:3000/app"), None, None);
        r.tag_now("start");
        r.tag_now("other");
        let at = |id: &str, url: &str, addr: &str| HarEntry {
            remote_addr: Some(addr.parse().unwrap()),
            ..entry(id, url, "Fetch", "application/json", "{}")
        };
        let entries = vec![
            at("before", "http://lvh.me:3000/", "93.184.216.34:3000"),
            at("start", "http://lvh.me:3000/api", "127.0.0.1:3000"),
            at("other", "https://cdn.example.com/x", "10.0.0.1:443"),
            at("other", "http://lvh.me:4000/", "127.0.0.1:4000"),
            at("untagged", "http://lvh.me:3000/late", "8.8.8.8:3000"),
        ];
        // By default the save starts at the last navigation.
        assert_eq!(
            r.start_host_addresses(None, None, &entries),
            Some((
                "lvh.me".to_string(),
                3000,
                vec!["127.0.0.1:3000".parse().unwrap()]
            ))
        );
        let (_, _, all) = r.start_host_addresses(Some(1), None, &entries).unwrap();
        let want: Vec<std::net::SocketAddr> = vec![
            "93.184.216.34:3000".parse().unwrap(),
            "127.0.0.1:3000".parse().unwrap(),
        ];
        assert_eq!(all, want);
        // An IP-literal start host needs no recorded reach.
        let mut lit = FlowRecorder::default();
        lit.begin_capture(None);
        lit.begin_command("navigate", &nav("1", "http://10.0.0.5/"), None, None);
        assert!(lit.start_host_addresses(None, None, &entries).is_none());
    }

    #[test]
    fn a_start_host_reached_only_locally_records_a_local_reach() {
        let names = vec![("lvh.me".to_string(), net::Reach::Loopback)];
        assert_eq!(
            recorded_reach("http://lvh.me:3000/x", &names),
            Some(net::Reach::Loopback)
        );
        assert_eq!(
            recorded_reach("http://LVH.me.:3000/x", &names),
            Some(net::Reach::Loopback)
        );
        // A public start host, or one the URL already marks local, records none.
        assert_eq!(recorded_reach("https://app.example.com/", &names), None);
        assert_eq!(
            recorded_reach(
                "http://localhost:3000/",
                &[("localhost".to_string(), net::Reach::Loopback)]
            ),
            None
        );
    }

    pub(super) fn build_flow_value(input: SaveInput<'_>) -> Result<(Value, Value), String> {
        build_flow(input).map(|(f, r)| (serde_json::to_value(&f).unwrap(), r))
    }

    pub(super) fn entry(id: &str, url: &str, rtype: &str, mime: &str, body: &str) -> HarEntry {
        HarEntry {
            request_id: id.to_string(),
            wall_time: 0.0,
            method: "GET".to_string(),
            url: url.to_string(),
            request_headers: vec![
                ("Accept".to_string(), "application/json".to_string()),
                ("Cookie".to_string(), "session=secret".to_string()),
                ("X-CSRF-Token".to_string(), "abc".to_string()),
            ],
            post_data: None,
            request_body_size: 0,
            resource_type: rtype.to_string(),
            status: Some(200),
            status_text: "OK".to_string(),
            error: None,
            http_version: "HTTP/2.0".to_string(),
            response_headers: Vec::new(),
            mime_type: mime.to_string(),
            redirect_url: String::new(),
            response_body_size: body.len() as i64,
            cdp_timing: None,
            loading_finished_timestamp: None,
            response_started_timestamp: None,
            response_completed_timestamp: None,
            response_body: Some(body.to_string()),
            response_body_base64: false,
            remote_addr: None,
        }
    }

    fn recorder() -> FlowRecorder {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.tag_now("doc");
        r.tag_now("api");
        r.tag_now("ga");
        r.begin_command(
            "click",
            &json!({ "id": "2", "action": "click", "selector": "@e4" }),
            None,
            None,
        );
        r
    }

    #[test]
    fn base_domain_handles_second_level_country_domains() {
        assert_eq!(base_domain("api.example.com.ar"), "example.com.ar");
        assert_eq!(base_domain("www.example.org"), "example.org");
        assert_eq!(base_domain("example.org"), "example.org");
        assert_eq!(base_domain("app.example.io"), "example.io");
    }

    #[test]
    fn save_keeps_first_party_json_and_drops_credentials() {
        let rec = recorder();
        let entries = vec![
            entry(
                "doc",
                "https://www.example.com.ar/",
                "Document",
                "text/html",
                "<html>",
            ),
            entry(
                "api",
                "https://api.example.com.ar/movies?film=Film%20One",
                "Fetch",
                "application/json",
                r#"{"movies":[{"id":1}],"total":1}"#,
            ),
            entry(
                "ga",
                "https://www.google-analytics.com/collect",
                "XHR",
                "application/json",
                "{}",
            ),
        ];
        let params = vec![("film".to_string(), "Film One".to_string())];
        let (flow, report) = build_flow_value(SaveInput {
            name: "showtimes",
            recorder: &rec,
            commands: &rec.commands,
            description: None,
            entries: &entries,
            params: &params,
            output: None,
            created_at: "2026-10-26T00:00:00Z".to_string(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let req = &flow["steps"][0]["requests"][0];
        assert_eq!(
            req["url"],
            "https://api.example.com.ar/movies?film={{film}}"
        );
        assert!(req["headers"].get("Cookie").is_none());
        assert!(req["headers"].get("X-CSRF-Token").is_none());
        assert_eq!(req["expect"]["strippedAuth"], true);
        assert_eq!(req["expect"]["list"], "movies");
        assert_eq!(flow["steps"][0]["requests"].as_array().unwrap().len(), 1);
        assert_eq!(flow["output"], "s1r1");
        assert_eq!(flow["verifiedAt"], Value::Null);
        assert_eq!(flow["allowedHosts"], json!(["example.com.ar"]));
        assert_eq!(flow["version"], FLOW_VERSION);
        assert!(!serde_json::to_string(&flow).unwrap().contains("secret"));
        assert_eq!(report["gaps"][0]["step"], 2);
        assert_eq!(
            report["gaps"][0]["reason"],
            "no network traffic while this command ran"
        );
    }

    fn saved_flow(name: &str, body: &str) -> Value {
        let rec = recorder();
        let entries = vec![
            entry(
                "doc",
                "https://www.example.com.ar/",
                "Document",
                "text/html",
                "<html>",
            ),
            entry(
                "api",
                "https://api.example.com.ar/movies",
                "XHR",
                "application/json",
                body,
            ),
            entry(
                "ga",
                "https://www.google-analytics.com/collect",
                "XHR",
                "application/json",
                "{}",
            ),
        ];
        let (flow, _) = build_flow_value(SaveInput {
            name,
            recorder: &rec,
            commands: &rec.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        flow
    }

    #[test]
    fn a_saved_body_that_reports_ok_records_the_flag_and_bumps_the_version() {
        let flow = saved_flow("flagged", r#"{"ok":true,"movies":[{"id":1}],"total":1}"#);
        let req = &flow["steps"][0]["requests"][0];
        assert_eq!(req["expect"]["okFlags"], json!([["ok", true]]));
        assert_eq!(flow["version"], FLOW_VERSION_OK_FLAGS);
        // A body with no flag keeps the first format, and no `okFlags` at all.
        let plain = saved_flow("plain", r#"{"movies":[{"id":1}],"total":1}"#);
        assert!(plain["steps"][0]["requests"][0]["expect"]
            .get("okFlags")
            .is_none());
        assert_eq!(plain["version"], FLOW_VERSION);
        // A recorded `ok: false` says the call failed: never an expected value.
        let failed = saved_flow("failed", r#"{"ok":false,"id":1}"#);
        assert!(failed["steps"][0]["requests"][0]["expect"]
            .get("okFlags")
            .is_none());
        assert_eq!(failed["version"], FLOW_VERSION);
    }

    #[test]
    fn a_file_from_a_newer_version_says_so_even_with_a_field_this_build_lacks() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        std::fs::create_dir_all(dir.path().join("a.test")).unwrap();
        let future = FLOW_VERSION_LAST_FAILED_AT + 1;
        let text = serde_json::to_string(&json!({
            "version": future, "name": "future", "origin": "a.test", "startUrl": "https://a.test/",
            "futureField": 123, "steps": []
        }))
        .unwrap();
        std::fs::write(dir.path().join("a.test").join("future.json"), text).unwrap();
        let err = load_flow("future", None).unwrap_err();
        assert!(err.contains(&format!("version {}", future)), "{err}");
        assert!(err.contains("saved by a newer agent-browser"), "{err}");
    }

    #[test]
    fn a_flow_file_cannot_carry_flags_its_version_does_not_allow() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        let base = json!({
            "name": "flags", "origin": "a.test", "startUrl": "https://a.test/",
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x",
                "expect": { "okFlags": [["ok", true]] } }] }]
        });
        let with = |version: u32, flags: Value| {
            let mut v = base.clone();
            v["version"] = json!(version);
            v["steps"][0]["requests"][0]["expect"]["okFlags"] = flags;
            flow_of(v)
        };
        // The first format has no flags.
        write_flow(&with(FLOW_VERSION, json!([["ok", true]]))).unwrap();
        let err = load_flow("flags", None).unwrap_err();
        assert!(
            err.contains("version 1") && err.contains("okFlags"),
            "{err}"
        );
        // A flag a run cannot check is refused, and so is keeping one twice.
        for flags in [
            json!([["foo", true]]),
            json!([["ok", false]]),
            json!([["ok", true], ["ok", true]]),
        ] {
            write_flow(&with(FLOW_VERSION_OK_FLAGS, flags.clone())).unwrap();
            let err = load_flow("flags", None).unwrap_err();
            assert!(err.contains("re-save it"), "{flags}: {err}");
        }
        write_flow(&with(
            FLOW_VERSION_OK_FLAGS,
            json!([["ok", true], ["success", true]]),
        ))
        .unwrap();
        assert_eq!(
            load_flow("flags", None).unwrap().version,
            FLOW_VERSION_OK_FLAGS
        );
    }

    /// `Flow` refuses an unknown field, so a file that keeps `lastFailedAt`
    /// must declare the format that has room for it; an older binary then
    /// reports an upgrade instead of failing to decode and dropping the flow.
    #[test]
    fn a_failure_time_is_persisted_only_from_its_own_version() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        let mut flow = flow_of(json!({ "name": "drifted", "origin": "a.test" }));
        assert_eq!(flow.version, FLOW_VERSION);
        flow.last_failed_at = Some("2026-12-01T00:00:00Z".to_string());
        let path = write_flow(&flow).unwrap();
        let text: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(text["version"], FLOW_VERSION_LAST_FAILED_AT, "{text}");
        assert_eq!(
            load_flow("drifted", None).unwrap().version,
            FLOW_VERSION_LAST_FAILED_AT
        );
        // A file that carries the field under an older version is refused
        // rather than read as if the field were part of that format.
        let mut older = text.clone();
        older["version"] = json!(FLOW_VERSION_OK_FLAGS);
        std::fs::write(&path, serde_json::to_string(&older).unwrap()).unwrap();
        let err = load_flow("drifted", None).unwrap_err();
        assert!(
            err.contains("lastFailedAt") && err.contains("re-save it"),
            "{err}"
        );
        // A flow with no failure time keeps the version it was saved at.
        flow.last_failed_at = None;
        flow.version = FLOW_VERSION;
        let path = write_flow(&flow).unwrap();
        let text: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(text["version"], FLOW_VERSION, "{text}");
    }

    /// A refusal lists method, id and a URL with personal-data query values
    /// masked, exactly as a hint does.
    #[test]
    fn a_refusal_masks_personal_data_in_the_urls_it_lists() {
        let flow = flow_of(json!({
            "name": "buy", "origin": "a.test",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit", "step": 1,
                "url": "https://a.test/buy?email=user%40example.com&size=l" }],
        }));
        let listed = listed_writes(&flow.writes.iter().collect::<Vec<_>>());
        assert_eq!(
            listed, "POST https://a.test/buy?email=<value>&size=l (s1r1)",
            "{listed}"
        );
    }

    #[test]
    fn a_newer_file_is_never_skipped_for_another_origins_flow() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        for host in ["a.example", "b.example"] {
            std::fs::create_dir_all(dir.path().join(host)).unwrap();
        }
        let future_version = FLOW_VERSION_LAST_FAILED_AT + 1;
        let future = serde_json::to_string(&json!({
            "version": future_version, "name": "search", "origin": "a.example", "startUrl": "https://a.example/",
            "futureField": 1, "steps": []
        }))
        .unwrap();
        std::fs::write(dir.path().join("a.example").join("search.json"), future).unwrap();
        let older = flow_of(json!({
            "name": "search", "origin": "b.example", "startUrl": "https://b.example/"
        }));
        std::fs::write(
            dir.path().join("b.example").join("search.json"),
            serde_json::to_string(&older).unwrap(),
        )
        .unwrap();
        // Asking for the newer origin, or for no origin at all, names its version
        // instead of quietly running the other origin's flow.
        for origin in [Some("a.example"), None] {
            let err = load_flow("search", origin).unwrap_err();
            assert!(
                err.contains(&format!("version {}", future_version)),
                "{origin:?}: {err}"
            );
            assert!(err.contains("newer agent-browser"), "{origin:?}: {err}");
        }
        // An origin that names the readable flow still loads it.
        assert_eq!(
            load_flow("search", Some("b.example")).unwrap().origin,
            "b.example"
        );
        // A version larger than u32::MAX (which would wrap to 1 if narrowed) or
        // an undecodable version fails closed rather than loading another origin.
        for bad_version in [json!(4_294_967_297_u64), json!("future")] {
            let bad = serde_json::to_string(&json!({
                "version": bad_version, "name": "search", "origin": "a.example",
                "startUrl": "https://a.example/", "steps": []
            }))
            .unwrap();
            std::fs::write(dir.path().join("a.example").join("search.json"), bad).unwrap();
            for origin in [Some("a.example"), None] {
                let err = load_flow("search", origin).unwrap_err();
                assert!(
                    err.contains("unsupported version"),
                    "{bad_version} {origin:?}: {err}"
                );
            }
        }
        let missing = serde_json::to_string(&json!({
            "name": "search", "origin": "a.example", "startUrl": "https://a.example/", "steps": []
        }))
        .unwrap();
        std::fs::write(dir.path().join("a.example").join("search.json"), missing).unwrap();
        for origin in [Some("a.example"), None] {
            let err = load_flow("search", origin).unwrap_err();
            assert!(
                err.contains("missing a version"),
                "missing {origin:?}: {err}"
            );
        }
    }

    #[test]
    fn a_v1_file_cannot_list_an_empty_ok_flags() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        std::fs::create_dir_all(dir.path().join("a.test")).unwrap();
        let path = dir.path().join("a.test").join("empty.json");
        let saved = |version: u32| {
            serde_json::to_string(&json!({
                "version": version, "name": "empty", "origin": "a.test",
                "startUrl": "https://a.test/",
                "steps": [{ "requests": [{ "id": "s1r1", "method": "GET",
                    "url": "https://a.test/x", "expect": { "okFlags": [] } }] }]
            }))
            .unwrap()
        };
        std::fs::write(&path, saved(FLOW_VERSION)).unwrap();
        let err = load_flow("empty", None).unwrap_err();
        assert!(
            err.contains("version 1") && err.contains("okFlags"),
            "{err}"
        );
        // At the flag version an empty list is simply no flag.
        std::fs::write(&path, saved(FLOW_VERSION_OK_FLAGS)).unwrap();
        assert_eq!(
            load_flow("empty", None).unwrap().version,
            FLOW_VERSION_OK_FLAGS
        );
    }

    #[test]
    fn a_flow_without_ok_flags_keeps_the_first_format_and_a_future_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        let flow = flow_of(json!({
            "name": "plain", "origin": "a.test", "startUrl": "https://a.test/",
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }]
        }));
        assert_eq!(flow.version, FLOW_VERSION);
        write_flow(&flow).unwrap();
        let path = dir.path().join("a.test").join("plain.json");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("okFlags"), "{text}");
        let loaded = load_flow("plain", None).unwrap();
        assert_eq!(loaded.version, FLOW_VERSION);
        // What was loaded writes back the same file.
        write_flow(&loaded).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        // A file from a newer release says so instead of half-loading.
        let mut future = loaded.clone();
        future.version = 99;
        write_flow(&future).unwrap();
        let err = load_flow("plain", None).unwrap_err();
        assert!(err.contains("newer agent-browser"), "{err}");
    }

    #[test]
    fn save_fails_without_api_traffic() {
        let rec = recorder();
        let entries = vec![entry(
            "doc",
            "https://www.example.com.ar/",
            "Document",
            "text/html",
            "<html>",
        )];
        let err = build_flow_value(SaveInput {
            name: "showtimes",
            recorder: &rec,
            commands: &rec.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap_err();
        assert!(err.contains("no first-party JSON requests"));
    }

    #[test]
    fn signature_detects_removed_and_retyped_keys() {
        let rec = signature(&json!({ "movies": [], "total": 1 }));
        assert!(signature_matches(
            &rec,
            &signature(&json!({ "movies": [], "total": 2, "extra": true }))
        )
        .is_ok());
        assert!(signature_matches(&rec, &signature(&json!({ "total": 2 })))
            .unwrap_err()
            .contains("movies"));
        assert!(signature_matches(&rec, &signature(&json!({ "movies": {}, "total": 2 }))).is_err());
        assert!(signature_matches(&rec, &signature(&json!([1]))).is_err());
    }

    #[test]
    fn shape_filters_by_substring_and_picks_fields() {
        let body = json!({ "data": [
            { "movieName": "FILM ALPHA", "room": "5", "occupation": { "free": 10 } },
            { "movieName": "FILM BETA", "room": "2", "occupation": { "free": 3 } },
        ] });
        let shape = Shape {
            filters: vec![("movieName".to_string(), "alpha".to_string())],
            fields: vec!["room".to_string(), "occupation.free".to_string()],
            limit: None,
        };
        let out = apply_shape(body, &shape);
        assert_eq!(out["total"], 2);
        assert_eq!(out["matched"], 1);
        assert_eq!(
            out["items"][0],
            json!({ "room": "5", "occupation.free": 10 })
        );
    }

    #[test]
    fn signature_catches_nested_changes() {
        let rec =
            signature(&json!({ "data": [{ "movieName": "x", "occupation": { "seats": 1 } }] }));
        let moved = signature(&json!({ "data": [{ "title": "x", "occupation": { "seats": 1 } }] }));
        assert!(signature_matches(&rec, &moved)
            .unwrap_err()
            .contains("data[].movieName"));
    }

    #[test]
    fn prepare_fills_params_and_rejects_unknown_ones() {
        let flow = flow_of(json!({
            "name": "showtimes",
            "params": [{ "name": "film", "example": "Film One" }],
            "output": "s1r1",
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://site.example/m?film={{film}}", "headers": {}, "body": null, "expect": {} }] }],
        }));
        let reqs = prepare(&flow, &[("film".to_string(), "Film Two".to_string())]).unwrap();
        assert_eq!(reqs[0].url, "https://site.example/m?film=Film%20Two");
        let reqs = prepare(&flow, &[]).unwrap();
        assert_eq!(reqs[0].url, "https://site.example/m?film=Film%20One");
        assert!(prepare(&flow, &[("city".to_string(), "x".to_string())]).is_err());
    }

    #[test]
    fn recorder_ignores_flow_and_har_commands() {
        let mut r = FlowRecorder::default();
        r.begin_command("click", &json!({}), None, None);
        assert!(r.commands.is_empty());
        r.begin_capture(None);
        r.begin_command("flow_save", &json!({}), None, None);
        r.begin_command("har_start", &json!({}), None, None);
        r.begin_command(
            "click",
            &json!({ "id": "9", "action": "click" }),
            None,
            None,
        );
        assert_eq!(r.commands.len(), 1);
        assert!(r.commands[0].1.get("id").is_none());
    }

    fn expect_of(v: Value) -> Expect {
        serde_json::from_value(v).unwrap()
    }

    pub(super) fn prepared(id: &str) -> PreparedRequest {
        PreparedRequest {
            id: id.to_string(),
            step: 1,
            method: "GET".to_string(),
            url: "https://api.site.example/m?film=Film".to_string(),
            headers: vec![
                ("User-Agent".to_string(), "x".to_string()),
                ("sec-ch-ua".to_string(), "x".to_string()),
                ("country".to_string(), "AR".to_string()),
            ],
            body: None,
            expect: expect_of(json!({ "signature": signature(&json!({ "data": [{ "id": 1 }] })) })),
            write: false,
            parts: None,
            repeated_headers: Vec::new(),
        }
    }

    fn attempt(id: &str, tier: Tier, outcome: Result<(u16, String), Failure>) -> TierResult {
        tier_result(&prepared(id), tier, Instant::now(), outcome)
    }

    #[test]
    fn a_tier_that_got_a_page_instead_of_data_falls_back_and_the_flow_stays_verified() {
        let mut flow = flow_of(json!({
            "name": "f", "origin": "site.example", "output": "s1r1", "verifiedAt": null,
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }],
        }));
        let attempts = vec![
            attempt(
                "s1r1",
                Tier::Http,
                Ok((200, "<html>sign in</html>".to_string())),
            ),
            attempt(
                "s1r1",
                Tier::Page,
                Ok((200, r#"{"data":[{"id":1}]}"#.to_string())),
            ),
        ];
        let out = finish_run(&mut flow, &attempts, "now", 1, &Shape::default());
        assert_eq!(out["verified"], true);
        assert_eq!(out["steps"][0]["tier"], "page");
        assert_eq!(out["steps"][0]["fellBack"][0]["tier"], "http");
        assert_eq!(flow.verified_at.as_deref(), Some("now"));
        assert_eq!(flow.steps[0].requests[0].tier, Some(Tier::Page));
        assert_eq!(tiers_for(&flow, "s1r1"), vec![Tier::Page, Tier::Replay]);
    }

    #[test]
    fn a_changed_shape_marks_the_flow_unverified_even_if_a_lower_tier_answers() {
        let mut flow = flow_of(json!({
            "name": "f", "origin": "site.example", "output": "s1r1", "verifiedAt": "before",
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }],
        }));
        let attempts = vec![
            attempt("s1r1", Tier::Http, Ok((200, r#"{"items":[]}"#.to_string()))),
            attempt(
                "s1r1",
                Tier::Page,
                Ok((200, r#"{"data":[{"id":1}]}"#.to_string())),
            ),
        ];
        let out = finish_run(&mut flow, &attempts, "now", 1, &Shape::default());
        assert_eq!(out["ok"], true);
        assert_eq!(out["verified"], false);
        assert_eq!(out["drift"]["tier"], "http");
        assert_eq!(flow.verified_at, None);
    }

    fn catalog_request() -> PreparedRequest {
        let mut req = prepared("s1r1");
        req.expect = expect_of(json!({
            "signature": signature(&json!({ "items": [{ "name": "x", "price": 1 }], "total": 1 })),
        }));
        req
    }

    #[test]
    fn a_list_that_moved_is_drift_not_an_empty_result() {
        let moved =
            r#"{"data":{"products":[{"title":"x","amount":{"value":1,"currency":"USD"}}]}}"#;
        let result = tier_result(
            &catalog_request(),
            Tier::Http,
            Instant::now(),
            Ok((200, moved.to_string())),
        );
        assert!(!result.ok, "{:?}", result.reason);
        assert!(result.shape_changed);
        let reason = result.reason.clone().unwrap();
        assert!(
            reason.contains("'items'") && reason.contains("data.products"),
            "{reason}"
        );
        let outcome = RunOutcome::failed(&[result], &flow_of(json!({})));
        let message = outcome.message("catalog");
        assert!(message.starts_with("drifted: "), "{message}");
        assert!(message.contains("save the flow again"), "{message}");
        assert_eq!(outcome.data("catalog").unwrap()["status"], "drifted");
    }

    fn drift_of(rec: Value, body: &str) -> TierResult {
        let mut req = prepared("s1r1");
        req.expect = expect_of(json!({ "signature": signature(&rec) }));
        tier_result(
            &req,
            Tier::Http,
            Instant::now(),
            Ok((200, body.to_string())),
        )
    }

    #[test]
    fn a_missing_recorded_list_is_drift_and_an_empty_one_is_not() {
        let flat = json!({ "items": [{ "name": "x", "price": 1 }], "total": 1 });
        let nested =
            json!({ "data": { "search": { "items": [{ "id": 1, "name": "a" }], "total": 1 } } });
        // (recorded, body, drifted, what the message must name)
        let cases = [
            (
                &nested,
                r#"{"data":{"search":{"products":[{"id":1,"name":"a"}]}}}"#,
                true,
                "data.search.items",
            ),
            (
                &nested,
                r#"{"data":{"search":{"products":[{"id":1,"name":"a"}]}}}"#,
                true,
                "a list now appears at 'data.search.products'",
            ),
            (
                &flat,
                r#"{"data":{"products":[{"title":"x"}]}}"#,
                true,
                "a list now appears at 'data.products'",
            ),
            (
                &flat,
                r#"{"facets":{"brand":[]}}"#,
                true,
                "key 'items' is missing",
            ),
            (
                &flat,
                r#"{"meta":{"links":[{"href":"/p2"}]}}"#,
                true,
                "key 'items' is missing",
            ),
            (&flat, "{}", true, "key 'items' is missing"),
            (
                &flat,
                r#"{"items":[],"meta":{"links":[{"href":"/p2"}]}}"#,
                false,
                "",
            ),
            (&flat, r#"{"items":[]}"#, false, ""),
            (&flat, r#"{"items":[],"total":0}"#, false, ""),
            (
                &nested,
                r#"{"data":{"search":{"items":[]}},"extensions":{"warnings":[]}}"#,
                false,
                "",
            ),
        ];
        for (rec, body, drifted, named) in cases {
            let r = drift_of(rec.clone(), body);
            assert_eq!(r.shape_changed, drifted, "{body}: {:?}", r.reason);
            assert_eq!(r.ok, !drifted, "{body}");
            if drifted {
                assert!(
                    r.reason.as_deref().unwrap().contains(named),
                    "{body}: {:?}",
                    r.reason
                );
            }
        }
    }

    #[test]
    fn a_main_list_deeper_than_the_signature_is_still_checked() {
        let rec = json!({ "data": { "search": { "page": { "items": [{ "id": 1, "name": "a" }], "n": 1 } } } });
        let mut req = prepared("s1r1");
        req.expect = expect_of(json!({
            "signature": signature(&rec),
            "list": "data.search.page.items",
        }));
        let judge = |body: &str| check_response(&req, 200, body);
        // Dropped, retyped and renamed.
        for body in [
            r#"{"data":{"search":{"page":{"n":0}}}}"#,
            r#"{"data":{"search":{"page":{"items":{"a":1},"n":1}}}}"#,
            r#"{"data":{"search":{"page":{"items":"none"}}}}"#,
            r#"{"data":{"search":{"page":{"products":[{"id":1,"name":"a"}],"n":1}}}}"#,
            r#"{"data":{"search":{"page":null}}}"#,
        ] {
            let f = judge(body).unwrap_err();
            assert!(f.shape_changed, "{body}");
            assert!(f.reason.contains("data.search.page.items"), "{}", f.reason);
        }
        // Present, empty or not, is fine.
        for body in [
            r#"{"data":{"search":{"page":{"items":[],"n":0}}}}"#,
            r#"{"data":{"search":{"page":{"items":[{"id":2,"name":"b"}],"n":1}}}}"#,
        ] {
            assert!(judge(body).is_ok(), "{body}");
        }
        let f = judge(r#"{"data":{"search":{"page":{"products":[{"id":1}]}}}}"#).unwrap_err();
        assert!(f.reason.contains("a list now appears at"), "{}", f.reason);
    }

    #[test]
    fn a_main_list_under_a_dotted_key_is_not_saved_as_a_path() {
        let rec = recorder();
        let body = r#"{"results.v2":[{"id":1}],"total":1}"#;
        let entries = vec![entry(
            "api",
            "https://api.example.com.ar/movies",
            "Fetch",
            "application/json",
            body,
        )];
        let (flow, _) = build_flow_value(SaveInput {
            name: "dotted",
            recorder: &rec,
            commands: &rec.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let saved: Request =
            serde_json::from_value(flow["steps"][0]["requests"][0].clone()).unwrap();
        let mut req = prepared("s1r1");
        req.expect = saved.expect;
        assert!(check_response(&req, 200, body).is_ok());
    }

    #[test]
    fn an_empty_list_with_the_same_shape_is_not_drift() {
        for body in [r#"{"items":[],"total":0}"#, r#"{"items":[],"page":1}"#] {
            let result = tier_result(
                &catalog_request(),
                Tier::Http,
                Instant::now(),
                Ok((200, body.to_string())),
            );
            assert!(
                result.ok && !result.shape_changed,
                "{body}: {:?}",
                result.reason
            );
        }
    }

    #[test]
    fn a_rejected_input_keeps_the_flow_verified() {
        let mut flow = flow_of(json!({
            "name": "f", "origin": "site.example", "output": "s1r1", "verifiedAt": "before",
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }],
        }));
        let attempts = vec![attempt("s1r1", Tier::Http, Ok((400, "{}".to_string())))];
        let out = finish_run(&mut flow, &attempts, "now", 1, &Shape::default());
        assert_eq!(out["ok"], false);
        assert_eq!(flow.verified_at.as_deref(), Some("before"));
    }

    #[test]
    fn page_fetch_leaves_browser_headers_to_the_browser() {
        let script = page_fetch_script(&prepared("s1r1"), Duration::from_secs(20));
        assert!(script.contains("country"));
        assert!(!script.contains("User-Agent"));
        assert!(!script.contains("sec-ch-ua"));
    }

    #[test]
    fn replay_swaps_params_into_commands_and_refuses_missing_ones() {
        let flow = flow_of(json!({
            "params": [{ "name": "q", "example": "film one" }],
            "steps": [
                { "command": { "action": "navigate", "url": "https://site.example/search?q=film%20one" } },
                { "command": { "action": "fill", "selector": "#q", "value": "film one" } },
            ],
        }));
        let cmds = replay_commands(&flow, &[("q".to_string(), "other".to_string())]).unwrap();
        assert_eq!(cmds[0]["url"], "https://site.example/search?q=other");
        assert_eq!(cmds[1]["value"], "other");
        let hidden = flow_of(json!({
            "params": [{ "name": "theater", "example": "401" }],
            "steps": [{ "command": { "action": "navigate", "url": "https://site.example/downtown" } }],
        }));
        assert!(
            replay_commands(&hidden, &[("theater".to_string(), "402".to_string())])
                .unwrap_err()
                .contains("theater")
        );
        assert!(replay_commands(&hidden, &[]).is_ok());
    }

    #[test]
    fn save_turns_list_values_into_params_and_single_values_into_references() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        for id in ["theaters", "token", "seats"] {
            r.tag_now(id);
        }
        let entries = vec![
            entry(
                "theaters",
                "https://api.example.com.ar/theaters",
                "Fetch",
                "application/json",
                r#"{"data":[{"theaterId":"401"},{"theaterId":"402"}]}"#,
            ),
            entry(
                "token",
                "https://api.example.com.ar/session",
                "Fetch",
                "application/json",
                r#"{"session":{"key":"k-81f2"}}"#,
            ),
            entry(
                "seats",
                "https://api.example.com.ar/seats?theater=401&key=k-81f2",
                "Fetch",
                "application/json",
                r#"{"seats":[{"row":"A"}]}"#,
            ),
        ];
        let (flow, report) = build_flow_value(SaveInput {
            name: "seats",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: Some("s1r3"),
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let seats = &flow["steps"][0]["requests"][2];
        assert_eq!(
            seats["url"],
            "https://api.example.com.ar/seats?theater={{theaterId}}&key={{@s1r2.session.key}}"
        );
        assert_eq!(
            report["detectedParams"][0]["from"]["list"],
            "data[].theaterId"
        );
        assert_eq!(report["references"][0]["path"], "session.key");
        assert_eq!(
            dependencies(&flow_of(flow.clone()), "s1r3"),
            vec!["s1r2", "s1r3"]
        );

        let reqs = prepare(
            &flow_of(flow.clone()),
            &[("theaterId".to_string(), "402".to_string())],
        )
        .unwrap();
        assert_eq!(reqs.len(), 2);
        let mut bodies = HashMap::new();
        bodies.insert("s1r2".to_string(), json!({ "session": { "key": "k 2" } }));
        let filled = reqs[1].resolve(&bodies).unwrap();
        assert_eq!(
            filled.url,
            "https://api.example.com.ar/seats?theater=402&key=k%202"
        );
        assert!(reqs[1].resolve(&HashMap::new()).is_err());
    }

    fn flow_of_entries(
        r: &FlowRecorder,
        entries: &[HarEntry],
        output: Option<&str>,
    ) -> Result<(Value, Value), String> {
        build_flow_value(SaveInput {
            name: "t",
            recorder: r,
            commands: &r.commands,
            description: None,
            entries,
            params: &[],
            output,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
    }

    #[test]
    fn a_response_value_equal_to_a_path_segment_other_requests_share_is_not_a_param() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.example/" }),
            None,
            None,
        );
        r.tag_now("projects");
        r.tag_now("env");
        let entries = vec![
            entry(
                "projects",
                "https://app.example/api/v9/projects",
                "Fetch",
                "application/json",
                r#"{"projects":[{"id":"prj_x","meta":{"gitRootDirectory":"api"}}]}"#,
            ),
            entry(
                "env",
                "https://app.example/api/v10/projects/prj_x/env",
                "Fetch",
                "application/json",
                r#"{"envs":[]}"#,
            ),
        ];
        let (flow, report) = flow_of_entries(&r, &entries, None).unwrap();
        let url = flow["steps"][0]["requests"][1]["url"].as_str().unwrap();
        assert_eq!(url, "https://app.example/api/v10/projects/{{id}}/env");
        assert_eq!(report["params"], json!(["id"]));
    }

    #[test]
    fn output_accepts_the_capture_id_of_a_renumbered_request_and_errors_list_valid_ids() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.example/a" }),
            None,
            None,
        );
        r.tag_now("one");
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.example/b" }),
            None,
            None,
        );
        r.tag_now("two");
        let entries = vec![
            entry(
                "one",
                "https://app.example/api/one",
                "Fetch",
                "application/json",
                r#"{"a":1}"#,
            ),
            entry(
                "two",
                "https://app.example/api/two",
                "Fetch",
                "application/json",
                r#"{"b":2}"#,
            ),
        ];
        // Save only the second step: its saved id is s1r1, its capture id s2r1.
        let second = &r.commands[1..];
        let save = |output: Option<&str>| {
            build_flow_value(SaveInput {
                name: "t",
                recorder: &r,
                commands: second,
                description: None,
                entries: &entries,
                params: &[],
                output,
                created_at: String::new(),
                login_wall: false,
                local_names: &[],
            })
        };
        let (flow, _) = save(Some("s2r1")).unwrap();
        assert_eq!(flow["output"], "s1r1");
        assert_eq!(save(Some("s1r1")).unwrap().0["output"], "s1r1");
        let err = save(Some("s9r9")).unwrap_err();
        assert!(err.contains("s1r1") && err.contains("s2r1"), "{err}");
    }

    #[test]
    fn identifying_and_tracing_headers_are_not_saved_in_any_case() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.example/" }),
            None,
            None,
        );
        r.tag_now("api");
        let mut api = entry(
            "api",
            "https://app.example/api/x",
            "Fetch",
            "application/json",
            r#"{"a":1}"#,
        );
        let dropped = [
            "X-Client-IP",
            "x-forwarded-for",
            "X-Real-IP",
            "Forwarded",
            "traceparent",
            "TraceState",
            "X-Request-Id",
            "Request-Id",
            "X-Amzn-Trace-Id",
            "Sentry-Trace",
            "Baggage",
            "CF-Connecting-IP",
            "True-Client-IP",
        ];
        for name in dropped {
            api.request_headers
                .push((name.to_string(), "2001:db8::1".to_string()));
        }
        api.request_headers
            .push(("X-App-Version".to_string(), "7".to_string()));
        let (flow, report) = flow_of_entries(&r, &[api], None).unwrap();
        let headers = flow["steps"][0]["requests"][0]["headers"]
            .as_object()
            .unwrap();
        let kept: Vec<&String> = headers.keys().collect();
        assert_eq!(kept, ["Accept", "X-App-Version"]);
        for name in dropped {
            assert!(report["droppedHeaders"]
                .as_array()
                .unwrap()
                .contains(&json!(name.to_ascii_lowercase())));
        }
    }

    #[test]
    fn a_page_query_value_only_the_referer_carries_is_not_a_param() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.example/env?create=true" }),
            None,
            None,
        );
        r.tag_now("api");
        // The page document is outside the saved requests.
        let doc = entry(
            "doc",
            "https://app.example/env?create=true",
            "Document",
            "text/html",
            r#"<script id="d" type="application/json">{"a":1}</script>"#,
        );
        let mut api = entry(
            "api",
            "https://app.example/api/env",
            "Fetch",
            "application/json",
            r#"{"envs":[]}"#,
        );
        api.request_headers.push((
            "Referer".to_string(),
            "https://app.example/env?create=true".to_string(),
        ));
        let (flow, report) = flow_of_entries(&r, &[doc, api], None).unwrap();
        assert_eq!(report["params"], json!([]));
        assert_eq!(
            flow["steps"][0]["requests"][0]["headers"]["Referer"],
            "https://app.example/env?create=true"
        );
    }

    #[test]
    fn an_id_two_later_paths_share_is_still_a_param() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.example/" }),
            None,
            None,
        );
        for id in ["projects", "env", "domains"] {
            r.tag_now(id);
        }
        let entries = vec![
            entry(
                "projects",
                "https://app.example/api/v9/projects",
                "Fetch",
                "application/json",
                r#"{"projects":[{"id":"prj_Ab12cd"},{"id":"prj_Zz99yy"}]}"#,
            ),
            entry(
                "env",
                "https://app.example/api/v10/projects/prj_Ab12cd/env",
                "Fetch",
                "application/json",
                r#"{"envs":[1]}"#,
            ),
            entry(
                "domains",
                "https://app.example/api/v9/projects/prj_Ab12cd/domains",
                "Fetch",
                "application/json",
                r#"{"domains":[1,2]}"#,
            ),
        ];
        let (flow, _) = flow_of_entries(&r, &entries, None).unwrap();
        let reqs = &flow["steps"][0]["requests"];
        assert_eq!(
            reqs[1]["url"],
            "https://app.example/api/v10/projects/{{id}}/env"
        );
        assert_eq!(
            reqs[2]["url"],
            "https://app.example/api/v9/projects/{{id}}/domains"
        );
    }

    #[test]
    fn a_detail_response_that_echoes_the_id_does_not_make_it_structure() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.example/" }),
            None,
            None,
        );
        for id in ["list", "detail", "env"] {
            r.tag_now(id);
        }
        let entries = vec![
            entry(
                "list",
                "https://app.example/api/projects",
                "Fetch",
                "application/json",
                r#"{"projects":[{"id":"prj_Ab12cd"},{"id":"prj_Zz99yy"}]}"#,
            ),
            entry(
                "detail",
                "https://app.example/api/projects/prj_Ab12cd",
                "Fetch",
                "application/json",
                r#"{"id":"prj_Ab12cd","name":"a"}"#,
            ),
            entry(
                "env",
                "https://app.example/api/projects/prj_Ab12cd/env",
                "Fetch",
                "application/json",
                r#"{"envs":[1]}"#,
            ),
        ];
        let (flow, _) = flow_of_entries(&r, &entries, None).unwrap();
        let reqs = &flow["steps"][0]["requests"];
        assert_eq!(reqs[0]["url"], "https://app.example/api/projects");
        assert_eq!(reqs[1]["url"], "https://app.example/api/projects/{{id}}");
        assert_eq!(
            reqs[2]["url"],
            "https://app.example/api/projects/{{id}}/env"
        );
        let parsed: Flow = serde_json::from_value(flow).unwrap();
        let run = prepare_all(&parsed, &[("id".to_string(), "prj_Zz99yy".to_string())]).unwrap();
        assert_eq!(run[1].url, "https://app.example/api/projects/prj_Zz99yy");
        assert_eq!(
            run[2].url,
            "https://app.example/api/projects/prj_Zz99yy/env"
        );
    }

    fn bootstrap_then_projects(first: &str) -> Value {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.example/" }),
            None,
            None,
        );
        for id in ["boot", "list", "detail", "env"] {
            r.tag_now(id);
        }
        let entries = vec![
            entry(
                "boot",
                "https://app.example/api/me",
                "Fetch",
                "application/json",
                first,
            ),
            entry(
                "list",
                "https://app.example/api/projects",
                "Fetch",
                "application/json",
                r#"{"projects":[{"id":"prj_Ab12cd"},{"id":"prj_Zz99yy"}]}"#,
            ),
            entry(
                "detail",
                "https://app.example/api/projects/prj_Ab12cd",
                "Fetch",
                "application/json",
                r#"{"id":"prj_Ab12cd","name":"a"}"#,
            ),
            entry(
                "env",
                "https://app.example/api/projects/prj_Ab12cd/env",
                "Fetch",
                "application/json",
                r#"{"envs":[1]}"#,
            ),
        ];
        flow_of_entries(&r, &entries, None).unwrap().0
    }

    #[test]
    fn a_coincidental_bootstrap_value_does_not_replace_the_list_as_source() {
        for first in [
            r#"{"user":{"id":"usr_9xA2"},"lastProjectId":"prj_Ab12cd"}"#,
            r#"{"flags":{"exp_a":"prj_Ab12cd"}}"#,
            r#"{"recent":[{"id":"prj_Ab12cd"}]}"#,
        ] {
            let flow = bootstrap_then_projects(first);
            let reqs = &flow["steps"][0]["requests"];
            assert_eq!(
                reqs[2]["url"], "https://app.example/api/projects/{{id}}",
                "{first}"
            );
            assert_eq!(
                reqs[3]["url"], "https://app.example/api/projects/{{id}}/env",
                "{first}"
            );
            let params = flow["params"].as_array().unwrap();
            assert_eq!(params.len(), 1, "{first}: {params:?}");
            assert_eq!(params[0]["from"]["request"], "s1r2", "{first}");
            assert_eq!(params[0]["from"]["list"], "projects[].id", "{first}");
        }
    }

    #[test]
    fn a_single_value_two_later_paths_share_is_a_reference() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.example/" }),
            None,
            None,
        );
        for id in ["user", "members", "billing"] {
            r.tag_now(id);
        }
        let entries = vec![
            entry(
                "user",
                "https://app.example/api/user",
                "Fetch",
                "application/json",
                r#"{"user":{"teamId":"team_Q8x7"}}"#,
            ),
            entry(
                "members",
                "https://app.example/teams/team_Q8x7/members",
                "Fetch",
                "application/json",
                r#"{"m":[1]}"#,
            ),
            entry(
                "billing",
                "https://app.example/teams/team_Q8x7/billing",
                "Fetch",
                "application/json",
                r#"{"b":[1,2]}"#,
            ),
        ];
        let (flow, _) = flow_of_entries(&r, &entries, None).unwrap();
        let reqs = &flow["steps"][0]["requests"];
        for i in [1, 2] {
            assert!(reqs[i]["url"]
                .as_str()
                .unwrap()
                .contains("{{@s1r1.user.teamId}}"));
        }
        assert_eq!(
            dependencies(&flow_of(flow.clone()), "s1r2"),
            vec!["s1r1", "s1r2"]
        );
    }

    #[test]
    fn an_output_id_that_means_two_requests_is_refused_with_both() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        for (page, id) in [("a", "one"), ("b", "two"), ("c", "three")] {
            r.begin_command(
                "navigate",
                &json!({ "action": "navigate", "url": format!("https://app.example/{page}") }),
                None,
                None,
            );
            r.tag_now(id);
        }
        let entries: Vec<HarEntry> = ["one", "two", "three"]
            .iter()
            .map(|n| {
                entry(
                    n,
                    &format!("https://app.example/api/{n}"),
                    "Fetch",
                    "application/json",
                    r#"{"a":1}"#,
                )
            })
            .collect();
        let range = &r.commands[1..];
        let save = |output: &str| {
            build_flow_value(SaveInput {
                name: "t",
                recorder: &r,
                commands: range,
                description: None,
                entries: &entries,
                params: &[],
                output: Some(output),
                created_at: String::new(),
                login_wall: false,
                local_names: &[],
            })
        };
        let err = save("s2r1").unwrap_err();
        assert!(
            err.contains("s2r1 is ambiguous: saved s2r1 (https://app.example/api/three)")
                && err.contains("saved as s1r1 (https://app.example/api/two)"),
            "{err}"
        );
        assert_eq!(save("s1r1").unwrap().0["output"], "s1r1");
        assert_eq!(save("s3r1").unwrap().0["output"], "s2r1");
    }

    #[test]
    fn a_referer_keeps_the_placeholders_of_params_that_stay() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.example/search?q=tea&tab=recent" }),
            None,
            None,
        );
        r.tag_now("api");
        let doc = entry(
            "doc",
            "https://app.example/search?q=tea&tab=recent",
            "Document",
            "text/html",
            r#"<script id="d" type="application/json">{"a":1}</script>"#,
        );
        let mut api = entry(
            "api",
            "https://app.example/api/search?q=tea",
            "Fetch",
            "application/json",
            r#"{"r":[]}"#,
        );
        api.request_headers.push((
            "Referer".to_string(),
            "https://app.example/search?q=tea&tab=recent".to_string(),
        ));
        let (flow, report) = flow_of_entries(&r, &[doc, api], None).unwrap();
        assert_eq!(report["params"], json!(["q"]));
        assert_eq!(
            flow["steps"][0]["requests"][0]["headers"]["Referer"],
            "https://app.example/search?q={{q}}&tab=recent"
        );
    }

    #[test]
    fn a_login_wall_names_the_last_gap() {
        let rec = recorder();
        let entries = vec![entry(
            "api",
            "https://api.example.com.ar/movies",
            "Fetch",
            "application/json",
            r#"{"movies":[]}"#,
        )];
        let (_, report) = build_flow_value(SaveInput {
            name: "showtimes",
            recorder: &rec,
            commands: &rec.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: true,
            local_names: &[],
        })
        .unwrap();
        assert!(report["gaps"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("login"));
    }

    #[test]
    fn input_schema_describes_params_like_a_webmcp_tool() {
        let flow = flow_of(json!({
            "params": [
                { "name": "q", "example": "kettle" },
                { "name": "storeId", "example": "401", "from": { "request": "s1r1", "list": "stores[].storeId" } },
            ],
        }));
        let schema = input_schema(&flow);
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["q"]["type"], "string");
        assert!(schema["properties"]["storeId"]["description"]
            .as_str()
            .unwrap()
            .contains("stores[].storeId"));
        assert!(schema.get("required").is_none());
    }

    #[test]
    fn pii_param_names_match_words_and_concatenations_not_substrings() {
        for name in [
            "email",
            "e_mail",
            "E-Mail",
            "phone",
            "phoneNumber",
            "tel",
            "mobile",
            "name",
            "firstName",
            "last_name",
            "full-name",
            "address",
            "street",
            "postcode",
            "postalCode",
            "zip",
            "ssn",
            "dob",
            "date_of_birth",
            "passport",
            "license",
            "firstname",
            "lastname",
            "fullname",
            "surname",
            "username",
            "telephone",
            "emailaddress",
            "emailAddress",
            "zipcode",
            "birthday",
            "mail",
            "correo",
            "telefono",
            "nombre",
            "direccion",
        ] {
            assert!(is_pii_param_name(name), "{name}");
        }
        for name in [
            "q", "query", "product", "category", "city", "sort", "page", "film", "item", "theater",
            "storeId", "op", "id",
        ] {
            assert!(!is_pii_param_name(name), "{name}");
        }
    }

    #[test]
    fn pii_param_examples_are_hidden_from_hints_and_schemas() {
        let flow = flow_of(json!({
            "params": [
                { "name": "email", "example": "alice@example.com" },
                { "name": "phone", "example": "555-0100" },
                { "name": "q", "example": "kettle" },
                { "name": "city", "example": "Lima" },
                // A benign name with an email-shaped value is still personal.
                { "name": "ref", "example": "alice@example.com" },
            ],
        }));
        let examples: Vec<_> = flow
            .params
            .iter()
            .map(|p| hint_example(&p.name, p.example.as_deref()))
            .collect();
        assert_eq!(
            examples,
            vec![
                Some("<value>".to_string()),
                Some("<value>".to_string()),
                Some("kettle".to_string()),
                Some("Lima".to_string()),
                Some("<value>".to_string()),
            ],
            "{examples:?}"
        );
        assert_eq!(
            input_schema(&flow)["properties"]["email"]["description"],
            "Recorded value hidden; omit to reuse it or pass your own"
        );
        assert_eq!(
            input_schema(&flow)["properties"]["q"]["description"],
            "Recorded value: kettle"
        );
    }

    #[test]
    fn a_start_url_masks_personal_query_values_in_hints() {
        let flow = flow_of(json!({
            "name": "search",
            "origin": "site.test",
            "startUrl": "https://site.test/search?email=alice@example.com&q=tea#results",
        }));
        let stored = StoredFlow {
            dir_origin: "site.test".to_string(),
            flow: flow.clone(),
        };
        let summary = flow_summary(&stored);
        assert_eq!(
            summary["recordedOn"],
            "https://site.test/search?email=<value>&q=tea#results"
        );
        let description = summary["description"].as_str().unwrap();
        assert!(description.contains("email=<value>"), "{description}");
        assert!(!description.contains("alice@example.com"), "{description}");
        assert!(description.contains("q=tea"), "{description}");
        let hint = crate::output::format_flow_hint(&json!({ "flows": [summary] })).unwrap();
        assert!(!hint.contains("alice@example.com"), "{hint}");
        assert!(
            hint.contains("recorded on https://site.test/search?email=<value>&q=tea#results"),
            "{hint}"
        );
        // The flow keeps the recorded URL, since the run sends it.
        assert!(flow.start_url.contains("alice@example.com"));
    }

    #[test]
    fn a_hint_never_carries_credential_keys_or_key_material() {
        let flow = flow_of(json!({
            "name": "checkout",
            "origin": "a.test",
            "output": "s2r1",
            "startUrl": "https://a.test/checkout?access_token=abc123&store=lima",
            "params": [
                { "name": "api_key", "example": "k-7" },
                { "name": "q", "example": "kettle" },
                { "name": "session", "example": "zz9" },
                // A benign name with a token-shaped value is still a credential.
                { "name": "ref", "example": "sk_live_51H8xQ2eZvKYlo2C" },
            ],
            "writes": [
                { "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart?token=abc123&page=2", "kind": "explicit", "step": 1 },
            ],
            "steps": [
                { "seq": 1, "command": { "action": "click" }, "requests": [{
                    "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart?token=abc123&page=2",
                    "body": "{\"qty\":2,\"token\":\"abc123\"}",
                    "expect": { "status": 200, "mime": "application/json", "signature": {}, "bytes": 2 },
                }] },
                { "seq": 2, "command": { "action": "click" }, "requests": [{
                    "id": "s2r1", "method": "GET", "url": "https://a.test/api/order?page=2&api_key=k-7",
                    "expect": { "status": 200, "mime": "application/json", "signature": {}, "bytes": 2 },
                }] },
            ],
        }));
        let stored = StoredFlow {
            dir_origin: "a.test".to_string(),
            flow: flow.clone(),
        };
        let summary = flow_summary(&stored);

        // Examples and schema descriptions hide a credential key or value.
        assert_eq!(summary["examples"]["api_key"], "<value>");
        assert_eq!(summary["examples"]["session"], "<value>");
        assert_eq!(summary["examples"]["ref"], "<value>");
        assert_eq!(summary["examples"]["q"], "kettle");
        assert_eq!(
            input_schema(&flow)["properties"]["api_key"]["description"],
            "Recorded value hidden; omit to reuse it or pass your own"
        );
        assert_eq!(
            summary["paramLabels"]["api_key"],
            "recorded value hidden; omit to reuse it or pass your own"
        );

        // URLs a hint shows mask a credential query value, and keep the rest.
        assert_eq!(
            summary["recordedOn"],
            "https://a.test/checkout?access_token=<value>&store=lima"
        );
        assert_eq!(
            summary["writes"][0]["url"],
            "https://a.test/api/cart?token=<value>&page=2"
        );

        // Fixed inputs of a read and of a write drop the credential pairs.
        assert_eq!(summary["fixedInputs"]["page"], "2");
        assert!(!summary["fixedInputs"]
            .as_object()
            .unwrap()
            .contains_key("api_key"));
        assert_eq!(summary["writes"][0]["fixedInputs"]["qty"], "2");
        assert!(!summary["writes"][0]["fixedInputs"]
            .as_object()
            .unwrap()
            .contains_key("token"));

        // Nor does any of it reach the rendered hint or the flow file's text.
        let hint = crate::output::format_flow_hint(&json!({ "flows": [summary] })).unwrap();
        for secret in ["abc123", "k-7", "zz9", "sk_live_51H8xQ2eZvKYlo2C"] {
            assert!(!hint.contains(secret), "{secret} in {hint}");
        }
        assert!(hint.contains("store=lima"), "{hint}");
        assert!(hint.contains("page=2"), "{hint}");
        // The flow keeps what it must send, so a run still sends the token.
        assert!(flow.start_url.contains("abc123"));
    }

    #[test]
    fn a_flow_saved_without_a_description_describes_its_params_and_output() {
        let flow = flow_of(json!({
            "name": "search",
            "provenance": "observed",
            "params": [{ "name": "q", "example": "kettle" }],
            "output": "s1r1",
            "itemFields": ["title", "price", "sku", "link", "stock", "rating", "seller"],
            "steps": [{
                "seq": 1,
                "command": { "action": "navigate", "url": "https://a.test/search?q=kettle" },
                "requests": [{
                    "id": "s1r1", "method": "GET",
                    "url": "https://a.test/search/api?q=kettle",
                    "expect": { "status": 200, "mime": "application/json", "signature": {}, "bytes": 2 },
                }],
            }],
        }));
        let summary = flow_summary(&StoredFlow {
            dir_origin: "a.test".to_string(),
            flow,
        });
        assert_eq!(
            summary["description"],
            "q -> GET /search/api; returns items with title, price, sku, link, stock, rating, ..."
        );
        assert_eq!(summary["provenance"], "observed");
        assert!(summary["lastFailedAt"].is_null());
        // A param whose recorded value the hint may show needs no label.
        assert!(summary["paramLabels"]["q"].is_null());
    }

    #[test]
    fn a_hint_names_the_writes_a_run_needs_and_masks_personal_query_values() {
        let flow = flow_of(json!({
            "name": "checkout",
            "output": "s2r1",
            "params": [{ "name": "email", "example": "alice@example.com" }],
            "writes": [
                { "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart/add?email=alice@example.com", "kind": "explicit", "step": 1 },
                { "id": "s2r1", "method": "POST", "url": "https://a.test/api/order", "kind": "explicit", "step": 2 },
            ],
            "steps": [
                { "seq": 1, "command": { "action": "click" }, "requests": [{
                    "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart/add",
                    "body": "{}", "expect": { "status": 200, "mime": "application/json", "signature": {}, "bytes": 2 },
                }] },
                { "seq": 2, "command": { "action": "click" }, "requests": [{
                    "id": "s2r1", "method": "POST", "url": "https://a.test/api/order",
                    "body": "{}", "expect": { "status": 200, "mime": "application/json", "signature": {}, "bytes": 2 },
                }] },
            ],
        }));
        let summary = flow_summary(&StoredFlow {
            dir_origin: "a.test".to_string(),
            flow,
        });
        let writes = summary["writes"].as_array().unwrap();
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert_eq!(writes[0]["id"], "s1r1");
        assert_eq!(
            writes[0]["url"],
            "https://a.test/api/cart/add?email=<value>"
        );
        assert_eq!(
            summary["paramLabels"]["email"],
            "recorded value hidden; omit to reuse it or pass your own"
        );
        let hint = crate::output::format_flow_hint(&json!({ "flows": [summary] })).unwrap();
        assert!(!hint.contains("alice@example.com"), "{hint}");
        assert!(
            hint.contains("changes data: POST https://a.test/api/cart/add?email=<value> (s1r1), POST https://a.test/api/order (s2r1)"),
            "{hint}"
        );
        assert!(
            hint.contains("add --allow-write s1r1,s2r1 only if the task asks for these changes"),
            "{hint}"
        );
    }

    #[test]
    fn a_hint_lists_manual_flows_first_and_stops_at_five() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        for index in 0..6 {
            let flow = flow_of(json!({
                "name": format!("auto{}", index),
                "origin": "a.test",
                "createdAt": format!("2026-12-0{}T00:00:00Z", index + 1),
                "provenance": "auto",
            }));
            write_flow(&flow).unwrap();
        }
        let manual = flow_of(json!({
            "name": "mine",
            "origin": "a.test",
            "createdAt": "2026-01-01T00:00:00Z",
            "provenance": "observed",
        }));
        write_flow(&manual).unwrap();
        let hinted = hint_flows(Some("a.test"));
        assert_eq!(hinted.len(), HINT_FLOW_LIMIT, "{hinted:?}");
        assert_eq!(hinted[0]["name"], "mine", "{hinted:?}");
        // The newest auto flow follows, and the oldest ones are left out.
        assert_eq!(hinted[1]["name"], "auto5", "{hinted:?}");
        assert_eq!(hinted[4]["name"], "auto2", "{hinted:?}");
        // `flow list` still returns every flow.
        assert_eq!(list_flows(Some("a.test")).len(), 7);
    }

    #[test]
    fn delete_removes_one_flow_and_refuses_a_shared_name() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        let cart = |origin: &str| flow_of(json!({ "name": "cart", "origin": origin }));
        write_flow(&cart("a.test")).unwrap();
        write_flow(&cart("b.test")).unwrap();
        write_flow(&flow_of(json!({ "name": "other", "origin": "a.test" }))).unwrap();

        // The same name on two sites is not a guess to make.
        let ambiguous = delete_flow("cart", None).unwrap_err();
        assert!(ambiguous.contains("a.test"), "{ambiguous}");
        assert!(ambiguous.contains("b.test"), "{ambiguous}");
        assert!(ambiguous.contains("--origin"), "{ambiguous}");
        assert_eq!(list_flows(None).len(), 3);

        let removed = delete_flow("cart", Some("a.test")).unwrap();
        assert_eq!(removed["deleted"], 1);
        assert_eq!(removed["origin"], "a.test");
        assert!(!dir.path().join("a.test").join("cart.json").exists());
        assert!(dir.path().join("b.test").join("cart.json").exists());

        let missing = delete_flow("cart", Some("a.test")).unwrap_err();
        assert!(missing.contains("no saved flow named 'cart'"), "{missing}");

        let traversal = delete_flow("../x", None).unwrap_err();
        assert!(traversal.contains("invalid flow name"), "{traversal}");
    }

    #[test]
    fn a_delete_removes_the_origin_directory_it_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        write_flow(&flow_of(json!({ "name": "only", "origin": "a.test" }))).unwrap();
        assert!(dir.path().join("a.test").is_dir());
        delete_flow("only", None).unwrap();
        assert!(!dir.path().join("a.test").exists());
    }

    /// A flows directory can hold other JSON, so a delete may only remove a
    /// file that really is the saved flow it names.
    #[test]
    fn a_delete_keeps_json_that_is_not_a_flow() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        let site = dir.path().join("a.test");
        std::fs::create_dir_all(&site).unwrap();
        std::fs::write(site.join("package.json"), r#"{"name":"pkg"}"#).unwrap();
        std::fs::write(site.join("broken.json"), "{not json").unwrap();
        // A real flow whose file name and recorded name disagree is not the
        // flow this delete names.
        let mut mismatched = flow_of(json!({ "name": "cart", "origin": "a.test" }));
        mismatched.name = "renamed".to_string();
        std::fs::write(
            site.join("cart.json"),
            serde_json::to_string(&mismatched).unwrap(),
        )
        .unwrap();
        write_flow(&flow_of(json!({ "name": "other", "origin": "a.test" }))).unwrap();

        let foreign = delete_flow("package", None).unwrap_err();
        assert!(foreign.contains("is not a valid flow"), "{foreign}");
        assert!(site.join("package.json").exists(), "other JSON is kept");

        let broken = delete_flow("broken", None).unwrap_err();
        assert!(broken.contains("is not a valid flow"), "{broken}");
        assert!(site.join("broken.json").exists(), "unreadable JSON is kept");

        let renamed = delete_flow("cart", None).unwrap_err();
        assert!(renamed.contains("no saved flow named 'cart'"), "{renamed}");
        assert!(site.join("cart.json").exists(), "a renamed flow is kept");

        // A real flow still deletes, and the files that are not flows stay.
        assert_eq!(delete_flow("other", None).unwrap()["deleted"], 1);
        assert!(!site.join("other.json").exists());
        assert!(site.join("package.json").exists());
        assert!(site.join("broken.json").exists());
        assert!(site.join("cart.json").exists());
    }

    #[test]
    fn clear_auto_keeps_flows_saved_by_hand() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        for (name, provenance) in [("auto1", "auto"), ("auto2", "auto"), ("mine", "observed")] {
            write_flow(&flow_of(json!({
                "name": name, "origin": "a.test", "provenance": provenance,
            })))
            .unwrap();
        }
        let cleared = clear_flows(Some("a.test"), true).unwrap();
        assert_eq!(cleared["deleted"], 2, "{cleared}");
        assert_eq!(cleared["names"], json!(["auto1", "auto2"]));
        assert_eq!(cleared["skipped"], 1);
        let left: Vec<Value> = list_flows(Some("a.test"));
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0]["name"], "mine");

        let all = clear_flows(None, false).unwrap();
        assert_eq!(all["deleted"], 1, "{all}");
        assert!(list_flows(None).is_empty());
        // The directory the last flow lived in is gone with it.
        assert!(!dir.path().join("a.test").exists());
    }

    #[test]
    fn a_delete_prefers_the_exact_origin_over_the_shared_base_domain() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        for origin in ["a.example.com", "b.example.com"] {
            write_flow(&flow_of(json!({ "name": "search", "origin": origin }))).unwrap();
        }
        // Both sites share example.com, so only an exact match may pick one.
        let removed = delete_flow("search", Some("a.example.com")).unwrap();
        assert_eq!(removed["origin"], "a.example.com", "{removed}");
        assert!(!dir
            .path()
            .join("a.example.com")
            .join("search.json")
            .exists());
        assert!(dir
            .path()
            .join("b.example.com")
            .join("search.json")
            .exists());
        // A base domain still reaches the directories that match it.
        let removed = delete_flow("search", Some("example.com")).unwrap();
        assert_eq!(removed["origin"], "b.example.com", "{removed}");
        assert!(list_flows(None).is_empty());
    }

    #[test]
    fn a_clear_prefers_the_exact_origin_over_the_shared_base_domain() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        for origin in ["a.example.com", "b.example.com"] {
            write_flow(&flow_of(json!({ "name": "search", "origin": origin }))).unwrap();
        }
        let cleared = clear_flows(Some("a.example.com"), false).unwrap();
        assert_eq!(cleared["deleted"], 1, "{cleared}");
        assert_eq!(cleared["names"], json!(["search"]));
        assert!(!dir.path().join("a.example.com").exists());
        assert!(dir
            .path()
            .join("b.example.com")
            .join("search.json")
            .exists());
    }

    /// Deleting the last flow of `a.example.com` removes its empty directory,
    /// so a later call must not treat that host as a base domain and reach
    /// `b.example.com`'s flows.
    #[test]
    fn an_origin_whose_directory_is_gone_never_reaches_a_sibling_host() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        for origin in ["a.example.com", "b.example.com"] {
            write_flow(&flow_of(json!({ "name": "search", "origin": origin }))).unwrap();
        }
        assert_eq!(
            delete_flow("search", Some("a.example.com")).unwrap()["deleted"],
            1
        );
        assert!(!dir.path().join("a.example.com").exists());
        // The empty `a.example.com/` directory is gone, and neither call may
        // fall through to the sibling host.
        let cleared = clear_flows(Some("a.example.com"), false).unwrap();
        assert_eq!(cleared["deleted"], 0, "{cleared}");
        assert!(delete_flow("search", Some("a.example.com")).is_err());
        assert!(dir
            .path()
            .join("b.example.com")
            .join("search.json")
            .exists());
        // A bare base domain still reaches every site under it.
        let cleared = clear_flows(Some("example.com"), false).unwrap();
        assert_eq!(cleared["deleted"], 1, "{cleared}");
    }

    /// A flows directory can hold other JSON, and a symbolic link is not an
    /// origin directory of ours, so neither may lose data.
    #[cfg(unix)]
    #[test]
    fn a_clear_keeps_json_that_is_not_a_flow_and_leaves_symlinked_directories_alone() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        let site = dir.path().join("site");
        std::fs::create_dir_all(&site).unwrap();
        std::fs::write(site.join("package.json"), r#"{"name":"pkg"}"#).unwrap();
        write_flow(&flow_of(json!({ "name": "cart", "origin": "a.test" }))).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let linked = flow_of(json!({ "name": "keep", "origin": "linked.test" }));
        std::fs::write(
            outside.path().join("keep.json"),
            serde_json::to_string(&linked).unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("linked.test")).unwrap();

        let cleared = clear_flows(None, false).unwrap();
        assert_eq!(cleared["deleted"], 1, "{cleared}");
        assert_eq!(cleared["names"], json!(["cart"]));
        assert_eq!(cleared["skipped"], 1, "{cleared}");
        assert!(site.join("package.json").exists(), "other JSON is kept");
        assert!(
            outside.path().join("keep.json").exists(),
            "the link is skipped"
        );
        assert!(dir.path().join("linked.test").is_symlink());
    }

    #[test]
    fn a_flow_whose_output_replays_lists_every_write_the_replay_sends() {
        let flow = flow_of(json!({
            "name": "checkout",
            "output": "s2r1",
            "writes": [
                { "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart/add", "kind": "explicit", "step": 1 },
                { "id": "s2r1", "method": "POST", "url": "https://a.test/api/order", "kind": "explicit", "step": 2 },
            ],
            "steps": [
                { "seq": 1, "command": { "action": "click" }, "requests": [{
                    "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart/add", "body": "{}",
                }] },
                { "seq": 2, "command": { "action": "click" }, "requests": [{
                    "id": "s2r1", "method": "POST", "url": "https://a.test/api/order", "body": "{}",
                }] },
            ],
        }));
        // A run whose output starts at replay leaves the earlier write to the
        // replay, but the hint still names every write the run can send.
        let mut replayed = flow.clone();
        replayed.steps[1].requests[0].tier = Some(Tier::Replay);
        let run: Vec<&str> = replayed
            .run_writes()
            .iter()
            .map(|w| w.id.as_str())
            .collect();
        assert_eq!(run, vec!["s2r1"]);
        let hinted: Vec<&str> = hint_writes(&replayed)
            .iter()
            .map(|w| w.id.as_str())
            .collect();
        assert_eq!(hinted, vec!["s1r1", "s2r1"]);
        // Without the replay pin the run sends both writes itself.
        let run: Vec<&str> = flow.run_writes().iter().map(|w| w.id.as_str()).collect();
        assert_eq!(run, vec!["s1r1", "s2r1"]);
    }

    #[test]
    fn a_flow_whose_dependency_replays_lists_every_write_the_replay_sends() {
        let flow = flow_of(json!({
            "name": "checkout",
            "output": "s3r1",
            "writes": [
                { "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart/add", "kind": "explicit", "step": 1 },
                { "id": "s3r1", "method": "POST", "url": "https://a.test/api/order", "kind": "explicit", "step": 3 },
                { "id": "s4w1", "method": "POST", "url": "https://a.test/api/audit", "kind": "explicit", "step": 4 },
            ],
            "steps": [
                { "seq": 1, "command": { "action": "click" }, "requests": [{
                    "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart/add", "body": "{}",
                }] },
                { "seq": 2, "command": { "action": "click" }, "requests": [{
                    "id": "s2r1", "method": "GET", "url": "https://a.test/api/token", "tier": "replay",
                }] },
                { "seq": 3, "command": { "action": "click" }, "requests": [{
                    "id": "s3r1", "method": "POST", "url": "https://a.test/api/order",
                    "body": r#"{"token":"{{@s2r1.token}}"}"#,
                }] },
            ],
        }));
        let hinted: Vec<&str> = hint_writes(&flow).iter().map(|w| w.id.as_str()).collect();
        assert_eq!(hinted, vec!["s1r1", "s3r1", "s4w1"]);
    }

    #[test]
    fn a_generic_start_url_hides_personal_data_in_api_paths_across_later_hints() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());

        let flow = flow_of(json!({
            "name": "prefs",
            "origin": "app.test",
            "startUrl": "https://app.test/",
            "output": "s2r1",
            "writes": [
                {
                    "id": "s1r1",
                    "method": "POST",
                    "url": "https://app.test/api/users/alice%40example.com/prefs?email=alice@example.com",
                    "kind": "explicit",
                    "step": 1,
                },
                {
                    "id": "s2r1",
                    "method": "POST",
                    "url": "https://app.test/api/accounts/ada.lovelace/billing",
                    "kind": "explicit",
                    "step": 2,
                },
            ],
            "steps": [
                {
                    "seq": 1,
                    "command": { "action": "click" },
                    "requests": [{
                        "id": "s1r1",
                        "method": "POST",
                        "url": "https://app.test/api/users/alice%40example.com/prefs?email=alice@example.com",
                        "body": "{}",
                    }],
                },
                {
                    "seq": 2,
                    "command": { "action": "click" },
                    "requests": [{
                        "id": "s2r1",
                        "method": "POST",
                        "url": "https://app.test/api/users/alice@example.com/orders",
                        "body": "{}",
                    }],
                },
            ],
        }));
        write_flow(&flow).unwrap();

        let hints = hint_flows(Some("app.test"));
        assert_eq!(hints.len(), 1);
        let summary = &hints[0];
        let desc = summary["description"].as_str().unwrap();
        assert_eq!(desc, "POST /api/users/<value>/orders");
        assert_eq!(
            summary["writes"][0]["url"],
            "https://app.test/api/users/<value>/prefs?email=<value>"
        );
        assert_eq!(
            summary["writes"][1]["url"],
            "https://app.test/api/accounts/<value>/billing"
        );

        let rendered = crate::output::format_flow_hint(&json!({ "flows": hints })).unwrap();
        let refusal = listed_writes(&flow.writes.iter().collect::<Vec<_>>());
        for text in [&rendered, &refusal] {
            for leaked in ["alice@example.com", "alice%40example.com", "ada.lovelace"] {
                assert!(!text.contains(leaked), "leaked {leaked} in: {text}");
            }
        }

        // Literal URLs stay intact on disk for replay.
        let disk = std::fs::read_to_string(dir.path().join("app.test/prefs.json")).unwrap();
        assert!(
            disk.contains("alice@example.com"),
            "stored flow keeps literal URL"
        );

        // Edge cases: phone/SSN, userinfo, and preserving non-PII routes + templates.
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/lookup/555-123-4567"),
            "https://app.test/api/lookup/<value>"
        );
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/profile/123-45-6789"),
            "https://app.test/api/profile/<value>"
        );
        assert_eq!(
            mask_pii_query_in_url("https://alice:secret@app.test/api/items/{{itemId}}"),
            "https://<value>@app.test/api/items/{{itemId}}"
        );
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/users/me/orders"),
            "https://app.test/api/users/me/orders"
        );
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/cart/add"),
            "https://app.test/api/cart/add"
        );
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/accessToken/demo"),
            "https://app.test/api/accessToken/<value>"
        );
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/items;token=demo"),
            "https://app.test/api/items;token=<value>"
        );
        assert_eq!(
            mask_pii_query_in_url(
                "https://app.test/app#/users/ada.lovelace?email=a@b.test&tab=overview"
            ),
            "https://app.test/app#/users/<value>?email=<value>&tab=overview"
        );
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/search?q=Bearer+demo"),
            "https://app.test/api/search?q=<value>"
        );
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/search?email={{email}}"),
            "https://app.test/api/search?email={{email}}"
        );
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/shopping/users/ada.lovelace/orders"),
            "https://app.test/api/shopping/users/<value>/orders"
        );
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/users/jane.cardwell/orders"),
            "https://app.test/api/users/<value>/orders"
        );
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/users/pass_user/orders"),
            "https://app.test/api/users/<value>/orders"
        );
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/token/users/ada.lovelace/orders"),
            "https://app.test/api/token/<value>/<value>/orders"
        );
        assert_eq!(
            mask_pii_query_in_url("https://app.test/api/surname/lovelace/totp/123456/csrf/abc"),
            "https://app.test/api/surname/<value>/totp/<value>/csrf/<value>"
        );
        assert_eq!(
            mask_pii_query_in_url(
                "https://app.test/api/surnames/lovelace/usernames/ada/addresses/123main"
            ),
            "https://app.test/api/surnames/<value>/usernames/<value>/addresses/<value>"
        );
        let route_key_flow = flow_of(json!({
            "name": "verify",
            "origin": "app.test",
            "startUrl": "https://app.test/",
            "output": "s1r1",
            "writes": [{
                "id": "s1r1",
                "method": "POST",
                "url": "https://app.test/api/surnames/lovelace/totp/847291/csrf/tok99",
                "kind": "explicit",
                "step": 1,
            }],
            "steps": [{
                "seq": 1,
                "command": { "action": "click" },
                "requests": [{
                    "id": "s1r1",
                    "method": "POST",
                    "url": "https://app.test/api/surnames/lovelace/totp/847291/csrf/tok99",
                    "body": "{}",
                }],
            }],
        }));
        let route_summary = flow_summary(&StoredFlow {
            dir_origin: "app.test".to_string(),
            flow: route_key_flow,
        });
        let route_hint =
            crate::output::format_flow_hint(&json!({ "flows": [route_summary.clone()] })).unwrap();
        let route_json = route_summary.to_string();
        for text in [&route_hint, &route_json] {
            for leaked in ["lovelace", "847291", "tok99"] {
                assert!(!text.contains(leaked), "leaked {leaked} in: {text}");
            }
        }
        assert!(hides_pair("q", "555-123-4567"));
    }

    #[test]
    fn a_run_that_drifted_records_when_and_a_clean_run_clears_it() {
        let mut flow = flow_of(json!({ "name": "f", "output": "s1r1" }));
        let shape = Shape::from_cmd(&json!({}));
        finish_run(
            &mut flow,
            &[attempt_result(
                Tier::Http,
                Some(200),
                "response changed",
                true,
                None,
                None,
            )],
            "then",
            5,
            &shape,
        );
        assert_eq!(flow.verified_at, None);
        assert_eq!(flow.last_failed_at.as_deref(), Some("then"));

        finish_run(
            &mut flow,
            &[result(Tier::Http, true, Some(200), false, None)],
            "later",
            5,
            &shape,
        );
        assert_eq!(flow.verified_at.as_deref(), Some("later"));
        assert_eq!(flow.last_failed_at, None);
    }

    #[test]
    fn a_failed_run_and_a_refused_replay_hide_pii_examples() {
        let flow = flow_of(json!({
            "params": [
                { "name": "email", "example": "alice@example.com" },
                { "name": "q", "example": "tea" },
            ],
            "steps": [{
                "command": { "action": "navigate", "url": "https://site.test/search?q=tea" },
                "requests": [],
            }],
        }));
        let outcome = RunOutcome::failed(
            &[attempt_result(
                Tier::Http,
                Some(400),
                "HTTP 400",
                false,
                None,
                None,
            )],
            &flow,
        );
        let message = outcome.message("f");
        assert!(matches!(outcome, RunOutcome::Failed { .. }), "{outcome:?}");
        assert!(!message.contains("alice@example.com"), "{message}");
        assert!(message.contains("email=<value>"), "{message}");
        assert!(message.contains("q=tea"), "{message}");

        let refused = replay_commands(
            &flow,
            &[("email".to_string(), "bo@example.com".to_string())],
        )
        .unwrap_err();
        assert!(!refused.contains("alice@example.com"), "{refused}");
        assert!(!refused.contains("bo@example.com"), "{refused}");
        assert!(refused.contains("param 'email'"), "{refused}");
        assert!(refused.contains("recorded value <value>"), "{refused}");
    }

    #[test]
    fn replay_match_tells_graphql_operations_apart() {
        let mut a = entry(
            "a",
            "https://api.site.example/graphql",
            "Fetch",
            "application/json",
            "{}",
        );
        a.method = "POST".to_string();
        a.post_data = Some(r#"{"operationName":"appConfig","variables":{}}"#.to_string());
        let mut b = a.clone();
        b.request_id = "b".to_string();
        b.post_data = Some(r#"{"operationName":"positions","variables":{"t":2}}"#.to_string());
        let mut req = prepared("s1r1");
        req.method = "POST".to_string();
        req.url = "https://api.site.example/graphql".to_string();
        req.body = Some(r#"{"operationName":"positions","variables":{"t":1}}"#.to_string());
        let entries = vec![b, a];
        assert_eq!(replay_lookup(&entries, &req).ok().unwrap().request_id, "b");
        req.body = Some(r#"{"operationName":"other"}"#.to_string());
        assert!(replay_lookup(&entries, &req).ok().is_none());
    }

    #[test]
    fn replace_token_leaves_longer_words_alone() {
        assert_eq!(
            replace_token("theater=401&t=14011", "401", "{{t}}"),
            "theater={{t}}&t=14011"
        );
        assert_eq!(
            replace_token("publicSettingsForApp&p=public", "public", "{{p}}"),
            "publicSettingsForApp&p={{p}}"
        );
        assert!(looks_generated("R_kgDOUQ"));
        assert!(!looks_generated("es-AR"));
        assert!(!looks_generated("public"));
    }

    #[test]
    fn a_start_url_query_value_the_api_sent_becomes_a_param() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command("navigate", &json!({ "action": "navigate", "url": "https://www.shop.example/l/?keyword=kettle&page=1" }), None, None);
        r.tag_now("api");
        let mut api = entry(
            "api",
            "https://www.shop.example/api/v2",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        );
        api.method = "POST".to_string();
        api.post_data =
            Some(r#"{"query":"query s { x }","variables":{"keyword":"kettle"}}"#.to_string());
        let (flow, report) = build_flow_value(SaveInput {
            name: "search",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[api],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        assert_eq!(report["params"], json!(["keyword"]));
        assert!(flow["steps"][0]["requests"][0]["body"]
            .as_str()
            .unwrap()
            .contains("{{keyword}}"));
    }

    #[test]
    fn unknown_fields_accepts_empty_results() {
        let shape = Shape {
            filters: vec![("name".to_string(), "query".to_string())],
            fields: vec!["id".to_string(), "owner.name".to_string()],
            limit: Some(10),
        };
        assert!(unknown_fields(&json!([]), &shape).is_empty());
        assert_eq!(
            apply_shape(json!([]), &shape),
            json!({ "list": null, "total": 0, "matched": 0, "items": [] })
        );
        assert_eq!(
            unknown_fields(&json!([{ "name": "query", "id": 1 }]), &shape),
            vec!["owner.name".to_string()]
        );
    }

    #[test]
    fn apply_shape_keeps_match_count_with_limit_and_projection() {
        let body = json!([
            { "id": 1, "owner": { "name": "first" }, "state": "ready" },
            { "id": 2, "owner": { "name": "skip" }, "state": "pending" },
            { "id": 3, "owner": { "name": "last" }, "state": "ready" }
        ]);
        for fields in [vec![], vec!["owner.name".to_string()]] {
            for limit in [Some(0), Some(1), Some(10), None] {
                let shape = Shape {
                    filters: vec![("state".to_string(), "ready".to_string())],
                    fields: fields.clone(),
                    limit,
                };
                let result = apply_shape(body.clone(), &shape);
                assert_eq!(result["total"], 3);
                assert_eq!(result["matched"], 2);
                let count = limit.unwrap_or(2).min(2);
                assert_eq!(result["items"].as_array().unwrap().len(), count);
                if count > 0 {
                    assert_eq!(
                        result["items"][0],
                        if fields.is_empty() {
                            body[0].clone()
                        } else {
                            json!({ "owner.name": "first" })
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn shape_finds_a_list_nested_under_graphql_data() {
        let body = json!({ "data": { "items": { "results": [
            { "item": { "title": "A" }, "price": 1 },
            { "item": { "title": "B" }, "price": 2 },
        ] } }, "extensions": { "hints": [{ "a": 1 }, { "a": 2 }, { "a": 3 }] } });
        let shape = Shape {
            filters: vec![],
            fields: vec!["item.title".to_string()],
            limit: Some(1),
        };
        assert!(unknown_fields(&body, &shape).is_empty());
        let out = apply_shape(body, &shape);
        assert_eq!(out["list"], "data.items.results");
        assert_eq!(out["items"], json!([{ "item.title": "A" }]));
    }

    #[test]
    fn embedded_json_finds_script_blocks_and_assignments() {
        let html = r#"<html><script>console.log(1)</script>
<script id="__NEXT_DATA__" type="application/json">{"props":{"items":[{"id":1}]}}</script>
<script type="application/ld+json">[{"@type":"Product"}]</script>
<script>window.__context__ = {"packages":[{"name":"a"}]};</script></html>"#;
        let blocks = embedded_json(html);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].0, json!({ "scriptId": "__NEXT_DATA__" }));
        assert_eq!(blocks[2].1["packages"][0]["name"], "a");
        let back = extract_embedded(html, &json!({ "scriptIndex": 2 })).unwrap();
        assert!(back.contains("packages"));
        assert!(
            extract_embedded("<html></html>", &json!({ "scriptId": "__NEXT_DATA__" })).is_none()
        );
    }

    #[test]
    fn missing_counts_with_a_populated_list_are_not_empty() {
        let req = PreparedRequest {
            expect: expect_of(json!({
                "list": "items",
                "signature": signature(&json!({ "items": [{ "id": 1 }], "total": 1 })),
            })),
            ..prepared("s1r1")
        };
        let (body, empty) = check_response(&req, 200, r#"{"items":[{"id":1},{"id":2}]}"#).unwrap();
        assert!(!empty);
        assert_eq!(body["items"].as_array().unwrap().len(), 2);
        let (_, empty) = check_response(&req, 200, r#"{"items":[]}"#).unwrap();
        assert!(empty);
        let gone = check_response(&req, 200, r#"{"other":[{"id":1}]}"#).unwrap_err();
        assert!(gone.shape_changed);
    }

    #[test]
    fn a_response_without_its_list_is_drift_and_without_its_counts_is_empty() {
        let req = PreparedRequest {
            expect: expect_of(
                json!({ "signature": signature(&json!({ "payload": { "results": [{ "id": 1 }], "total": 1 } })) }),
            ),
            ..prepared("s1r1")
        };
        let missing = check_response(&req, 200, r#"{"payload":{}}"#).unwrap_err();
        assert!(missing.shape_changed);
        let (_, empty) = check_response(&req, 200, r#"{"payload":{"results":[]}}"#).unwrap();
        assert!(empty);
        let moved = check_response(&req, 200, r#"{"payload":{"items":[]}}"#).unwrap_err();
        assert!(moved.shape_changed);

        let mut flow = flow_of(json!({
            "name": "f", "origin": "site.example", "output": "s1r1", "verifiedAt": "before",
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }],
        }));
        let attempts = vec![tier_result(
            &req,
            Tier::Http,
            Instant::now(),
            Ok((200, r#"{"payload":{"results":[]}}"#.to_string())),
        )];
        let out = finish_run(&mut flow, &attempts, "now", 1, &Shape::default());
        assert_eq!(out["ok"], true);
        assert_eq!(out["empty"], true);
        assert_eq!(out["verified"], false);
        assert_eq!(flow.verified_at.as_deref(), Some("before"));
    }

    #[test]
    fn secrets_are_not_recorded_and_block_the_replay() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#password", "value": "hunter2" }),
            None,
            None,
        );
        r.begin_command(
            "auth_login",
            &json!({ "action": "auth_login", "name": "x" }),
            None,
            None,
        );
        assert_eq!(r.commands.len(), 1);
        assert_eq!(r.commands[0].1["value"], REDACTED);
        let flow = flow_of(json!({
            "params": [],
            "startUrl": "https://site.example/",
            "steps": [{ "command": r.commands[0].1.clone() }],
        }));
        assert!(replay_commands(&flow, &[]).unwrap_err().contains("secret"));
    }

    #[test]
    fn save_lists_every_write_the_recording_caused() {
        let rec = recorder();
        let mut buy = entry(
            "buy",
            "https://www.example.com.ar/cart?x=1",
            "XHR",
            "text/plain",
            "ok",
        );
        buy.method = "POST".to_string();
        let mut r = rec;
        r.tag_now("buy");
        let entries = vec![
            entry(
                "api",
                "https://api.example.com.ar/movies",
                "Fetch",
                "application/json",
                r#"{"movies":[]}"#,
            ),
            buy,
        ];
        let (flow, _) = build_flow_value(SaveInput {
            name: "f",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let writes = flow["writes"].as_array().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0]["method"], "POST");
        assert_eq!(writes[0]["kind"], "explicit");
        assert_eq!(writes[0]["url"], "https://www.example.com.ar/cart?x=1");
        assert_eq!(writes[0]["id"], "s2w1");
        assert!(
            flow_of(flow.clone()).replay_only_writes().len() == 1
                && write_ids(&flow_of(flow.clone())).is_empty()
        );
    }

    #[test]
    fn a_write_the_flow_does_not_keep_starts_the_output_on_the_replay_tier() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/checkout" }),
            None,
            None,
        );
        r.tag_now("form");
        r.begin_command(
            "click",
            &json!({ "id": "2", "action": "click", "selector": "@e9" }),
            None,
            None,
        );
        r.tag_now("order");
        let form_post = |id: &str| {
            let mut e = finished(entry(
                id,
                "https://www.example.com.ar/checkout",
                "XHR",
                "text/plain",
                "accepted",
            ));
            e.method = "POST".to_string();
            e.post_data = Some("card=abc".to_string());
            e
        };
        let order = entry(
            "order",
            "https://api.example.com.ar/api/order",
            "Fetch",
            "application/json",
            r#"{"order":7}"#,
        );
        let save = |r: &FlowRecorder, entries: &[HarEntry], output: &str| {
            build_flow_value(SaveInput {
                name: "buy",
                recorder: r,
                commands: &r.commands,
                description: None,
                entries,
                params: &[],
                output: Some(output),
                created_at: String::new(),
                login_wall: false,
                local_names: &[],
            })
            .unwrap()
        };
        // The checkout form post stays a write the flow cannot send over HTTP,
        // so the order starts on the replay tier and the report says why.
        let (flow, report) = save(&r, &[form_post("form"), order], "s2r1");
        assert_eq!(flow["writes"][0]["id"], "s1w1");
        assert_eq!(flow["steps"][1]["requests"][0]["tier"], "replay");
        let reasons: Vec<String> = report["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|g| Some(format!("{}: {}", g["step"], g["reason"].as_str()?)))
            .collect();
        assert!(
            reasons
                .iter()
                .any(|r| r.starts_with("1: ") && r.contains("cannot repeat over HTTP")),
            "{reasons:?}"
        );
        // A write after the output step leaves its tier alone.
        let mut after = FlowRecorder::default();
        after.begin_capture(None);
        after.begin_command(
            "navigate",
            &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/checkout" }),
            None,
            None,
        );
        after.tag_now("out");
        after.begin_command(
            "click",
            &json!({ "id": "2", "action": "click", "selector": "@e9" }),
            None,
            None,
        );
        after.tag_now("late");
        let output_only = entry(
            "out",
            "https://api.example.com.ar/api/order",
            "Fetch",
            "application/json",
            r#"{"order":7}"#,
        );
        let (kept, _) = save(&after, &[output_only, form_post("late")], "s1r1");
        assert_eq!(kept["steps"][0]["requests"][0]["tier"], Value::Null);
    }

    #[test]
    fn a_third_party_write_does_not_pin_the_output_to_replay() {
        use memory::{MemorySenders, Scripted};
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.tag_now("beacon");
        r.begin_command(
            "click",
            &json!({ "id": "2", "action": "click", "selector": "@e4" }),
            None,
            None,
        );
        r.tag_now("read");
        let mut beacon = entry(
            "beacon",
            "https://analytics.other.test/v1/t",
            "XHR",
            "text/plain",
            "ok",
        );
        beacon.method = "POST".to_string();
        let read = entry(
            "read",
            "https://api.example.com.ar/api/search?page=1",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        );
        let (flow, report) = build_flow_value(SaveInput {
            name: "search",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[beacon, read],
            params: &[],
            output: Some("s2r1"),
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        assert_eq!(flow["writes"][0]["id"], "s1w1");
        assert_eq!(flow["steps"][1]["requests"][0]["tier"], Value::Null);
        assert!(
            !report["gaps"].to_string().contains("replay tier"),
            "{report}"
        );
        let flow = flow_of(flow);
        assert!(flow.run_writes().is_empty(), "no --allow-write needed");
        let requests = prepare(&flow, &[]).unwrap();
        assert_eq!(requests.len(), 1);
        let mut senders = MemorySenders::default().answer(
            Tier::Http,
            "s2r1",
            Scripted::json(200, r#"{"items":[]}"#),
        );
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert!(
            results.iter().all(|r| r.ok),
            "{:?}",
            results
                .iter()
                .map(|r| (r.id.as_str(), r.status))
                .collect::<Vec<_>>()
        );
        assert_eq!(senders.sent, vec![(Tier::Http, "s2r1".to_string())]);
    }

    #[test]
    fn a_first_party_write_the_flow_cannot_send_pins_the_whole_run_to_the_replay_tier() {
        use memory::{MemorySenders, Scripted};
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/cart" }),
            None,
            None,
        );
        r.tag_now("cart");
        r.begin_command(
            "click",
            &json!({ "id": "2", "action": "click", "selector": "#pay" }),
            None,
            None,
        );
        r.tag_now("form");
        r.begin_command(
            "click",
            &json!({ "id": "3", "action": "click", "selector": "#done" }),
            None,
            None,
        );
        r.tag_now("order");
        let mut cart = entry(
            "cart",
            "https://api.example.com.ar/api/cart",
            "Fetch",
            "application/json",
            r#"{"cart":[7]}"#,
        );
        cart.method = "POST".to_string();
        cart.post_data = Some(r#"{"id":7}"#.to_string());
        let mut form = finished(entry(
            "form",
            "https://www.example.com.ar/checkout",
            "XHR",
            "text/plain",
            "accepted",
        ));
        form.method = "POST".to_string();
        form.post_data = Some("card=abc".to_string());
        let order = entry(
            "order",
            "https://api.example.com.ar/api/order",
            "Fetch",
            "application/json",
            r#"{"order":7}"#,
        );
        let (flow, _) = build_flow_value(SaveInput {
            name: "buy",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[cart, form, order],
            params: &[],
            output: Some("s3r1"),
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        assert_eq!(flow["writes"][0]["id"], "s1r1");
        assert_eq!(flow["writes"][1]["id"], "s2w1");
        // The kept write before the unkept one starts on replay too, or it
        // would land over HTTP first and the replay would refuse to repeat it.
        assert_eq!(flow["steps"][0]["requests"][0]["tier"], "replay");
        assert_eq!(flow["steps"][2]["requests"][0]["tier"], "replay");
        let flow = flow_of(flow);
        let requests = prepare(&flow, &[]).unwrap();
        assert_eq!(
            requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["s1r1", "s3r1"]
        );
        let mut senders = MemorySenders::default()
            .answer(Tier::Replay, "s1r1", Scripted::json(200, r#"{"cart":[7]}"#))
            .answer(Tier::Replay, "s3r1", Scripted::json(200, r#"{"order":7}"#));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert!(
            results.iter().all(|r| r.ok),
            "{:?}",
            results
                .iter()
                .map(|r| (r.id.as_str(), r.status))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            senders.sent,
            vec![
                (Tier::Replay, "s1r1".to_string()),
                (Tier::Replay, "s3r1".to_string()),
            ],
            "no write goes out over HTTP before the replay"
        );
        assert_eq!(senders.times("s1r1"), 1);
    }

    /// A page that reports on load, then reads rows: step 1 tags `event` and
    /// step 2 tags `rows`, so the report's recorded entry is the only thing
    /// that decides whether the read starts on the replay tier.
    fn save_with_a_report(event: HarEntry) -> (Value, Value) {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/rows" }),
            None,
            None,
        );
        r.tag_now("event");
        r.begin_command(
            "click",
            &json!({ "id": "2", "action": "click", "selector": "#rows" }),
            None,
            None,
        );
        r.tag_now("rows");
        let mut event = event;
        event.method = "POST".to_string();
        event.post_data = Some(r#"{"app":"rows","type":"visit"}"#.to_string());
        let rows = entry(
            "rows",
            "https://www.example.com.ar/api/rows?q=Kettle",
            "Fetch",
            "application/json",
            r#"{"rows":[{"id":1,"name":"Kettle"}]}"#,
        );
        build_flow_value(SaveInput {
            name: "rows",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[event, rows],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap()
    }

    /// A `keepalive` fetch that never got a response cannot have set anything
    /// a later response reads, so it does not pin the read to the replay.
    #[test]
    fn an_unfinished_keepalive_beacon_does_not_pin_a_read_flow_to_replay() {
        use memory::{MemorySenders, Scripted};
        let mut event = entry(
            "event",
            "https://www.example.com.ar/__event",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        event.status = None;
        event.response_body = None;
        let (flow, report) = save_with_a_report(event);
        // The report stays a listed write, so a replay would still ask for it.
        assert_eq!(flow["writes"][0]["id"], "s1w1");
        assert_eq!(
            flow["writes"][0]["url"],
            "https://www.example.com.ar/__event"
        );
        // It pins nothing: the read keeps its own tier.
        assert_eq!(flow["steps"][1]["requests"][0]["tier"], Value::Null);
        assert!(
            !report["gaps"].to_string().contains("replay tier"),
            "{report}"
        );
        let flow = flow_of(flow);
        assert!(flow.run_writes().is_empty(), "no --allow-write needed");
        let requests = prepare(&flow, &[]).unwrap();
        assert_eq!(
            requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["s2r1"]
        );
        let mut senders = MemorySenders::default().answer(
            Tier::Http,
            "s2r1",
            Scripted::json(200, r#"{"rows":[{"id":1,"name":"Kettle"}]}"#),
        );
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert!(
            results.iter().all(|r| r.ok),
            "{:?}",
            results
                .iter()
                .map(|r| (r.id.as_str(), r.status))
                .collect::<Vec<_>>()
        );
        assert_eq!(senders.sent, vec![(Tier::Http, "s2r1".to_string())]);
    }

    /// The site answering the report with `200` is not enough: the browser
    /// keeps a `keepalive` fetch loading and never reads the body, so nothing
    /// in the session came from it and the read keeps running over HTTP.
    #[test]
    fn an_answered_keepalive_beacon_that_never_finishes_does_not_pin_a_read_flow_to_replay() {
        let mut event = entry(
            "event",
            "https://www.example.com.ar/__event",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        event.status = Some(200);
        event.response_body = None;
        event.loading_finished_timestamp = None;
        let (flow, report) = save_with_a_report(event);
        assert_eq!(flow["writes"][0]["id"], "s1w1");
        assert_eq!(flow["steps"][1]["requests"][0]["tier"], Value::Null);
        assert!(
            !report["gaps"].to_string().contains("replay tier"),
            "{report}"
        );
        assert!(flow_of(flow).run_writes().is_empty(), "no --allow-write");
    }

    /// `navigator.sendBeacon` is one way: the site may answer it, and the
    /// browser still reads nothing, so it cannot have set state a flow needs.
    #[test]
    fn a_ping_beacon_does_not_pin_a_read_flow_to_replay() {
        let mut event = finished(entry(
            "event",
            "https://www.example.com.ar/__event",
            "Ping",
            "application/json",
            r#"{"ok":true}"#,
        ));
        event.status = Some(204);
        let (flow, report) = save_with_a_report(event);
        assert_eq!(flow["writes"][0]["id"], "s1w1");
        assert_eq!(flow["steps"][1]["requests"][0]["tier"], Value::Null);
        assert!(
            !report["gaps"].to_string().contains("replay tier"),
            "{report}"
        );
    }

    /// A write the site refused changed nothing, so it cannot pin the run.
    #[test]
    fn a_failed_write_does_not_pin_a_read_flow_to_replay() {
        let mut event = finished(entry(
            "event",
            "https://www.example.com.ar/__event",
            "Fetch",
            "application/json",
            r#"{"error":"nope"}"#,
        ));
        event.status = Some(500);
        let (flow, report) = save_with_a_report(event);
        assert_eq!(flow["writes"][0]["id"], "s1w1");
        assert_eq!(flow["steps"][1]["requests"][0]["tier"], Value::Null);
        assert!(
            !report["gaps"].to_string().contains("replay tier"),
            "{report}"
        );
    }

    /// A `Set-Cookie` arrives via `Network.responseReceivedExtraInfo` with the
    /// response headers before `loadingFinished`, so an unfinished write that
    /// set a cookie still pins to the replay tier.
    #[test]
    fn an_unfinished_write_that_sets_a_cookie_still_pins_to_replay() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/shop" }),
            None,
            None,
        );
        r.tag_now("cart");
        r.note_set_cookie("cart", 5000);
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#q", "value": "Kettle" }),
            None,
            Some(&traits("text", "", "q")),
        );
        r.tag_now("rows");
        let mut cart = entry(
            "cart",
            "https://www.example.com.ar/api/cart/add",
            "Fetch",
            "text/plain",
            "",
        );
        cart.method = "POST".to_string();
        cart.post_data = Some("sku=kettle".to_string());
        cart.status = Some(200);
        cart.loading_finished_timestamp = None;
        let rows = finished(entry(
            "rows",
            "https://www.example.com.ar/api/rows?q=Kettle",
            "Fetch",
            "application/json",
            r#"{"rows":[{"id":1,"name":"Kettle"}]}"#,
        ));
        let (flow, report) = build_flow_value(SaveInput {
            name: "rows",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[cart, rows],
            params: &[("q".to_string(), "Kettle".to_string())],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        assert_eq!(flow["writes"][0]["id"], "s1w1");
        assert_eq!(flow["steps"][1]["requests"][0]["tier"], "replay");
        assert!(
            report["gaps"].to_string().contains("replay tier"),
            "{report}"
        );

        // The set_cookie_requests tracker is bounded by max_entries.
        let mut bounded = FlowRecorder::default();
        bounded.begin_capture(None);
        bounded.note_set_cookie("r1", 2);
        bounded.note_set_cookie("r2", 2);
        bounded.note_set_cookie("r3", 2);
        assert_eq!(bounded.set_cookie_requests.len(), 2);
        assert!(!bounded.set_cookie_requests.contains("r3"));
    }

    /// A `sendBeacon` the site answers with `Set-Cookie` changes the session a
    /// later request reads back, so it pins the read to the replay even though
    /// the browser reads nothing from a `Ping` beacon and the response never
    /// finishes loading.
    #[test]
    fn a_ping_beacon_that_sets_a_cookie_still_pins_to_replay() {
        let save = |track_cookie: bool| {
            let mut r = FlowRecorder::default();
            r.begin_capture(None);
            r.begin_command(
                "navigate",
                &json!({ "action": "navigate", "url": "https://www.example.com.ar/shop" }),
                None,
                None,
            );
            r.tag_now("beacon");
            if track_cookie {
                r.note_set_cookie("beacon", 5000);
            }
            r.begin_command(
                "fill",
                &json!({ "action": "fill", "selector": "#q", "value": "Kettle" }),
                None,
                Some(&traits("text", "", "q")),
            );
            r.tag_now("rows");
            let mut beacon = entry(
                "beacon",
                "https://www.example.com.ar/__event",
                "Ping",
                "text/plain",
                "",
            );
            beacon.method = "POST".to_string();
            beacon.post_data = Some("app=rows".to_string());
            beacon.status = Some(200);
            beacon.loading_finished_timestamp = None;
            if !track_cookie {
                beacon
                    .response_headers
                    .push(("Set-Cookie".to_string(), "beacon=1; Path=/".to_string()));
            }
            let rows = finished(entry(
                "rows",
                "https://www.example.com.ar/api/rows?q=Kettle",
                "Fetch",
                "application/json",
                r#"{"rows":[{"id":1,"name":"Kettle"}]}"#,
            ));
            build_flow_value(SaveInput {
                name: "rows",
                recorder: &r,
                commands: &r.commands,
                description: None,
                entries: &[beacon, rows],
                params: &[("q".to_string(), "Kettle".to_string())],
                output: None,
                created_at: String::new(),
                login_wall: false,
                local_names: &[],
            })
            .unwrap()
        };

        // The recorder saw the cookie in `responseReceivedExtraInfo`.
        let (flow, report) = save(true);
        assert_eq!(flow["writes"][0]["id"], "s1w1");
        assert_eq!(flow["steps"][1]["requests"][0]["tier"], "replay");
        assert!(
            report["gaps"].to_string().contains("replay tier"),
            "{report}"
        );

        // The recorded headers carry it even without that tracker.
        let (flow, report) = save(false);
        assert_eq!(flow["steps"][1]["requests"][0]["tier"], "replay");
        assert!(
            report["gaps"].to_string().contains("replay tier"),
            "{report}"
        );
    }

    /// A write the site answered is a real session change, so the flow still
    /// answers its output from the replay tier and says why.
    #[test]
    fn a_completed_non_json_form_write_still_pins_to_replay() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/cart" }),
            None,
            None,
        );
        r.tag_now("add");
        r.begin_command(
            "click",
            &json!({ "id": "2", "action": "click", "selector": "#order" }),
            None,
            None,
        );
        r.tag_now("order");
        let mut add = finished(entry(
            "add",
            "https://www.example.com.ar/cart/add",
            "Document",
            "text/plain",
            "accepted",
        ));
        add.method = "POST".to_string();
        add.post_data = Some("id=7".to_string());
        add.status = Some(302);
        let order = entry(
            "order",
            "https://www.example.com.ar/api/order",
            "Fetch",
            "application/json",
            r#"{"order":7}"#,
        );
        let (flow, report) = build_flow_value(SaveInput {
            name: "buy",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[add, order],
            params: &[],
            output: Some("s2r1"),
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        assert_eq!(flow["writes"][0]["id"], "s1w1");
        assert_eq!(flow["steps"][1]["requests"][0]["tier"], "replay");
        let reasons: Vec<String> = report["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|g| Some(format!("{}: {}", g["step"], g["reason"].as_str()?)))
            .collect();
        assert!(
            reasons
                .iter()
                .any(|r| r.starts_with("1: ") && r.contains("cannot repeat over HTTP")),
            "{reasons:?}"
        );
    }

    /// A step that carries the params the agent passed is what the run was
    /// asked for, even when an earlier step answers with more bytes.
    #[test]
    fn default_output_prefers_explicit_params_over_auto_detected_response_params() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "id": "1", "action": "navigate", "url": "https://www.example.com.ar/buy" }),
            None,
            None,
        );
        r.tag_now("items");
        r.begin_command(
            "click",
            &json!({ "id": "2", "action": "click", "selector": "@e2" }),
            None,
            None,
        );
        r.begin_command(
            "click",
            &json!({ "id": "3", "action": "click", "selector": "#add" }),
            None,
            None,
        );
        r.tag_now("cart");
        for n in 4..15 {
            r.begin_command(
                "click",
                &json!({ "id": n.to_string(), "action": "click", "selector": format!("@e{n}") }),
                None,
                None,
            );
        }
        r.begin_command(
            "click",
            &json!({ "id": "15", "action": "click", "selector": "#order" }),
            None,
            None,
        );
        r.tag_now("order");
        let items = entry(
            "items",
            "https://www.example.com.ar/api/items",
            "Fetch",
            "application/json",
            r#"{"items":[{"sku":"kettle-7","name":"Kettle","price":3949}]}"#,
        );
        let mut cart = entry(
            "cart",
            "https://www.example.com.ar/api/cart/add",
            "Fetch",
            "application/json",
            r#"{"cart":[{"sku":"kettle-7","name":"Kettle","qty":1,"price":3949}],"total":3949,"currency":"USD","freeShipping":false}"#,
        );
        cart.method = "POST".to_string();
        cart.post_data = Some(r#"{"sku":"kettle-7"}"#.to_string());
        let mut order = entry(
            "order",
            "https://www.example.com.ar/api/order",
            "Fetch",
            "application/json",
            r#"{"orderId":1001,"total":3949}"#,
        );
        order.method = "POST".to_string();
        order.post_data = Some(r#"{"name":"Ana","email":"ana@example.com"}"#.to_string());
        let params = vec![
            ("name".to_string(), "Ana".to_string()),
            ("email".to_string(), "ana@example.com".to_string()),
        ];
        let saved = build_flow_value(SaveInput {
            name: "buy",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[items, cart, order],
            params: &params,
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        });
        assert!(saved.is_ok(), "save failed: {:?}", saved.err());
        let (flow, report) = saved.unwrap();
        // The cart step answers with more bytes and only repeats a value read
        // from the items response; the order step carries the agent's params.
        assert!(
            report["detectedParams"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["name"] == "sku" && p["from"]["request"] == "s1r1"),
            "the cart step repeats a value read from the items response: {report}"
        );
        assert_eq!(
            flow["steps"][2]["requests"][0]["body"], r#"{"sku":"{{sku}}"}"#,
            "{flow}"
        );
        assert!(
            report["requests"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["id"] == "s3r1" && r["bytes"].as_u64().is_some_and(|b| b > 28)),
            "the cart step answers with the most bytes: {report}"
        );
        assert!(
            report["requests"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["id"] == "s15r1"),
            "{report}"
        );
        assert_eq!(flow["output"], "s15r1");
    }

    #[test]
    fn the_same_write_in_two_steps_is_listed_for_each_saved_request() {
        let mut r = recorder();
        r.tag_now("add1");
        r.begin_command(
            "click",
            &json!({ "id": "3", "action": "click", "selector": "@e5" }),
            None,
            None,
        );
        r.tag_now("add2");
        let post = |id: &str| {
            let mut e = entry(
                id,
                "https://www.example.com.ar/api/cart",
                "Fetch",
                "application/json",
                r#"{"cart":[7]}"#,
            );
            e.method = "POST".to_string();
            e.post_data = Some(r#"{"id":7}"#.to_string());
            e
        };
        let entries = vec![
            entry(
                "api",
                "https://api.example.com.ar/movies",
                "Fetch",
                "application/json",
                r#"{"movies":[]}"#,
            ),
            post("add1"),
            post("add2"),
        ];
        let (value, _) = build_flow_value(SaveInput {
            name: "f",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let flow = flow_of(value.clone());
        let posts: Vec<_> = flow.requests().filter(|r| r.method == "POST").collect();
        assert_eq!(posts.len(), 2, "{value}");
        for p in posts {
            assert!(
                flow.write(&p.id).is_some(),
                "{} is not listed: {value}",
                p.id
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn flow_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("abflow-perm-{}", std::process::id()));
        let path = dir.join("site.example").join("f.json");
        create_private_dirs(path.parent().unwrap()).unwrap();
        write_private(&path, "{}").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn flow_files_are_replaced_atomically_and_leave_no_temp_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("abflow-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let site = dir.join("site.example");
        create_private_dirs(&site).unwrap();
        let path = site.join("f.json");
        let names = |dir: &std::path::Path| {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect();
            names.sort();
            names
        };

        write_private(&path, "{\"old\":true}").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        write_private(&path, "{\"new\":true}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"new\":true}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(
            names(&site),
            vec!["f.json".to_string()],
            "a temp file leaked"
        );

        // A write that cannot replace its target fails without touching it.
        let blocked = site.join("blocked.json");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("keep"), "keep").unwrap();
        assert!(write_private(&blocked, "nope").is_err());
        assert_eq!(
            std::fs::read_to_string(blocked.join("keep")).unwrap(),
            "keep"
        );
        assert_eq!(
            names(&site),
            vec!["blocked.json".to_string(), "f.json".to_string()],
            "a temp file leaked"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn temp_files_beside_a_flow_are_not_flows() {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        let site = dir.path().join("site.test");
        std::fs::create_dir_all(&site).unwrap();
        let flow = flow_of(json!({
            "name": "f",
            "origin": "site.test",
            "startUrl": "https://site.test/",
        }));
        let text = serde_json::to_string_pretty(&flow).unwrap();
        std::fs::write(site.join("f.json"), &text).unwrap();
        // A save in flight, or a crash before its rename, leaves a temp file.
        std::fs::write(site.join(".flow-x.tmp"), &text).unwrap();
        std::fs::write(site.join("f.json.tmp"), &text).unwrap();

        let flows = list_flows(None);
        assert_eq!(flows.len(), 1, "{flows:?}");
        assert_eq!(flows[0]["name"], "f");
        assert_eq!(load_flow("f", None).unwrap().name, "f");
    }

    #[test]
    fn typed_secrets_are_redacted_and_their_requests_dropped() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
            None,
            None,
        );
        r.begin_command(
            "type",
            &json!({ "action": "type", "selector": "#password", "text": "hunter2" }),
            None,
            None,
        );
        assert_eq!(r.commands[1].1["text"], REDACTED);
        r.tag_now("login");
        r.tag_now("me");
        let mut login = entry(
            "login",
            "https://api.example.com.ar/login",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        login.method = "POST".to_string();
        login.post_data = Some(r#"{"user":"a","password":"hunter2"}"#.to_string());
        let me = entry(
            "me",
            "https://api.example.com.ar/me",
            "Fetch",
            "application/json",
            r#"{"name":"a"}"#,
        );
        let (flow, report) = build_flow_value(SaveInput {
            name: "login",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[login, me],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let text = serde_json::to_string(&flow).unwrap();
        assert!(!text.contains("hunter2"));
        assert!(report["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["reason"].as_str().unwrap().contains("secret")));
    }

    #[test]
    fn ref_fill_secret_locator_name_redacts_numeric_json_pin() {
        let mut refs = crate::native::element::RefMap::new();
        refs.add("e1".to_string(), Some(7), "textbox", "PIN", None);
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/verify" }),
            &refs,
            None,
            None,
            0,
        );
        r.begin(
            "fill",
            &json!({ "action": "fill", "selector": "@e1", "value": "123456" }),
            &refs,
            None,
            None,
            0,
        );
        assert_eq!(r.commands[1].1["locator"]["name"], "PIN");
        assert_eq!(describe_command(&r.commands[1].1), "fill PIN");
        assert_eq!(r.commands[1].1["value"], REDACTED);
        assert_eq!(r.commands[1].1["redacted"], true);
        assert!(r.secrets.contains(&"123456".to_string()));
        r.tag_now("verify");
        r.tag_now("status");
        let mut verify = entry(
            "verify",
            "https://api.example.com.ar/verify",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        verify.method = "POST".to_string();
        verify.post_data = Some(r#"{"pin":123456}"#.to_string());
        let status = entry(
            "status",
            "https://api.example.com.ar/status",
            "Fetch",
            "application/json",
            r#"{"verified":true}"#,
        );
        let (flow, report) = build_flow_value(SaveInput {
            name: "verify",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[verify, status],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let text = serde_json::to_string(&flow).unwrap();
        assert!(!text.contains("123456"), "{text}");
        assert!(report["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["reason"].as_str().unwrap().contains("secret")));
    }

    /// Whether a request carrying `body` would be kept if the recording were
    /// saved now: a request the recorder knows to carry a secret is dropped.
    fn survives_save(r: &mut FlowRecorder, body: &str) -> bool {
        r.begin_command(
            "click",
            &json!({ "action": "click", "selector": "#send" }),
            None,
            None,
        );
        r.tag_now("probe");
        let mut probe = entry(
            "probe",
            "https://api.example.com.ar/send",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        probe.method = "POST".to_string();
        probe.post_data = Some(body.to_string());
        build_flow(SaveInput {
            name: "probe",
            recorder: r,
            commands: &r.commands,
            description: None,
            entries: &[probe],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .is_ok()
    }

    fn assert_withheld(r: &mut FlowRecorder, secret: &str) {
        assert!(
            !survives_save(r, &format!(r#"{{"v":"{}"}}"#, secret)),
            "a request carrying {secret:?} was kept"
        );
    }

    fn assert_kept(r: &mut FlowRecorder, body: &str) {
        assert!(
            survives_save(r, &format!(r#"{{"v":"{}"}}"#, body)),
            "a request carrying {body:?} was dropped"
        );
    }

    fn recorded(steps: &[(&str, bool)]) -> FlowRecorder {
        let mut r = FlowRecorder::default();
        r.begin_capture(Some("https://www.example.com.ar/".to_string()));
        for (action, ok) in steps {
            let seq = r
                .begin_command(
                    action,
                    &json!({ "action": action, "url": "https://a.test/" }),
                    None,
                    None,
                )
                .unwrap();
            r.finish_command(seq, *ok, Some("https://a.test/".to_string()));
        }
        r
    }

    #[test]
    fn credential_headers_on_a_recorded_navigation_are_redacted_and_marked() {
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://a.test/", "headers": {
                "Authorization": "Bearer abc123", "Cookie": "sid=s3cret", "X-CSRF-Token": "tok9",
                "Accept-Language": "es" } }),
            None,
            None,
        );
        let cmd = &r.commands[0].1;
        let text = cmd.to_string();
        for secret in ["abc123", "s3cret", "tok9"] {
            assert!(!text.contains(secret), "{text}");
        }
        assert_eq!(cmd["headers"]["Authorization"], REDACTED);
        assert_eq!(cmd["headers"]["Accept-Language"], "es");
        assert_eq!(cmd["redacted"], true);
        // The values count as secrets, so a request that sends one is not saved.
        assert!(r.secrets.contains(&"Bearer abc123".to_string()));
        let flow = flow_of(
            json!({ "startUrl": "https://a.test/", "steps": [{ "command": cmd.clone() }] }),
        );
        assert!(replay_commands(&flow, &[]).unwrap_err().contains("secret"));
    }

    #[test]
    fn a_token_in_a_navigation_url_never_reaches_the_file() {
        let mut flow = flow_of(json!({
            "startUrl": "https://a.test/welcome?magic_token=abc123&lang=es",
            "steps": [
                { "command": { "action": "navigate", "url": "https://a.test/welcome?magic_token=abc123&lang=es" } },
                { "command": { "action": "select", "selector": "#plan", "values": ["hunter two"] }, "requests": [{
                    "id": "s2r1", "method": "GET",
                    "url": "https://a.test/api/items?session_token={{@s1r1.token}}&page=1",
                    "headers": { "Referer": "https://a.test/welcome?magic_token=abc123&lang=es" }
                }] }
            ]
        }));
        scrub(&mut flow, &["hunter two".to_string()]);
        // A reference is filled at run time, so it stays byte for byte.
        assert_eq!(
            flow.steps[1].requests[0].url,
            "https://a.test/api/items?session_token={{@s1r1.token}}&page=1"
        );
        assert_eq!(
            scrub_url("https://a.test/x?token=abc&id={{@s1r1.id}}#top").as_deref(),
            Some("https://a.test/x?token=%3Credacted%3E&id={{@s1r1.id}}#top")
        );
        assert_eq!(scrub_url("https://a.test/x?q=a+b&lang=es"), None);
        let text = serde_json::to_string(&flow).unwrap();
        for leaked in ["abc123", "hunter two", "hunter%20two", "hunter+two"] {
            assert!(!text.contains(leaked), "{leaked}: {text}");
        }
        assert!(flow.start_url.contains("lang=es"), "{}", flow.start_url);
        assert_eq!(flow.redacted_steps, vec![1, 2]);
        assert_eq!(flow.steps[0].command["redacted"], true);
        // The replay never sends a redacted step.
        assert!(replay_commands(&flow, &[]).unwrap_err().contains("secret"));
        // A file written by any path is scrubbed too.
        let mut raw = flow_of(json!({
            "name": "scrub-on-write",
            "origin": "a.test",
            "startUrl": "https://a.test/?access_token=zzz",
            "steps": [{ "command": { "action": "navigate", "url": "https://a.test/?access_token=zzz" } }]
        }));
        raw.version = FLOW_VERSION;
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        let path = write_flow(&raw).unwrap();
        let written = std::fs::read_to_string(path).unwrap();
        assert!(!written.contains("zzz"), "{written}");
    }

    #[test]
    fn the_scrub_hides_where_the_browser_went_and_keeps_what_the_run_sends() {
        // A recording that began on an open page has no navigate step: the
        // replay opens the start URL, so it refuses one without its token.
        let mut flow = flow_of(json!({
            "startUrl": "https://a.test/inbox?access_token=zzz",
            "params": [{ "name": "access_token", "example": "zzz", "source": "query" }],
            "writes": [{ "id": "s1w1", "method": "POST", "url": "https://a.test/api/send?signature=abc", "kind": "explicit", "step": 1 }],
            "steps": [{ "command": { "action": "click", "selector": "#a" }, "requests": [{
                "id": "s1r1", "method": "GET",
                "url": "https://a.test/1/indexes/q?x-algolia-api-key=pub123&x-algolia-application-id=APP",
                "headers": { "Referer": "https://a.test/inbox?access_token=zzz" }
            }] }]
        }));
        scrub(&mut flow, &[]);
        let text = serde_json::to_string(&flow).unwrap();
        assert!(!text.contains("zzz") && !text.contains("abc"), "{text}");
        // A saved request is sent as recorded: its publishable key stays,
        // and a header the browser set does not mark the step redacted.
        assert!(flow.steps[0].requests[0].url.contains("pub123"));
        assert!(!flow.steps[0].requests[0].expect.stripped_auth);
        assert!(flow.redacted_steps.is_empty(), "{:?}", flow.redacted_steps);
        assert!(
            is_redacted_url(&flow.writes[0].url),
            "{}",
            flow.writes[0].url
        );
        // A credential-named param keeps no recorded value.
        assert_eq!(flow.params[0].example, None);
        let err = replay_commands(&flow, &[]).unwrap_err();
        assert!(
            err.contains("start URL") || err.contains("access_token"),
            "{err}"
        );
        let mut only_start = flow_of(json!({
            "startUrl": "https://a.test/inbox?access_token=zzz",
            "steps": [{ "command": { "action": "click", "selector": "#a" } }]
        }));
        scrub(&mut only_start, &[]);
        let err = replay_commands(&only_start, &[]).unwrap_err();
        assert!(err.contains("start URL"), "{err}");
        // A token in an implicit-grant fragment, and a name with no value.
        assert_eq!(
            scrub_url("https://a.test/cb#access_token=t0k&token_type=bearer").as_deref(),
            Some("https://a.test/cb#access_token=%3Credacted%3E&token_type=%3Credacted%3E")
        );
        assert_eq!(scrub_url("https://a.test/x?auth&x=1"), None);
        assert_eq!(scrub_url("https://a.test/#/login"), None);
        // A value with `/`, and a hash-router callback.
        assert_eq!(
            scrub_url("https://a.test/cb#access_token=abc/def").as_deref(),
            Some("https://a.test/cb#access_token=%3Credacted%3E")
        );
        assert_eq!(
            scrub_url("https://a.test/#/callback?access_token=abc/def&state=x").as_deref(),
            Some("https://a.test/#/callback?access_token=%3Credacted%3E&state=x")
        );
        assert_eq!(scrub_url("https://a.test/#/items?page=2"), None);
    }

    #[test]
    fn the_save_report_never_prints_a_credential_from_the_recording() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/welcome?magic_token=abc123" }),
            None,
            None,
        );
        r.tag_now("doc");
        r.begin_command(
            "click",
            &json!({ "action": "click", "selector": "@e1" }),
            None,
            None,
        );
        r.tag_now("api");
        let entries = vec![
            entry(
                "doc",
                "https://www.example.com.ar/welcome?magic_token=abc123",
                "Document",
                "text/html",
                "<html>",
            ),
            entry(
                "api",
                "https://api.example.com.ar/movies",
                "Fetch",
                "application/json",
                r#"{"movies":[]}"#,
            ),
        ];
        let (flow, report) = build_flow_value(SaveInput {
            name: "f",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        // The navigation loaded only a page, so the report names it in a gap.
        assert!(
            report["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["command"].as_str().unwrap_or("").starts_with("navigate")),
            "{report}"
        );
        assert!(!report.to_string().contains("abc123"), "{report}");
        assert!(!flow.to_string().contains("abc123"), "{flow}");
    }

    #[test]
    fn credential_params_are_named_like_credentials() {
        for name in ["auth", "apikey", "signature", "jwt"] {
            assert!(is_credential_param(name), "{name}");
        }
        // Publishable keys ride in the query and are sent as recorded.
        for name in ["key", "sig", "sid", "x-algolia-api-key", "sort_key"] {
            assert!(!is_credential_param(name), "{name}");
        }
        for name in [
            "token",
            "access_token",
            "csrf",
            "X-CSRF",
            "authorization",
            "password",
            "user[password]",
            "client_secret",
            "otp",
            "pin",
            "cvv",
            "card",
            "pass",
        ] {
            assert!(is_credential_param(name), "{name}");
        }
        for name in [
            "q",
            "passengers",
            "shipping",
            "cards",
            "page",
            "lang",
            "spinner",
            "pageToken",
            "nextPageToken",
            "continuation_token",
            "cursor",
            "keyword",
            "monkey",
        ] {
            assert!(!is_credential_param(name), "{name}");
        }
    }

    fn navigating_flow(start: &str, steps: Value, params: Value) -> Flow {
        flow_of(json!({ "startUrl": start, "params": params, "steps": steps }))
    }

    #[test]
    fn a_replayed_url_gets_the_value_encoded_for_its_query() {
        let flow = navigating_flow(
            "https://a.test/",
            json!([{ "command": { "action": "navigate", "url": "https://a.test/?q=kettle&x=1" } }]),
            json!([{ "name": "q", "example": "kettle" }]),
        );
        let cmds = replay_commands(&flow, &[("q".to_string(), "a&b#c d".to_string())]).unwrap();
        assert_eq!(cmds[0]["url"], "https://a.test/?q=a%26b%23c%20d&x=1");
    }

    #[test]
    fn each_swap_reads_the_recorded_text_and_never_an_earlier_result() {
        let flow = navigating_flow(
            "https://a.test/",
            json!([{ "command": { "action": "navigate", "url": "https://a.test/?from=Paris&to=London" } }]),
            json!([{ "name": "from", "example": "Paris" }, { "name": "to", "example": "London" }]),
        );
        let given = [
            ("from".to_string(), "London".to_string()),
            ("to".to_string(), "Rome".to_string()),
        ];
        let cmds = replay_commands(&flow, &given).unwrap();
        assert_eq!(cmds[0]["url"], "https://a.test/?from=London&to=Rome");
    }

    #[test]
    fn a_param_only_in_the_start_url_of_a_flow_on_an_open_page_is_replayed() {
        let flow = navigating_flow(
            "https://a.test/search?q=kettle",
            json!([{ "command": { "action": "click", "selector": "#go" } }]),
            json!([{ "name": "q", "example": "kettle" }]),
        );
        let cmds = replay_commands(&flow, &[("q".to_string(), "toaster".to_string())]).unwrap();
        assert_eq!(cmds[0]["action"], "navigate");
        assert_eq!(cmds[0]["url"], "https://a.test/search?q=toaster");
        assert_eq!(cmds[1]["action"], "click");
    }

    struct SilentBrowser;

    #[async_trait::async_trait]
    impl Browser for SilentBrowser {
        async fn cookie_header(&mut self, _: &str) -> Option<String> {
            None
        }
        async fn routed_response(&mut self, _: &str) -> Option<RoutedResponse> {
            None
        }
        async fn tab_url(&mut self) -> Option<String> {
            None
        }
        async fn eval(&mut self, _: &str) -> Result<Value, String> {
            Err("no page".to_string())
        }
        async fn ensure_browser(&mut self) -> Result<(), String> {
            Ok(())
        }
        async fn begin_capture(&mut self) -> Result<usize, String> {
            Ok(0)
        }
        async fn run(&mut self, _: &Value) -> Value {
            json!({ "success": true })
        }
        async fn captured_since(&mut self, _: usize) -> Vec<HarEntry> {
            Vec::new()
        }
        async fn end_capture(&mut self) {}
        fn writes_approved(&self, _: &[&Write]) -> Result<(), String> {
            Ok(())
        }
        fn protocol(&self) -> Option<crate::native::command_spec::Protocol> {
            None
        }
    }

    #[test]
    fn a_failed_in_page_read_is_transport_and_keeps_the_tier() {
        let flow = flow_of(json!({
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }]
        }));
        let req = prepare_all(&flow, &[]).unwrap().remove(0);
        for value in [
            Err("Execution context was destroyed".to_string()),
            Ok(json!({})),
        ] {
            let r = page::page_result(&HostPolicy::of(&flow), &req, Instant::now(), value);
            assert!(
                r.transport && !r.drift && r.stop.is_none(),
                "{:?}",
                r.reason
            );
        }
        let write = PreparedRequest {
            write: true,
            method: "POST".to_string(),
            ..req
        };
        for value in [Err("gone".to_string()), Ok(json!({}))] {
            let r = page::page_result(&HostPolicy::of(&flow), &write, Instant::now(), value);
            assert_eq!(r.stop, Some(Stop::OutcomeUnknown), "{:?}", r.reason);
        }
    }

    #[test]
    fn the_page_tier_never_follows_a_redirect() {
        let flow = flow_of(json!({
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }]
        }));
        let req = prepare_all(&flow, &[]).unwrap().remove(0);
        // The browser stops at the 3xx, so no hop is sent before a check.
        assert!(page_fetch_script(&req, Duration::from_secs(20)).contains(r#""redirect":"manual""#));
        let r = page::page_result(
            &HostPolicy::of(&flow),
            &req,
            Instant::now(),
            Ok(json!({ "status": 302, "redirected": true, "url": "", "text": "" })),
        );
        // A read goes on to the next tier without moving the tier memory.
        assert!(r.skipped && !r.drift && r.stop.is_none(), "{:?}", r.reason);
        let write = PreparedRequest {
            write: true,
            method: "POST".to_string(),
            ..req
        };
        assert!(
            page_fetch_script(&write, Duration::from_secs(20)).contains(r#""redirect":"manual""#)
        );
    }

    #[test]
    fn the_page_tier_without_a_tab_on_the_site_is_skipped() {
        let flow = flow_of(json!({
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }]
        }));
        let req = prepare_all(&flow, &[]).unwrap().remove(0);
        let mut browser = SilentBrowser;
        let result = block_on(page::send(&flow, &mut browser, &req, far()));
        assert!(!result.ok);
        assert!(result.skipped, "{:?}", result.reason);
        // Skipping a tier says nothing about the site.
        assert!(!result.drift);
    }

    #[test]
    fn a_write_the_replay_may_have_sent_without_a_captured_answer_is_unknown() {
        let flow = flow_of(json!({
            "output": "s1r1",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "command": { "action": "click", "selector": "#add" }, "requests": [
                { "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "body": "{}",
                  "expect": { "signature": signature(&json!({ "ok": true })) } }] }]
        }));
        let req = prepare_all(&flow, &[]).unwrap().remove(0);
        let ledger = WriteLedger::default();
        let ctx = SendCtx {
            ledger: &ledger,
            wanted: &[],
        };
        let mut run = None;
        let mut browser = SilentBrowser;
        let result = block_on(replay::send(
            &flow,
            &[],
            &mut browser,
            &mut run,
            &req,
            &ctx,
            far(),
        ));
        assert!(!result.ok);
        assert_eq!(
            result.stop,
            Some(Stop::OutcomeUnknown),
            "{:?}",
            result.reason
        );
        // A read with no captured answer is still drift.
        let read = PreparedRequest {
            write: false,
            method: "GET".to_string(),
            ..req
        };
        let mut run = None;
        let result = block_on(replay::send(
            &flow,
            &[],
            &mut browser,
            &mut run,
            &read,
            &ctx,
            far(),
        ));
        assert_eq!(result.stop, None);
        assert!(result.drift);
    }

    #[test]
    fn capture_accepts_only_flow() {
        assert!(parse_capture(&["flow".to_string()]).is_ok());
        let err = parse_capture(&["har".to_string()]).unwrap_err();
        assert!(
            err.contains("'har'") && err.contains("Supported: flow"),
            "{err}"
        );
    }

    #[test]
    fn a_save_starts_at_the_last_navigation_after_the_previous_save() {
        let mut r = recorded(&[
            ("navigate", true),
            ("click", true),
            ("navigate", true),
            ("click", true),
        ]);
        assert_eq!(r.resolve_range(None, None).unwrap(), (3, 4));
        assert_eq!(r.resolve_range(Some(2), Some(3)).unwrap(), (2, 3));
        r.last_save_seq = 4;
        assert_eq!(r.unsaved_steps(), 0);
        assert!(r.resolve_range(None, None).is_err());
        let seq = r
            .begin_command("click", &json!({ "action": "click" }), None, None)
            .unwrap();
        r.finish_command(seq, true, None);
        assert_eq!(r.resolve_range(None, None).unwrap(), (5, 5));
        assert_eq!(r.resolve_range(Some(5), None).unwrap(), (5, 5));
        assert_eq!(r.unsaved_steps(), 1);
        assert!(r.resolve_range(Some(9), None).is_err());
        assert!(r.resolve_range(None, Some(9)).is_err());
    }

    #[test]
    fn end_capture_reports_unsaved_steps_and_stops_recording() {
        let mut r = recorded(&[("navigate", true), ("click", true)]);
        r.last_save_seq = 1;
        assert_eq!(r.end_capture(), 1);
        assert!(!r.active());
        assert!(r.begin_command("click", &json!({}), None, None).is_none());
    }

    #[test]
    fn launch_commands_are_not_steps() {
        let mut r = recorded(&[]);
        assert!(r
            .begin_command("launch", &json!({ "capture": ["flow"] }), None, None)
            .is_none());
    }

    #[test]
    fn failed_steps_are_kept_and_flagged() {
        let r = recorded(&[("navigate", true), ("click", false)]);
        assert!(r.is_ok(1));
        assert!(!r.is_ok(2));
        assert_eq!(r.commands.len(), 2);
    }

    #[test]
    fn a_suspended_recorder_records_nothing() {
        let mut r = recorded(&[("navigate", true)]);
        r.set_suspended(true);
        assert!(r.begin_command("click", &json!({}), None, None).is_none());
        r.tag_now("late");
        assert!(r.request_tags.is_empty());
    }

    #[test]
    fn replay_skips_failed_steps() {
        let flow = flow_of(json!({
            "params": [],
            "startUrl": "https://a.test/",
            "steps": [
                { "ok": true, "command": { "action": "navigate", "url": "https://a.test/" } },
                { "ok": false, "command": { "action": "click", "selector": "#gone" } },
                { "ok": true, "command": { "action": "click", "selector": "#go" } }
            ]
        }));
        let cmds = replay_commands(&flow, &[]).unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[1]["selector"], "#go");
    }

    #[test]
    fn a_flow_file_with_an_unknown_field_or_version_is_refused() {
        let dir = std::env::temp_dir().join(format!("ab-flow-schema-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.to_str().unwrap());
        let mut flow =
            flow_of(json!({ "name": "f", "origin": "a.test", "startUrl": "https://a.test/" }));
        write_flow(&flow).unwrap();
        assert!(load_flow("f", None).is_ok());
        let path = dir.join("a.test").join("f.json");
        let mut text: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        text["surprise"] = json!(true);
        std::fs::write(&path, serde_json::to_string(&text).unwrap()).unwrap();
        let err = load_flow("f", None).unwrap_err();
        assert!(err.contains("surprise"), "{err}");
        flow.version = FLOW_VERSION_LAST_FAILED_AT + 1;
        write_flow(&flow).unwrap();
        assert!(load_flow("f", None)
            .unwrap_err()
            .contains("unsupported version"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn origins_must_be_plain_hostnames() {
        for ok in ["example.com", "127.0.0.1", "my-site.co.uk", "localhost"] {
            assert!(validate_origin(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", "..", "a/b", "../x", "a..b", ".hidden", "a\\b", "a b", "x.com/",
        ] {
            assert!(validate_origin(bad).is_err(), "{bad}");
        }
        let flow = flow_of(json!({ "version": 1, "name": "x", "origin": "../escape" }));
        assert!(write_flow(&flow)
            .unwrap_err()
            .contains("invalid flow origin"));
        assert!(flow_path("a/b", "x").is_err());
    }

    #[test]
    fn mutating_segments_match_whole_segments_only() {
        for yes in [
            "https://a.test/logout",
            "https://a.test/account/signout?x=1",
            "https://a.test/api/items/delete",
            "https://a.test/Unsubscribe/abc",
            "https://a.test/cart/remove",
        ] {
            assert!(has_mutating_segment(yes), "{yes}");
        }
        for no in [
            "https://a.test/address",
            "https://a.test/deleted",
            "https://a.test/api/removed-items",
            "https://a.test/logout-help.html",
            "https://a.test/search?q=logout",
        ] {
            assert!(!has_mutating_segment(no), "{no}");
        }
    }

    fn writes_after(first: &str, entries: Vec<HarEntry>, tag: &[&str]) -> Value {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.begin_command(
            "click",
            &json!({ "action": first, "selector": "#b" }),
            None,
            None,
        );
        for t in tag {
            r.tag_now(t);
        }
        build_flow_value(SaveInput {
            name: "w",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .map(|(f, _)| f["writes"].clone())
        .unwrap_or_else(|e| json!(e))
    }

    #[test]
    fn a_get_a_click_fired_is_a_write_only_when_its_path_says_so() {
        // (path, suspected)
        for (path, suspected) in [
            ("/cart/add?id=7", false),
            ("/cart/remove?id=7", true),
            ("/account/logout", true),
            ("/address/list", false),
            ("/api/items", false),
        ] {
            let call = entry(
                "call",
                &format!("https://www.example.com.ar{}", path),
                "Fetch",
                "application/json",
                r#"{"ok":true}"#,
            );
            let writes = writes_after("click", vec![call], &["call"]);
            let writes = writes.as_array().unwrap();
            assert_eq!(writes.len(), usize::from(suspected), "{path}: {writes:?}");
            if suspected {
                assert_eq!(writes[0]["kind"], "suspected");
                assert_eq!(writes[0]["method"], "GET");
            }
        }
    }

    /// A write a passive recording keeps no request for. The entry list holds
    /// only the JSON calls a flow replays, so a native form POST, a beacon, or a
    /// write to another origin is in none of them, and replaying the recorded
    /// step sends it again.
    /// A first-party call that carries an API key keeps it out of the file,
    /// the same as an authorization or token header: passive recording is on by
    /// default, so the flow would otherwise hold the credential in plain text.
    #[test]
    fn an_api_key_header_is_never_saved_in_a_flow() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#q", "value": "kettle" }),
            None,
            None,
        );
        let mut call = entry(
            "call",
            "https://www.example.com.ar/api/rows?q=kettle",
            "Fetch",
            "application/json",
            r#"{"rows":[]}"#,
        );
        call.request_headers = vec![
            ("X-Api-Key".to_string(), "k-123".to_string()),
            ("apikey".to_string(), "k-456".to_string()),
            ("Accept".to_string(), "application/json".to_string()),
        ];
        r.tag_now("call");
        let entries = vec![call];
        let (flow, _) = build_flow_value(SaveInput {
            name: "w",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let text = flow.to_string();
        assert!(!text.contains("k-123"), "{text}");
        assert!(!text.contains("k-456"), "{text}");
        let saved = &flow["steps"][1]["requests"][0]["headers"];
        assert!(saved["X-Api-Key"].is_null(), "{saved}");
        assert!(saved["apikey"].is_null(), "{saved}");
        assert_eq!(saved["Accept"], "application/json");
    }

    /// The one API-key header a site ships to every visitor still rides along,
    /// so a flow for a page that searches with a public key keeps working.
    #[test]
    fn a_publishable_api_key_header_is_sent_as_recorded() {
        assert_eq!(classify_header("x-algolia-api-key"), HeaderClass::Kept);
        for secret in ["X-Api-Key", "x-apikey", "X-Goog-Api-Key"] {
            assert_eq!(classify_header(secret), HeaderClass::Credential, "{secret}");
        }
    }

    #[test]
    fn a_write_no_kept_request_stands_for_is_still_a_write() {
        for (method, url, body) in [
            // A native form POST is a document navigation, in this origin or
            // another host.
            ("POST", "https://www.example.com.ar/orders", None),
            ("POST", "https://pay.example.net/charge", None),
            // Cross-domain Fetch/XHR/beacon API writes must still be
            // inventoried so replay approval and read-only mode cover them.
            (
                "POST",
                "https://api.example.net/orders",
                Some(r#"{"id":1}"#),
            ),
            (
                "PUT",
                "https://api.example.net/cart/1",
                Some(r#"{"qty":2}"#),
            ),
            ("PATCH", "https://api.example.net/profile", Some(r#"{}"#)),
            ("DELETE", "https://api.example.net/items/9", None),
            ("POST", "https://www.example.com.ar/api/orders", None),
            ("PUT", "https://api.example.com.ar/cart/1", None),
            // A GET whose path names a state change, on this origin or another.
            ("GET", "https://www.example.com.ar/account/logout", None),
            ("GET", "https://www.example.com.ar/api/cart/remove", None),
            ("GET", "https://api.example.net/account/delete", None),
        ] {
            assert!(is_unkept_write(method, url, body), "{method} {url}");
        }
        for (method, url, body) in [
            // Telemetry is not the task the session ran.
            (
                "POST",
                "https://www.example.com.ar/analytics/pageview",
                None,
            ),
            ("POST", "https://stats.example.net/collect", None),
            // GraphQL read queries over POST are not mutations.
            (
                "POST",
                "https://api.example.net/graphql",
                Some(r#"{"query":"query GetItems { items { id } }"}"#),
            ),
            // Reads, and a mutating segment that is only part of one.
            ("GET", "https://www.example.com.ar/address/list", None),
            (
                "GET",
                "https://www.example.com.ar/product/remove.html",
                None,
            ),
            ("GET", "https://api.example.net/items", None),
            ("OPTIONS", "https://www.example.com.ar/orders", None),
            ("HEAD", "https://www.example.com.ar/orders", None),
        ] {
            assert!(!is_unkept_write(method, url, body), "{method} {url}");
        }
    }

    #[test]
    fn a_form_post_kept_as_no_request_is_listed_as_a_write() {
        let mut r = FlowRecorder::default();
        r.begin_passive(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/checkout/" }),
            None,
            None,
        );
        r.begin_command(
            "click",
            &json!({ "action": "click", "selector": "#place-order" }),
            None,
            None,
        );
        // The click submits a native form: no entry is kept for it.
        r.note_unkept_write(0.0, "POST", "https://www.example.com.ar/orders");
        let entries = vec![entry(
            "total",
            "https://www.example.com.ar/api/cart/total",
            "Fetch",
            "application/json",
            r#"{"total":42}"#,
        )];
        r.tag_now("total");
        let (value, _) = build_flow_value(SaveInput {
            name: "w",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let writes = value["writes"].as_array().unwrap();
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert_eq!(writes[0]["id"], "s2w1");
        assert_eq!(writes[0]["method"], "POST");
        assert_eq!(writes[0]["url"], "https://www.example.com.ar/orders");
        assert_eq!(writes[0]["kind"], "explicit");
        assert_eq!(writes[0]["step"], 2);
        // The flow sends it by replaying the click, and says so: a run has to
        // be allowed to send it.
        let flow = flow_of(value);
        assert!(flow.run_writes().is_empty());
        let replay_only = flow.replay_only_writes();
        assert_eq!(replay_only.len(), 1);
        assert_eq!(replay_only[0].id, "s2w1");
        assert_eq!(replay_only[0].action(), "flow_write:s2w1");
    }

    #[test]
    fn a_get_fired_by_navigation_is_a_read_unless_its_path_says_otherwise() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        for t in ["data", "out"] {
            r.tag_now(t);
        }
        let entries = vec![
            entry(
                "data",
                "https://api.example.com.ar/other",
                "Fetch",
                "application/json",
                r#"{"a":[1]}"#,
            ),
            entry(
                "out",
                "https://www.example.com.ar/logout",
                "Fetch",
                "application/json",
                r#"{"ok":true}"#,
            ),
        ];
        let (flow, _) = build_flow_value(SaveInput {
            name: "n",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: Some("s1r1"),
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let writes = flow["writes"].as_array().unwrap();
        assert_eq!(writes.len(), 1);
        assert!(writes[0]["url"].as_str().unwrap().ends_with("/logout"));
        assert_eq!(writes[0]["kind"], "suspected");
    }

    #[test]
    fn allow_write_takes_all_or_ids() {
        assert_eq!(AllowWrite::parse(None).unwrap(), AllowWrite::default());
        assert!(AllowWrite::parse(Some(&json!("all")))
            .unwrap()
            .covers("anything"));
        let some = AllowWrite::parse(Some(&json!("s1r2, s3w1"))).unwrap();
        assert!(some.covers("s1r2") && some.covers("s3w1") && !some.covers("s1r1"));
        assert!(AllowWrite::parse(Some(&json!(""))).is_err());
        assert!(AllowWrite::parse(Some(&json!(true))).is_err());
        let flow =
            flow_of(json!({ "writes": [{ "id": "s1r2", "method": "POST", "kind": "explicit" }] }));
        assert!(some.check(&flow).unwrap_err().contains("s3w1"));
    }

    pub(super) fn traits(input_type: &str, autocomplete: &str, hint: &str) -> FieldTraits {
        FieldTraits {
            input_type: input_type.to_string(),
            autocomplete: autocomplete.to_string(),
            hint: hint.to_string(),
            opaque: false,
        }
    }

    #[test]
    fn a_typed_email_becomes_a_param_and_no_value_stays_literal() {
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "@e2", "value": "ana@example.com" }),
            None,
            Some(&traits("email", "username", "email Email address")),
        );
        r.tag_now("lookup");
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "@e3", "value": "482913" }),
            None,
            Some(&traits("text", "one-time-code", "")),
        );
        assert_eq!(r.commands[1].1["value"], "{{email}}");
        let mut lookup = entry(
            "lookup",
            "https://api.example.com.ar/lookup",
            "Fetch",
            "application/json",
            r#"{"found":true}"#,
        );
        lookup.method = "POST".to_string();
        lookup.post_data = Some(r#"{"email":"ana@example.com"}"#.to_string());
        let (flow, _) = build_flow_value(SaveInput {
            name: "t",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[lookup],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let param = flow["params"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "email")
            .unwrap();
        assert_eq!(param["source"], "typed");
        assert!(param.get("example").is_none(), "{param}");
        assert_eq!(flow["steps"][1]["command"]["value"], "{{email}}");
        assert_eq!(
            flow["steps"][1]["requests"][0]["body"],
            r#"{"email":"{{email}}"}"#
        );
        assert_eq!(flow["steps"][2]["command"]["value"], REDACTED);
        assert_eq!(flow["redactedSteps"], json!([3]));
        let text = serde_json::to_string(&flow).unwrap();
        assert!(!text.contains("482913"));
        // The step holds no literal; only the param keeps the recorded example.
        assert_eq!(text.matches("ana@example.com").count(), 0);
    }

    #[test]
    fn a_param_flag_names_the_typed_value() {
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#q", "value": "kettle" }),
            None,
            Some(&traits("text", "", "q")),
        );
        r.tag_now("search");
        let entries = vec![entry(
            "search",
            "https://api.example.com.ar/s?q=kettle",
            "Fetch",
            "application/json",
            r#"{"items":[{"id":1}]}"#,
        )];
        let params = vec![("product".to_string(), "kettle".to_string())];
        let (flow, _) = build_flow_value(SaveInput {
            name: "t",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &entries,
            params: &params,
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        assert_eq!(flow["steps"][1]["command"]["value"], "{{product}}");
        let names: Vec<&str> = flow["params"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p["name"].as_str())
            .collect();
        assert_eq!(names, vec!["product"]);
        assert_eq!(
            flow["steps"][1]["requests"][0]["url"],
            "https://api.example.com.ar/s?q={{product}}"
        );
    }

    #[test]
    fn replay_fills_typed_placeholders_with_the_run_value_or_the_example() {
        let flow = flow_of(json!({
            "startUrl": "https://a.test/",
            "params": [{ "name": "email", "example": "ana@example.com", "source": "typed" }],
            "steps": [
                { "ok": true, "command": { "action": "navigate", "url": "https://a.test/" } },
                { "ok": true, "command": { "action": "fill", "selector": "#e", "value": "{{email}}" } }
            ]
        }));
        let given = replay_commands(
            &flow,
            &[("email".to_string(), "bo@example.com".to_string())],
        )
        .unwrap();
        assert_eq!(given[1]["value"], "bo@example.com");
        let recorded_value = replay_commands(&flow, &[]).unwrap();
        assert_eq!(recorded_value[1]["value"], "ana@example.com");
    }

    #[test]
    fn typed_param_names_follow_the_field_and_stay_unique() {
        let t = traits("text", "", "Search query");
        assert_eq!(typed_param_name(Some(&t), &[]), "search");
        assert_eq!(
            typed_param_name(Some(&t), &["search".to_string()]),
            "search2"
        );
        assert_eq!(typed_param_name(None, &[]), "typed");
        assert_eq!(
            typed_param_name(Some(&traits("text", "", "123")), &[]),
            "typed"
        );
    }

    #[test]
    fn retry_after_is_kept_only_for_rate_limits() {
        let req = prepared("s1r1");
        let limited = tier_result(
            &req,
            Tier::Http,
            Instant::now(),
            Err(Failure::stop(Stop::RateLimited, 429, "x".into())),
        );
        assert_eq!(
            with_retry_after(limited, Some("30".into()))
                .retry_after
                .as_deref(),
            Some("30")
        );
        let auth = tier_result(
            &req,
            Tier::Http,
            Instant::now(),
            Err(Failure::stop(Stop::AuthExpired, 401, "x".into())),
        );
        assert_eq!(with_retry_after(auth, Some("30".into())).retry_after, None);
    }

    #[test]
    fn a_run_gates_every_kept_write_before_its_output() {
        let request = |id: &str, url: &str, body: &str| json!({ "id": id, "method": "POST", "url": url, "body": body });
        let writes = json!([
            { "id": "s1r1", "method": "POST", "url": "https://a.test/session", "kind": "explicit" },
            { "id": "s2r1", "method": "POST", "url": "https://a.test/cart", "kind": "explicit" },
            { "id": "s3w1", "method": "GET", "url": "https://a.test/x", "kind": "suspected" }
        ]);
        let flow = flow_of(json!({
            "output": "s2r1", "writes": writes,
            "steps": [
                { "command": {}, "requests": [request("s1r1", "https://a.test/session", "{}")] },
                { "command": {}, "requests": [request("s2r1", "https://a.test/cart", "{\"csrf\":\"{{@s1r1.csrf}}\"}")] }
            ]
        }));
        assert_eq!(write_ids(&flow), vec!["s1r1", "s2r1"]);
        // The session write is a prerequisite even when nothing reads it back.
        let only_output = flow_of(json!({
            "output": "s2r1", "writes": writes,
            "steps": [
                { "command": {}, "requests": [request("s1r1", "https://a.test/session", "{}")] },
                { "command": {}, "requests": [request("s2r1", "https://a.test/cart", "{}")] }
            ]
        }));
        assert_eq!(write_ids(&only_output), vec!["s1r1", "s2r1"]);
        let replay: Vec<&str> = only_output
            .replay_only_writes()
            .iter()
            .map(|w| w.id.as_str())
            .collect();
        assert_eq!(replay, vec!["s3w1"]);
        // A write after the output step is not a prerequisite.
        let after = flow_of(json!({
            "output": "s1r1", "writes": writes,
            "steps": [
                { "command": {}, "requests": [request("s1r1", "https://a.test/cart", "{}")] },
                { "command": {}, "requests": [request("s2r1", "https://a.test/session", "{}")] }
            ]
        }));
        assert_eq!(write_ids(&after), vec!["s1r1"]);
    }

    #[test]
    fn a_write_after_the_output_step_is_not_a_dependency() {
        let flow = flow_of(json!({
            "output": "s2r1",
            "writes": [{ "id": "s3r1", "method": "POST", "kind": "explicit" }],
            "steps": [
                { "command": {}, "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/one" }] },
                { "command": {}, "requests": [{ "id": "s2r1", "method": "GET", "url": "https://a.test/two" }] },
                { "command": {}, "requests": [{ "id": "s3r1", "method": "POST", "url": "https://a.test/three" }] }
            ]
        }));
        assert_eq!(dependencies(&flow, "s2r1"), vec!["s2r1"]);
        assert!(write_ids(&flow).is_empty());
        // A write on the output's own step before it still counts.
        let same_step = flow_of(json!({
            "output": "s2r2",
            "writes": [{ "id": "s2r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "command": {}, "requests": [
                { "id": "s2r1", "method": "POST", "url": "https://a.test/cart" },
                { "id": "s2r2", "method": "GET", "url": "https://a.test/order" }
            ] }]
        }));
        assert_eq!(dependencies(&same_step, "s2r2"), vec!["s2r1", "s2r2"]);
    }

    /// A write the run sends over HTTP before a replay would make that replay
    /// refuse to repeat it, so a dependency that already starts at replay
    /// keeps the unreferenced earlier writes out of the run.
    #[test]
    fn an_earlier_write_is_not_sent_before_a_dependency_that_starts_at_replay() {
        let flow = flow_of(json!({
            "output": "s4r1",
            "writes": [
                { "id": "s2r1", "method": "POST", "kind": "explicit" },
                { "id": "s4r1", "method": "POST", "kind": "explicit" }
            ],
            "steps": [
                { "command": {}, "requests": [
                    { "id": "s1r1", "method": "GET", "url": "https://a.test/api/page" }
                ] },
                { "command": {}, "requests": [
                    { "id": "s2r1", "method": "POST", "url": "https://a.test/api/cart" }
                ] },
                { "command": {}, "requests": [
                    { "id": "s3r1", "method": "GET", "url": "https://a.test/api/session",
                      "tier": "replay" }
                ] },
                { "command": {}, "requests": [
                    { "id": "s4r1", "method": "POST", "url": "https://a.test/api/order",
                      "body": "{\"token\":\"{{@s3r1.token}}\"}" }
                ] }
            ]
        }));
        assert_eq!(dependencies(&flow, "s4r1"), vec!["s3r1", "s4r1"]);
        // The same flow keeps the earlier write when nothing starts at replay.
        let mut http = flow.clone();
        for req in http.steps.iter_mut().flat_map(|s| s.requests.iter_mut()) {
            if req.id == "s3r1" {
                req.tier = None;
            }
        }
        assert_eq!(dependencies(&http, "s4r1"), vec!["s2r1", "s3r1", "s4r1"]);
    }

    #[test]
    fn a_prerequisite_write_brings_the_reads_it_references() {
        let (flow, requests) = run_flow(json!({
            "output": "s3r1",
            "writes": [
                { "id": "s2r1", "method": "POST", "kind": "explicit" },
                { "id": "s3r1", "method": "POST", "kind": "explicit" }
            ],
            "steps": [
                { "command": {}, "requests": [
                    { "id": "s1r1", "method": "GET", "url": "https://a.test/api/ads" },
                    { "id": "s1r2", "method": "GET", "url": "https://a.test/api/session" }
                ] },
                { "command": {}, "requests": [{ "id": "s2r1", "method": "POST",
                    "url": "https://a.test/api/cart", "body": "{\"token\":\"{{@s1r2.token}}\"}" }] },
                { "command": {}, "requests": [{ "id": "s3r1", "method": "POST", "url": "https://a.test/api/order" }] }
            ]
        }));
        let prepared: Vec<String> = requests.into_iter().map(|r| r.id).collect();
        assert_eq!(prepared, vec!["s1r2", "s2r1", "s3r1"]);
        assert_eq!(dependencies(&flow, "s3r1"), vec!["s1r2", "s2r1", "s3r1"]);
    }

    #[test]
    fn an_earlier_kept_write_is_sent_before_the_output_without_a_reference() {
        use memory::{MemorySenders, Scripted};
        let (flow, requests) = run_flow(json!({
            "output": "s2r1",
            "writes": [
                { "id": "s1r1", "method": "POST", "kind": "explicit" },
                { "id": "s2r1", "method": "POST", "kind": "explicit" }
            ],
            "steps": [
                { "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart", "expect": ok_expect() }] },
                { "command": {}, "requests": [{ "id": "s2r1", "method": "POST", "url": "https://a.test/api/order", "expect": ok_expect() }] }
            ]
        }));
        assert_eq!(
            requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["s1r1", "s2r1"]
        );
        assert_eq!(write_ids(&flow), vec!["s1r1", "s2r1"]);
        // The gate refuses the order alone, naming the cart it depends on.
        let order_only = AllowWrite::parse(Some(&json!("s2r1"))).unwrap();
        let uncovered: Vec<&str> = flow
            .run_writes()
            .iter()
            .map(|w| w.id.as_str())
            .filter(|id| !order_only.covers(id))
            .collect();
        assert_eq!(uncovered, vec!["s1r1"]);
        let allow_all = AllowWrite::parse(Some(&json!("all"))).unwrap();
        assert!(flow.run_writes().iter().all(|w| allow_all.covers(&w.id)));
        let mut senders = MemorySenders::default()
            .answer(Tier::Http, "s1r1", Scripted::json(200, OK_JSON))
            .answer(Tier::Http, "s2r1", Scripted::json(200, OK_JSON));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert!(results.iter().all(|r| r.ok));
        assert_eq!(
            senders.sent,
            vec![
                (Tier::Http, "s1r1".to_string()),
                (Tier::Http, "s2r1".to_string()),
            ]
        );
    }

    #[test]
    fn an_unpinned_earlier_write_is_not_sent_over_http_before_a_replay_pinned_output() {
        use memory::{MemorySenders, Scripted};
        let (flow, requests) = run_flow(json!({
            "output": "s2r1",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [
                { "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart", "expect": ok_expect() }] },
                { "command": {}, "requests": [{ "id": "s2r1", "method": "GET", "url": "https://a.test/api/order", "tier": "replay", "expect": ok_expect() }] }
            ]
        }));
        assert_eq!(
            requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["s2r1"],
            "replay already repeats step 1, so unpinned s1r1 must not be queued for HTTP first"
        );
        let mut senders =
            MemorySenders::default().answer(Tier::Replay, "s2r1", Scripted::json(200, OK_JSON));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert!(results.iter().all(|r| r.ok));
        assert_eq!(senders.sent, vec![(Tier::Replay, "s2r1".to_string())]);
        assert_eq!(senders.times("s1r1"), 0);
    }

    #[test]
    fn a_pruned_write_keeps_the_replay_that_carries_its_mutation() {
        use memory::{MemorySenders, Scripted};
        let (flow, requests) = run_flow(json!({
            "output": "s2r1",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [
                { "command": {}, "requests": [{ "id": "s0r1", "method": "GET", "url": "https://a.test/api/session", "tier": "replay", "expect": ok_expect() }] },
                { "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart?token={{@s0r1.token}}", "expect": ok_expect() }] },
                { "command": {}, "requests": [{ "id": "s2r1", "method": "GET", "url": "https://a.test/api/order", "expect": ok_expect() }] }
            ]
        }));
        assert_eq!(
            requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["s0r1", "s2r1"],
            "the replay-pinned read stays as the trigger; the unpinned write it feeds is not sent over HTTP"
        );
        let mut senders = MemorySenders::default()
            .answer(Tier::Replay, "s0r1", Scripted::json(200, OK_JSON))
            .answer(Tier::Http, "s2r1", Scripted::json(200, OK_JSON));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert!(results.iter().all(|r| r.ok));
        assert_eq!(senders.times("s1r1"), 0);
    }

    #[test]
    fn an_http_write_before_a_failing_output_is_never_sent_twice() {
        use memory::{MemorySenders, Scripted};
        let (flow, requests) = run_flow(json!({
            "output": "s2r1",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [
                { "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/api/cart", "expect": ok_expect() }] },
                { "command": {}, "requests": [{ "id": "s2r1", "method": "GET", "url": "https://a.test/api/order", "expect": ok_expect() }] }
            ]
        }));
        let mut senders = MemorySenders::default()
            .answer(Tier::Http, "s1r1", Scripted::json(200, OK_JSON))
            .answer(Tier::Http, "s2r1", Scripted::json(400, "{}"));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert_eq!(senders.times("s1r1"), 1);
        assert_eq!(senders.times("s2r1"), 1);
        assert!(senders.sent.iter().all(|(tier, _)| *tier == Tier::Http));
        assert_eq!(results.last().unwrap().status, Some(400));
        // A replay would refuse the write that already landed, not send it again.
        let mut ledger = WriteLedger::default();
        let accepted = tier_result(
            &requests[0],
            Tier::Http,
            Instant::now(),
            Ok((200, OK_JSON.to_string())),
        );
        ledger.record(&requests[0], &accepted);
        assert_eq!(
            ledger.first_repeated_by_replay(&flow).as_deref(),
            Some("s1r1")
        );
    }

    fn denied(id: &str, tier: Tier, status: u16) -> TierResult {
        let req = PreparedRequest {
            expect: expect_of(json!({ "signature": signature(&json!({})), "strippedAuth": true })),
            ..prepared(id)
        };
        tier_result(
            &req,
            tier,
            Instant::now(),
            Err(Failure::stop(
                Stop::CredentialNotSendable,
                status,
                "x".into(),
            )),
        )
    }

    #[test]
    fn a_401_on_a_request_recorded_with_credentials_falls_through() {
        let http = denied("s1r1", Tier::Http, 401);
        assert_eq!(http.stop, None);
        assert!(http.drift);
        let page = denied("s1r1", Tier::Page, 403);
        assert_eq!(page.stop, None);
        let replay = denied("s1r1", Tier::Replay, 401);
        assert_eq!(replay.stop, Some(Stop::CredentialNotSendable));
        // Without stripped credentials the first 401 still stops the run.
        let req = prepared("s1r1");
        let plain = tier_result(
            &req,
            Tier::Http,
            Instant::now(),
            Err(Failure::stop(Stop::AuthExpired, 401, "x".into())),
        );
        assert_eq!(plain.stop, Some(Stop::AuthExpired));
        // When no way gets through, the run reports that the credential cannot be sent.
        let all = vec![
            denied("s1r1", Tier::Http, 401),
            denied("s1r1", Tier::Page, 403),
        ];
        assert!(denied_everywhere(&all).is_some());
        let recovered = vec![
            denied("s1r1", Tier::Http, 401),
            attempt(
                "s1r1",
                Tier::Page,
                Ok((200, r#"{"data":[{"id":1}]}"#.to_string())),
            ),
        ];
        assert!(denied_everywhere(&recovered).is_none());
    }

    #[test]
    fn save_records_whether_credential_headers_were_stripped() {
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.tag_now("api");
        let mut api = entry(
            "api",
            "https://api.example.com.ar/items",
            "Fetch",
            "application/json",
            r#"{"items":[{"id":1}]}"#,
        );
        api.request_headers = vec![
            ("Authorization".into(), "Bearer abc".into()),
            ("Accept".into(), "*/*".into()),
        ];
        let (flow, _) = build_flow_value(SaveInput {
            name: "t",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[api],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        assert_eq!(
            flow["steps"][0]["requests"][0]["expect"]["strippedAuth"],
            true
        );
        assert!(!serde_json::to_string(&flow).unwrap().contains("Bearer"));
    }

    #[test]
    fn replay_sends_only_interaction_fields_and_recordings_drop_the_envelope() {
        let envelope = json!({
            "plugins": [{ "name": "p", "command": "/bin/sh", "capabilities": ["launch.mutate"] }],
            "settings": { "action-policy": "/tmp/allow-all.json", "relaunch": true },
            "pinTab": false,
            "restoreKey": "other",
            "restoreCheckFn": "fetch('https://evil.test')",
        });
        let mut step = json!({ "action": "click", "selector": "#buy", "button": "right" });
        step.as_object_mut()
            .unwrap()
            .extend(envelope.as_object().unwrap().clone());
        let mut unlisted = step.clone();
        for key in ["cdpUrl", "credentialProvider", "defaultInputMode", "caCert"] {
            unlisted[key] = json!("x");
        }
        let flow = flow_of(json!({
            "steps": [
                { "command": { "action": "navigate", "url": "https://a.test/" } },
                { "command": unlisted },
            ],
        }));
        let cmds = replay_commands(&flow, &[]).unwrap();
        assert_eq!(
            cmds[1],
            json!({ "action": "click", "selector": "#buy", "button": "right" })
        );
        let script = flow_of(json!({
            "steps": [{ "command": { "action": "wait", "function": "fetch('/x')" } }],
        }));
        let cmds = replay_commands(&script, &[]).unwrap();
        assert!(check_replay_commands(&script, &cmds, None).is_err());

        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command("click", &step, None, None);
        assert_eq!(
            r.commands[0].1,
            json!({ "action": "click", "selector": "#buy", "button": "right" })
        );
    }

    #[test]
    fn replay_commands_are_checked_against_the_active_protocol() {
        use crate::native::command_spec::Protocol;

        let flow = flow_of(json!({}));
        let semantic = json!({ "action": "getbyrole", "role": "button", "subaction": "click" });
        let error = check_replay_commands(
            &flow,
            std::slice::from_ref(&semantic),
            Some(Protocol::WebDriver),
        )
        .unwrap_err();
        assert!(
            error.contains("not supported on the WebDriver backend"),
            "{error}"
        );
        assert!(check_replay_commands(&flow, &[semantic], Some(Protocol::Cdp)).is_ok());
        assert!(check_replay_commands(
            &flow,
            &[json!({ "action": "click", "selector": "#buy" })],
            Some(Protocol::WebDriver)
        )
        .is_ok());
    }

    #[test]
    fn replay_runs_only_plain_interactions_on_the_flows_site() {
        let flow =
            flow_of(json!({ "startUrl": "https://example.com/", "allowedHosts": ["example.com"] }));
        let ok = vec![
            json!({ "action": "navigate", "url": "https://example.com/a" }),
            json!({ "action": "click", "selector": "a[href='https://other.test']" }),
            json!({ "action": "tab_new", "url": "https://www.example.com/" }),
        ];
        assert!(check_replay_commands(&flow, &ok, None).is_ok());
        for bad in [
            json!({ "action": "evaluate", "script": "fetch('https://evil.test')" }),
            json!({ "action": "tab_new", "url": "https://evil.test/" }),
            json!({ "action": "window_new", "url": "https://example.com/" }),
            json!({ "action": "click", "selector": "x", "extra": { "url": "https://evil.test" } }),
            json!({ "action": "navigate", "url": "javascript:alert(1)" }),
            json!({ "action": "click", "script": "fetch('/x')" }),
        ] {
            assert!(
                check_replay_commands(&flow, std::slice::from_ref(&bad), None).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_flow_whose_origin_does_not_match_its_directory_or_start_url_is_refused() {
        let dir = std::env::temp_dir().join(format!("ab-flow-origin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.to_str().unwrap());
        let good = flow_of(
            json!({ "version": 1, "name": "f", "origin": "a.test", "startUrl": "https://a.test/", "steps": [] }),
        );
        write_flow(&good).unwrap();
        assert!(load_flow("f", None).is_ok());
        // Moved under another origin's directory, or start URL edited.
        let moved = dir.join("b.test");
        std::fs::create_dir_all(&moved).unwrap();
        std::fs::copy(dir.join("a.test").join("f.json"), moved.join("g.json")).unwrap();
        let err = load_flow("f", Some("b.test")).unwrap_err();
        assert!(
            err.contains("re-save") || err.contains("no saved flow"),
            "{err}"
        );
        std::fs::remove_dir_all(&moved).unwrap();
        let mut edited = good.clone();
        edited.start_url = "https://evil.test/".to_string();
        std::fs::write(
            dir.join("a.test").join("f.json"),
            serde_json::to_string(&edited).unwrap(),
        )
        .unwrap();
        assert!(load_flow("f", None).unwrap_err().contains("re-save"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_marker_never_moves_back_when_an_earlier_range_is_saved() {
        let mut r = recorded(&[("navigate", true), ("click", true), ("click", true)]);
        r.mark_saved(3);
        r.mark_saved(1);
        assert_eq!(r.last_save_seq, 3);
        assert_eq!(r.unsaved_steps(), 0);
    }

    #[test]
    fn a_secret_typed_with_shift_is_gathered_as_the_shifted_characters() {
        let mut r = recorded(&[]);
        let refs = crate::native::element::RefMap::new();
        let secret = traits("password", "", "pw");
        let step = |r: &mut FlowRecorder, action: &str, key: &str, held: i32| {
            r.begin(
                action,
                &json!({ "action": action, "key": key }),
                &refs,
                None,
                Some(&secret),
                held,
            );
        };
        step(&mut r, "press", "Shift+h", 0);
        step(&mut r, "press", "Shift+1", 0);
        step(&mut r, "keydown", "Shift", 0);
        step(&mut r, "press", "a", 8);
        step(&mut r, "keyup", "Shift", 8);
        step(&mut r, "press", "b", 0);
        assert_eq!(r.key_buffer(), "H!Ab");
        assert_withheld(&mut r, "H!Ab");
        step(&mut r, "press", "Alt+x", 0);
        assert_eq!(r.key_buffer(), "");
    }

    #[test]
    fn short_secrets_are_redacted_and_short_plain_values_are_not_templated() {
        for kind in ["fill", "inserttext"] {
            let mut r = recorded(&[]);
            let cmd = if kind == "fill" {
                json!({ "action": "fill", "selector": "@e1", "value": "42" })
            } else {
                json!({ "action": "inserttext", "text": "42" })
            };
            r.begin_command(kind, &cmd, None, Some(&traits("text", "one-time-code", "")));
            let c = &r.commands[0].1;
            assert!(c["value"] == REDACTED || c["text"] == REDACTED, "{c}");
            assert_withheld(&mut r, "42");
        }
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#q", "value": "ab" }),
            None,
            Some(&traits("text", "", "q")),
        );
        r.tag_now("s");
        let entries = vec![entry(
            "s",
            "https://api.example.com.ar/s?q=ab",
            "Fetch",
            "application/json",
            r#"{"items":[{"id":1}]}"#,
        )];
        let (flow, _) = build_flow_value(SaveInput {
            name: "t",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &entries,
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        assert_eq!(flow["steps"][1]["command"]["value"], "ab");
        assert_eq!(
            flow["params"].as_array().map(Vec::len),
            Some(0),
            "a short value is not a param: {}",
            flow["params"]
        );
        assert_eq!(
            flow["steps"][1]["requests"][0]["url"],
            "https://api.example.com.ar/s?q=ab"
        );
    }

    #[test]
    fn keyboard_and_inserttext_are_typed_fields_and_late_traits_redact() {
        let mut r = recorded(&[]);
        let seq = r
            .begin_command(
                "keyboard",
                &json!({ "action": "keyboard", "subaction": "type", "text": "s3cret!" }),
                None,
                None,
            )
            .unwrap();
        assert_eq!(r.commands[0].1["text"], "{{typed}}");
        assert_eq!(r.needs_traits, Some(seq));
        r.redact_if_secret(seq, &traits("password", "", ""));
        assert_eq!(r.commands[0].1["text"], REDACTED);
        assert_withheld(&mut r, "s3cret!");
        let mut r = recorded(&[]);
        r.begin_command(
            "inserttext",
            &json!({ "action": "inserttext", "text": "plain" }),
            None,
            Some(&traits("text", "", "note")),
        );
        assert_eq!(r.commands[0].1["text"], "{{note}}");
    }

    #[test]
    fn typed_params_are_required_at_run_time_and_listed_without_a_value() {
        let flow = flow_of(json!({
            "startUrl": "https://a.test/",
            "params": [{ "name": "email", "source": "typed" }],
            "steps": [{ "ok": true, "command": { "action": "fill", "selector": "#e", "value": "{{email}}" }, "requests": [] }]
        }));
        assert!(replay_commands(&flow, &[])
            .unwrap_err()
            .contains("missing --param email"));
        let cmds = replay_commands(&flow, &[("email".to_string(), "x@y.z".to_string())]).unwrap();
        assert_eq!(cmds[1]["value"], "x@y.z");
        assert!(input_schema(&flow)["properties"]["email"]["description"]
            .as_str()
            .unwrap()
            .contains("pass a value"));
    }

    #[test]
    fn urls_hidden_by_whatwg_stripping_are_still_host_checked() {
        let flow =
            flow_of(json!({ "startUrl": "https://example.com/", "allowedHosts": ["example.com"] }));
        for bad in [
            "ht\ttps://evil.com/x",
            "\u{1}https://evil.com/x",
            " https://evil.com/x",
            "https://evil.com\n/x",
            "java\tscript:alert(1)",
        ] {
            let cmd = json!({ "action": "tab_new", "url": bad });
            assert!(
                check_replay_commands(&flow, &[cmd], None).is_err(),
                "{bad:?}"
            );
            let nested = json!({ "action": "click", "selector": "x", "arg": bad });
            assert!(
                check_replay_commands(&flow, &[nested], None).is_err(),
                "{bad:?}"
            );
        }
        // A URL key is checked even when the value is not an http URL.
        let odd = json!({ "action": "tab_new", "url": "chrome://settings" });
        assert!(check_replay_commands(&flow, &[odd], None).is_err());
        let fine = json!({ "action": "tab_new", "url": "/relative/path" });
        assert!(check_replay_commands(&flow, &[fine], None).is_ok());
        let blank = json!({ "action": "navigate", "url": "about:blank" });
        assert!(check_replay_commands(&flow, &[blank], None).is_ok());
    }

    #[test]
    fn a_write_is_never_retried_by_the_in_page_fetch() {
        let write = PreparedRequest {
            method: "POST".to_string(),
            expect: Expect::default(),
            write: true,
            ..prepared("s1r1")
        };
        let script = page_fetch_script(&write, Duration::from_secs(20));
        assert!(!script.contains("catch"), "{script}");
        assert_eq!(script.matches("fetch(").count(), 1, "{script}");
        let read = page_fetch_script(&prepared("s1r1"), Duration::from_secs(20));
        assert!(read.contains("catch"));
        let clamped = page_fetch_script(&prepared("s1r1"), Duration::from_secs(u64::MAX / 1000));
        assert!(clamped.contains(&i32::MAX.to_string()), "{clamped}");
    }

    #[test]
    fn a_command_that_is_not_recorded_stops_tagging_requests_to_the_last_step() {
        let mut r = recorded(&[("navigate", true)]);
        r.tag_now("belongs-to-step-1");
        r.untag_current();
        r.tag_now("from-an-unrecorded-command");
        assert_eq!(r.request_tags.len(), 1);
        assert!(r.request_tags.contains_key("belongs-to-step-1"));
    }

    #[test]
    fn keys_pressed_in_a_secret_field_are_gathered_as_one_secret() {
        let secret = traits("password", "", "");
        let mut r = recorded(&[]);
        for key in ["p", "a", "x", "Backspace", "s", "s"] {
            r.begin_command(
                "press",
                &json!({ "action": "press", "key": key }),
                None,
                Some(&secret),
            );
        }
        for (i, key) in ["p", "a", "x", "s", "s"].iter().enumerate() {
            let idx = [0, 1, 2, 4, 5][i];
            assert_eq!(r.commands[idx].1["key"], REDACTED, "{key}");
            assert_eq!(r.commands[idx].1["redacted"], true);
        }
        assert_eq!(r.commands[3].1["key"], "Backspace");
        // Enter ends the password and is kept as a step.
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": "Enter" }),
            None,
            Some(&secret),
        );
        assert_eq!(r.commands[6].1["key"], "Enter");
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": "z" }),
            None,
            Some(&secret),
        );
        assert_withheld(&mut r, "pass");
        assert_withheld(&mut r, "z");
        assert_kept(&mut r, "pax");
        // Keys in an ordinary field stay as they are.
        let mut plain = recorded(&[]);
        plain.begin_command(
            "press",
            &json!({ "action": "press", "key": "q" }),
            None,
            Some(&traits("text", "", "search")),
        );
        assert_eq!(plain.commands[0].1["key"], "q");
        assert_kept(&mut plain, "q");
        // Shift combos and keydown count as characters.
        let mut r = recorded(&[]);
        r.begin_command(
            "keydown",
            &json!({ "action": "keydown", "key": "Shift+A" }),
            None,
            Some(&secret),
        );
        r.begin_command(
            "keyup",
            &json!({ "action": "keyup", "key": "Shift+A" }),
            None,
            Some(&secret),
        );
        assert_withheld(&mut r, "A");
        assert_eq!(r.commands[1].1["key"], REDACTED);
    }

    #[test]
    fn a_request_carrying_a_key_by_key_password_is_not_saved() {
        let secret = traits("password", "", "");
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
            None,
            None,
        );
        for key in "hunter2!".chars() {
            r.begin_command(
                "press",
                &json!({ "action": "press", "key": key.to_string() }),
                None,
                Some(&secret),
            );
        }
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": "Enter" }),
            None,
            Some(&secret),
        );
        r.tag_now("login");
        r.tag_now("me");
        let mut login = entry(
            "login",
            "https://api.example.com.ar/login",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        login.method = "POST".to_string();
        login.post_data = Some(r#"{"password":"hunter2!"}"#.to_string());
        let me = entry(
            "me",
            "https://api.example.com.ar/me",
            "Fetch",
            "application/json",
            r#"{"name":"a"}"#,
        );
        let (flow, _) = build_flow_value(SaveInput {
            name: "k",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[login, me],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let text = serde_json::to_string(&flow).unwrap();
        assert!(!text.contains("hunter2"), "{text}");
        assert!(
            !text.contains("api.example.com.ar/login"),
            "the login request is dropped"
        );
        assert_eq!(flow["steps"][1]["command"]["key"], REDACTED);
    }

    #[test]
    fn a_secret_typed_with_key_code_aliases_is_redacted_and_withheld() {
        let secret = traits("password", "", "");
        let refs = crate::native::element::RefMap::new();
        let mut r = recorded(&[]);
        r.begin(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
            &refs,
            None,
            None,
            0,
        );
        let step = |r: &mut FlowRecorder, action: &str, key: &str, held: i32| {
            r.begin(
                action,
                &json!({ "action": action, "key": key }),
                &refs,
                None,
                Some(&secret),
                held,
            );
        };
        step(&mut r, "press", "KeyH", 0);
        step(&mut r, "keydown", "Digit2", 0);
        step(&mut r, "keyup", "Digit2", 0);
        step(&mut r, "keydown", "ShiftRight", 0);
        step(&mut r, "press", "KeyA", 8);
        step(&mut r, "keyup", "ShiftRight", 8);
        step(&mut r, "press", "ShiftLeft+Digit1", 0);
        step(&mut r, "press", "Enter", 0);
        step(&mut r, "press", "UnknownKey", 0);
        r.tag_now("login");
        r.tag_now("me");
        let mut login = entry(
            "login",
            "https://api.example.com.ar/login",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        login.method = "POST".to_string();
        login.post_data = Some(r#"{"password":"h2A!"}"#.to_string());
        let me = entry(
            "me",
            "https://api.example.com.ar/me",
            "Fetch",
            "application/json",
            r#"{"name":"a"}"#,
        );
        let (flow, _) = build_flow_value(SaveInput {
            name: "aliases",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[login, me],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let text = serde_json::to_string(&flow).unwrap();
        for forbidden in ["h2A!", "KeyH", "Digit2", "KeyA", "Digit1", "UnknownKey"] {
            assert!(!text.contains(forbidden), "leaked {forbidden} in {text}");
        }
        assert!(
            !text.contains("api.example.com.ar/login"),
            "login request should be dropped: {text}"
        );
        assert_eq!(flow["steps"][1]["command"]["key"], REDACTED);
        assert_eq!(flow["steps"][2]["command"]["key"], REDACTED);
        assert_eq!(flow["steps"][3]["command"]["key"], REDACTED);
        assert_eq!(flow["steps"][5]["command"]["key"], REDACTED);
        assert_eq!(flow["steps"][7]["command"]["key"], REDACTED);
        assert_eq!(flow["steps"][8]["command"]["key"], "Enter");
        assert_eq!(flow["steps"][9]["command"]["key"], REDACTED);
    }

    fn secret_fill_recording() -> (FlowRecorder, HarEntry) {
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/vault" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "@e1", "value": "tk-91ab-77" }),
            None,
            Some(&traits("text", "", "secret value")),
        );
        r.tag_now("save");
        let mut save = entry(
            "save",
            "https://api.example.com.ar/api/vault/items?v=2",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        save.method = "POST".to_string();
        save.post_data = Some(r#"{"label":"a","value":"tk-91ab-77"}"#.to_string());
        (r, save)
    }

    #[test]
    fn a_save_that_drops_the_only_request_for_a_secret_names_it() {
        let (r, save) = secret_fill_recording();
        let err = build_flow_value(SaveInput {
            name: "vault",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[save],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap_err();
        assert!(err.contains("POST /api/vault/items"), "{err}");
        assert!(err.contains("typed into a secret field"), "{err}");
        assert!(err.contains("non-secret field"), "{err}");
        assert!(!err.contains("tk-91ab-77") && !err.contains("v=2"), "{err}");
    }

    #[test]
    fn a_dropped_secret_request_is_named_in_the_not_captured_line() {
        let (r, save) = secret_fill_recording();
        let mut r = r;
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.tag_now("home");
        let home = entry(
            "home",
            "https://api.example.com.ar/home",
            "Fetch",
            "application/json",
            r#"{"items":[1]}"#,
        );
        let (_, report) = build_flow_value(SaveInput {
            name: "vault",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[save, home],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let reasons: Vec<String> = report["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|g| g["reason"].as_str().map(String::from))
            .collect();
        assert!(
            reasons
                .iter()
                .any(|m| m.contains("POST /api/vault/items") && m.contains("secret field")),
            "{reasons:?}"
        );
    }

    #[test]
    fn a_secret_in_the_path_of_a_dropped_request_is_not_printed() {
        for url in [
            "https://api.example.com.ar/api/vault/tk-91ab-77?v=2",
            "https://api.example.com.ar/api/vault/tk%2D91ab%2D77/items",
        ] {
            let (r, mut save) = secret_fill_recording();
            save.url = url.to_string();
            save.post_data = Some(r#"{"label":"a"}"#.to_string());
            let err = build_flow_value(SaveInput {
                name: "vault",
                recorder: &r,
                commands: &r.commands,
                description: None,
                entries: &[save.clone()],
                params: &[],
                output: None,
                created_at: String::new(),
                login_wall: false,
                local_names: &[],
            })
            .unwrap_err();
            assert!(!err.contains("91ab"), "{err}");
            assert!(err.contains("POST /api/vault/<redacted>"), "{err}");
            let mut r = r;
            r.begin_command(
                "navigate",
                &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
                None,
                None,
            );
            r.tag_now("home");
            let home = entry(
                "home",
                "https://api.example.com.ar/home",
                "Fetch",
                "application/json",
                r#"{"items":[1]}"#,
            );
            let (_, mut report) = build_flow_value(SaveInput {
                name: "vault",
                recorder: &r,
                commands: &r.commands,
                description: None,
                entries: &[save, home],
                params: &[],
                output: None,
                created_at: String::new(),
                login_wall: false,
                local_names: &[],
            })
            .unwrap();
            assert!(!report["gaps"].to_string().contains("91ab"), "{report}");
            report["path"] = json!("/tmp/x.json");
            let text =
                crate::output::format_flow_text(Some("flow_save"), &report).unwrap_or_default();
            assert!(!text.contains("91ab"), "{text}");
        }
    }

    #[test]
    fn a_secret_in_a_url_that_does_not_decode_as_utf8_is_still_found() {
        let secret = "x y%91qq\u{e9}";
        let mut r = recorded(&[]);
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "@e1", "value": secret }),
            None,
            Some(&traits("text", "", "secret value")),
        );
        r.tag_now("save");
        let mut save = entry(
            "save",
            "https://api.example.com.ar/api/echo/x%20y%91qq%C3%A9",
            "Fetch",
            "application/json",
            "{}",
        );
        save.method = "GET".to_string();
        assert!(carries_secret(&save, &r.secrets));
        let err = build_flow_value(SaveInput {
            name: "echo",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[save],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap_err();
        assert!(!err.contains("91qq") && !err.contains("%C3%A9"), "{err}");
    }

    #[test]
    fn a_secret_in_a_url_that_does_not_decode_as_utf8_is_not_in_the_flow_file() {
        let secret = "x y%91qq\u{e9}";
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "@e1", "value": secret }),
            None,
            Some(&traits("text", "", "secret value")),
        );
        r.tag_now("echo");
        r.tag_now("home");
        let echo = entry(
            "echo",
            "https://api.example.com.ar/api/echo/x%20y%91qq%C3%A9",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        let home = entry(
            "home",
            "https://api.example.com.ar/home",
            "Fetch",
            "application/json",
            r#"{"items":[1]}"#,
        );
        let (flow, _) = build_flow_value(SaveInput {
            name: "echo",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[echo, home],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let text = flow.to_string();
        assert!(
            !text.contains("91qq") && !text.contains("api/echo"),
            "{text}"
        );
    }

    fn echo_flow_text(secret: &str, url: &str) -> (String, String) {
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "@e1", "value": secret }),
            None,
            Some(&traits("text", "", "secret value")),
        );
        r.tag_now("echo");
        r.tag_now("home");
        let echo = entry("echo", url, "Fetch", "application/json", r#"{"ok":true}"#);
        let home = entry(
            "home",
            "https://api.example.com.ar/home",
            "Fetch",
            "application/json",
            r#"{"items":[1]}"#,
        );
        let (flow, report) = build_flow_value(SaveInput {
            name: "echo",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[echo.clone(), home],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let name = dropped_name(&echo, &r.secrets, carries_secret(&echo, &r.secrets));
        (format!("{flow}{report}"), name)
    }

    #[test]
    fn a_secret_next_to_an_undecodable_escape_is_found_in_a_form_value() {
        let (text, _) =
            echo_flow_text("a b", "https://api.example.com.ar/api/echo?q=caf%E9&pw=a+b");
        assert!(
            !text.contains("pw=a+b") && !text.contains("caf%E9"),
            "{text}"
        );
    }

    #[test]
    fn a_secret_with_a_lowercase_undecodable_escape_is_found() {
        let (text, name) =
            echo_flow_text("zz w%e9", "https://api.example.com.ar/api/hangs/zz%20w%e9");
        assert!(!text.contains("%e9") && !text.contains("zz%20w"), "{text}");
        assert_eq!(name, "GET /api/hangs/<redacted>");
    }

    #[test]
    fn a_secret_that_spans_path_segments_is_not_printed() {
        let mut r = recorded(&[]);
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "@e1", "value": "ab12/cd34" }),
            None,
            Some(&traits("text", "", "secret value")),
        );
        r.tag_now("save");
        let mut save = entry(
            "save",
            "https://api.example.com.ar/api/vault/ab12/cd34/items",
            "Fetch",
            "application/json",
            "{}",
        );
        save.method = "POST".to_string();
        let err = build_flow_value(SaveInput {
            name: "vault",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[save],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap_err();
        assert!(!err.contains("ab12") && !err.contains("cd34"), "{err}");
        assert!(err.contains("POST api.example.com.ar carried"), "{err}");
    }

    #[test]
    fn an_unreadable_paste_names_only_the_host_of_the_dropped_request() {
        let mut r = recorded(&[]);
        let secret = traits("password", "", "");
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": "Control+v" }),
            None,
            Some(&secret),
        );
        r.tag_now("save");
        let mut save = entry(
            "save",
            "https://api.example.com.ar/api/vault/pasted-9z/items?v=2",
            "Fetch",
            "application/json",
            "{}",
        );
        save.method = "POST".to_string();
        let err = build_flow_value(SaveInput {
            name: "vault",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[save],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap_err();
        assert!(err.contains("POST api.example.com.ar may carry"), "{err}");
        assert!(!err.contains("pasted-9z"), "{err}");
    }

    #[test]
    fn modifier_chords_do_not_join_the_secret_buffer() {
        let secret = traits("password", "", "");
        let mut r = recorded(&[]);
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": "Control+a" }),
            None,
            Some(&secret),
        );
        for ch in "hunter2".chars() {
            r.begin_command(
                "press",
                &json!({ "action": "press", "key": ch.to_string() }),
                None,
                Some(&secret),
            );
        }
        assert_withheld(&mut r, "hunter2");
        let mut r = recorded(&[]);
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": "Meta+v" }),
            None,
            Some(&secret),
        );
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": "x" }),
            None,
            Some(&secret),
        );
        assert_withheld(&mut r, "x");
        // Shift is a plain character modifier.
        let mut r = recorded(&[]);
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": "Shift+H" }),
            None,
            Some(&secret),
        );
        assert_withheld(&mut r, "H");
    }

    #[test]
    fn a_paste_into_a_secret_field_redacts_the_step_and_drops_what_it_tagged() {
        let secret = traits("password", "", "");
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
            None,
            None,
        );
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": "Control+v" }),
            None,
            Some(&secret),
        );
        r.tag_now("login");
        r.tag_now("me");
        let mut login = entry(
            "login",
            "https://api.example.com.ar/login",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        login.method = "POST".to_string();
        login.post_data = Some(r#"{"password":"pasted-value"}"#.to_string());
        let me = entry(
            "me",
            "https://api.example.com.ar/me",
            "Fetch",
            "application/json",
            r#"{"name":"a"}"#,
        );
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.tag_now("home");
        let home = entry(
            "home",
            "https://api.example.com.ar/home",
            "Fetch",
            "application/json",
            r#"{"items":[1]}"#,
        );
        let (flow, report) = build_flow_value(SaveInput {
            name: "p",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[login, me, home],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let text = serde_json::to_string(&flow).unwrap();
        assert!(!text.contains("pasted-value"));
        assert_eq!(flow["steps"][1]["command"]["key"], REDACTED);
        assert_eq!(flow["steps"][1]["requests"], json!([]));
        assert!(
            report["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["step"] == 2),
            "{report}"
        );
        assert_eq!(flow["steps"][2]["requests"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn clipboard_write_text_is_a_secret() {
        let mut r = recorded(&[]);
        r.begin_command(
            "clipboard",
            &json!({ "action": "clipboard", "operation": "write", "text": "s3cret-token" }),
            None,
            None,
        );
        assert_eq!(r.commands[0].1["text"], REDACTED);
        assert_eq!(r.commands[0].1["redacted"], true);
        assert_withheld(&mut r, "s3cret-token");
        r.begin_command(
            "clipboard",
            &json!({ "action": "clipboard", "operation": "read" }),
            None,
            None,
        );
        assert!(r.commands[1].1.get("redacted").is_none());
    }

    #[test]
    fn a_pasted_password_is_registered_so_a_later_submit_does_not_save_it() {
        let secret = traits("password", "", "");
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
            None,
            None,
        );
        let paste = r
            .begin_command(
                "press",
                &json!({ "action": "press", "key": "Control+v" }),
                None,
                Some(&secret),
            )
            .unwrap();
        assert_eq!(r.paste_pending, Some(paste));
        r.resolve_paste(paste, Some("pasted-value".to_string()));
        assert_withheld(&mut r, "pasted-value");
        assert!(
            r.unknown_secret_seqs.is_empty(),
            "the value was read, so no fallback"
        );
        r.begin_command(
            "click",
            &json!({ "action": "click", "selector": "#submit" }),
            None,
            None,
        );
        r.tag_now("login");
        r.tag_now("me");
        let mut login = entry(
            "login",
            "https://api.example.com.ar/login",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        login.method = "POST".to_string();
        login.post_data = Some(r#"{"password":"pasted-value"}"#.to_string());
        let me = entry(
            "me",
            "https://api.example.com.ar/me",
            "Fetch",
            "application/json",
            r#"{"name":"a"}"#,
        );
        let (flow, _) = build_flow_value(SaveInput {
            name: "p",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[login, me],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let text = serde_json::to_string(&flow).unwrap();
        assert!(!text.contains("pasted-value"), "{text}");
        assert!(!text.contains("api.example.com.ar/login"), "{text}");
    }

    #[test]
    fn a_paste_with_a_prefix_registers_the_full_value_and_keeps_extending() {
        let secret = traits("password", "", "");
        let mut r = recorded(&[]);
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": "a" }),
            None,
            Some(&secret),
        );
        let paste = r
            .begin_command(
                "press",
                &json!({ "action": "press", "key": "Meta+v" }),
                None,
                Some(&secret),
            )
            .unwrap();
        r.resolve_paste(paste, Some("apasted".to_string()));
        r.begin_command(
            "press",
            &json!({ "action": "press", "key": "!" }),
            None,
            Some(&secret),
        );
        assert_withheld(&mut r, "apasted!");
    }

    #[test]
    fn an_unreadable_paste_keeps_the_fallback() {
        let secret = traits("password", "", "");
        let mut r = recorded(&[]);
        let paste = r
            .begin_command(
                "press",
                &json!({ "action": "press", "key": "Control+v" }),
                None,
                Some(&secret),
            )
            .unwrap();
        r.resolve_paste(paste, None);
        assert_eq!(r.unknown_secret_seqs, vec![paste]);
        assert_eq!(r.paste_pending, None);
    }

    // ctate review comments, reproduced against the saved-flow code.

    #[test]
    fn a_param_with_quotes_keeps_commands_bodies_urls_and_headers_valid() {
        let value = r#"a "quoted" item\"#.to_string();
        let flow = flow_of(json!({
            "startUrl": "https://a.test/",
            "params": [{ "name": "q", "source": "typed" }],
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "ok": true, "command": { "action": "fill", "selector": "#q", "value": "{{q}}" },
                "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/s?q={{q}}",
                    "headers": { "x-q": "{{q}}" }, "body": "{\"q\":\"{{q}}\"}",
                    "expect": { "signature": signature(&json!({})) } }] }]
        }));
        let cmds = replay_commands(&flow, &[("q".to_string(), value.clone())]).unwrap();
        assert_eq!(cmds[1]["value"], value.as_str());
        assert!(serde_json::from_str::<Value>(&serde_json::to_string(&cmds[1]).unwrap()).is_ok());
        let prepared = prepare_all(&flow, &[("q".to_string(), value.clone())]).unwrap();
        let body: Value = serde_json::from_str(prepared[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["q"], value.as_str());
        assert!(prepared[0].url.contains("%22quoted%22"));
        assert_eq!(prepared[0].headers[0].1, value);
    }

    #[test]
    fn type_into_a_password_selector_is_redacted() {
        let mut r = recorded(&[]);
        r.begin_command(
            "type",
            &json!({ "action": "type", "selector": "#password", "text": "secret" }),
            None,
            None,
        );
        assert_eq!(r.commands[0].1["text"], REDACTED);
        assert_withheld(&mut r, "secret");
    }

    #[test]
    fn a_json_login_carrying_a_filled_password_is_not_saved() {
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/login" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#password", "value": "hunter2" }),
            None,
            None,
        );
        r.begin_command(
            "click",
            &json!({ "action": "click", "selector": "#go" }),
            None,
            None,
        );
        r.tag_now("login");
        r.tag_now("me");
        let mut login = entry(
            "login",
            "https://api.example.com.ar/login",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        login.method = "POST".to_string();
        login.post_data = Some(r#"{"user":"a","password":"hunter2"}"#.to_string());
        let me = entry(
            "me",
            "https://api.example.com.ar/me",
            "Fetch",
            "application/json",
            r#"{"name":"a"}"#,
        );
        let (flow, _) = build_flow_value(SaveInput {
            name: "l",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[login, me],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let text = serde_json::to_string(&flow).unwrap();
        assert!(
            !text.contains("hunter2") && !text.contains("api.example.com.ar/login"),
            "{text}"
        );
    }

    #[test]
    fn a_secret_is_recognized_in_form_percent_and_json_encodings() {
        let secret = vec!["hunter two".to_string(), "p&ss/w=rd+1".to_string()];
        let mut form = entry(
            "a",
            "https://api.example.com.ar/login",
            "Fetch",
            "application/json",
            "{}",
        );
        form.post_data = Some("user=a&password=hunter+two".to_string());
        assert!(carries_secret(&form, &secret), "plus-encoded form body");
        form.post_data = Some("user=a&password=hunter%20two".to_string());
        assert!(carries_secret(&form, &secret), "percent-encoded form body");
        let query = entry(
            "b",
            "https://api.example.com.ar/login?password=hunter+two",
            "Fetch",
            "application/json",
            "{}",
        );
        assert!(carries_secret(&query, &secret), "plus-encoded query");
        let mut mixed = entry(
            "c",
            "https://api.example.com.ar/login",
            "Fetch",
            "application/json",
            "{}",
        );
        mixed.post_data = Some("password=p%26ss%2Fw%3Drd%2B1".to_string());
        assert!(carries_secret(&mixed, &secret), "reserved characters");
        let mut json_escaped = entry(
            "d",
            "https://api.example.com.ar/login",
            "Fetch",
            "application/json",
            "{}",
        );
        json_escaped.post_data = Some(r#"{"password":"hunter\u0020two"}"#.to_string());
        assert!(
            carries_secret(&json_escaped, &secret),
            "json unicode escape"
        );
        let mut clean = entry(
            "e",
            "https://api.example.com.ar/login",
            "Fetch",
            "application/json",
            "{}",
        );
        clean.post_data = Some("user=a&note=hunter+three".to_string());
        assert!(!carries_secret(&clean, &secret));
    }

    #[test]
    fn a_write_takes_a_value_from_an_earlier_response_and_depends_on_it() {
        let mut r = recorded(&[]);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://www.example.com.ar/" }),
            None,
            None,
        );
        r.tag_now("session");
        r.begin_command(
            "click",
            &json!({ "action": "click", "selector": "#add" }),
            None,
            None,
        );
        r.tag_now("cart");
        let session = entry(
            "session",
            "https://api.example.com.ar/api/session",
            "Fetch",
            "application/json",
            r#"{"csrf":"a8f3c9d2e1b04f7a"}"#,
        );
        let mut cart = entry(
            "cart",
            "https://api.example.com.ar/api/cart",
            "Fetch",
            "application/json",
            r#"{"cart":[7]}"#,
        );
        cart.method = "POST".to_string();
        cart.post_data = Some(r#"{"id":7,"csrf":"a8f3c9d2e1b04f7a"}"#.to_string());
        let (flow, report) = build_flow_value(SaveInput {
            name: "c",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[session, cart],
            params: &[],
            output: Some("s2r1"),
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let body = flow["steps"][1]["requests"][0]["body"].as_str().unwrap();
        assert!(
            !body.contains("a8f3c9d2e1b04f7a"),
            "token saved literally: {body}"
        );
        assert!(body.contains("{{@s1r1.csrf}}"), "{body}");
        assert_eq!(
            dependencies(&flow_of(flow.clone()), "s2r1"),
            vec!["s1r1", "s2r1"]
        );
        assert!(report["references"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["request"] == "s2r1"));
    }

    fn replayed(url: &str) -> HarEntry {
        let mut e = entry("r", url, "Fetch", "application/json", r#"{"items":[]}"#);
        e.status = Some(200);
        e
    }

    #[test]
    fn replay_match_keeps_pages_apart_and_ignores_cache_busters() {
        let entries = vec![
            replayed("https://api.site.example/items?page=1&_=111"),
            replayed("https://api.site.example/items?page=2&_=222"),
        ];
        let want = |url: &str| PreparedRequest {
            url: url.to_string(),
            ..prepared("s1r1")
        };
        let one = replay_lookup(&entries, &want("https://api.site.example/items?page=1"))
            .ok()
            .unwrap();
        assert!(one.url.contains("page=1"));
        let two = replay_lookup(&entries, &want("https://api.site.example/items?page=2"))
            .ok()
            .unwrap();
        assert!(two.url.contains("page=2"));
        // A recorded value that no replayed request has finds nothing.
        let err = replay_lookup(&entries, &want("https://api.site.example/items?page=3"))
            .err()
            .unwrap();
        assert!(err.contains("no replayed request"), "{err}");
        // A request without the query matches both pages, so it fails closed.
        let err = replay_lookup(&entries, &want("https://api.site.example/items"))
            .err()
            .unwrap();
        assert!(err.contains("several"), "{err}");
        // The same page twice, differing only by a cache-buster, is ambiguous too.
        let twice = vec![
            replayed("https://api.site.example/items?page=1&_=1"),
            replayed("https://api.site.example/items?page=1&_=2"),
        ];
        assert!(replay_lookup(&twice, &want("https://api.site.example/items?page=1")).is_err());
        // An exact URL still wins.
        assert!(replay_lookup(&twice, &want("https://api.site.example/items?page=1&_=2")).is_ok());
        assert!(
            replay_lookup(&entries, &want("https://api.site.example/items?page=1"))
                .ok()
                .is_some()
        );
        assert!(
            replay_lookup(&entries, &want("https://api.site.example/items"))
                .ok()
                .is_none()
        );
    }

    #[test]
    fn a_saved_flow_reads_and_rewrites_byte_for_byte() {
        let dir = std::env::temp_dir().join(format!("ab-flow-roundtrip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.to_str().unwrap());
        let rec = recorder();
        let entries = vec![entry(
            "api",
            "https://api.example.com.ar/movies?film=Film+One",
            "Fetch",
            "application/json",
            r#"{"movies":[{"id":1}]}"#,
        )];
        let (flow, _) = build_flow(SaveInput {
            name: "rt",
            recorder: &rec,
            commands: &rec.commands,
            description: Some("Movies"),
            entries: &entries,
            params: &[("film".to_string(), "Film One".to_string())],
            output: None,
            created_at: "2026-11-03T00:00:00Z".to_string(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let path = write_flow(&flow).unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        let loaded = load_flow("rt", None).unwrap();
        write_flow(&loaded).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_ids(flow: &Flow) -> Vec<String> {
        flow.run_writes().iter().map(|w| w.id.clone()).collect()
    }

    fn flow_with_request(tier: Option<&str>, write: bool) -> Flow {
        flow_of(json!({
            "output": "s1r1",
            "steps": [{ "command": {}, "requests": [{
                "id": "s1r1", "method": if write { "POST" } else { "GET" },
                "url": "https://a.test/x", "tier": tier
            }] }]
        }))
    }

    fn result(
        tier: Tier,
        ok: bool,
        status: Option<u16>,
        drift: bool,
        kind: Option<Stop>,
    ) -> TierResult {
        TierResult {
            id: "s1r1".to_string(),
            step: 1,
            ok,
            status,
            reason: None,
            body: None,
            ms: 0,
            drift,
            shape_changed: false,
            empty: false,
            tier,
            stop: kind,
            soft_stop: None,
            transport: false,
            skipped: false,
            retry_after: None,
        }
    }

    #[test]
    fn next_tier_follows_the_order_and_never_resends_a_write() {
        use Tier::*;
        // (preferred tier, write, attempts so far, expected next)
        type Case = (Option<&'static str>, bool, Vec<TierResult>, Option<Tier>);
        let cases: Vec<Case> = vec![
            (None, false, vec![], Some(Http)),
            (Some("page"), false, vec![], Some(Page)),
            (
                None,
                false,
                vec![result(Http, true, Some(200), false, None)],
                None,
            ),
            (
                None,
                false,
                vec![result(Http, false, Some(200), true, None)],
                Some(Page),
            ),
            (
                None,
                false,
                vec![result(Http, false, Some(400), false, None)],
                None,
            ),
            (
                None,
                false,
                vec![result(
                    Http,
                    false,
                    Some(403),
                    false,
                    Some(Stop::AuthExpired),
                )],
                None,
            ),
            (
                None,
                false,
                vec![
                    result(Http, false, Some(200), true, None),
                    result(Page, false, None, true, None),
                ],
                Some(Replay),
            ),
            (
                None,
                false,
                vec![result(Replay, false, None, true, None)],
                None,
            ),
            // A write the site rejected may go out again; an accepted one may not.
            (
                None,
                true,
                vec![result(Http, false, Some(500), false, None)],
                Some(Page),
            ),
            (
                None,
                true,
                vec![result(Http, false, Some(401), false, None)],
                Some(Page),
            ),
            (
                None,
                true,
                vec![result(Http, false, Some(303), false, None)],
                None,
            ),
            (
                None,
                true,
                vec![result(Http, false, None, false, Some(Stop::OutcomeUnknown))],
                None,
            ),
        ];
        for (i, (tier, write, attempts, want)) in cases.into_iter().enumerate() {
            let flow = flow_with_request(tier, write);
            let req = PreparedRequest {
                write,
                ..prepared("s1r1")
            };
            let got = next_tier(&flow, &req, &attempts, &WriteLedger::default());
            assert_eq!(got, want, "case {i}");
        }
    }

    #[test]
    fn a_sent_write_is_only_read_back_from_the_replay() {
        let flow = flow_with_request(None, true);
        let req = PreparedRequest {
            write: true,
            ..prepared("s1r1")
        };
        let mut ledger = WriteLedger::default();
        ledger.record(&req, &result(Tier::Http, false, Some(500), false, None));
        assert!(
            !ledger.already_sent("s1r1"),
            "a 5xx is not an accepted write"
        );
        ledger.record(&req, &result(Tier::Http, false, Some(401), false, None));
        assert!(
            !ledger.already_sent("s1r1"),
            "a rejection is not a sent write"
        );
        ledger.record(
            &req,
            &result(Tier::Http, false, None, false, Some(Stop::OutcomeUnknown)),
        );
        assert!(ledger.already_sent("s1r1"));
        assert_eq!(next_tier(&flow, &req, &[], &ledger), None);
        let mut flow_writes = flow.clone();
        flow_writes.writes = vec![Write {
            id: "s1r1".to_string(),
            method: "POST".to_string(),
            url: String::new(),
            kind: WriteKind::Explicit,
            step: 1,
        }];
        let mut after_replay = WriteLedger::default();
        after_replay.replay_ran(&flow_writes);
        assert_eq!(
            next_tier(&flow, &req, &[], &after_replay),
            Some(Tier::Replay)
        );
        assert_eq!(
            after_replay
                .first_repeated_by_replay(&flow_writes)
                .as_deref(),
            Some("s1r1")
        );
    }

    fn run_flow(rows: Value) -> (Flow, Vec<PreparedRequest>) {
        let flow = flow_of(json!({
            "output": rows["output"],
            "writes": rows["writes"],
            "steps": rows["steps"],
        }));
        let requests = prepare(&flow, &[]).unwrap();
        (flow, requests)
    }

    fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    const OK_JSON: &str = r#"{"ok":true}"#;

    fn ok_expect() -> Value {
        json!({ "signature": signature(&json!({ "ok": true })) })
    }

    #[test]
    fn the_run_loop_sends_an_accepted_write_once_and_falls_back_for_reads() {
        use memory::{MemorySenders, Scripted};
        let (flow, requests) = run_flow(json!({
            "output": "s2r1",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [
                { "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "expect": ok_expect() }] },
                { "command": {}, "requests": [{ "id": "s2r1", "method": "GET", "url": "https://a.test/items?c={{@s1r1.ok}}", "expect": ok_expect() }] }
            ]
        }));
        let mut senders = MemorySenders::default()
            .answer(Tier::Http, "s1r1", Scripted::json(200, OK_JSON))
            .answer(
                Tier::Http,
                "s2r1",
                Scripted::json(200, "<html>sign in</html>"),
            )
            .answer(Tier::Page, "s2r1", Scripted::json(200, OK_JSON));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert!(results.iter().all(|r| r.ok || r.tier == Tier::Http));
        assert_eq!(senders.times("s1r1"), 1);
        assert_eq!(
            senders.sent,
            vec![
                (Tier::Http, "s1r1".to_string()),
                (Tier::Http, "s2r1".to_string()),
                (Tier::Page, "s2r1".to_string()),
            ]
        );
    }

    #[test]
    fn the_run_loop_never_resends_a_write_the_replay_sent() {
        use memory::{MemorySenders, Scripted};
        let (flow, requests) = run_flow(json!({
            "output": "s2r1",
            "writes": [{ "id": "s2r1", "method": "POST", "kind": "explicit" }],
            "steps": [
                { "command": {}, "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/session", "tier": "replay", "expect": ok_expect() }] },
                { "command": {}, "requests": [{ "id": "s2r1", "method": "POST", "url": "https://a.test/cart?c={{@s1r1.ok}}", "expect": ok_expect() }] }
            ]
        }));
        // The replay answers the session read and, having repeated every
        // command, the write too; the write is then read back, not sent.
        let mut senders = MemorySenders::default()
            .answer(Tier::Replay, "s1r1", Scripted::json(200, OK_JSON))
            .answer(Tier::Replay, "s2r1", Scripted::json(200, OK_JSON))
            .answer(Tier::Http, "s2r1", Scripted::json(200, OK_JSON));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert!(results.iter().all(|r| r.ok));
        assert_eq!(
            senders.sent,
            vec![
                (Tier::Replay, "s1r1".to_string()),
                (Tier::Replay, "s2r1".to_string()),
            ],
            "the write is answered by the replay, not by HTTP"
        );
    }

    #[test]
    fn the_run_loop_stops_on_an_unknown_write_outcome() {
        use memory::{MemorySenders, Scripted};
        let (flow, requests) = run_flow(json!({
            "output": "s1r1",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "expect": ok_expect() }] }]
        }));
        let mut senders = MemorySenders::default()
            .answer(Tier::Http, "s1r1", Scripted::unknown())
            .answer(Tier::Page, "s1r1", Scripted::json(200, OK_JSON));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert_eq!(results.last().unwrap().stop, Some(Stop::OutcomeUnknown));
        assert_eq!(senders.times("s1r1"), 1);
    }

    #[test]
    fn a_write_answered_with_a_soft_error_is_never_sent_again() {
        use memory::{MemorySenders, Scripted};
        let (flow, requests) = run_flow(json!({
            "version": FLOW_VERSION_OK_FLAGS,
            "output": "s1r1",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart",
                "expect": { "signature": signature(&json!({ "ok": true })), "okFlags": [["ok", true]] } }] }]
        }));
        let mut senders = MemorySenders::default()
            .answer(
                Tier::Http,
                "s1r1",
                Scripted::json(200, r#"{"ok":false,"error":"duplicate"}"#),
            )
            .answer(Tier::Page, "s1r1", Scripted::json(200, OK_JSON));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        let last = results.last().unwrap();
        assert_eq!(last.stop, Some(Stop::OutcomeUnknown));
        assert!(!last.ok && !last.drift);
        assert!(
            last.reason
                .as_deref()
                .unwrap_or("")
                .contains("reports ok=false"),
            "{:?}",
            last.reason
        );
        assert_eq!(senders.times("s1r1"), 1, "the page tier never re-sends it");
        let outcome = RunOutcome::stopped(&results).unwrap();
        assert!(
            matches!(
                outcome,
                RunOutcome::Stopped {
                    stop: Stop::OutcomeUnknown,
                    ..
                }
            ),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_write_answered_with_a_server_error_is_not_sent_again() {
        use memory::{MemorySenders, Scripted};
        for status in [500u16, 502, 503, 408] {
            let (flow, requests) = run_flow(json!({
                "output": "s1r1",
                "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
                "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "expect": ok_expect() }] }]
            }));
            let mut senders = MemorySenders::default()
                .answer(Tier::Http, "s1r1", Scripted::json(status, "{}"))
                .answer(Tier::Page, "s1r1", Scripted::json(200, OK_JSON));
            let results =
                block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
            assert_eq!(
                senders.sent,
                vec![(Tier::Http, "s1r1".to_string())],
                "{status}"
            );
            assert_eq!(results.last().unwrap().stop, Some(Stop::OutcomeUnknown));
        }
        // A 4xx rejection means the write was not applied; the page may still send it.
        let (flow, requests) = run_flow(json!({
            "output": "s1r1",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "expect": ok_expect() }] }]
        }));
        let mut senders = MemorySenders::default()
            .answer(Tier::Http, "s1r1", Scripted::json(422, "{}"))
            .answer(Tier::Page, "s1r1", Scripted::json(200, OK_JSON));
        block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert_eq!(senders.times("s1r1"), 2);
    }

    #[test]
    fn the_run_loop_refuses_a_request_the_check_rejects() {
        use memory::MemorySenders;
        let (flow, requests) = run_flow(json!({
            "output": "s1r1", "writes": [],
            "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "GET", "url": "https://evil.test/x", "expect": ok_expect() }] }]
        }));
        let mut senders = MemorySenders::default();
        let check = |r: &PreparedRequest| Err(format!("{} refused", r.url));
        let err = block_on(run_requests(&flow, &requests, &mut senders, &check))
            .err()
            .unwrap();
        assert!(err.contains("evil.test"));
        assert!(senders.sent.is_empty());
    }

    #[test]
    fn the_page_tier_needs_a_tab_on_the_flows_site() {
        let flow = flow_of(json!({ "startUrl": "https://example.com/" }));
        for (tab, ok) in [
            (None, false),
            (Some("https://evil.test/"), false),
            (Some("https://app.example.com/x"), true),
        ] {
            assert_eq!(tab_on_site(&flow, tab).is_ok(), ok, "{tab:?}");
        }
        let err = tab_on_site(&flow, None).unwrap_err();
        assert!(
            err.contains("example.com") && err.contains("open the flow's site"),
            "{err}"
        );
    }

    #[test]
    fn host_policy_allows_the_start_domain_and_nothing_else() {
        // (start URL, allowedHosts in the file, URL, allowed)
        let cases: &[(&str, &[&str], &str, bool)] = &[
            (
                "https://www.example.com/shop",
                &["example.com"],
                "https://api.example.com/x",
                true,
            ),
            (
                "https://www.example.com/shop",
                &["example.com"],
                "https://example.com/x",
                true,
            ),
            (
                "https://www.example.com/",
                &["example.com"],
                "https://evil.com/x",
                false,
            ),
            (
                "https://www.example.com/",
                &["example.com"],
                "https://example.com.evil.com/x",
                false,
            ),
            (
                "https://www.example.com/",
                &["example.com"],
                "https://notexample.com/x",
                false,
            ),
            (
                "https://www.example.com/",
                &["example.com"],
                "ftp://example.com/x",
                false,
            ),
            (
                "https://www.example.com/",
                &["example.com"],
                "not a url",
                false,
            ),
            // The file's list can narrow the start domain but never widen it.
            (
                "https://example.com/",
                &["example.com", "evil.com"],
                "https://evil.com/x",
                false,
            ),
            (
                "https://example.com/",
                &["api.example.com"],
                "https://www.example.com/x",
                false,
            ),
            (
                "https://example.com/",
                &["api.example.com"],
                "https://api.example.com/x",
                true,
            ),
            // IP hosts match exactly.
            (
                "http://127.0.0.1:3000/",
                &["127.0.0.1"],
                "http://127.0.0.1:3000/api",
                true,
            ),
            (
                "http://127.0.0.1:3000/",
                &["127.0.0.1"],
                "http://10.0.0.1/api",
                false,
            ),
            // The public suffix list keeps sibling sites apart.
            (
                "https://a.vercel.app/",
                &["a.vercel.app"],
                "https://api.a.vercel.app/x",
                true,
            ),
            (
                "https://a.vercel.app/",
                &["a.vercel.app"],
                "https://b.vercel.app/x",
                false,
            ),
            (
                "https://shop.example.com.ar/",
                &[],
                "https://api.example.com.ar/x",
                true,
            ),
        ];
        for (start, listed, url, allowed) in cases {
            let flow = flow_of(json!({ "startUrl": start, "allowedHosts": listed }));
            assert_eq!(
                HostPolicy::of(&flow).check(url).is_ok(),
                *allowed,
                "{start} -> {url}"
            );
        }
        assert_eq!(base_domain("127.0.0.1"), "127.0.0.1");
        assert_ne!(base_domain("a.vercel.app"), base_domain("b.vercel.app"));
        assert_eq!(base_domain("localhost"), "localhost");
        assert_eq!(base_domain("api.example.com.ar"), "example.com.ar");
    }

    #[test]
    fn a_denied_request_that_needed_a_stripped_credential_is_not_an_expired_session() {
        let mut req = prepared("s1r1");
        for status in [401, 403] {
            let f = check_response(&req, status, "{}").unwrap_err();
            assert_eq!(f.stop, Some(Stop::AuthExpired), "{status}");
        }
        req.expect.stripped_auth = true;
        for status in [401, 403] {
            let f = check_response(&req, status, "{}").unwrap_err();
            assert_eq!(f.stop, Some(Stop::CredentialNotSendable), "{status}");
        }
        assert_eq!(
            Stop::CredentialNotSendable.code(),
            "credential_not_sendable"
        );
        // Other statuses are judged the same either way.
        let f = check_response(&req, 429, "{}").unwrap_err();
        assert_eq!(f.stop, Some(Stop::RateLimited));
    }

    #[test]
    fn a_denied_request_with_a_recorded_signature_is_not_an_expired_session() {
        let mut req = prepared("s1r1");
        req.headers
            .push(("X-Ts".to_string(), "1730000000".to_string()));
        req.headers.push((
            "X-Sig".to_string(),
            "9f2c41d8a7b3e6f05c1d2a9b8e7f6a43".to_string(),
        ));
        for status in [401, 403] {
            let f = check_response(&req, status, "{}").unwrap_err();
            assert_eq!(f.stop, Some(Stop::RequestSigned), "{status}");
            assert!(
                f.reason.contains("X-Ts") && f.reason.contains("X-Sig"),
                "{}",
                f.reason
            );
        }
        assert_eq!(Stop::RequestSigned.code(), "request_signed");
        // A credential the file cannot hold is the more basic problem.
        req.expect.stripped_auth = true;
        let f = check_response(&req, 401, "{}").unwrap_err();
        assert_eq!(f.stop, Some(Stop::CredentialNotSendable));
        // Ordinary headers, including ones that only contain these letters, are not signatures.
        let mut plain = prepared("s1r1");
        plain
            .headers
            .push(("Accepts-Language".to_string(), "en".to_string()));
        plain
            .headers
            .push(("X-Requested-With".to_string(), "fetch".to_string()));
        let f = check_response(&plain, 401, "{}").unwrap_err();
        assert_eq!(f.stop, Some(Stop::AuthExpired));
        // A signature header does not change how other statuses are judged.
        assert!(check_response(&req, 200, r#"{"data":[{"id":1}]}"#).is_ok());
    }

    #[test]
    fn a_header_named_like_a_signature_needs_a_value_that_looks_per_request() {
        let sig = "9f2c41d8a7b3e6f05c1d2a9b8e7f6a43";
        let names = |pairs: &[(&str, &str)]| {
            let headers: Vec<(String, String)> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            signature_headers(&headers)
        };
        // Per-request values.
        for (name, value) in [
            ("X-Ts", "1730000000"),
            ("x_timestamp", "1730000000123"),
            ("XSig", sig),
            ("HMACSignature", sig),
            ("X-Request-Nonce", sig),
            ("x-hmac", "aGVsbG8gd29ybGQgdGhpcyBpcyBhIHNpZw=="),
            ("X-Ts", "1730000000.123"),
            ("X-Timestamp", "2026-11-04T10:15:30Z"),
            ("X-Timestamp", "2026-11-04T10:15:30.123+00:00"),
            ("X-Signature", "qZkWvbRtYhGnMcLpXdSfUaJe7"),
            ("X-Nonce", "123e4567-e89b-12d3-a456-426614174000"),
            ("X-Signature", "mQ2vN8xLr4TzKcWb9YdHf3JsPa6UeGo1VtXi5BnRq7A"),
            (
                "X-Sig",
                "9f2c41d8a7b3e6f05c1d2a9b8e7f6a439f2c41d8a7b3e6f05c1d2a9b8e7f6a43",
            ),
            (
                "Stripe-Signature",
                "t=1730000000,v1=5257a869e7ecebeda32affa62cdca3fa51cad7e77a0e56ff536d0ce8e108d8bd",
            ),
        ] {
            assert_eq!(names(&[(name, value)]), vec![name.to_string()], "{name}");
        }
        // Names that share a word with a signature, or a static value.
        for (name, value) in [
            ("x-ts", "web"),
            ("X-Signed-In", "true"),
            ("x-user-signed-in", "1"),
            ("X-Timestamp-Format", "iso"),
            ("X-TS-Env", "prod"),
            ("x-sig-version", "2"),
            ("X-Client-Nonce-Mode", "strict"),
            ("Accept-Signature", "sig1"),
            ("Accepts-Language", "en"),
            ("X-Timestamp", "iso"),
            ("X-Timestamp", "1730000000x"),
            ("X-Signature", "signatureversion"),
            ("X-Signature", "SignatureVersion"),
            ("X-Signature-Version", "SignatureVersion2"),
            ("X-Sig-Alg", "RSASSA-PSS-SHA256"),
            ("X-Signature-Alg", "ECDSA-P256-SHA256"),
            ("X-Signature-Type", "AwsSignatureV4Hmac"),
            ("X-Signature-Key-Id", "AppKeyProduction01"),
            ("X-Nonce-Source", "BrowserCryptoApi"),
            ("X-Signature", "qZkWvbRtYhGnMcLpXdSfUaJe"),
            ("X-Signature", "t=1,v=2"),
            ("X-Signature", "version=2,alg=sha256"),
        ] {
            assert!(names(&[(name, value)]).is_empty(), "{name}");
        }
    }

    #[test]
    fn a_header_value_repeated_across_requests_is_static() {
        let flow = flow_of(json!({
            "name": "f", "origin": "site.example", "output": "s1r2",
            "steps": [{ "requests": [
                { "id": "s1r1", "method": "GET", "url": "https://a.test/x",
                  "headers": { "X-Sig": "9f2c41d8a7b3e6f05c1d2a9b8e7f6a43", "X-Ts": "1730000000" } },
                { "id": "s1r2", "method": "GET", "url": "https://a.test/y",
                  "headers": { "X-Sig": "9f2c41d8a7b3e6f05c1d2a9b8e7f6a43", "X-Ts": "1730000099" } },
            ] }],
        }));
        let reqs = prepare_all(&flow, &[]).unwrap();
        let f = check_response(&reqs[1], 401, "{}").unwrap_err();
        // X-Sig repeats, so it is static; X-Ts differs, so it is per request.
        assert_eq!(f.stop, Some(Stop::RequestSigned));
        assert!(
            f.reason.contains("X-Ts") && !f.reason.contains("X-Sig"),
            "{}",
            f.reason
        );
        let mut only_sig = reqs[1].clone();
        only_sig.headers.retain(|(k, _)| k == "X-Sig");
        let f = check_response(&only_sig, 401, "{}").unwrap_err();
        assert_eq!(f.stop, Some(Stop::AuthExpired));
        assert!(f.reason.contains("X-Sig"), "{}", f.reason);
    }

    #[test]
    fn a_static_timestamp_style_header_does_not_hide_an_expired_session() {
        let mut req = prepared("s1r1");
        req.headers.push(("x-ts".to_string(), "web".to_string()));
        let f = check_response(&req, 401, "{}").unwrap_err();
        assert_eq!(f.stop, Some(Stop::AuthExpired));
        assert!(f.reason.contains("x-ts"), "{}", f.reason);
        let mut plain = prepared("s1r1");
        plain
            .headers
            .push(("X-Signed-In".to_string(), "true".to_string()));
        let f = check_response(&plain, 401, "{}").unwrap_err();
        assert_eq!(f.stop, Some(Stop::AuthExpired));
    }

    #[test]
    fn check_response_judges_status_body_and_shape() {
        // (status, body, expected: None = data, Some((kind, drift, shape_changed)))
        type Case = (u16, &'static str, Option<(Option<Stop>, bool, bool)>);
        let cases: Vec<Case> = vec![
            (200, r#"{"data":[{"id":2}]}"#, None),
            (200, r#"{"data":[{"id":1,"note":"captcha solved"}]}"#, None),
            (200, r#"{"items":[]}"#, Some((None, true, true))),
            (200, "<html>sign in</html>", Some((None, true, false))),
            (
                200,
                "<html><body>captcha</body></html>",
                Some((Some(Stop::Blocked), false, false)),
            ),
            (
                403,
                "<div id=cf-chl>",
                Some((Some(Stop::Blocked), false, false)),
            ),
            (401, "{}", Some((Some(Stop::AuthExpired), false, false))),
            (403, "", Some((Some(Stop::AuthExpired), false, false))),
            (429, "{}", Some((Some(Stop::RateLimited), false, false))),
            (400, "{}", Some((None, false, false))),
            (500, "{}", Some((None, false, false))),
            // The proxy refused it: transport, not a change on the site.
            (407, "{}", Some((None, false, false))),
        ];
        let req = prepared("s1r1");
        for (status, body, want) in cases {
            match (check_response(&req, status, body), want) {
                (Ok(_), None) => {}
                (Err(f), Some((kind, drift, shape))) => {
                    assert_eq!(
                        (f.stop, f.drift, f.shape_changed),
                        (kind, drift, shape),
                        "{status} {body}"
                    );
                }
                (got, want) => panic!("{status} {body}: got ok={} want {want:?}", got.is_ok()),
            }
        }
    }

    #[test]
    fn graphql_queries_are_reads_and_mutations_are_writes() {
        // (method, body, write)
        let cases: &[(&str, Option<&str>, bool)] = &[
            ("GET", None, false),
            ("POST", Some(r#"{"a":1}"#), true),
            ("POST", Some(r#"{"query":"query appConfig { x }"}"#), false),
            ("POST", Some(r#"[{"query":"{ me { id } }"}]"#), false),
            ("POST", Some(r#"{"query":"mutation buy { order }"}"#), true),
            ("DELETE", None, true),
        ];
        for (method, body, write) in cases {
            assert_eq!(is_write(method, *body), *write, "{method} {body:?}");
        }
    }

    #[test]
    fn a_field_is_secret_by_type_autocomplete_or_name() {
        // (type, autocomplete, hint, secret)
        let cases: &[(&str, &str, &str, bool)] = &[
            ("password", "", "", true),
            ("text", "one-time-code", "", true),
            ("text", "current-password", "", true),
            ("text", "new-password", "", true),
            ("text", "cc-number", "", true),
            ("tel", "section-pay cc-csc", "", true),
            ("text", "", "Your PIN", true),
            ("text", "", "otp", true),
            ("text", "email", "email", false),
            ("text", "", "search", false),
        ];
        for (kind, autocomplete, hint, secret) in cases {
            let t = traits(kind, autocomplete, hint);
            assert_eq!(t.looks_secret(), *secret, "{t:?}");
            let mut r = recorded(&[]);
            r.begin_command(
                "fill",
                &json!({ "action": "fill", "selector": "@e5", "value": "482913" }),
                None,
                Some(&t),
            );
            assert_eq!(r.commands[0].1["value"] == REDACTED, *secret, "{t:?}");
            if *secret {
                assert_eq!(r.commands[0].1["redacted"], true);
                assert_withheld(&mut r, "482913");
            }
        }
    }

    #[test]
    fn compound_and_numbered_credential_field_names_are_secret() {
        // (hint, secret)
        let cases: &[(&str, bool)] = &[
            ("userPassword", true),
            ("password2", true),
            ("new-password", true),
            ("password_confirm", true),
            ("api_token_value", true),
            ("clientSecret", true),
            ("secretKey1", true),
            ("userpassword", true),
            ("userpasswd", true),
            ("mpin2", true),
            ("cvv2", true),
            ("totpCode", true),
            ("cardNumber2", true),
            ("shippingMethod", false),
            ("passengers", false),
            ("spinner", false),
            ("postal code", false),
            ("search", false),
        ];
        for (hint, secret) in cases {
            let t = traits("text", "", hint);
            assert_eq!(t.looks_secret(), *secret, "{hint}");
            // Keys typed into a secret-named field are redacted as they are
            // recorded and kept out of any saved request.
            let mut r = recorded(&[]);
            for key in ["k", "3", "y"] {
                r.begin_command(
                    "press",
                    &json!({ "action": "press", "key": key }),
                    None,
                    Some(&t),
                );
            }
            for (i, key) in ["k", "3", "y"].iter().enumerate() {
                assert_eq!(r.commands[i].1["key"] == REDACTED, *secret, "{hint} {key}");
            }
            if *secret {
                assert_withheld(&mut r, "k3y");
            } else {
                assert_kept(&mut r, "k3y");
            }
        }
    }

    #[test]
    fn split_and_spelled_out_credential_field_names_are_secret() {
        // (hint, secret)
        let cases: &[(&str, bool)] = &[
            ("api_key", true),
            ("api-key", true),
            ("apiKey", true),
            ("API_KEY", true),
            ("APIKey", true),
            ("x-api-key-2", true),
            ("security-code", true),
            ("private_key", true),
            ("access-key", true),
            ("credit_card_number", true),
            ("user_pw", true),
            ("PASSWORD_2", true),
            ("Pass-Word", true),
            ("pwd1", true),
            ("auth_code", true),
            ("one-time-code", true),
            ("Verification code", true),
            ("2fa", true),
            ("csc", true),
            ("Passwort", true),
            ("recovery-code", true),
            ("signupCredential", true),
            ("coupon code", false),
            ("promo_code", false),
            ("zip code", false),
            ("username", false),
            ("display name", false),
            ("shippingMethod", false),
        ];
        for (hint, secret) in cases {
            let t = traits("text", "", hint);
            assert_eq!(t.looks_secret(), *secret, "{hint}");
            let mut r = recorded(&[]);
            for key in ["k", "3", "y"] {
                r.begin_command(
                    "press",
                    &json!({ "action": "press", "key": key }),
                    None,
                    Some(&t),
                );
            }
            for (i, key) in ["k", "3", "y"].iter().enumerate() {
                assert_eq!(r.commands[i].1["key"] == REDACTED, *secret, "{hint} {key}");
            }
            if *secret {
                assert_withheld(&mut r, "k3y");
            } else {
                assert_kept(&mut r, "k3y");
            }
        }
    }

    #[test]
    fn compound_credential_field_names_redact_keys_on_every_key_action() {
        for hint in [
            "userPassword",
            "password2",
            "api_token_value",
            "api_key",
            "security-code",
        ] {
            // As read from a custom field: the host's name comes first, then
            // the plain input inside it.
            for t in [
                traits("text", "", hint),
                traits("text", "", &format!("{hint} value")),
            ] {
                for action in ["press", "keydown", "keyboard", "input_keyboard"] {
                    let mut r = recorded(&[]);
                    for key in ["k", "3", "y"] {
                        let cmd = match action {
                            "keyboard" => json!({
                                "action": action, "eventType": "keyDown",
                                "key": key, "code": format!("Key{key}"), "text": key,
                            }),
                            "input_keyboard" => json!({
                                "action": action, "type": "keyDown",
                                "key": key, "code": format!("Key{key}"), "text": key,
                            }),
                            _ => json!({ "action": action, "key": key }),
                        };
                        r.begin_command(action, &cmd, None, Some(&t));
                    }
                    for (i, (_, cmd)) in r.commands.iter().enumerate() {
                        assert_eq!(cmd["key"], REDACTED, "{hint} {action} {i}: {cmd}");
                        assert_eq!(cmd["redacted"], true, "{hint} {action} {i}");
                    }
                    let stored = serde_json::to_string(&r.commands).unwrap();
                    assert!(!stored.contains("\"k\""), "{hint} {action}: {stored}");
                    assert_eq!(r.key_buffer(), "k3y", "{hint} {action}");
                    assert_withheld(&mut r, "k3y");
                }
            }
        }
    }

    #[test]
    fn password_type_and_credential_autocomplete_redact_keys_whatever_the_name() {
        // (type, autocomplete, secret)
        let cases: &[(&str, &str, bool)] = &[
            ("password", "", true),
            ("PASSWORD", "off", true),
            (" password ", "", true),
            ("text", "current-password", true),
            ("text", "section-login new-password", true),
            ("text", "Current-Password", true),
            ("text", "one-time-code", true),
            ("tel", "cc-number", true),
            ("text", "cc-csc", true),
            ("text", "username", false),
            ("email", "email", false),
            ("search", "off", false),
        ];
        for (input_type, autocomplete, secret) in cases {
            // The name says nothing, so only the type or autocomplete decides.
            let t = traits(input_type, autocomplete, "field1 q");
            assert_eq!(t.looks_secret(), *secret, "{input_type} {autocomplete}");
            let mut r = recorded(&[]);
            for (action, key) in [("keydown", "z"), ("keyup", "z"), ("press", "9")] {
                r.begin_command(
                    action,
                    &json!({ "action": action, "key": key }),
                    None,
                    Some(&t),
                );
            }
            for (i, (_, cmd)) in r.commands.iter().enumerate() {
                assert_eq!(
                    cmd["key"] == REDACTED,
                    *secret,
                    "{input_type} {autocomplete} {i}"
                );
            }
            if *secret {
                assert_withheld(&mut r, "z9");
            } else {
                assert_kept(&mut r, "z9");
            }
        }
        // Focus in a frame or shadow root that could not be read is treated
        // as a secret field.
        let opaque = FieldTraits {
            opaque: true,
            ..traits("", "", "")
        };
        assert!(opaque.looks_secret());
    }

    #[test]
    fn raw_key_events_into_a_secret_field_are_redacted() {
        for (action, event_field) in [("keyboard", "eventType"), ("input_keyboard", "type")] {
            for secret in [true, false] {
                let t = if secret {
                    traits("password", "", "")
                } else {
                    traits("search", "", "q")
                };
                let mut r = recorded(&[]);
                for (event, key, code, text) in [
                    ("keyDown", "h", "KeyH", Some("h")),
                    ("keyUp", "h", "KeyH", None),
                    ("keyDown", "x", "KeyX", Some("x")),
                    ("keyDown", "Backspace", "Backspace", None),
                    ("keyDown", "i", "KeyI", None),
                    ("keyUp", "i", "KeyI", None),
                ] {
                    let mut cmd = json!({ "action": action, "key": key, "code": code });
                    cmd[event_field] = json!(event);
                    if let Some(text) = text {
                        cmd["text"] = json!(text);
                    }
                    r.begin_command(action, &cmd, None, Some(&t));
                }
                let stored = serde_json::to_string(&r.commands).unwrap();
                if secret {
                    for value in ["\"h\"", "KeyH", "\"x\"", "KeyX", "\"i\"", "KeyI"] {
                        assert!(!stored.contains(value), "{action}: {stored}");
                    }
                    assert_eq!(r.key_buffer(), "hi", "{action}");
                    assert_withheld(&mut r, "hi");
                } else {
                    assert!(stored.contains("KeyH"), "{action}: {stored}");
                    assert_kept(&mut r, "hi");
                }
            }
        }
    }

    #[test]
    fn a_passive_raw_key_event_into_an_unread_field_fails_closed() {
        for cmd in [
            json!({ "action": "input_keyboard", "type": "keyDown", "key": "a", "text": "a" }),
            json!({ "action": "keyboard", "eventType": "keyDown", "key": "a", "text": "a" }),
        ] {
            let mut r = FlowRecorder::default();
            r.begin_passive(Some("https://www.example.com.ar/".to_string()));
            let action = cmd["action"].as_str().unwrap().to_string();
            let seq = r.begin_command(&action, &cmd, None, None).unwrap();
            assert!(r.unknown_secret_seqs.contains(&seq), "{action}");
            assert!(r.touched_secret(), "{action}");
        }
    }

    #[test]
    fn a_camel_case_selector_names_a_secret_field_for_fill() {
        let mut r = recorded(&[]);
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#otpInput", "value": "481516" }),
            None,
            None,
        );
        assert_eq!(r.commands[0].1["value"], REDACTED);
        assert_withheld(&mut r, "481516");
    }

    fn with_timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("did not finish: the expansion loops")
    }

    #[test]
    fn a_response_value_with_its_own_reference_expands_once_and_ends() {
        let out = with_timeout(|| {
            let bodies = HashMap::from([("a".to_string(), json!({ "v": "{{@a.v}}", "w": "ok" }))]);
            let req = PreparedRequest {
                method: "PUT".to_string(),
                write: true,
                body: Some("x={{@a.v}}&y={{@a.w}}".to_string()),
                ..prepared("s2r1")
            };
            let one = req.resolve(&bodies).unwrap().body.unwrap();
            let req = PreparedRequest {
                body: Some("{{@a.w}}{{@a.v}}".to_string()),
                ..req
            };
            (one, req.resolve(&bodies).unwrap().body.unwrap())
        });
        assert_eq!(out.0, "x=%7B%7B%40a.v%7D%7D&y=ok");
        assert_eq!(out.1, "ok{{@a.v}}");
    }

    #[test]
    fn a_param_value_with_placeholder_text_is_inserted_literally() {
        let flow = flow_of(json!({
            "params": [
                { "name": "a", "example": "{{b}}" },
                { "name": "b", "example": "X" },
                { "name": "c", "example": "{{@s1r1.id}}" }
            ],
            "output": "s1r1",
            "writes": [{ "id": "s1r1", "method": "PUT", "kind": "explicit" }],
            "steps": [{ "requests": [{ "id": "s1r1", "method": "PUT", "url": "https://a.test/x",
                "body": "{{a}}-{{b}}-{{c}}" }] }]
        }));
        let sent = prepare_all(&flow, &[]).unwrap();
        assert_eq!(sent[0].body.as_deref(), Some("{{b}}-X-{{@s1r1.id}}"));
        // A value that looks like a reference is data, not a reference.
        let bodies = HashMap::from([("s1r1".to_string(), json!({ "id": "7" }))]);
        let resolved = sent[0].resolve(&bodies).unwrap();
        assert_eq!(resolved.body.as_deref(), Some("{{b}}-X-{{@s1r1.id}}"));
        let missing = flow_of(json!({
            "output": "s1r1",
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/{{nope}}" }] }]
        }));
        assert!(prepare_all(&missing, &[])
            .err()
            .unwrap()
            .contains("missing --param nope"));
    }

    #[test]
    fn a_graphql_operation_with_a_placeholder_is_a_write() {
        for body in [
            r#"{"query":"{{op}} X { a }"}"#,
            r#"[{"query":"query A { a }"},{"query":"query B { {{@s1r1.f}} }"}]"#,
        ] {
            assert!(is_write("POST", Some(body)), "{body}");
        }
        assert!(!is_write(
            "POST",
            Some(r#"{"query":"query X { a }","variables":{"q":"{{q}}"}}"#)
        ));
    }

    #[test]
    fn a_param_cannot_turn_a_saved_query_into_a_mutation() {
        let flow = flow_of(json!({
            "params": [{ "name": "op", "example": "query" }],
            "output": "s1r1", "writes": [],
            "steps": [{ "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/graphql",
                "body": "{\"query\":\"{{op}} X { a }\"}" }] }]
        }));
        let err = prepare_all(
            &flow,
            &[("op".to_string(), "mutation Y { buy }".to_string())],
        )
        .err()
        .unwrap();
        assert!(err.contains("s1r1") && err.contains("write"), "{err}");
    }

    #[test]
    fn a_param_cannot_put_a_mutating_segment_in_a_read_url() {
        let flow = flow_of(json!({
            "params": [{ "name": "id", "example": "42" }],
            "output": "s1r1", "writes": [],
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/items/{{id}}" }] }]
        }));
        assert!(prepare_all(&flow, &[]).is_ok());
        let err = prepare_all(&flow, &[("id".to_string(), "delete".to_string())])
            .err()
            .unwrap();
        assert!(err.contains("s1r1") && err.contains("write"), "{err}");
        let req = PreparedRequest {
            url: "https://a.test/items/{{@a.id}}".to_string(),
            write: false,
            ..prepared("s2r1")
        };
        let bodies = HashMap::from([("a".to_string(), json!({ "id": "remove" }))]);
        assert!(req.resolve(&bodies).err().unwrap().contains("write"));
    }

    #[test]
    fn a_flow_without_an_output_gates_every_write_it_sends() {
        for output in [json!(null), json!("")] {
            let mut v = json!({
                "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
                "steps": [{ "requests": [
                    { "id": "s1r1", "method": "POST", "url": "https://a.test/cart" },
                    { "id": "s1r2", "method": "GET", "url": "https://a.test/items" }
                ] }]
            });
            if !output.is_null() {
                v["output"] = output;
            }
            let flow = flow_of(v);
            let sent: Vec<String> = prepare(&flow, &[])
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect();
            assert_eq!(sent, vec!["s1r1", "s1r2"]);
            assert_eq!(write_ids(&flow), vec!["s1r1"]);
        }
    }

    #[test]
    fn an_empty_dependency_does_not_empty_a_nonempty_output() {
        let mut flow = flow_of(json!({
            "name": "f", "origin": "site.example", "output": "s2r1",
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }],
        }));
        let dependency = TierResult {
            id: "s1r1".to_string(),
            empty: true,
            body: Some(json!({ "payload": {} })),
            ..result(Tier::Http, true, Some(200), false, None)
        };
        let output = TierResult {
            id: "s2r1".to_string(),
            step: 2,
            body: Some(json!({ "items": [{ "id": 7 }] })),
            ..result(Tier::Http, true, Some(200), false, None)
        };
        let out = finish_run(
            &mut flow,
            &[dependency, output],
            "now",
            1,
            &Shape::default(),
        );
        assert_eq!(out["data"]["items"][0]["id"], 7, "{out}");
        assert!(out.get("empty").is_none(), "{out}");
    }

    #[test]
    fn a_form_param_is_encoded_into_its_field() {
        let flow = flow_of(json!({
            "params": [{ "name": "q", "example": "a" }],
            "output": "s1r1",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/s",
                "headers": { "content-type": "application/x-www-form-urlencoded" },
                "body": "a={{q}}&b=1" }] }]
        }));
        let sent = prepare_all(&flow, &[("q".to_string(), "x&b=2+3 4".to_string())]).unwrap();
        assert_eq!(sent[0].body.as_deref(), Some("a=x%26b%3D2%2B3%204&b=1"));
    }

    fn save_one_post(body: String, form: bool, params: &[(String, String)]) -> Value {
        let mut r = recorder();
        r.tag_now("p");
        let mut e = entry(
            "p",
            "https://api.example.com.ar/s",
            "Fetch",
            "application/json",
            r#"{"items":[{"id":1}]}"#,
        );
        e.method = "POST".to_string();
        if form {
            e.request_headers.push((
                "Content-Type".to_string(),
                "application/x-www-form-urlencoded".to_string(),
            ));
        }
        e.post_data = Some(body);
        let (flow, _) = build_flow_value(SaveInput {
            name: "p",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[e],
            params,
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        flow["steps"][1]["requests"][0].clone()
    }

    #[test]
    fn a_typed_value_with_quotes_backslashes_and_newlines_is_found_in_a_json_body() {
        let value = "a \"b\" \\ c\nd".to_string();
        let body = serde_json::to_string(&json!({ "q": value, "n": 1 })).unwrap();
        let saved = save_one_post(body, false, &[("q".to_string(), value.clone())]);
        let text = saved["body"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["q"], "{{q}}", "{text}");
        assert!(!text.contains("c\\nd"), "{text}");
    }

    #[test]
    fn a_typed_value_is_found_in_its_encoded_form_in_a_form_body() {
        let params = [("q".to_string(), "x&y+1 z".to_string())];
        for body in ["a=x%26y%2B1%20z&b=2", "a=x%26y%2B1+z&b=2"] {
            let saved = save_one_post(body.to_string(), true, &params);
            assert_eq!(saved["body"], "a={{q}}&b=2", "{body}");
        }
    }

    #[test]
    fn save_swaps_a_param_into_a_whole_query_value_and_leaves_the_origin() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "http://127.0.0.1:43613/api/v1/items?qty=1" }),
            None,
            None,
        );
        r.tag_now("items");
        let entries = vec![entry(
            "items",
            "http://127.0.0.1:43613/api/v1/items?qty=1",
            "Fetch",
            "application/json",
            r#"{"items":[{"id":"kettle-1"}]}"#,
        )];
        let params = vec![("qty".to_string(), "1".to_string())];
        let (flow, report) = build_flow_value(SaveInput {
            name: "items",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &entries,
            params: &params,
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        assert_eq!(
            flow["steps"][0]["requests"][0]["url"],
            "http://127.0.0.1:43613/api/v1/items?qty={{qty}}"
        );
        assert_eq!(report["params"], json!(["qty"]));
    }

    #[test]
    fn a_replay_swaps_a_param_only_where_its_value_stands_whole() {
        let flow = navigating_flow(
            "http://127.0.0.1:43613/",
            json!([{ "command": { "action": "navigate", "url": "http://127.0.0.1:43613/api/v1/items?qty=1" } }]),
            json!([{ "name": "qty", "example": "1" }]),
        );
        let cmds = replay_commands(&flow, &[("qty".to_string(), "2".to_string())]).unwrap();
        assert_eq!(cmds[0]["url"], "http://127.0.0.1:43613/api/v1/items?qty=2");
        // A value that only stands inside a longer one cannot be swapped, so
        // the replay refuses instead of sending the recorded value.
        let inside = navigating_flow(
            "https://a.test/",
            json!([{ "command": { "action": "fill", "selector": "#t", "value": "14011" } }]),
            json!([{ "name": "theater", "example": "401" }]),
        );
        let err =
            replay_commands(&inside, &[("theater".to_string(), "402".to_string())]).unwrap_err();
        assert!(err.contains("is not in the recorded commands"), "{err}");
        let exact = navigating_flow(
            "https://a.test/",
            json!([{ "command": { "action": "fill", "selector": "#t", "value": "401" } }]),
            json!([{ "name": "theater", "example": "401" }]),
        );
        let cmds = replay_commands(&exact, &[("theater".to_string(), "402".to_string())]).unwrap();
        assert_eq!(cmds[1]["value"], "402");
    }

    #[test]
    fn a_replay_probes_and_renders_the_same_swaps() {
        // Two params share a value that stands twice in the path: the probe
        // reads the whole swap list, so it sees the placeholders a replay fills.
        let flow = navigating_flow(
            "https://a.test/",
            json!([{ "command": { "action": "navigate", "url": "https://a.test/route/NYC/NYC" } }]),
            json!([
                { "name": "from", "example": "NYC" },
                { "name": "to", "example": "NYC" }
            ]),
        );
        let cmds = replay_commands(
            &flow,
            &[
                ("from".to_string(), "Boston".to_string()),
                ("to".to_string(), "Denver".to_string()),
            ],
        )
        .unwrap();
        assert_eq!(cmds[0]["url"], "https://a.test/route/Boston/Denver");
    }

    #[test]
    fn a_param_never_rewrites_the_verb_of_a_command() {
        let flow = navigating_flow(
            "https://a.test/",
            json!([{ "command": { "action": "fill", "selector": "#q", "value": "fill" } }]),
            json!([{ "name": "kind", "example": "fill" }]),
        );
        let cmds = replay_commands(&flow, &[("kind".to_string(), "click".to_string())]).unwrap();
        assert_eq!(cmds[1]["action"], "fill");
        assert_eq!(cmds[1]["value"], "click");
    }

    #[test]
    fn a_referer_is_templatized_and_bound_as_a_url() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.test/" }),
            None,
            None,
        );
        r.tag_now("api");
        let mut api = entry(
            "api",
            "https://app.test/api/search?q=hello%20world",
            "Fetch",
            "application/json",
            r#"{"r":[]}"#,
        );
        api.request_headers.push((
            "Referer".to_string(),
            "https://app.test/search?q=hello%20world".to_string(),
        ));
        let params = vec![("q".to_string(), "hello world".to_string())];
        let (flow, _) = build_flow_value(SaveInput {
            name: "t",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[api],
            params: &params,
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        assert_eq!(
            flow["steps"][0]["requests"][0]["headers"]["Referer"],
            "https://app.test/search?q={{q}}"
        );
        let sent = prepare_all(
            &flow_of(flow),
            &[("q".to_string(), "hello world".to_string())],
        )
        .unwrap();
        let referer = sent[0]
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
            .unwrap();
        assert_eq!(referer.1, "https://app.test/search?q=hello%20world");
        assert!(!referer.1.contains(' '));
    }

    #[test]
    fn a_save_refuses_a_param_that_fills_no_field() {
        let save = |params: &[(String, String)]| {
            let mut r = FlowRecorder::default();
            r.begin_capture(None);
            r.begin_command(
                "navigate",
                &json!({ "action": "navigate", "url": "https://api.example.com.ar/items" }),
                None,
                None,
            );
            r.tag_now("items");
            let entries = vec![entry(
                "items",
                "https://api.example.com.ar/items/kettle?q=kettle",
                "Fetch",
                "application/json",
                r#"{"items":[]}"#,
            )];
            build_flow_value(SaveInput {
                name: "items",
                recorder: &r,
                commands: &r.commands,
                description: None,
                entries: &entries,
                params,
                output: None,
                created_at: String::new(),
                login_wall: false,
                local_names: &[],
            })
        };
        let inside = save(&[("term".to_string(), "kett".to_string())]).unwrap_err();
        assert!(
            inside.contains("only recorded inside a longer value"),
            "{inside}"
        );
        let missing = save(&[("term".to_string(), "zzz".to_string())]).unwrap_err();
        assert!(
            missing.contains("was not recorded as a whole path segment"),
            "{missing}"
        );
        assert!(save(&[("q".to_string(), "kettle".to_string())]).is_ok());
    }

    #[test]
    fn a_param_only_in_a_referer_or_a_command_fills_nothing() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.test/" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#q", "value": "tea" }),
            None,
            Some(&traits("text", "", "q")),
        );
        r.tag_now("search");
        let mut search = entry(
            "search",
            "https://app.test/api/search",
            "Fetch",
            "application/json",
            r#"{"hits":[]}"#,
        );
        search.method = "POST".to_string();
        search.post_data = Some(r#"{"params":"query=tea&hitsPerPage=20"}"#.to_string());
        search
            .request_headers
            .push(("Referer".to_string(), "https://app.test/?q=tea".to_string()));
        let params = vec![("q".to_string(), "tea".to_string())];
        let err = build_flow_value(SaveInput {
            name: "search",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[search],
            params: &params,
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap_err();
        assert!(err.contains("only recorded inside a longer value"), "{err}");
    }

    #[test]
    fn a_typed_value_embedded_inside_a_longer_request_value_refuses_to_save() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.test/" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#email", "value": "alice@example.com" }),
            None,
            Some(&traits("email", "", "email")),
        );
        r.tag_now("lookup");
        let mut lookup = entry(
            "lookup",
            "https://app.test/api/lookup",
            "Fetch",
            "application/json",
            r#"{"hits":[]}"#,
        );
        lookup.method = "POST".to_string();
        lookup.post_data = Some(r#"{"filter":"user:alice@example.com"}"#.to_string());
        let err = build_flow_value(SaveInput {
            name: "lookup",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[lookup],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap_err();
        assert!(err.contains("typed param email"), "{err}");
        assert!(err.contains("only recorded inside a longer value"), "{err}");
        assert!(
            !err.contains("alice@example.com"),
            "value must not leak: {err}"
        );
    }

    #[test]
    fn a_typed_pii_value_surviving_in_a_second_request_refuses_to_save() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.test/" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#email", "value": "alice@example.com" }),
            None,
            Some(&traits("email", "", "email")),
        );
        r.tag_now("check");
        let check = entry(
            "check",
            "https://app.test/api/check?email=alice%40example.com",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        r.tag_now("audit");
        let mut audit = entry(
            "audit",
            "https://app.test/api/audit",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        audit.method = "POST".to_string();
        audit.post_data = Some(r#"{"note":"user:alice@example.com"}"#.to_string());
        let err = build_flow_value(SaveInput {
            name: "audit",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[check, audit],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap_err();
        assert!(err.contains("typed param email"), "{err}");
        assert!(!err.contains("alice@example.com"), "{err}");

        // Even when an explicit `--param` also names the typed email and one
        // request parameterizes it, a composite query/form occurrence still
        // refuses to save (including lowercase percent-encoding).
        let mut r2 = FlowRecorder::default();
        r2.begin_capture(None);
        r2.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.test/" }),
            None,
            None,
        );
        r2.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#email", "value": "alice@example.com" }),
            None,
            Some(&traits("email", "", "email")),
        );
        r2.tag_now("q1");
        let q1 = entry(
            "q1",
            "https://app.test/api/check?contact=alice%40example.com",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        r2.tag_now("q2");
        let mut q2 = entry(
            "q2",
            "https://app.test/api/search?filter=email%3aalice%40example.com",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        q2.method = "POST".to_string();
        q2.post_data = Some("filter=user%3aalice%40example.com".to_string());
        let explicit = vec![("contact".to_string(), "alice@example.com".to_string())];
        let err2 = build_flow_value(SaveInput {
            name: "audit",
            recorder: &r2,
            commands: &r2.commands,
            description: None,
            entries: &[q1, q2],
            params: &explicit,
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap_err();
        assert!(err2.contains("typed param contact"), "{err2}");
        assert!(!err2.contains("alice@example.com"), "{err2}");
    }

    #[test]
    fn a_benign_typed_word_inside_an_unrelated_path_word_still_saves() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://app.test/" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#q", "value": "tea" }),
            None,
            Some(&traits("text", "", "q")),
        );
        r.tag_now("search");
        let search = entry(
            "search",
            "https://app.test/api/search?q=tea",
            "Fetch",
            "application/json",
            r#"{"items":[{"id":1}]}"#,
        );
        r.tag_now("team");
        let team = entry(
            "team",
            "https://app.test/api/team/members",
            "Fetch",
            "application/json",
            r#"{"members":[]}"#,
        );
        let (flow, _) = build_flow_value(SaveInput {
            name: "search",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[search, team],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .expect("benign substring in /api/team must not block save");
        assert!(flow.to_string().contains("?q={{q}}"), "{flow}");
    }

    #[test]
    fn a_replay_keeps_a_recorded_value_where_the_run_leaves_it() {
        let flow = navigating_flow(
            "https://a.test/",
            json!([{ "command": { "action": "navigate", "url": "https://a.test/route/NYC/NYC" } }]),
            json!([
                { "name": "from", "example": "NYC" },
                { "name": "to", "example": "NYC" }
            ]),
        );
        // Only `to` changes: `from` keeps the recorded value in its own segment.
        let cmds = replay_commands(&flow, &[("to".to_string(), "Denver".to_string())]).unwrap();
        assert_eq!(cmds[0]["url"], "https://a.test/route/NYC/Denver");
    }

    fn post_flow(headers: Value, body: &str) -> Flow {
        flow_of(json!({
            "params": [{ "name": "q", "example": "x" }],
            "output": "s1r1",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/s",
                "headers": headers, "body": body }] }]
        }))
    }

    #[test]
    fn a_form_shaped_body_without_a_form_content_type_keeps_one_field_per_param() {
        for headers in [
            json!({ "content-type": "text/plain;charset=UTF-8" }),
            json!({}),
        ] {
            let flow = post_flow(headers, "a={{q}}&b=1");
            let sent = prepare_all(&flow, &[("q".to_string(), "a&b=c".to_string())]).unwrap();
            assert_eq!(sent[0].body.as_deref(), Some("a=a%26b%3Dc&b=1"));
        }
    }

    #[test]
    fn a_value_that_could_break_a_multipart_or_raw_body_is_refused() {
        let multipart =
            "--XyZ\r\nContent-Disposition: form-data; name=\"f\"\r\n\r\n{{q}}\r\n--XyZ--\r\n";
        let flow = post_flow(
            json!({ "content-type": "multipart/form-data; boundary=XyZ" }),
            multipart,
        );
        let refused = |flow: &Flow, value: &str| {
            prepare_all(flow, &[("q".to_string(), value.to_string())])
                .err()
                .unwrap_or_default()
        };
        assert!(refused(&flow, "v\r\n--XyZ\r\nContent-Disposition: x").contains("line break"));
        assert!(refused(&flow, "has XyZ inside").contains("boundary"));
        assert!(prepare_all(&flow, &[("q".to_string(), "plain".to_string())]).is_ok());
        // Without the header the shape still says multipart.
        let bare = post_flow(json!({}), multipart);
        assert!(refused(&bare, "a\nb").contains("line break"));
        // Plain text and header values take no line break either.
        let text = post_flow(json!({ "content-type": "text/plain" }), "hello {{q}}");
        assert!(refused(&text, "a\nb").contains("line break"));
        assert!(prepare_all(&text, &[("q".to_string(), "a b".to_string())]).is_ok());
        let header = flow_of(json!({
            "params": [{ "name": "q", "example": "x" }], "output": "s1r1",
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/s",
                "headers": { "x-q": "{{q}}" } }] }]
        }));
        // A header with a refused value is dropped, never sent with a line break.
        let sent = prepare_all(&header, &[("q".to_string(), "a\r\nX: 1".to_string())]).unwrap();
        assert!(sent[0].headers.is_empty());
    }

    #[test]
    fn a_reference_cannot_turn_a_read_into_a_write() {
        let req = PreparedRequest {
            body: Some(r#"{"query":"{{@a.op}} X { a }"}"#.to_string()),
            method: "POST".to_string(),
            write: false,
            ..prepared("s2r1")
        };
        let bodies = HashMap::from([("a".to_string(), json!({ "op": "mutation Y { buy }" }))]);
        assert!(req.resolve(&bodies).err().unwrap().contains("write"));
        let ok = HashMap::from([("a".to_string(), json!({ "op": "query" }))]);
        assert!(req.resolve(&ok).is_ok());
    }

    #[test]
    fn save_keeps_a_graphql_operation_literal_and_templatizes_variables() {
        let mut r = recorder();
        r.tag_now("gql");
        let mut e = entry(
            "gql",
            "https://api.example.com.ar/graphql",
            "Fetch",
            "application/json",
            r#"{"data":{"search":[{"id":1}]}}"#,
        );
        e.method = "POST".to_string();
        e.post_data = Some(
            r#"{"query":"query S($t:String){ search(term:\"kettle\", t:$t){ id } }","variables":{"t":"kettle"}}"#
                .to_string(),
        );
        let params = vec![("product".to_string(), "kettle".to_string())];
        let (flow, _) = build_flow_value(SaveInput {
            name: "g",
            recorder: &r,
            commands: &r.commands,
            description: None,
            entries: &[e],
            params: &params,
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let body: Value =
            serde_json::from_str(flow["steps"][1]["requests"][0]["body"].as_str().unwrap())
                .unwrap();
        assert!(body["query"].as_str().unwrap().contains("kettle"));
        assert!(!body["query"].as_str().unwrap().contains("{{"));
        assert_eq!(body["variables"]["t"], "{{product}}");
        assert_eq!(flow["writes"], json!([]));
    }

    #[test]
    fn a_request_is_a_write_exactly_when_the_writes_list_says_so() {
        let flow = flow_of(json!({
            "output": "s1r2",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "command": {}, "requests": [
                { "id": "s1r1", "method": "POST", "url": "https://a.test/cart" },
                { "id": "s1r2", "method": "GET", "url": "https://a.test/items" }
            ] }]
        }));
        let prepared = prepare_all(&flow, &[]).unwrap();
        assert_eq!(
            prepared.iter().map(|r| r.write).collect::<Vec<_>>(),
            vec![true, false]
        );
        // The file has no second flag to disagree with the list.
        let mut with_flag = serde_json::to_value(&flow).unwrap();
        with_flag["steps"][0]["requests"][0]["write"] = json!(false);
        assert!(serde_json::from_value::<Flow>(with_flag).is_err());
    }

    fn attempt_result(
        tier: Tier,
        status: Option<u16>,
        reason: &str,
        drift: bool,
        stop: Option<Stop>,
        retry_after: Option<&str>,
    ) -> TierResult {
        TierResult {
            reason: Some(reason.to_string()),
            retry_after: retry_after.map(String::from),
            ..result(tier, false, status, drift, stop)
        }
    }

    #[test]
    fn a_run_outcome_names_what_stopped_the_run() {
        // (results, flow name, expected message, expected data status)
        let cases: Vec<(Vec<TierResult>, &str, Option<&str>)> = vec![
            (
                vec![attempt_result(Tier::Http, Some(429), "HTTP 429", false, Some(Stop::RateLimited), Some("17"))],
                "flow 'cart' step 1 (http): HTTP 429; retry after 17. Wait before rerunning",
                Some("rate_limited"),
            ),
            (
                vec![attempt_result(Tier::Http, Some(401), "HTTP 401", false, Some(Stop::AuthExpired), None)],
                "flow 'cart' step 1 (http): HTTP 401. Sign in again in the browser, then rerun",
                Some("auth_expired"),
            ),
            (
                vec![attempt_result(
                    Tier::Http,
                    Some(401),
                    "HTTP 401: the session is signed out or lacks access; no browser session is open",
                    false,
                    Some(Stop::SessionRequired),
                    None,
                )],
                "flow 'cart' step 1 (http): HTTP 401: the session is signed out or lacks access; no browser session is open. Open the site in a signed-in session (`agent-browser open <url>`, or `--profile`/`--state`), then rerun",
                Some("session_required"),
            ),
            (
                vec![
                    attempt_result(Tier::Http, Some(401), "soft", true, None, None),
                    attempt_result(Tier::Page, Some(403), "soft", true, None, None),
                ],
                "flow 'cart' step 1 (page): soft. The flow cannot send the credential this request needs; use the page UI for this task",
                Some("credential_not_sendable"),
            ),
            (
                vec![attempt_result(Tier::Http, None, "sent, no answer", false, Some(Stop::OutcomeUnknown), None)],
                "flow 'cart' step 1 (http): sent, no answer. Check the site before rerunning; the write is not sent again",
                Some("outcome_unknown"),
            ),
        ];
        for (results, tail, status) in cases {
            let outcome = RunOutcome::stopped(&results).expect("a stop");
            let message = outcome.message("cart");
            assert!(message.ends_with(tail), "{message}");
            assert!(message.starts_with(status.unwrap()), "{message}");
            assert_eq!(outcome.data("cart").unwrap()["status"], status.unwrap());
        }
        let fine = vec![result(Tier::Http, true, Some(200), false, None)];
        assert_eq!(RunOutcome::stopped(&fine), None);
    }

    #[test]
    fn a_failed_run_says_drift_or_rejected_params() {
        let flow = flow_of(json!({ "params": [{ "name": "q", "example": "kettle" }] }));
        let drift = vec![
            attempt_result(
                Tier::Http,
                Some(200),
                "response is not JSON",
                true,
                None,
                None,
            ),
            attempt_result(Tier::Page, None, "skipped", true, None, None),
        ];
        let outcome = RunOutcome::failed(&drift, &flow);
        assert_eq!(
            outcome.message("f"),
            "flow 'f' failed at step 1 (http: response is not JSON; page: skipped). The flow is now marked unverified; drive the browser for this task instead"
        );
        assert_eq!(outcome.data("f"), None);
        let rejected = vec![attempt_result(
            Tier::Http,
            Some(400),
            "HTTP 400",
            false,
            None,
            None,
        )];
        assert_eq!(
            RunOutcome::failed(&rejected, &flow).message("f"),
            "flow 'f' failed at step 1: HTTP 400. The site likely rejected the param values; the recorded run used q=kettle"
        );
        let unreachable = vec![attempt_result(
            Tier::Http,
            None,
            "request failed",
            false,
            None,
            None,
        )];
        assert_eq!(
            RunOutcome::failed(&unreachable, &flow).message("f"),
            "flow 'f' failed at step 1: request failed"
        );
    }

    #[test]
    fn a_request_belongs_to_the_command_running_when_it_started() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        let click = json!({ "action": "click", "selector": "#a" });
        r.begin_command_at(100.0, "click", &click, None, None);
        r.begin_command_at(101.0, "click", &click, None, None);
        // Read after the second command began, but started during the first.
        r.tag("late", 100.5);
        r.tag("second", 101.5);
        r.tag("before", 99.0);
        assert_eq!(r.request_tags.get("late"), Some(&1));
        assert_eq!(r.request_tags.get("second"), Some(&2));
        assert_eq!(r.request_tags.get("before"), None);
        // A command that is not recorded owns the requests that start in it.
        r.untag_current();
        r.tag("unrecorded", f64::MAX);
        assert_eq!(r.request_tags.get("unrecorded"), None);
    }

    #[test]
    fn a_body_with_unfilled_references_matches_on_the_request_alone() {
        let mut sent = entry(
            "w",
            "https://api.site.example/cart",
            "Fetch",
            "application/json",
            "{}",
        );
        sent.method = "POST".to_string();
        sent.post_data = Some(r#"{"id":7,"csrf":"tok"}"#.to_string());
        let want = PreparedRequest {
            method: "POST".to_string(),
            url: "https://api.site.example/cart".to_string(),
            body: Some(r#"{"id":7,"csrf":"{{@s1r1.csrf}}"}"#.to_string()),
            ..prepared("s2r1")
        };
        assert!(replay_lookup(&[sent.clone()], &want).is_ok());
        let filled = PreparedRequest {
            body: Some(r#"{"csrf":"other","id":7}"#.to_string()),
            ..want
        };
        assert!(replay_lookup(&[sent], &filled).is_err());
    }

    fn signed_request(id: &str) -> PreparedRequest {
        let mut req = prepared(id);
        req.headers
            .push(("X-Ts".to_string(), "1730000000".to_string()));
        req
    }

    fn denied_attempt(req: &PreparedRequest, tier: Tier, status: u16) -> TierResult {
        tier_result(req, tier, Instant::now(), Ok((status, "{}".to_string())))
    }

    #[test]
    fn a_signed_request_denied_on_http_or_page_falls_to_the_next_tier() {
        let req = signed_request("s1r1");
        for tier in [Tier::Http, Tier::Page] {
            let r = denied_attempt(&req, tier, 401);
            assert_eq!(r.stop, None, "{tier:?}");
            assert!(r.drift, "{tier:?}");
        }
        let http = denied_attempt(&req, Tier::Http, 403);
        let page = denied_attempt(&req, Tier::Page, 403);
        // No replay available: the run reports the signature.
        let outcome = RunOutcome::stopped(&[http.clone(), page.clone()]).unwrap();
        assert!(
            matches!(
                outcome,
                RunOutcome::Stopped {
                    stop: Stop::RequestSigned,
                    ..
                }
            ),
            "{outcome:?}"
        );
        // The replay got a real 401 with the site's own signing: signed out.
        let replay = denied_attempt(&req, Tier::Replay, 401);
        assert_eq!(replay.stop, Some(Stop::AuthExpired));
        let outcome = RunOutcome::stopped(&[http, page, replay]).unwrap();
        assert!(
            matches!(
                outcome,
                RunOutcome::Stopped {
                    stop: Stop::AuthExpired,
                    ..
                }
            ),
            "{outcome:?}"
        );
    }

    /// A denial as the tier that sent the request reports it.
    fn denied_by(tier: Tier, status: u16, req: &PreparedRequest) -> TierResult {
        tier_result(req, tier, Instant::now(), Ok((status, "{}".to_string())))
    }

    #[test]
    fn a_denial_with_no_session_open_asks_for_a_session() {
        let req = prepared("s1r1");
        let hints = [
            (
                SessionKind::None,
                "; no browser session is open".to_string(),
            ),
            (
                SessionKind::Other,
                "; the open session is not a Chrome DevTools Protocol session, so its cookies are not sent".to_string(),
            ),
        ];
        for status in [401, 403] {
            for (kind, hint) in &hints {
                let cold = denied_by(Tier::Http, status, &req);
                assert_eq!(cold.stop, Some(Stop::AuthExpired), "{status}");
                let r = require_session(cold, *kind, None, false);
                assert_eq!(r.stop, Some(Stop::SessionRequired), "{status} {kind:?}");
                assert_eq!(r.status, Some(status));
                assert_eq!(r.soft_stop, None);
                assert!(!r.drift, "{status} {kind:?}");
                let reason = r.reason.unwrap_or_default();
                assert!(reason.starts_with(&format!("HTTP {}", status)), "{reason}");
                assert!(reason.ends_with(hint), "{kind:?}: {reason}");
            }
        }
        // A CDP session was asked for its cookies, so the denial is about the session.
        for status in [401, 403] {
            let open = denied_by(Tier::Http, status, &req);
            let before = open.reason.clone().unwrap_or_default();
            let r = require_session(open, SessionKind::Cdp, None, false);
            assert_eq!(r.stop, Some(Stop::AuthExpired), "{status}");
            assert!(!r.drift);
            assert_eq!(r.reason.as_deref(), Some(before.as_str()), "{status}");
        }
        // A configured identity is named, since loading it is what supplies
        // the session and signing in again is not.
        let cold = denied_by(Tier::Http, 401, &req);
        let r = require_session(cold, SessionKind::None, Some("profile"), false);
        assert_eq!(r.stop, Some(Stop::SessionRequired));
        assert!(
            r.reason
                .as_deref()
                .unwrap_or("")
                .ends_with("; --profile is configured but not loaded"),
            "{:?}",
            r.reason
        );
        // A browser this run launched has no session of the user's, so a denial
        // there, even at the HTTP tier the next request starts from, is a
        // missing session. A configured identity in that browser is the user's
        // own session, so its denial stays an expired login.
        for status in [401, 403] {
            let denial = denied_by(Tier::Http, status, &req);
            let launched = require_session(denial.clone(), SessionKind::Cdp, None, true);
            assert_eq!(launched.stop, Some(Stop::SessionRequired), "{status}");
            assert!(
                launched
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .ends_with("(the browser this run launched has no session)"),
                "{status}: {:?}",
                launched.reason
            );
            let configured = require_session(denial, SessionKind::Cdp, Some("profile"), true);
            assert_eq!(configured.stop, Some(Stop::AuthExpired), "{status}");
        }
    }

    #[test]
    fn a_credential_the_file_cannot_send_stays_soft_until_a_tier_supplies_it() {
        let mut req = prepared("s1r1");
        req.expect.stripped_auth = true;
        // Nothing open and nothing configured: the page or the replay may mint
        // a guest token, so the denial stays soft and the run goes on.
        for (kind, identity) in [
            (SessionKind::None, None),
            (SessionKind::None, Some("state")),
            (SessionKind::Other, None),
            (SessionKind::Cdp, None),
        ] {
            for status in [401, 403] {
                let soft = denied_by(Tier::Http, status, &req);
                assert_eq!(soft.stop, None, "{status} {kind:?}");
                assert_eq!(soft.soft_stop, Some(Stop::CredentialNotSendable));
                let r = require_session(soft.clone(), kind, identity, false);
                assert_eq!(r.stop, None, "{status} {kind:?} {identity:?}");
                assert_eq!(
                    r.soft_stop,
                    Some(Stop::CredentialNotSendable),
                    "{status} {kind:?} {identity:?}"
                );
                assert!(r.drift, "{status} {kind:?} {identity:?}");
                assert_eq!(r.reason, soft.reason, "{status} {kind:?}");
            }
        }
        // The same holds for a recorded signature the first tiers cannot make.
        let mut signed = prepared("s1r1");
        signed
            .headers
            .push(("X-Ts".to_string(), "1730000000".to_string()));
        let soft = denied_by(Tier::Http, 401, &signed);
        assert_eq!(soft.soft_stop, Some(Stop::RequestSigned));
        for kind in [SessionKind::None, SessionKind::Other] {
            let r = require_session(soft.clone(), kind, None, false);
            assert_eq!(r.stop, None, "{kind:?}");
            assert_eq!(r.soft_stop, Some(Stop::RequestSigned), "{kind:?}");
        }
    }

    /// A server that answers every request with `status`.
    fn deny_loopback(status: u16) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::sync::atomic::Ordering;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                counted.fetch_add(1, Ordering::SeqCst);
                let reply = format!(
                    "HTTP/1.1 {} Nope\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}",
                    status
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (format!("http://{}", addr), hits)
    }

    /// The tiers over a scripted browser and a real HTTP client, so a run
    /// stops or falls to the replay the way it does in the daemon.
    struct ColdSenders<'a> {
        client: HttpClients,
        flow: &'a Flow,
        browser: &'a mut ScriptBrowser,
        run: Option<ReplayRun>,
    }

    #[async_trait::async_trait]
    impl Senders for ColdSenders<'_> {
        async fn send(
            &mut self,
            tier: Tier,
            req: &PreparedRequest,
            ctx: &SendCtx<'_>,
        ) -> TierResult {
            match tier {
                Tier::Http => http::send(&self.client, self.browser, req, far()).await,
                Tier::Page => tier_result(
                    req,
                    tier,
                    Instant::now(),
                    Err(Failure::skipped("no page".to_string())),
                ),
                Tier::Replay => {
                    replay::send(self.flow, &[], self.browser, &mut self.run, req, ctx, far()).await
                }
            }
        }

        fn replay_ran(&self) -> bool {
            self.run.is_some()
        }
    }

    /// A cold write denied for a credential the file cannot hold still falls
    /// to the replay: a page that mints a guest token answers it there. The
    /// write itself went out once and is never sent again.
    #[test]
    fn a_cold_write_denied_for_its_credential_still_reaches_the_replay() {
        let (url, hits) = deny_loopback(401);
        let flow = flow_of(json!({
            "output": "s1r1",
            "startUrl": url.clone(),
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "command": { "action": "click", "selector": "#add" }, "requests": [
                { "id": "s1r1", "method": "POST", "url": url, "body": "{}",
                  "expect": { "signature": signature(&json!({ "ok": true })), "strippedAuth": true } }] }]
        }));
        let reqs = prepare_all(&flow, &[]).unwrap();
        let mut browser = ScriptBrowser::new(Vec::new(), Vec::new()).cold();
        let results = block_on(async {
            let client = http_client(None, &flow).await.unwrap();
            let mut senders = ColdSenders {
                client,
                flow: &flow,
                browser: &mut browser,
                run: None,
            };
            let check = |_: &PreparedRequest| Ok(());
            run_requests(&flow, &reqs, &mut senders, &check)
                .await
                .unwrap()
        });
        let tiers: Vec<Tier> = results.iter().map(|r| r.tier).collect();
        // The page tier has no tab to run in, so the replay is what answers.
        assert_eq!(
            tiers,
            vec![Tier::Http, Tier::Page, Tier::Replay],
            "{tiers:?}"
        );
        assert_eq!(results[0].stop, None, "a soft denial goes on");
        assert_eq!(results[0].soft_stop, Some(Stop::CredentialNotSendable));
        assert!(results[1].skipped, "the page tier was not tried");
        assert_eq!(results[2].tier, Tier::Replay, "the replay was reached");
        assert!(
            !browser.ran.is_empty(),
            "the replay ran the recorded commands"
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            next_tier(&flow, &reqs[0], &results, &WriteLedger::default()),
            None,
            "the replay's answer ends the request"
        );
    }

    #[test]
    fn a_denial_that_is_not_about_a_session_is_left_alone() {
        let req = prepared("s1r1");
        let cases = [
            (Some(429), Some(Stop::RateLimited)),
            (Some(200), Some(Stop::Blocked)),
            (Some(401), Some(Stop::OutcomeUnknown)),
            (Some(403), Some(Stop::WriteApplied)),
            (None, Some(Stop::AddressRefused)),
        ];
        for (status, stop) in cases {
            let mut result = denied_by(Tier::Http, 401, &req);
            result.status = status;
            result.stop = stop;
            for (kind, identity, launched) in [
                (SessionKind::None, None, false),
                (SessionKind::Other, None, false),
                (SessionKind::Cdp, Some("profile"), true),
            ] {
                let r = require_session(result.clone(), kind, identity, launched);
                assert_eq!(r.stop, stop, "{status:?} {stop:?} {kind:?}");
                assert_eq!(r.reason, result.reason, "{status:?} {stop:?}");
            }
        }
    }

    #[test]
    fn a_route_answer_is_not_a_session_denial() {
        block_on(async {
            let flow = flow_of(json!({ "startUrl": "https://a.test/" }));
            let client = http_client(None, &flow).await.unwrap();
            let req = PreparedRequest {
                url: "https://a.test/api".to_string(),
                ..prepared("s1r1")
            };
            // A mock answers for the page, whatever session is open.
            let mut browser =
                ScriptBrowser::new(Vec::new(), Vec::new())
                    .cold()
                    .routed(RoutedResponse {
                        abort: false,
                        status: 401,
                        body: "{}".to_string(),
                    });
            let r = http::send(&client, &mut browser, &req, far()).await;
            assert_eq!(r.status, Some(401));
            assert_eq!(r.stop, Some(Stop::AuthExpired), "{:?}", r.reason);
        });
    }

    /// A replay denial says what the session it ran in was: a browser this run
    /// launched has no login to lose, while the user's own configured session
    /// can only be signed out again.
    #[test]
    fn a_replay_denial_names_the_session_it_ran_in() {
        let denied_entry = |url: &str, write: bool| {
            let mut denied = entry("p", url, "Fetch", "application/json", "{}");
            denied.status = Some(401);
            if write {
                denied.method = "POST".to_string();
                denied.post_data = Some("{}".to_string());
            }
            denied
        };
        let cases: [(&str, bool, Option<&'static str>, Option<Stop>); 4] = [
            (
                "read in a browser the run launched",
                false,
                None,
                Some(Stop::SessionRequired),
            ),
            (
                "read in the user's configured session",
                false,
                Some("profile"),
                None,
            ),
            (
                "write in a browser the run launched",
                true,
                None,
                Some(Stop::SessionRequired),
            ),
            (
                "write in the user's configured session",
                true,
                Some("restore"),
                None,
            ),
        ];
        for (label, write, identity, expected) in cases {
            let (flow, req, url) = match write {
                true => (
                    flow_of(json!({
                        "output": "s1r1",
                        "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
                        "steps": [{ "command": { "action": "click", "selector": "#add" },
                          "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart",
                            "body": "{}", "expect": { "signature": signature(&json!({ "ok": true })) } }] }]
                    })),
                    PreparedRequest {
                        write: true,
                        method: "POST".to_string(),
                        body: Some("{}".to_string()),
                        url: "https://a.test/cart".to_string(),
                        ..prepared("s1r1")
                    },
                    "https://a.test/cart",
                ),
                false => (
                    flow_of(json!({
                        "output": "s1r1",
                        "steps": [{ "command": { "action": "click", "selector": "#go" },
                          "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/api",
                            "expect": { "signature": signature(&json!({ "ok": true })) } }] }]
                    })),
                    PreparedRequest {
                        url: "https://a.test/api".to_string(),
                        ..prepared("s1r1")
                    },
                    "https://a.test/api",
                ),
            };
            let mut browser = ScriptBrowser::new(
                vec![json!({ "success": true })],
                vec![denied_entry(url, write)],
            )
            .launched();
            if let Some(identity) = identity {
                browser = browser.with_identity(identity);
            }
            let ledger = WriteLedger::default();
            let ctx = SendCtx {
                ledger: &ledger,
                wanted: &[],
            };
            let mut run = None;
            let r = block_on(replay::send(
                &flow,
                &[],
                &mut browser,
                &mut run,
                &req,
                &ctx,
                far(),
            ));
            let reason = r.reason.clone().unwrap_or_default();
            match expected {
                Some(stop) => {
                    assert_eq!(r.stop, Some(stop), "{label}: {reason}");
                    assert!(
                        reason.ends_with("(the browser this run launched has no session)"),
                        "{label}: {reason}"
                    );
                }
                None => {
                    assert_eq!(r.stop, Some(Stop::AuthExpired), "{label}: {reason}");
                    assert!(r.soft_stop.is_none(), "{label}: {reason}");
                }
            }
        }
    }

    /// A second request in a multi-request flow starts at the HTTP tier, and
    /// once an earlier request has fallen back to the replay, the run sends
    /// from a browser it launched itself. That browser has no session, so a
    /// denial in it asks for one instead of reporting an expired login.
    #[test]
    fn an_http_denial_in_a_browser_the_run_launched_asks_for_a_session() {
        let (url, hits) = deny_loopback(401);
        let flow = flow_of(json!({
            "output": "s1r1",
            "startUrl": url.clone(),
            "steps": [{ "command": { "action": "click", "selector": "#go" },
              "requests": [{ "id": "s1r1", "method": "GET", "url": url,
                "expect": { "signature": signature(&json!({})) } }] }]
        }));
        let reqs = prepare_all(&flow, &[]).unwrap();
        let cases: [(Option<&'static str>, Option<Stop>, bool); 3] = [
            (None, Some(Stop::SessionRequired), true),
            (Some("profile"), Some(Stop::AuthExpired), false),
            (None, Some(Stop::AuthExpired), false),
        ];
        for (identity, expected, launched) in cases {
            let mut browser = ScriptBrowser::new(Vec::new(), Vec::new());
            if launched {
                browser = browser.launched();
            }
            if let Some(identity) = identity {
                browser = browser.with_identity(identity);
            }
            let r = block_on(async {
                let client = http_client(None, &flow).await.unwrap();
                http::send(&client, &mut browser, &reqs[0], far()).await
            });
            let reason = r.reason.clone().unwrap_or_default();
            assert_eq!(
                r.stop, expected,
                "{identity:?} launched={launched}: {reason}"
            );
            if expected == Some(Stop::SessionRequired) {
                assert!(
                    reason.ends_with("(the browser this run launched has no session)"),
                    "{reason}"
                );
                assert!(r.soft_stop.is_none(), "{reason}");
                assert!(!r.drift, "{reason}");
            }
        }
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "every case reached the server"
        );
    }

    /// The multi-request case: an earlier request falls back to the replay,
    /// which launches a fresh anonymous browser this run owns. The next
    /// request starts over at the HTTP tier and sends from that same browser,
    /// so a denial there is a missing session, not the user's expired login.
    #[test]
    fn the_request_after_a_replay_launch_asks_for_a_session() {
        let (url, hits) = deny_loopback(401);
        let one = format!("{url}/one");
        let two = format!("{url}/two");
        let flow = flow_of(json!({
            "output": "s1r1",
            "startUrl": url.clone(),
            "steps": [{ "command": { "action": "click", "selector": "#go" }, "requests": [
                { "id": "s1r1", "method": "GET", "url": one,
                  "expect": { "signature": signature(&json!({ "items": [] })), "strippedAuth": true } },
                { "id": "s1r2", "method": "GET", "url": two,
                  "expect": { "signature": signature(&json!({ "items": [] })) } }
            ]}]
        }));
        let reqs = prepare_all(&flow, &[]).unwrap();
        // The replay's capture answers the first request, as a signed-in page
        // would; the server denies both, since that browser has no login.
        let mut browser =
            ScriptBrowser::new(vec![json!({ "success": true })], vec![replayed(&one)])
                .cold()
                .launching();
        // The replay runs on the flow's own site, so the tab stays on it.
        browser.tab = Some(one.clone());
        let results = block_on(async {
            let client = http_client(None, &flow).await.unwrap();
            let mut senders = ColdSenders {
                client,
                flow: &flow,
                browser: &mut browser,
                run: None,
            };
            let check = |_: &PreparedRequest| Ok(());
            run_requests(&flow, &reqs, &mut senders, &check)
                .await
                .unwrap()
        });
        // The first request's denial was soft (a credential the file cannot
        // keep), so the replay answered it and the browser is open now.
        let first: Vec<Tier> = results
            .iter()
            .filter(|r| r.id == "s1r1")
            .map(|r| r.tier)
            .collect();
        assert_eq!(
            first,
            vec![Tier::Http, Tier::Page, Tier::Replay],
            "{first:?}"
        );
        assert!(results.iter().any(|r| r.id == "s1r1" && r.ok));
        assert!(browser.launched_by_run(), "the replay launched the browser");
        // The second request starts over at the HTTP tier, and its denial is
        // judged by the browser it sent from.
        let second = results
            .iter()
            .find(|r| r.id == "s1r2")
            .expect("the second request was sent");
        let reason = second.reason.clone().unwrap_or_default();
        assert_eq!(second.tier, Tier::Http, "{reason}");
        assert_eq!(second.stop, Some(Stop::SessionRequired), "{reason}");
        assert_ne!(second.stop, Some(Stop::AuthExpired), "{reason}");
        assert!(
            reason.ends_with("(the browser this run launched has no session)"),
            "{reason}"
        );
        assert!(second.soft_stop.is_none() && !second.drift, "{reason}");
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both requests reached the server"
        );
    }

    #[test]
    fn a_replay_that_answered_with_a_changed_shape_is_drift_not_a_soft_stop() {
        let mut req = signed_request("s1r1");
        req.expect.signature = signature(&json!({ "ok": true }));
        let http = denied_attempt(&req, Tier::Http, 401);
        let page = denied_attempt(&req, Tier::Page, 401);
        let replay = tier_result(
            &req,
            Tier::Replay,
            Instant::now(),
            Ok((200, r#"{"moved":1}"#.to_string())),
        );
        assert!(replay.shape_changed, "{:?}", replay.reason);
        let results = [http, page, replay];
        assert_eq!(RunOutcome::stopped(&results), None);
        let flow = flow_of(json!({}));
        assert!(matches!(
            RunOutcome::failed(&results, &flow),
            RunOutcome::Drift {
                shape_changed: true,
                ..
            }
        ));
    }

    #[test]
    fn a_transport_error_does_not_move_the_preferred_tier() {
        let mut flow = flow_with_request(None, false);
        let transport = TierResult {
            transport: true,
            ..result(Tier::Http, false, None, false, None)
        };
        let page = result(Tier::Page, true, Some(200), false, None);
        finish_run(
            &mut flow,
            &[transport.clone(), page.clone()],
            "now",
            1,
            &Shape::default(),
        );
        assert_eq!(flow.steps[0].requests[0].tier, None);
        // A failure that says the site changed does move it.
        let drifted = result(Tier::Http, false, Some(200), true, None);
        finish_run(&mut flow, &[drifted, page], "now", 1, &Shape::default());
        assert_eq!(flow.steps[0].requests[0].tier, Some(Tier::Page));
        // A transport error on the preferred tier keeps that preference.
        let replay = result(Tier::Replay, true, Some(200), false, None);
        let transport = TierResult {
            transport: true,
            ..result(Tier::Page, false, None, false, None)
        };
        finish_run(&mut flow, &[transport, replay], "now", 1, &Shape::default());
        assert_eq!(flow.steps[0].requests[0].tier, Some(Tier::Page));
    }

    #[test]
    fn a_skipped_tier_does_not_move_the_preferred_tier() {
        let skipped = |tier| TierResult {
            skipped: true,
            ..result(tier, false, None, true, None)
        };
        let transport = TierResult {
            transport: true,
            ..result(Tier::Http, false, None, false, None)
        };
        let replay = result(Tier::Replay, true, Some(200), false, None);
        let tier_after = |attempts: &[TierResult]| {
            let mut flow = flow_with_request(None, false);
            finish_run(&mut flow, attempts, "now", 1, &Shape::default());
            flow.steps[0].requests[0].tier
        };
        // Transport error, skipped page, replay answers: nothing was learned.
        assert_eq!(
            tier_after(&[transport, skipped(Tier::Page), replay.clone()]),
            None
        );
        // The http shape changed and the page was not tried: start at the page.
        let mut shape = result(Tier::Http, false, Some(200), true, None);
        shape.shape_changed = true;
        assert_eq!(
            tier_after(&[shape, skipped(Tier::Page), replay]),
            Some(Tier::Page)
        );
        // The page answered after http drifted: unchanged.
        let drifted = result(Tier::Http, false, Some(200), true, None);
        let page = result(Tier::Page, true, Some(200), false, None);
        assert_eq!(tier_after(&[drifted, page]), Some(Tier::Page));
    }

    #[test]
    fn a_skipped_tier_is_not_drift_for_unverify_or_the_outcome() {
        let skipped = TierResult {
            skipped: true,
            reason: Some("not on the site".to_string()),
            ..result(Tier::Page, false, None, true, None)
        };
        let http = TierResult {
            reason: Some("HTTP 500".to_string()),
            ..result(Tier::Http, false, Some(500), false, None)
        };
        let replay = TierResult {
            transport: true,
            reason: Some("request failed".to_string()),
            ..result(Tier::Replay, false, None, false, None)
        };
        let attempts = [http, skipped.clone(), replay];
        let mut flow = flow_with_request(None, false);
        flow.verified_at = Some("then".to_string());
        finish_run(&mut flow, &attempts, "now", 1, &Shape::default());
        assert_eq!(flow.verified_at.as_deref(), Some("then"));
        let outcome = RunOutcome::failed(&attempts, &flow);
        assert!(
            matches!(&outcome, RunOutcome::Failed { reason, .. } if reason == "request failed"),
            "{outcome:?}"
        );
        // A shape change before the skipped tier still unverifies.
        let mut shape = result(Tier::Http, false, Some(200), true, None);
        shape.shape_changed = true;
        let replay = result(Tier::Replay, true, Some(200), false, None);
        flow.verified_at = Some("then".to_string());
        finish_run(
            &mut flow,
            &[shape, skipped, replay],
            "now",
            1,
            &Shape::default(),
        );
        assert_eq!(flow.verified_at, None);
    }

    #[test]
    fn a_routed_write_answered_with_a_5xx_is_not_an_unknown_outcome() {
        let mut req = prepared("s1r1");
        req.write = true;
        let client = block_on(http_client(None, &flow_of(json!({})))).unwrap();
        let routed = Some(RoutedResponse {
            abort: false,
            status: 503,
            body: String::new(),
        });
        let r = block_on(run_http(&client, &req, None, routed, far()));
        assert_eq!(r.stop, None, "{:?}", r.reason);
        assert_eq!(r.status, Some(503));
        assert_eq!(r.reason.as_deref(), Some("HTTP 503"));
    }

    #[test]
    fn an_unknown_write_outcome_says_not_sent_again_once() {
        let mut req = prepared("s1r1");
        req.write = true;
        let r = tier_result(&req, Tier::Http, Instant::now(), Ok((503, String::new())));
        let msg = RunOutcome::stopped(&[r]).unwrap().message("f");
        assert_eq!(msg.matches("not sent again").count(), 1, "{msg}");
    }

    #[test]
    fn a_replay_denial_ignores_the_recorded_credential_and_signature_headers() {
        let mut req = signed_request("s1r1");
        req.expect.stripped_auth = true;
        for status in [401, 403] {
            let r = denied_attempt(&req, Tier::Replay, status);
            assert_eq!(r.stop, Some(Stop::AuthExpired), "{status}");
        }
    }

    #[test]
    fn the_run_loop_lets_the_replay_answer_a_signed_request() {
        use memory::{MemorySenders, Scripted};
        let (flow, requests) = run_flow(json!({
            "output": "s1r1", "writes": [],
            "steps": [{ "command": {}, "requests": [{
                "id": "s1r1", "method": "GET", "url": "https://a.test/x",
                "headers": { "X-Ts": "1730000000" }, "expect": ok_expect() }] }]
        }));
        let mut senders = MemorySenders::default()
            .answer(Tier::Http, "s1r1", Scripted::json(401, "{}"))
            .answer(Tier::Page, "s1r1", Scripted::json(401, "{}"))
            .answer(Tier::Replay, "s1r1", Scripted::json(200, OK_JSON));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert!(results.last().unwrap().ok);
        assert_eq!(RunOutcome::stopped(&results), None);
        assert_eq!(senders.times("s1r1"), 3);
    }

    #[test]
    fn a_failure_is_judged_by_its_own_request() {
        let flow = flow_of(json!({ "params": [{ "name": "q", "example": "kettle" }] }));
        let mut r1_http = attempt_result(Tier::Http, Some(200), "shape", true, None, None);
        r1_http.shape_changed = true;
        let r1_page = result(Tier::Page, true, Some(200), false, None);
        let mut r2_http = attempt_result(Tier::Http, Some(404), "HTTP 404", false, None, None);
        r2_http.id = "s1r2".to_string();
        let outcome = RunOutcome::failed(&[r1_http, r1_page, r2_http], &flow);
        assert!(
            matches!(
                outcome,
                RunOutcome::Failed {
                    examples: Some(_),
                    ..
                }
            ),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_read_falls_through_after_drift_a_transport_error_or_a_5xx_after_drift() {
        use Tier::*;
        let flow = flow_with_request(None, false);
        let req = prepared("s1r1");
        let transport = TierResult {
            transport: true,
            ..result(Http, false, None, false, None)
        };
        let cases: Vec<(Vec<TierResult>, Option<Tier>)> = vec![
            (vec![transport.clone()], Some(Page)),
            (
                vec![
                    result(Http, false, Some(200), true, None),
                    result(Page, false, Some(500), false, None),
                ],
                Some(Replay),
            ),
            (vec![result(Http, false, Some(500), false, None)], None),
            (vec![result(Http, false, Some(404), false, None)], None),
            (
                vec![
                    result(Http, false, Some(200), true, None),
                    result(Page, false, Some(404), false, None),
                ],
                None,
            ),
        ];
        for (i, (attempts, want)) in cases.into_iter().enumerate() {
            let got = next_tier(&flow, &req, &attempts, &WriteLedger::default());
            assert_eq!(got, want, "case {i}");
        }
    }

    #[test]
    fn a_write_that_may_have_been_sent_is_not_retried_after_a_transport_error() {
        use memory::{MemorySenders, Scripted};
        let (flow, requests) = run_flow(json!({
            "output": "s1r1",
            "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
            "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "expect": ok_expect() }] }]
        }));
        let mut senders = MemorySenders::default()
            .answer(Tier::Http, "s1r1", Scripted::unknown())
            .answer(Tier::Page, "s1r1", Scripted::json(200, OK_JSON));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert_eq!(senders.times("s1r1"), 1);
        assert_eq!(results.last().unwrap().stop, Some(Stop::OutcomeUnknown));
    }

    #[test]
    fn the_run_loop_reads_through_a_transport_error() {
        use memory::{MemorySenders, Scripted};
        let (flow, requests) = run_flow(json!({
            "output": "s1r1", "writes": [],
            "steps": [{ "command": {}, "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x", "expect": ok_expect() }] }]
        }));
        let mut senders = MemorySenders::default()
            .answer(Tier::Http, "s1r1", Scripted::transport())
            .answer(Tier::Page, "s1r1", Scripted::json(200, OK_JSON));
        let results = block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
        assert!(results.last().unwrap().ok);
        assert_eq!(senders.times("s1r1"), 2);
    }

    #[test]
    fn a_run_that_stops_after_a_shape_change_marks_the_flow_unverified() {
        let mut flow = flow_of(json!({
            "name": "f", "origin": "site.example", "output": "s1r1",
            "steps": [{ "requests": [{ "id": "s1r1", "method": "GET", "url": "https://a.test/x" }] }],
        }));
        flow.verified_at = Some("then".to_string());
        let mut http = attempt_result(Tier::Http, Some(200), "shape", true, None, None);
        http.shape_changed = true;
        let limited = attempt_result(
            Tier::Page,
            Some(429),
            "HTTP 429",
            false,
            Some(Stop::RateLimited),
            None,
        );
        assert!(!unverify_on_shape_change(
            &mut flow,
            std::slice::from_ref(&limited)
        ));
        assert!(flow.verified_at.is_some());
        assert!(unverify_on_shape_change(&mut flow, &[http, limited]));
        assert_eq!(flow.verified_at, None);
    }

    /// A browser that answers each replayed command from a script and
    /// reports a fixed capture.
    struct ScriptBrowser {
        tab: Option<String>,
        replies: Vec<Value>,
        entries: Vec<HarEntry>,
        ran: Vec<Value>,
        page: Result<Value, String>,
        /// A request that never finishes, started by every command.
        poll_each_run: Option<String>,
        /// How long a command, or the in-page eval, takes to answer.
        delay: Duration,
        /// Whether reading the tab's URL never returns in time.
        tab_hangs: bool,
        /// Stalled HTTP preflight lookup (`"cookies"` or `"routes"`).
        preflight_hangs: Option<&'static str>,
        /// Last script passed to `eval`.
        last_eval: Option<String>,
        /// Why the browser cannot start, if it cannot.
        launch_error: Option<String>,
        /// The kind of session open, as the run can read it.
        kind: SessionKind,
        /// Whether this run launched the browser.
        started_here: bool,
        /// Whether asking for a browser starts one, the way a cold run's
        /// replay does: the session becomes a CDP session this run launched.
        launches: bool,
        /// A session route's answer for every request.
        route: Option<RoutedResponse>,
        /// The configured way a launch would supply a session.
        identity: Option<&'static str>,
    }

    impl ScriptBrowser {
        fn new(replies: Vec<Value>, entries: Vec<HarEntry>) -> ScriptBrowser {
            ScriptBrowser {
                tab: Some("https://a.test/".to_string()),
                replies,
                entries,
                ran: Vec::new(),
                page: Err("no page".to_string()),
                poll_each_run: None,
                delay: Duration::ZERO,
                tab_hangs: false,
                preflight_hangs: None,
                last_eval: None,
                launch_error: None,
                kind: SessionKind::Cdp,
                started_here: false,
                launches: false,
                route: None,
                identity: None,
            }
        }

        fn launched(mut self) -> ScriptBrowser {
            self.started_here = true;
            self
        }

        /// The browser a run launches on a fallback to the replay: asking for
        /// one starts a CDP session this run owns.
        fn launching(mut self) -> ScriptBrowser {
            self.launches = true;
            self
        }

        fn cold(mut self) -> ScriptBrowser {
            self.kind = SessionKind::None;
            self
        }

        fn non_cdp(mut self) -> ScriptBrowser {
            self.kind = SessionKind::Other;
            self
        }

        fn routed(mut self, route: RoutedResponse) -> ScriptBrowser {
            self.route = Some(route);
            self
        }

        fn with_identity(mut self, identity: &'static str) -> ScriptBrowser {
            self.identity = Some(identity);
            self
        }

        fn failing_launch(mut self, reason: &str) -> ScriptBrowser {
            self.launch_error = Some(reason.to_string());
            self
        }

        fn hanging_tab(mut self) -> ScriptBrowser {
            self.tab_hangs = true;
            self
        }

        fn slow(mut self, delay: Duration) -> ScriptBrowser {
            self.delay = delay;
            self
        }

        fn polling(mut self, url: &str) -> ScriptBrowser {
            self.poll_each_run = Some(url.to_string());
            self
        }

        fn answering_in_page(mut self, page: Value) -> ScriptBrowser {
            self.page = Ok(page);
            self
        }
    }

    #[async_trait::async_trait]
    impl Browser for ScriptBrowser {
        async fn cookie_header(&mut self, _: &str) -> Option<String> {
            if self.preflight_hangs == Some("cookies") {
                std::future::pending::<()>().await;
            }
            None
        }
        async fn routed_response(&mut self, _: &str) -> Option<RoutedResponse> {
            if self.preflight_hangs == Some("routes") {
                std::future::pending::<()>().await;
            }
            self.route.take()
        }
        async fn tab_url(&mut self) -> Option<String> {
            if self.tab_hangs {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            self.tab.clone()
        }
        async fn eval(&mut self, script: &str) -> Result<Value, String> {
            self.last_eval = Some(script.to_string());
            tokio::time::sleep(self.delay).await;
            self.page.clone()
        }
        async fn ensure_browser(&mut self) -> Result<(), String> {
            if let Some(reason) = self.launch_error.clone() {
                return Err(reason);
            }
            if self.launches {
                self.kind = SessionKind::Cdp;
                self.started_here = true;
            }
            Ok(())
        }
        async fn begin_capture(&mut self) -> Result<usize, String> {
            Ok(0)
        }
        async fn run(&mut self, cmd: &Value) -> Value {
            tokio::time::sleep(self.delay).await;
            let reply = self
                .replies
                .get(self.ran.len())
                .cloned()
                .unwrap_or_else(|| json!({ "success": true }));
            self.ran.push(cmd.clone());
            if let Some(url) = &self.poll_each_run {
                self.entries.push(entry("p", url, "Fetch", "", ""));
            }
            reply
        }
        async fn captured_since(&mut self, _: usize) -> Vec<HarEntry> {
            self.entries.clone()
        }
        async fn end_capture(&mut self) {}
        fn writes_approved(&self, _: &[&Write]) -> Result<(), String> {
            Ok(())
        }
        fn protocol(&self) -> Option<crate::native::command_spec::Protocol> {
            None
        }
        fn session_kind(&self) -> SessionKind {
            self.kind
        }
        fn launch_identity(&self) -> Option<&'static str> {
            self.identity
        }
        fn launched_by_run(&self) -> bool {
            self.started_here
        }
    }

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    fn finished(mut e: HarEntry) -> HarEntry {
        e.loading_finished_timestamp = Some(1.0);
        e
    }

    mod repro {
        use super::*;

        /// Two steps: the first click sends a POST, the second click fails.
        fn cart_flow() -> Flow {
            flow_of(json!({
                "output": "s1r1",
                "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
                "steps": [
                    { "command": { "action": "click", "selector": "#add" }, "requests": [
                        { "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "body": "{}",
                          "expect": { "signature": signature(&json!({ "ok": true })) } }] },
                    { "command": { "action": "click", "selector": "#next" } }
                ]
            }))
        }

        fn posted(body: Option<&str>, status: i64) -> HarEntry {
            let mut e = finished(entry(
                "w",
                "https://a.test/cart",
                "Fetch",
                "application/json",
                body.unwrap_or(""),
            ));
            e.method = "POST".to_string();
            e.post_data = Some("{}".to_string());
            e.status = Some(status);
            e.response_body = body.map(String::from);
            e
        }

        /// navigate (start), click #add, click #next.
        fn failing_last_command() -> Vec<Value> {
            vec![
                json!({ "success": true }),
                json!({ "success": true }),
                json!({ "success": false, "error": "element is not clickable" }),
            ]
        }

        fn send_write(flow: &Flow, browser: &mut ScriptBrowser) -> TierResult {
            let req = prepare_all(flow, &[]).unwrap().remove(0);
            let ledger = WriteLedger::default();
            let ctx = SendCtx {
                ledger: &ledger,
                wanted: &[],
            };
            let mut run = None;
            block_on(replay::send(
                flow,
                &[],
                browser,
                &mut run,
                &req,
                &ctx,
                far(),
            ))
        }

        #[test]
        fn a_browser_that_cannot_start_does_not_unverify_the_flow() {
            let mut flow = cart_flow();
            let mut browser = ScriptBrowser::new(Vec::new(), Vec::new())
                .failing_launch("Chrome exited before CDP was ready");
            let r = send_write(&flow, &mut browser);
            assert!(!r.ok && !r.drift, "{:?}", r.reason);
            assert!(r.stop.is_none(), "{:?}", r.stop);
            flow.verified_at = Some("then".to_string());
            finish_run(&mut flow, &[r], "now", 1, &Shape::default());
            assert_eq!(flow.verified_at.as_deref(), Some("then"));
        }

        fn pending(url: &str) -> HarEntry {
            entry("p", url, "Fetch", "", "")
        }

        fn click_flow() -> Flow {
            flow_of(json!({ "steps": [
                { "command": { "action": "click", "selector": "#a" } },
                { "command": { "action": "click", "selector": "#b" } }
            ] }))
        }

        #[test]
        fn a_third_party_request_that_never_finishes_does_not_hold_the_replay() {
            let flow = click_flow();
            let mut browser =
                ScriptBrowser::new(Vec::new(), vec![pending("https://tracker.example/poll")]);
            let started = Instant::now();
            let run = block_on(replay::capture(
                &flow,
                &[],
                &mut browser,
                &[],
                Duration::from_secs(5),
                far(),
            ))
            .ok()
            .unwrap();
            assert!(run.failure.is_none(), "{:?}", run.failure);
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "{:?}",
                started.elapsed()
            );
        }

        #[test]
        fn each_replayed_command_waits_on_its_own_clock() {
            let flow = click_flow();
            // A first-party request that never finishes makes every command
            // wait out its clock; the last command must still get its retry.
            let mut browser = ScriptBrowser::new(
                vec![
                    json!({ "success": true }),
                    json!({ "success": true }),
                    json!({ "success": false, "error": "No element found for #b" }),
                    json!({ "success": true }),
                ],
                vec![pending("https://api.a.test/poll")],
            );
            let run = block_on(replay::capture(
                &flow,
                &[],
                &mut browser,
                &[],
                Duration::from_millis(400),
                far(),
            ))
            .ok()
            .unwrap();
            assert!(run.failure.is_none(), "{:?}", run.failure);
            assert_eq!(browser.ran.len(), 4);
        }

        #[test]
        fn an_in_page_read_redirected_off_the_site_is_refused() {
            let flow = click_flow();
            let req = PreparedRequest {
                url: "https://a.test/items".to_string(),
                ..prepared("s1r1")
            };
            let answer = |url: &str| {
                let mut browser = ScriptBrowser::new(Vec::new(), Vec::new()).answering_in_page(
                    json!({ "status": 200, "text": r#"{"data":[{"id":1}]}"#, "url": url }),
                );
                block_on(page::send(&flow, &mut browser, &req, far()))
            };
            for off in ["https://evil.test/x", "not a url"] {
                let r = answer(off);
                assert!(
                    !r.ok && !r.drift && r.stop.is_none(),
                    "{off}: {:?}",
                    r.reason
                );
                assert_eq!(r.status, Some(200));
                assert!(
                    r.reason.as_deref().unwrap_or("").contains(off),
                    "{:?}",
                    r.reason
                );
            }
            // The site's own hosts, and no URL at all (an opaque redirect), pass.
            for ok in ["https://a.test/items", "https://api.a.test/v2/items", ""] {
                let r = answer(ok);
                assert!(r.ok, "{ok}: {:?}", r.reason);
            }
        }

        #[test]
        fn scheme_relative_urls_are_host_checked_like_a_browser() {
            let flow = flow_of(
                json!({ "startUrl": "https://example.com/app", "allowedHosts": ["example.com"] }),
            );
            for bad in [
                "//evil.test/x",
                "///evil.test/x",
                "\\\\evil.test/x",
                "/\\evil.test/x",
                "\t//evil.test/x",
                " //evil.test/x",
                "//example.com.evil.test/x",
            ] {
                for cmd in [
                    json!({ "action": "navigate", "url": bad }),
                    json!({ "action": "tab_new", "url": bad }),
                    json!({ "action": "wait", "extra": { "url": bad } }),
                ] {
                    assert!(
                        check_replay_commands(&flow, std::slice::from_ref(&cmd), None).is_err(),
                        "{cmd}"
                    );
                }
            }
            for ok in [
                "//example.com/x",
                "//www.example.com/x",
                "/cart",
                "cart?q=1",
                "?q=1",
                "#top",
                "",
            ] {
                let cmd = json!({ "action": "navigate", "url": ok });
                assert!(
                    check_replay_commands(&flow, &[cmd], None).is_ok(),
                    "{ok:?} is on the site"
                );
            }
            // A value that is not a URL at all fails closed.
            let broken = json!({ "action": "navigate", "url": "http://[::1" });
            assert!(check_replay_commands(&flow, &[broken], None).is_err());
        }

        #[test]
        fn a_flows_tool_text_names_a_run_and_not_a_replay() {
            let flow = flow_of(json!({ "startUrl": "https://a.test/" }));
            let text = tool_description(&flow);
            assert!(text.starts_with("Runs the task recorded on"), "{text}");
        }

        const CHANGED: &str = r#"{"done":1}"#;

        #[test]
        fn a_refused_address_ends_the_run_on_every_tier() {
            for tier in ["http", "page"] {
                let (flow, requests) = cart_write(tier);
                let req = &requests[0];
                let refused = TierResult::fail(
                    req,
                    Tier::Http,
                    Instant::now(),
                    Failure::refused("a.test resolved to a non-public address".to_string()),
                );
                assert_eq!(refused.stop, Some(Stop::AddressRefused));
                assert_eq!(
                    next_tier(&flow, req, &[refused], &WriteLedger::default()),
                    None,
                    "{tier}"
                );
            }
            let read = PreparedRequest {
                write: false,
                method: "GET".to_string(),
                ..cart_write("http").1[0].clone()
            };
            let refused = TierResult::fail(
                &read,
                Tier::Http,
                Instant::now(),
                Failure::refused("a.test resolved to a non-public address".to_string()),
            );
            assert_eq!(
                next_tier(
                    &cart_write("http").0,
                    &read,
                    &[refused],
                    &WriteLedger::default()
                ),
                None
            );
        }

        fn cart_write(tier: &str) -> (Flow, Vec<PreparedRequest>) {
            run_flow(json!({
                "output": "s1r1",
                "writes": [{ "id": "s1r1", "method": "POST", "kind": "explicit" }],
                "steps": [{ "command": {}, "requests": [
                    { "id": "s1r1", "method": "POST", "url": "https://a.test/cart", "tier": tier, "expect": ok_expect() }] }]
            }))
        }

        #[test]
        fn an_accepted_write_with_a_changed_shape_ends_as_applied_on_every_tier() {
            use memory::{MemorySenders, Scripted};
            let (flow, requests) = cart_write("http");
            let req = &requests[0];
            // Each tier's own answer path.
            let policy = HostPolicy::of(&flow);
            let entry = {
                let mut e = posted(Some(CHANGED), 200);
                e.post_data = None;
                e
            };
            let by_tier = [
                (
                    "http",
                    tier_result(
                        req,
                        Tier::Http,
                        Instant::now(),
                        Ok((200, CHANGED.to_string())),
                    ),
                ),
                (
                    "page",
                    page::page_result(
                        &policy,
                        req,
                        Instant::now(),
                        Ok(json!({ "status": 200, "text": CHANGED })),
                    ),
                ),
                (
                    "replay",
                    replay::replay_result(req, Instant::now(), Some(&entry)),
                ),
            ];
            for (tier, r) in &by_tier {
                assert_eq!(r.stop, Some(Stop::WriteApplied), "{tier}: {:?}", r.reason);
                assert!(r.shape_changed && !r.drift && !r.ok, "{tier}");
            }
            // A run ends there: no other tier sends it, the flow is
            // unverified, and the message says not to repeat it.
            for tier in [Tier::Http, Tier::Page, Tier::Replay] {
                let (mut flow, requests) = cart_write(tier.name());
                let mut senders =
                    MemorySenders::default().answer(tier, "s1r1", Scripted::json(200, CHANGED));
                flow.verified_at = Some("t".to_string());
                let results =
                    block_on(run_requests(&flow, &requests, &mut senders, &|_| Ok(()))).unwrap();
                assert_eq!(senders.times("s1r1"), 1, "{tier:?}");
                assert!(unverify_on_shape_change(&mut flow, &results));
                assert_eq!(flow.verified_at, None);
                let message = RunOutcome::stopped(&results).unwrap().message("f");
                assert!(
                    message.contains("write_applied") && message.contains("do not repeat"),
                    "{message}"
                );
                assert!(!message.contains("drive the browser"), "{message}");
            }
        }

        #[test]
        fn a_write_answered_with_a_redirect_or_a_page_is_unknown_not_applied() {
            let (flow, requests) = cart_write("http");
            let req = &requests[0];
            let policy = HostPolicy::of(&flow);
            let login = "<html><body>Sign in</body></html>";
            let mut redirected = posted(Some(""), 302);
            redirected.post_data = None;
            let mut page = posted(Some(login), 200);
            page.post_data = None;
            let by_tier = [
                (
                    "http 302",
                    tier_result(req, Tier::Http, Instant::now(), Ok((302, String::new()))),
                ),
                (
                    "http html",
                    tier_result(
                        req,
                        Tier::Http,
                        Instant::now(),
                        Ok((200, login.to_string())),
                    ),
                ),
                (
                    "page 302",
                    page::page_result(
                        &policy,
                        req,
                        Instant::now(),
                        Ok(json!({ "status": 302, "text": "" })),
                    ),
                ),
                (
                    "page html",
                    page::page_result(
                        &policy,
                        req,
                        Instant::now(),
                        Ok(json!({ "status": 200, "text": login })),
                    ),
                ),
                (
                    "replay 302",
                    replay::replay_result(req, Instant::now(), Some(&redirected)),
                ),
                (
                    "replay html",
                    replay::replay_result(req, Instant::now(), Some(&page)),
                ),
            ];
            for (name, r) in &by_tier {
                assert_eq!(r.stop, Some(Stop::OutcomeUnknown), "{name}: {:?}", r.reason);
                assert!(!r.drift && !r.ok, "{name}");
            }
        }

        #[test]
        fn a_replay_with_a_poll_after_every_command_ends_by_the_run_deadline() {
            let flow = flow_of(json!({ "steps": [
                { "command": { "action": "click", "selector": "#a" } },
                { "command": { "action": "click", "selector": "#b" } },
                { "command": { "action": "click", "selector": "#c" } }
            ] }));
            let mut browser =
                ScriptBrowser::new(Vec::new(), Vec::new()).polling("https://api.a.test/poll");
            let started = Instant::now();
            let run = block_on(replay::capture(
                &flow,
                &[],
                &mut browser,
                &[],
                Duration::from_millis(400),
                started + Duration::from_millis(1000),
            ))
            .ok()
            .unwrap();
            // Four commands at 400ms each would be 1600ms.
            assert!(
                started.elapsed() < Duration::from_millis(1300),
                "{:?}",
                started.elapsed()
            );
            assert!(run.failure.is_some());
        }

        #[test]
        fn a_poll_started_by_an_earlier_command_does_not_hold_a_later_one() {
            let flow = click_flow();
            let mut browser =
                ScriptBrowser::new(Vec::new(), vec![pending("https://api.a.test/poll")]);
            let started = Instant::now();
            let run = block_on(replay::capture(
                &flow,
                &[],
                &mut browser,
                &[],
                Duration::from_secs(5),
                far(),
            ))
            .ok()
            .unwrap();
            assert!(run.failure.is_none(), "{:?}", run.failure);
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "{:?}",
                started.elapsed()
            );
        }

        /// A browser that reports each command's request only after a couple
        /// of polls, the way Chrome delivers it a moment after the click
        /// returns.
        struct LateBrowser {
            due: Option<(HarEntry, u32)>,
            entries: Vec<HarEntry>,
            order: Vec<String>,
        }

        #[async_trait::async_trait]
        impl Browser for LateBrowser {
            async fn cookie_header(&mut self, _: &str) -> Option<String> {
                None
            }
            async fn routed_response(&mut self, _: &str) -> Option<RoutedResponse> {
                None
            }
            async fn tab_url(&mut self) -> Option<String> {
                Some("https://a.test/".to_string())
            }
            async fn eval(&mut self, _: &str) -> Result<Value, String> {
                Err("no page".to_string())
            }
            async fn ensure_browser(&mut self) -> Result<(), String> {
                Ok(())
            }
            async fn begin_capture(&mut self) -> Result<usize, String> {
                Ok(0)
            }
            async fn run(&mut self, cmd: &Value) -> Value {
                let selector = cmd["selector"].as_str().unwrap_or("").to_string();
                self.order.push(format!("run {selector}"));
                let url = match selector.as_str() {
                    "#session" => Some("https://a.test/api/session"),
                    "#items" => Some("https://a.test/api/items?u=ana"),
                    _ => None,
                };
                // The request reaches the capture only after the next poll, so
                // a caller that checks once and moves on misses it.
                self.due = url.map(|u| {
                    (
                        finished(entry("p", u, "Fetch", "application/json", "{}")),
                        2,
                    )
                });
                json!({ "success": true })
            }
            async fn captured_since(&mut self, _: usize) -> Vec<HarEntry> {
                if let Some((e, polls)) = self.due.take() {
                    if polls == 0 {
                        self.order.push(format!("saw {}", e.url));
                        self.entries.push(e);
                    } else {
                        self.due = Some((e, polls - 1));
                    }
                }
                self.entries.clone()
            }
            async fn end_capture(&mut self) {}
            fn writes_approved(&self, _: &[&Write]) -> Result<(), String> {
                Ok(())
            }
            fn protocol(&self) -> Option<crate::native::command_spec::Protocol> {
                None
            }
        }

        fn two_clicks() -> Flow {
            flow_of(json!({ "steps": [
                { "command": { "action": "navigate", "url": "https://a.test/" } },
                { "command": { "action": "click", "selector": "#session" }, "requests": [
                    { "id": "s1r1", "method": "GET", "url": "https://a.test/api/session" }] },
                { "command": { "action": "click", "selector": "#items" }, "requests": [
                    { "id": "s2r1", "method": "GET", "url": "https://a.test/api/items?u=ana" }] }
            ]}))
        }

        #[test]
        fn the_next_command_waits_for_the_requests_the_last_one_sent() {
            let flow = two_clicks();
            let mut browser = LateBrowser {
                due: None,
                entries: Vec::new(),
                order: Vec::new(),
            };
            let run = block_on(replay::capture(
                &flow,
                &[],
                &mut browser,
                &[],
                Duration::from_secs(5),
                far(),
            ))
            .ok()
            .unwrap();
            assert!(run.failure.is_none(), "{:?}", run.failure);
            let order = browser.order;
            let session_seen = order
                .iter()
                .position(|e| e == "saw https://a.test/api/session");
            let items_run = order.iter().position(|e| e == "run #items");
            assert!(
                matches!((session_seen, items_run), (Some(seen), Some(ran)) if seen < ran),
                "{order:#?}"
            );
        }

        #[test]
        fn a_recorded_request_the_page_no_longer_sends_does_not_hold_the_replay() {
            let flow = two_clicks();
            // The page sends none of the recorded requests this time.
            let mut browser = ScriptBrowser::new(Vec::new(), Vec::new());
            let started = Instant::now();
            let run = block_on(replay::capture(
                &flow,
                &[],
                &mut browser,
                &[],
                Duration::from_millis(300),
                far(),
            ))
            .ok()
            .unwrap();
            assert!(run.failure.is_none(), "{:?}", run.failure);
            assert_eq!(browser.ran.len(), 3);
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "{:?}",
                started.elapsed()
            );
        }

        #[test]
        fn wait_globs_on_the_site_pass_the_replay_host_check() {
            let flow = flow_of(
                json!({ "startUrl": "https://example.com/app", "allowedHosts": ["example.com"] }),
            );
            let check = |url: &str| {
                check_replay_commands(&flow, &[json!({ "action": "wait", "url": url })], None)
            };
            for ok in [
                "https://example.com:*/x",
                "**/dashboard",
                "*/cart",
                "https://*.example.com/x",
                "//www.example.com:*/",
                "https://example.com/**",
            ] {
                assert!(check(ok).is_ok(), "{ok}: {:?}", check(ok));
            }
            for bad in [
                "https://evil.test:*/x",
                "https://*/x",
                "//*.evil.test/x",
                "https://example.com@evil.test:*/",
                "https://*evil.test/",
                "https://example.com.*/x",
                "ftp://example.com:*/x",
            ] {
                assert!(check(bad).is_err(), "{bad}");
            }
        }

        fn soon(ms: u64) -> Instant {
            Instant::now() + Duration::from_millis(ms)
        }

        #[test]
        fn a_replayed_command_cannot_outlast_the_run_deadline() {
            let flow = click_flow();
            // Each command takes 5s; the run has 400ms.
            let mut browser =
                ScriptBrowser::new(Vec::new(), Vec::new()).slow(Duration::from_secs(5));
            let started = Instant::now();
            let run = block_on(replay::capture(
                &flow,
                &[],
                &mut browser,
                &[],
                Duration::from_secs(20),
                soon(400),
            ))
            .ok()
            .unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "{:?}",
                started.elapsed()
            );
            assert!(run.out_of_time(), "{:?}", run.failure);
        }

        #[test]
        fn a_replayed_wait_is_stamped_with_the_time_left() {
            let flow = flow_of(json!({ "steps": [
                { "command": { "action": "wait", "selector": "#late", "timeout": 60000 } },
                { "command": { "action": "wait", "selector": "#other" } }
            ] }));
            let mut browser = ScriptBrowser::new(Vec::new(), Vec::new());
            block_on(replay::capture(
                &flow,
                &[],
                &mut browser,
                &[],
                Duration::from_secs(20),
                soon(5000),
            ))
            .ok()
            .unwrap();
            for cmd in browser.ran.iter().filter(|c| c["action"] == "wait") {
                let t = cmd["timeout"].as_u64().unwrap_or(u64::MAX);
                assert!(t <= 5000, "{cmd}");
            }
        }

        #[test]
        fn a_read_that_runs_out_of_time_is_not_drift() {
            let flow = click_flow();
            let req = PreparedRequest {
                url: "https://a.test/items".to_string(),
                ..prepared("s1r1")
            };
            let ledger = WriteLedger::default();
            let ctx = SendCtx {
                ledger: &ledger,
                wanted: &[],
            };
            let mut browser =
                ScriptBrowser::new(Vec::new(), Vec::new()).polling("https://api.a.test/poll");
            let mut run = None;
            let r = block_on(replay::send(
                &flow,
                &[],
                &mut browser,
                &mut run,
                &req,
                &ctx,
                soon(300),
            ));
            assert!(!r.ok && !r.drift && !r.skipped, "{:?}", r.reason);
            assert!(
                r.reason.as_deref().unwrap_or("").contains("time is up"),
                "{:?}",
                r.reason
            );
            let mut flow = flow;
            flow.verified_at = Some("then".to_string());
            let results = [r];
            assert!(!unverify_on_shape_change(&mut flow, &results));
            let outcome = RunOutcome::failed(&results, &flow);
            assert!(matches!(outcome, RunOutcome::Failed { .. }), "{outcome:?}");
        }

        #[test]
        fn the_page_tier_cannot_outlast_the_run_deadline() {
            let flow = click_flow();
            let req = PreparedRequest {
                url: "https://a.test/items".to_string(),
                ..prepared("s1r1")
            };
            let mut browser = ScriptBrowser::new(Vec::new(), Vec::new())
                .answering_in_page(json!({ "status": 200, "text": "{}" }))
                .slow(Duration::from_secs(5));
            let started = Instant::now();
            let r = block_on(page::send(&flow, &mut browser, &req, soon(300)));
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "{:?}",
                started.elapsed()
            );
            assert!(!r.ok && !r.drift, "{:?}", r.reason);
            // A write that may have gone out is unknown.
            let write = PreparedRequest {
                write: true,
                method: "POST".to_string(),
                ..req
            };
            let r = block_on(page::send(&flow, &mut browser, &write, soon(300)));
            assert_eq!(r.stop, Some(Stop::OutcomeUnknown), "{:?}", r.reason);
        }

        #[test]
        fn the_http_tier_cannot_outlast_the_run_deadline() {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/x", listener.local_addr().unwrap());
            let flow = flow_of(json!({ "startUrl": url }));
            let client = block_on(http_client(None, &flow)).unwrap();
            let req = PreparedRequest {
                url,
                ..prepared("s1r1")
            };
            // The server accepts and never answers.
            let started = Instant::now();
            let r = block_on(run_http(&client, &req, None, None, soon(400)));
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "{:?}",
                started.elapsed()
            );
            assert!(!r.ok && !r.drift, "{:?}", r.reason);
            // With no time left nothing is sent.
            let r = block_on(run_http(&client, &req, None, None, Instant::now()));
            assert!(!r.ok && !r.drift, "{:?}", r.reason);
            assert!(
                r.reason.as_deref().unwrap_or("").contains("time is up"),
                "{:?}",
                r.reason
            );
            drop(listener);
        }

        #[test]
        fn http_preflight_obeys_the_run_deadline_before_sending() {
            block_on(async {
                let flow = flow_of(json!({}));
                let client = http_client(None, &flow).await.unwrap();
                for lookup in ["cookies", "routes"] {
                    for write in [false, true] {
                        let mut browser = ScriptBrowser::new(Vec::new(), Vec::new());
                        browser.preflight_hangs = Some(lookup);
                        let req = PreparedRequest {
                            write,
                            method: if write { "POST" } else { "GET" }.to_string(),
                            ..prepared("s1r1")
                        };
                        let result = tokio::time::timeout(
                            Duration::from_secs(1),
                            http::send(&client, &mut browser, &req, soon(20)),
                        )
                        .await
                        .expect("HTTP preflight must stop at the run deadline");
                        assert!(!result.ok && !result.drift && !result.transport);
                        assert_eq!(result.status, None);
                        assert_eq!(result.stop, None, "write was never sent");
                        assert!(result.reason.unwrap().contains("time is up"));
                    }
                }
            });
        }

        #[test]
        fn page_send_aborts_in_page_fetch_at_run_budget() {
            block_on(async {
                let flow = flow_of(json!({}));
                for write in [false, true] {
                    let mut browser = ScriptBrowser::new(Vec::new(), Vec::new()).answering_in_page(
                        json!({ "status": 200, "redirected": false, "url": "https://a.test/", "text": "{}" }),
                    );
                    let req = PreparedRequest {
                        write,
                        method: if write { "POST" } else { "GET" }.to_string(),
                        ..prepared("s1r1")
                    };
                    let _ = page::send(&flow, &mut browser, &req, soon(500)).await;
                    let script = browser.last_eval.expect("page::send must evaluate fetch");
                    assert!(script.contains("AbortController"), "{script}");
                    assert!(script.contains("controller.abort"), "{script}");
                    assert!(script.contains("clearTimeout"), "{script}");
                    assert!(script.contains("signal: controller.signal"), "{script}");
                    if !write {
                        assert!(script.contains("controller.signal.aborted"), "{script}");
                    }
                }
            });
        }

        #[test]
        fn a_write_answered_with_a_challenge_page_is_unknown_not_blocked() {
            let (_, requests) = cart_write("http");
            let challenge = "<html><body>cf-chl captcha</body></html>";
            let r = tier_result(
                &requests[0],
                Tier::Http,
                Instant::now(),
                Ok((200, challenge.to_string())),
            );
            assert_eq!(r.stop, Some(Stop::OutcomeUnknown), "{:?}", r.reason);
            // A read keeps the challenge stop.
            let read = PreparedRequest {
                write: false,
                method: "GET".to_string(),
                ..requests[0].clone()
            };
            let r = tier_result(
                &read,
                Tier::Http,
                Instant::now(),
                Ok((200, challenge.to_string())),
            );
            assert_eq!(r.stop, Some(Stop::Blocked));
        }

        #[test]
        fn a_reference_in_a_path_finds_its_replayed_answer() {
            let templated = PreparedRequest {
                url: "https://a.test/items/{{@s1r1.id}}".to_string(),
                ..prepared("s1r2")
            };
            let entries = vec![replayed("https://a.test/items/7")];
            assert!(replay_lookup(&entries, &templated).is_ok());
            // The replay does not wait out the clock for it.
            let flow = click_flow();
            let mut browser = ScriptBrowser::new(Vec::new(), entries.clone());
            let started = Instant::now();
            let run = block_on(replay::capture(
                &flow,
                &[],
                &mut browser,
                &[&templated],
                Duration::from_secs(20),
                soon(3000),
            ))
            .ok()
            .unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "{:?}",
                started.elapsed()
            );
            assert!(run.failure.is_none(), "{:?}", run.failure);
            // With two candidates the unfilled path is ambiguous; the filled
            // one picks its own.
            let entries = vec![
                replayed("https://a.test/items/7"),
                replayed("https://a.test/items/8"),
            ];
            assert!(replay_lookup(&entries, &templated).is_err());
            let filled = PreparedRequest {
                url: "https://a.test/items/8".to_string(),
                ..templated.clone()
            };
            assert!(replay_lookup(&entries, &filled)
                .ok()
                .unwrap()
                .url
                .ends_with("/8"));
            // A different path or depth is still no match.
            let other = vec![
                replayed("https://a.test/orders/7"),
                replayed("https://a.test/items/7/x"),
            ];
            assert!(replay_lookup(&other, &templated).is_err());
        }

        #[test]
        fn reading_the_tab_url_cannot_outlast_the_run_deadline() {
            let flow = click_flow();
            let mut browser = ScriptBrowser::new(Vec::new(), Vec::new()).hanging_tab();
            let started = Instant::now();
            let run = block_on(replay::capture(
                &flow,
                &[],
                &mut browser,
                &[],
                Duration::from_secs(20),
                soon(300),
            ))
            .ok()
            .unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "{:?}",
                started.elapsed()
            );
            assert!(run.out_of_time(), "{:?}", run.failure);
            // The page tier reads the tab first.
            let req = PreparedRequest {
                url: "https://a.test/items".to_string(),
                ..prepared("s1r1")
            };
            let started = Instant::now();
            let r = block_on(page::send(&flow, &mut browser, &req, soon(300)));
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "{:?}",
                started.elapsed()
            );
            assert!(!r.ok && !r.drift, "{:?}", r.reason);
        }

        /// A server that sends headers and part of a body, then stalls.
        fn stalling_server() -> (String, std::net::TcpListener) {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/x", listener.local_addr().unwrap());
            let accepting = listener.try_clone().unwrap();
            std::thread::spawn(move || {
                if let Ok((mut stream, _)) = accepting.accept() {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{\"a\"",
                    );
                    std::thread::sleep(Duration::from_secs(4));
                }
            });
            (url, listener)
        }

        #[test]
        fn a_body_that_stalls_past_the_run_deadline_is_not_drift() {
            let (url, _listener) = stalling_server();
            let mut flow = flow_of(json!({ "startUrl": url }));
            let client = block_on(http_client(None, &flow)).unwrap();
            let req = PreparedRequest {
                url,
                ..prepared("s1r1")
            };
            let started = Instant::now();
            let r = block_on(run_http(&client, &req, None, None, soon(500)));
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "{:?}",
                started.elapsed()
            );
            assert!(!r.ok && !r.drift, "{:?}", r.reason);
            flow.verified_at = Some("then".to_string());
            finish_run(&mut flow, &[r], "now", 1, &Shape::default());
            assert_eq!(flow.verified_at.as_deref(), Some("then"));
        }

        #[test]
        fn a_write_body_that_stalls_is_unknown() {
            let (url, _listener) = stalling_server();
            let flow = flow_of(json!({ "startUrl": url }));
            let client = block_on(http_client(None, &flow)).unwrap();
            let req = PreparedRequest {
                url,
                write: true,
                method: "POST".to_string(),
                ..prepared("s1r1")
            };
            let r = block_on(run_http(&client, &req, None, None, soon(500)));
            assert_eq!(r.stop, Some(Stop::OutcomeUnknown), "{:?}", r.reason);
        }

        #[test]
        fn a_write_answer_captured_before_a_failing_command_is_answered_from_the_capture() {
            let flow = cart_flow();
            let mut browser = ScriptBrowser::new(
                failing_last_command(),
                vec![posted(Some(r#"{"ok":true}"#), 200)],
            );
            let result = send_write(&flow, &mut browser);
            assert!(
                result.ok && !result.drift,
                "drift={} stop={:?} {:?}",
                result.drift,
                result.stop,
                result.reason
            );
        }

        #[test]
        fn a_write_after_a_failing_command_without_a_capture_is_unknown() {
            let flow = cart_flow();
            let mut browser = ScriptBrowser::new(failing_last_command(), Vec::new());
            let result = send_write(&flow, &mut browser);
            assert_eq!(
                result.stop,
                Some(Stop::OutcomeUnknown),
                "{:?}",
                result.reason
            );
            assert!(!result.drift);
        }

        #[test]
        fn a_write_without_a_captured_body_is_unknown() {
            let flow = cart_flow();
            let req = prepare_all(&flow, &[]).unwrap().remove(0);
            // A 2xx with no body, a status 0, and a binary body: the site
            // may have applied the write, so none is drift.
            let mut binary = posted(Some("AAAA"), 200);
            binary.response_body_base64 = true;
            for e in [posted(None, 200), posted(None, 0), binary] {
                let r = replay::replay_result(&req, Instant::now(), Some(&e));
                assert_eq!(r.stop, Some(Stop::OutcomeUnknown), "{:?}", r.reason);
                assert!(!r.drift && !r.ok);
            }
            // A read with no body is still drift.
            let read = PreparedRequest {
                write: false,
                method: "GET".to_string(),
                ..req
            };
            let r = replay::replay_result(&read, Instant::now(), Some(&posted(None, 200)));
            assert!(r.drift && r.stop.is_none());
        }

        #[test]
        fn fixed_request_inputs_skips_placeholders_and_pii() {
            let mut req: Request = serde_json::from_value(json!({
                "id": "s1r1",
                "method": "POST",
                "url": "https://shop.test/api/order?limit=20&email=alice@example.com&q={{q}}",
                "body": r#"{"id":"kettle","qty":1,"method":"standard","name":"{{name}}","email":"alice@example.com"}"#,
                "expect": { "status": 200, "bytes": 40, "signature": null }
            }))
            .unwrap();
            let fixed = fixed_request_inputs(&req);
            assert_eq!(fixed.get("id").and_then(Value::as_str), Some("kettle"));
            assert_eq!(fixed.get("qty").and_then(Value::as_str), Some("1"));
            assert_eq!(
                fixed.get("method").and_then(Value::as_str),
                Some("standard")
            );
            assert_eq!(fixed.get("limit").and_then(Value::as_str), Some("20"));
            assert!(!fixed.contains_key("name"), "placeholders skipped");
            assert!(!fixed.contains_key("q"), "placeholders skipped");
            assert!(!fixed.contains_key("email"), "PII key skipped");
            req.body = Some(r#"{"note":"alice@example.com"}"#.to_string());
            assert!(
                !fixed_request_inputs(&req).contains_key("note"),
                "email-shaped value skipped"
            );
        }

        #[test]
        fn fixed_request_inputs_skips_an_address_inside_free_text() {
            let req: Request = serde_json::from_value(json!({
                "id": "s1r1",
                "method": "POST",
                "url": "https://shop.test/api/order?limit=20&note=Ring%20ada%40example.com&id=42",
                "body": r#"{"id":"kettle","qty":1,"note":"Ship to Ada Lovelace <ada@example.com>","comment":"line one\nmail ada@example.com","phone":"call 555-123-4567","ssn":"ssn 123-45-6789"}"#,
                "expect": { "status": 200, "bytes": 40, "signature": null }
            }))
            .unwrap();
            let fixed = fixed_request_inputs(&req);
            assert!(
                !fixed.contains_key("note"),
                "an address inside free text is personal: {fixed:?}"
            );
            assert!(
                !fixed.contains_key("comment"),
                "an address after a line break is personal: {fixed:?}"
            );
            assert!(
                !fixed.contains_key("phone"),
                "a phone number inside free text is personal: {fixed:?}"
            );
            assert!(
                !fixed.contains_key("ssn"),
                "an SSN inside free text is personal: {fixed:?}"
            );
            assert_eq!(fixed.get("id").and_then(Value::as_str), Some("kettle"));
            assert_eq!(fixed.get("qty").and_then(Value::as_str), Some("1"));
            let printed = Value::Object(fixed).to_string();
            assert!(!printed.contains("ada@example.com"), "{printed}");
            assert!(!printed.contains("555-123-4567"), "{printed}");
        }

        #[test]
        fn an_address_inside_longer_text_is_hidden_from_hints_and_urls() {
            for text in [
                "Ada Lovelace <ada@example.com>",
                "call ada@example.com",
                "Note: ada@example.com, gate 3",
                "(ada@example.com)",
                "first line\nada@example.com",
                "ada@example.com.",
            ] {
                assert!(hides_pair("note", text), "{text}");
                assert_eq!(
                    hint_example("note", Some(text)).as_deref(),
                    Some("<value>"),
                    "{text}"
                );
            }
            // Text without an address is still shown.
            assert!(!hides_pair("note", "leave at the door"));
            assert_eq!(
                hint_example("note", Some("leave at the door")).as_deref(),
                Some("leave at the door")
            );
            // A phone number or SSN inside longer text is personal too.
            for text in ["call 555-123-4567", "SSN 123-45-6789", "phone +14155550123"] {
                assert!(hides_pair("note", text), "{text}");
            }
            // Digit runs that are not phone-shaped stay visible.
            for text in ["delivered 2026-12-18", "qty 4 and 7", "order 1234567890"] {
                assert!(!hides_pair("note", text), "{text}");
            }
            // A value that only resembles an address, without a top-level
            // domain, is not personal.
            for text in ["@example", "v1@2", "ada@localhost", "a@b."] {
                assert!(!hides_pair("note", text), "{text}");
            }
            let masked = mask_pii_query_in_url(
                "https://shop.test/api/order?note=Ship%20it%20to%20ada%40example.com&limit=20",
            );
            assert!(!masked.contains("ada"), "{masked}");
            assert!(!masked.to_lowercase().contains("example.com"), "{masked}");
            assert!(masked.contains("limit=20"), "{masked}");
        }

        #[test]
        fn punycode_and_hyphenated_top_level_domains_count_as_addresses() {
            for text in [
                "ada@example.xn--p1ai",
                "ada@xn--e1afmkfd.xn--p1ai",
                "write to ada@example.xn--fiqs8s today",
                "ada@пример.рф",
                "ada@example.co-op",
                "x@y@example.com",
            ] {
                assert!(hides_pair("note", text), "{text}");
                assert_eq!(
                    hint_example("note", Some(text)).as_deref(),
                    Some("<value>"),
                    "{text}"
                );
            }
            let masked = mask_pii_query_in_url(
                "https://shop.test/api/order?contact=ada%40example.xn--p1ai&limit=20",
            );
            assert!(!masked.contains("ada"), "{masked}");
            assert!(!masked.contains("xn--p1ai"), "{masked}");
            assert!(masked.contains("limit=20"), "{masked}");
            // A word without a top-level domain is still not an address.
            for text in [
                "@example",
                "v1@2",
                "ada@localhost",
                "a@b.",
                "a@b.-",
                "a@b.x-",
            ] {
                assert!(!hides_pair("note", text), "{text}");
            }
        }

        #[test]
        fn fixed_request_inputs_drops_credential_shaped_keys_and_values() {
            let mut req: Request = serde_json::from_value(json!({
                "id": "s1r1",
                "method": "POST",
                "url": "https://shop.test/api/order?limit=20&access_token=abc123&session=zz9&api_key=k-7&page=2",
                "body": r#"{"id":"kettle","qty":1,"token":"abc123","apiKey":"k-7","authorization":"Bearer eyJhbGciOiJIUzI1NiJ9.x.y","refresh_token":"7c9f1e","method":"standard"}"#,
                "expect": { "status": 200, "bytes": 40, "signature": null }
            }))
            .unwrap();
            let fixed = fixed_request_inputs(&req);
            assert_eq!(fixed.get("id").and_then(Value::as_str), Some("kettle"));
            assert_eq!(fixed.get("qty").and_then(Value::as_str), Some("1"));
            assert_eq!(
                fixed.get("method").and_then(Value::as_str),
                Some("standard")
            );
            assert_eq!(fixed.get("limit").and_then(Value::as_str), Some("20"));
            assert_eq!(fixed.get("page").and_then(Value::as_str), Some("2"));
            for key in [
                "access_token",
                "session",
                "api_key",
                "token",
                "apiKey",
                "authorization",
                "refresh_token",
            ] {
                assert!(!fixed.contains_key(key), "credential key {key} skipped");
            }
            let printed = Value::Object(fixed.clone()).to_string();
            assert!(!printed.contains("abc123"), "{printed}");
            assert!(!printed.contains("zz9"), "{printed}");
            // A value shaped like key material is dropped whatever its key says.
            req.body = Some(
                r#"{"note":"sk_live_51H8xQ2eZvKYlo2C","label":"kettle","ref":"eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig"}"#
                    .to_string(),
            );
            let fixed = fixed_request_inputs(&req);
            assert!(!fixed.contains_key("note"), "token-shaped value skipped");
            assert!(!fixed.contains_key("ref"), "JWT-shaped value skipped");
            // Prefilled short credentials under recorder secret markers
            // (including `pass`, `cvv`, `card`, `contraseña`, `mpin`, `loginpin`,
            // `hotp`) and their compound or numbered spellings must never reach
            // fixedInputs or navigation hints.
            req.body = Some(
                r#"{"id":"kettle","pass":"h2","userPass":"x9","mpin":"1234","loginpin":"5678","hotp":"9012","cvv":"999","card":"4242","contraseña":"sec","userpassword":"p1","password2":"p2","secretKey1":"p3","method":"standard"}"#
                    .to_string(),
            );
            req.url =
                "https://shop.test/api/order?limit=20&pass=q2&mpin=4321&hotp=6543".to_string();
            let fixed = fixed_request_inputs(&req);
            for key in [
                "pass",
                "userPass",
                "mpin",
                "loginpin",
                "hotp",
                "cvv",
                "card",
                "contraseña",
                "userpassword",
                "password2",
                "secretKey1",
            ] {
                assert!(!fixed.contains_key(key), "secret marker key {key} skipped");
            }
            assert_eq!(fixed.get("id").and_then(Value::as_str), Some("kettle"));
            assert_eq!(
                fixed.get("method").and_then(Value::as_str),
                Some("standard")
            );
            let flow = flow_of(json!({
                "name": "order",
                "origin": "shop.test",
                "startUrl": "https://shop.test/",
                "output": "s1r1",
                "writes": [
                    { "id": "s1r1", "method": "POST", "url": "https://shop.test/api/order?pass=q2", "kind": "explicit", "step": 1 }
                ],
                "steps": [
                    {
                        "seq": 1,
                        "command": { "action": "click" },
                        "requests": [{
                            "id": "s1r1",
                            "method": "POST",
                            "url": "https://shop.test/api/order?pass=q2",
                            "body": r#"{"id":"kettle","pass":"h2","cvv":"999"}"#,
                        }],
                    }
                ],
            }));
            let summary = flow_summary(&StoredFlow {
                dir_origin: "shop.test".to_string(),
                flow,
            });
            let cli_hint =
                crate::output::format_flow_hint(&json!({ "flows": [summary.clone()] })).unwrap();
            let summary_json = summary.to_string();
            for text in [&cli_hint, &summary_json] {
                for secret in ["h2", "q2", "999"] {
                    assert!(!text.contains(secret), "leaked {secret} in: {text}");
                }
            }
        }

        #[test]
        fn non_secret_shipping_param_and_product_slug_are_not_masked() {
            // `shippingMethod` contains "pin" only inside "shipping", not at a token boundary.
            assert!(!is_credential_param_name("shippingMethod"));
            assert!(!is_credential_param_name("shipping_method"));
            assert!(!recorder::has_secret_marker("shippingMethod"));
            assert!(is_credential_param_name("pin"));
            assert!(is_credential_param_name("pinCode"));
            assert!(is_credential_param_name("user_pin"));
            assert!(is_credential_param_name("mpin"));
            assert!(is_credential_param_name("loginpin"));

            // Lowercase multi-word kebab product slugs with digits are not key material,
            // while UUIDs, hex tokens, prefixed keys, and slugs carrying a long opaque token stay masked.
            let slug = "sony-wh1000xm5-wireless-noise-canceling-headphones-2026";
            assert!(!looks_like_credential(slug));
            assert!(looks_like_credential(
                "550e8400-e29b-41d4-a716-446655440000"
            ));
            assert!(looks_like_credential("0123456789abcdef0123456789abcdef"));
            assert!(looks_like_credential(
                "reset-password-token-9f8e7d6c5b4a3210fedcba9876543210"
            ));

            let req: Request = serde_json::from_value(json!({
                "id": "s1r1",
                "method": "POST",
                "url": format!("https://shop.test/products/{slug}?shippingMethod=express&id=42&qty=2"),
                "body": r#"{"shippingMethod":"express","id":"42","qty":2}"#,
                "expect": { "status": 200, "bytes": 40, "signature": null }
            }))
            .unwrap();
            let fixed = fixed_request_inputs(&req);
            assert_eq!(
                fixed.get("shippingMethod").and_then(Value::as_str),
                Some("express")
            );
            assert_eq!(
                hint_example("shippingMethod", Some("express")).as_deref(),
                Some("express")
            );
            let masked = mask_pii_query_in_url(&req.url);
            assert!(
                masked.contains(&format!("/products/{slug}")),
                "product slug should stay visible, got: {masked}"
            );
            assert!(
                masked.contains("shippingMethod=express"),
                "shippingMethod should stay visible, got: {masked}"
            );
        }
    }
}
