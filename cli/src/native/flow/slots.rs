//! Where a recorded value counts as data.
//!
//! A save puts a param's placeholder back where the recorded value stood whole,
//! and then checks that the value did not stay literal anywhere a request would
//! send it. Only fields carry data: a URL's scheme and host name a site, a query
//! name names a field, an existing `{{...}}` placeholder stands for whatever the
//! run binds there, and a header the client formats (a media type, a cache
//! directive) holds syntax rather than a field. Reading any of those as data
//! refuses a save that parameterized the value correctly, so they are blanked
//! before the search.

use serde_json::Value;

use super::{decoded_forms, holds_secret};

/// Whether `haystack` holds `needle` standing alone, not as part of a longer
/// word: `tea` stands alone in `?q=tea` and in `tea,pot`, never in `team`.
fn contains_at_boundary(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    haystack.match_indices(needle).any(|(at, _)| {
        let before = haystack[..at].chars().next_back();
        let after = haystack[at + needle.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// Headers whose value the browser formats: a media type, an encoding or
/// language list, or a transport/cache directive. A param is never one of these
/// as a whole, so a recorded value that reads as a token inside one is syntax,
/// not a field.
fn formatted(name: &str) -> bool {
    matches!(
        name,
        "accept"
            | "accept-charset"
            | "accept-encoding"
            | "accept-language"
            | "cache-control"
            | "connection"
            | "content-encoding"
            | "content-language"
            | "content-type"
            | "dnt"
            | "keep-alive"
            | "pragma"
            | "priority"
            | "range"
            | "te"
            | "transfer-encoding"
            | "upgrade"
            | "upgrade-insecure-requests"
    )
}

/// Length in bytes of the `{{...}}` placeholder opening `text`, when it opens a
/// valid one (`{{name}}` or `{{@id.path}}`), as the template writer accepts it.
fn placeholder_len(text: &str) -> Option<usize> {
    let inner = text.strip_prefix("{{")?;
    let end = inner.find("}}")?;
    let name = &inner[..end];
    if name.is_empty()
        || name
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '{' | '}'))
    {
        return None;
    }
    Some(end + 4)
}

/// `text` without its existing placeholders: what a placeholder stands for is
/// bound at run time, so the text inside one is no recorded value.
fn drop_placeholders(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        match placeholder_len(rest) {
            Some(len) => at += len,
            None => {
                let c = rest.chars().next().unwrap_or_default();
                out.push(c);
                at += c.len_utf8().max(1);
            }
        }
    }
    out
}

/// When `text` is a single URL as a whole, return its path, query and fragment
/// without its scheme and host: a host names a site, and a param never fills
/// one, so `news` typed on `news.app.test` is not a literal value. Free text
/// that merely mentions a URL keeps all surrounding text intact so typed data
/// before an embedded URL is never hidden.
fn drop_url_host(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return text.to_string();
    }
    let Some(at) = trimmed.find("://") else {
        return text.to_string();
    };
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return text.to_string();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return text.to_string();
    }
    let after = &trimmed[at + 3..];
    after[after.find(['/', '?', '#']).unwrap_or(after.len())..].to_string()
}

/// `text` without the names of its `k=v` fields, keeping each value and the
/// path before it. A name names a field; only the value carries data, so a
/// typed `page` is not a literal value in an unrelated `?page=2`.
fn drop_field_names(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, part) in text.split('&').enumerate() {
        if i > 0 {
            out.push('&');
        }
        // The first name starts after the `?` that opens the query, if any.
        let start = if i == 0 {
            part.rfind('?').map_or(0, |at| at + 1)
        } else {
            0
        };
        match part[start..].find('=') {
            Some(eq) => {
                out.push_str(&part[..start]);
                out.push('=');
                out.push_str(&part[start + eq + 1..]);
            }
            None => out.push_str(part),
        }
    }
    out
}

/// Collect the strings and numbers of a JSON document, without its object keys:
/// a key names a field, and a `{"page":2}` key is not a literal `page`.
fn collect_data(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => map.values().for_each(|v| collect_data(v, out)),
        Value::Array(items) => items.iter().for_each(|v| collect_data(v, out)),
        Value::String(s) => out.push(s.clone()),
        Value::Number(n) => out.push(n.to_string()),
        _ => {}
    }
}

/// Recorded text reduced to what can carry a value: placeholders, a URL's host
/// and field names are blanked, and a JSON document keeps only its values. Text
/// that is neither stays as it stands.
fn carried(text: &str) -> String {
    let text = drop_placeholders(text);
    if let Ok(value) = serde_json::from_str::<Value>(&text) {
        let mut data = Vec::new();
        collect_data(&value, &mut data);
        return data
            .iter()
            .map(|value| drop_url_host(value))
            .collect::<Vec<_>>()
            .join(" ");
    }
    drop_field_names(&drop_url_host(&text))
}

/// One place a request sends or saves a recorded value.
pub(super) enum Field {
    /// A URL: its path and value, never its host or field names.
    Url(String),
    /// A body, or any other text where the value stands as written.
    Text(String),
    /// A header value, carried only where the whole value is the param.
    Header { name: String, value: String },
    /// The `Referer` or `Origin` header: a URL, never sent by an in-page fetch.
    Page(String),
}

impl Field {
    /// The recorded text as it stands, for a search that must not miss a value.
    pub(super) fn raw(&self) -> &str {
        match self {
            Field::Url(text) | Field::Text(text) | Field::Page(text) => text,
            Field::Header { value, .. } => value,
        }
    }

    /// Whether a typed value stayed literal here as a residual copy. Bodies,
    /// custom headers, and URL query/fragment values always check loose
    /// containment so alphanumeric prefixes or suffixes (such as `tel5550199`
    /// or `5550199acct` in JSON) are never missed even after another request
    /// parameterized the same input. Only URL path segments use a token
    /// boundary for pure ASCII-alphabetic words so unrelated paths such as
    /// `/api/team` do not collide with `tea`.
    pub(super) fn holds_residual(&self, value: &str) -> bool {
        match self {
            Field::Header { name, value: text } => {
                !formatted(name) && held_loose(&drop_placeholders(text), value)
            }
            Field::Text(text) => held_loose(&carried(text), value),
            Field::Url(text) | Field::Page(text) => {
                let data = carried(text);
                let (path, rest) = match data.find(['?', '#']) {
                    Some(at) => (&data[..at], &data[at..]),
                    None => (data.as_str(), ""),
                };
                if !rest.is_empty() && held_loose(rest, value) {
                    return true;
                }
                if value.chars().all(|c| c.is_ascii_alphabetic()) {
                    held_bounded(path, value)
                } else {
                    held_loose(path, value)
                }
            }
        }
    }

    /// Whether the value stayed literal here anywhere, inside a longer value too.
    pub(super) fn holds_loose(&self, value: &str) -> bool {
        match self {
            Field::Header { name, value: text } => {
                !formatted(name) && held_loose(&drop_placeholders(text), value)
            }
            Field::Url(text) | Field::Text(text) | Field::Page(text) => {
                held_loose(&carried(text), value)
            }
        }
    }

    /// Whether the value stayed literal here at all, as it stands, encoded or
    /// escaped. Nothing is blanked: a personal value must never slip through in
    /// a host, a field name or a formatted header.
    pub(super) fn holds_anywhere(&self, value: &str) -> bool {
        holds_secret(self.raw(), &[value.to_string()])
    }
}

/// Whether `text` holds `value` standing alone, as it stands, URL-encoded,
/// form-encoded, JSON-escaped or percent-decoded.
fn held_bounded(text: &str, value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let encoded = urlencoding::encode(value).into_owned();
    let plus = encoded.replace("%20", "+");
    let escaped = serde_json::to_string(value).unwrap_or_default();
    let escaped = escaped.trim_matches('"');
    let needles = [value, encoded.as_str(), plus.as_str(), escaped];
    needles
        .iter()
        .any(|needle| contains_at_boundary(text, needle))
        || decoded_forms(text)
            .iter()
            .any(|decoded| contains_at_boundary(decoded, value))
}

/// Whether `text` holds `value` anywhere, as it stands, encoded or decoded.
fn held_loose(text: &str, value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let encoded = urlencoding::encode(value).into_owned();
    let plus = encoded.replace("%20", "+");
    let escaped = serde_json::to_string(value).unwrap_or_default();
    let escaped = escaped.trim_matches('"');
    text.contains(value)
        || text.contains(&encoded)
        || text.contains(&plus)
        || text.contains(escaped)
        || decoded_forms(text).iter().any(|d| d.contains(value))
}

/// A kept header's value with the param's placeholder where the param stands as
/// the whole value. A value inside a media type or a list is syntax the server
/// parses, not a field, so typing `json` leaves `Accept: application/json` as
/// recorded instead of sending the typed value as the media type.
pub(super) fn templatize_header(name: &str, value: &str, params: &[(String, String)]) -> String {
    let whole = value.trim();
    if whole.is_empty() || formatted(name) {
        return value.to_string();
    }
    match params.iter().find(|(_, param)| param == whole) {
        Some((param, _)) => value.replacen(whole, &format!("{{{{{}}}}}", param), 1),
        None => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{build_flow_value, entry, traits};
    use super::super::{FlowRecorder, SaveInput};
    use super::*;
    use serde_json::json;

    #[test]
    fn a_host_a_field_name_a_placeholder_and_a_json_key_are_not_data() {
        assert_eq!(
            carried("https://news.app.test/api/items?page=2&q=kettle"),
            "/api/items?=2&=kettle"
        );
        assert_eq!(
            carried("https://app.test/api/search?q={{news}}"),
            "/api/search?="
        );
        assert_eq!(carried(r#"{"page":2,"note":"news"}"#), "news 2");
        // A whole URL inside a JSON value keeps its path and value, never its host.
        assert_eq!(carried(r#"{"url":"https://x.test/news"}"#), "/news");
        // Free text mentioning a URL preserves the text before the URL intact.
        assert_eq!(
            carried(r#"{"note":"call 555-0199 see https://x.test/help"}"#),
            "call 555-0199 see https://x.test/help"
        );
        // Text that is neither a URL nor JSON stands as it stands.
        assert_eq!(carried("application/json"), "application/json");
    }

    #[test]
    fn a_header_carries_a_param_only_as_its_whole_value() {
        let params = vec![
            ("q".to_string(), "json".to_string()),
            ("tenant".to_string(), "acme-corp".to_string()),
        ];
        // A typed `json` is not the media type the client sends.
        assert_eq!(
            templatize_header("accept", "application/json", &params),
            "application/json"
        );
        assert_eq!(templatize_header("content-type", "json", &params), "json");
        // A field header binds where the param is the whole value.
        assert_eq!(
            templatize_header("x-tenant", "acme-corp", &params),
            "{{tenant}}"
        );
        assert_eq!(
            templatize_header("x-note", "acme-corp ltd", &params),
            "acme-corp ltd"
        );
    }

    fn save(
        recorder: &FlowRecorder,
        entries: &[super::super::HarEntry],
    ) -> Result<serde_json::Value, String> {
        build_flow_value(SaveInput {
            name: "search",
            recorder,
            commands: &recorder.commands,
            description: None,
            entries,
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .map(|(flow, _)| flow)
    }

    #[test]
    fn a_typed_value_that_matches_a_placeholder_name_saves() {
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
            &json!({ "action": "fill", "selector": "#q", "value": "news" }),
            None,
            Some(&traits("text", "", "news")),
        );
        r.tag_now("search");
        let search = entry(
            "search",
            "https://app.test/api/search?q=news",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        );
        let flow =
            save(&r, &[search]).expect("a value equal to its own placeholder name must save");
        assert!(flow.to_string().contains("?q={{news}}"), "{flow}");
    }

    #[test]
    fn a_typed_value_that_matches_a_host_label_or_a_query_name_saves() {
        let mut r = FlowRecorder::default();
        r.begin_capture(None);
        r.begin_command(
            "navigate",
            &json!({ "action": "navigate", "url": "https://news.app.test/" }),
            None,
            None,
        );
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#q", "value": "news" }),
            None,
            Some(&traits("text", "", "news")),
        );
        r.tag_now("search");
        r.begin_command(
            "fill",
            &json!({ "action": "fill", "selector": "#term", "value": "page" }),
            None,
            Some(&traits("text", "", "term")),
        );
        r.tag_now("items");
        let search = entry(
            "search",
            "https://news.app.test/api/search?q=news&page=2",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        );
        let items = entry(
            "items",
            "https://news.app.test/api/items?page=2",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        );
        let flow = save(&r, &[search, items])
            .expect("a host label and an unrelated field name are not data");
        assert!(flow.to_string().contains("?q={{news}}&page=2"), "{flow}");
    }

    #[test]
    fn a_typed_value_that_reads_as_a_media_type_stays_out_of_the_accept_header() {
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
            &json!({ "action": "fill", "selector": "#q", "value": "json" }),
            None,
            Some(&traits("text", "", "q")),
        );
        r.tag_now("search");
        let search = entry(
            "search",
            "https://app.test/api/search?q=json",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        );
        let flow = save(&r, &[search]).expect("a media type is not a field");
        // The request was recorded during the fill, the second step.
        let request = &flow["steps"][1]["requests"][0];
        assert_eq!(request["headers"]["Accept"], "application/json");
        assert!(
            request["url"].as_str().unwrap().contains("q={{q}}"),
            "{flow}"
        );
    }

    #[test]
    fn a_typed_value_that_survives_literally_still_refuses_to_save() {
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
            &json!({ "action": "fill", "selector": "#q", "value": "news" }),
            None,
            Some(&traits("text", "", "news")),
        );
        r.tag_now("search");
        let search = entry(
            "search",
            "https://app.test/api/search?q=news",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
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
        // A value inside a longer body value stays literal.
        audit.post_data = Some(r#"{"note":"news desk"}"#.to_string());
        let err = save(&r, &[search, audit]).unwrap_err();
        assert!(err.contains("typed param news"), "{err}");
        assert!(err.contains("would remain literal"), "{err}");
    }

    #[test]
    fn a_compound_custom_header_holding_a_typed_value_refuses_to_save() {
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
            &json!({ "action": "fill", "selector": "#q", "value": "555-0199" }),
            None,
            Some(&traits("text", "", "q")),
        );
        r.tag_now("search");
        let mut search = entry(
            "search",
            "https://app.test/api/search?q=555-0199",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        );
        search
            .request_headers
            .push(("X-Search".to_string(), "phone:555-0199".to_string()));
        let err = save(&r, &[search]).unwrap_err();
        assert!(err.contains("typed param q"), "{err}");
        assert!(err.contains("would remain literal"), "{err}");
        assert!(!err.contains("555-0199"), "{err}");
    }

    #[test]
    fn a_typed_value_before_an_embedded_url_in_json_refuses_to_save() {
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
            &json!({ "action": "fill", "selector": "#q", "value": "555-0199" }),
            None,
            Some(&traits("text", "", "q")),
        );
        r.tag_now("search");
        let search = entry(
            "search",
            "https://app.test/api/search?q=555-0199",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        );
        r.tag_now("note");
        let mut note = entry(
            "note",
            "https://app.test/api/note",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        note.method = "POST".to_string();
        note.post_data = Some(r#"{"note":"call 555-0199 https://app.test/help"}"#.to_string());
        let err = save(&r, &[search, note]).unwrap_err();
        assert!(err.contains("typed param q"), "{err}");
        assert!(err.contains("would remain literal"), "{err}");
        assert!(!err.contains("555-0199"), "{err}");
    }

    #[test]
    fn a_typed_value_with_alphanumeric_affix_in_json_refuses_to_save() {
        for body in [
            r#"{"ref":"tel5550199"}"#,
            r#"{"ref":"5550199acct"}"#,
            r#"{"ref":"id5550199x"}"#,
        ] {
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
                &json!({ "action": "fill", "selector": "#q", "value": "5550199" }),
                None,
                Some(&traits("text", "", "q")),
            );
            r.tag_now("search");
            let search = entry(
                "search",
                "https://app.test/api/search?q=5550199",
                "Fetch",
                "application/json",
                r#"{"items":[]}"#,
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
            audit.post_data = Some(body.to_string());
            let err = save(&r, &[search, audit]).unwrap_err();
            assert!(err.contains("typed param q"), "{body}: {err}");
            assert!(err.contains("would remain literal"), "{body}: {err}");
            assert!(!err.contains("5550199"), "{body}: {err}");
        }
    }
}
