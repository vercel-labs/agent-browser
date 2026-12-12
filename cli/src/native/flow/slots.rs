//! Where a recorded value counts as data.
//!
//! A save puts a param's placeholder back where the recorded value stood whole,
//! and then checks that the value did not stay literal anywhere a request would
//! send it. Structural syntax that a param never fills — a request URL's own
//! scheme and host, an existing `{{...}}` placeholder, and browser-formatted
//! protocol headers such as `Accept` — is excluded so a save that parameterized
//! the value correctly is not falsely rejected. Request bodies, custom headers,
//! query strings (including keys), and unreached URL paths are never exempt.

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

/// When `text` is a single `http`/`https` URL as a whole, return its path,
/// query and fragment without its scheme and host: a host names a site, and a
/// param never fills one, so `news` typed on `news.app.test` is not a literal
/// value. Anything else stays intact.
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

/// One place a request sends or saves a recorded value.
pub(super) enum Field {
    /// A request or write URL: its path, query and fragment, never its own host.
    Url(String),
    /// A request body (JSON, form, multipart, or raw): checked verbatim after
    /// removing existing `{{...}}` placeholders.
    Text(String),
    /// A header value; browser-formatted syntax headers are skipped.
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

    /// Whether a typed value stayed literal here as a residual copy. Bodies
    /// (including JSON keys, form keys, and strings mentioning URLs), custom
    /// headers, and URL query/fragment strings (including query keys) always
    /// check loose containment. URL path segments also check loose containment
    /// unless `reached` is true and `value` is a pure ASCII-alphabetic word, in
    /// which case a token boundary avoids colliding unrelated paths such as
    /// `/api/team` with a parameterized `tea`.
    pub(super) fn holds_residual(&self, value: &str, reached: bool) -> bool {
        match self {
            Field::Header { name, value: text } => {
                !formatted(name) && held_loose(&drop_placeholders(text), value)
            }
            Field::Text(text) => held_loose(&drop_placeholders(text), value),
            Field::Url(text) | Field::Page(text) => {
                let data = drop_url_host(&drop_placeholders(text));
                let (path, rest) = match data.find(['?', '#']) {
                    Some(at) => (&data[..at], &data[at..]),
                    None => (data.as_str(), ""),
                };
                if !rest.is_empty() && held_loose(rest, value) {
                    return true;
                }
                if reached && value.chars().all(|c| c.is_ascii_alphabetic()) {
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
            Field::Text(text) => held_loose(&drop_placeholders(text), value),
            Field::Url(text) | Field::Page(text) => {
                held_loose(&drop_url_host(&drop_placeholders(text)), value)
            }
        }
    }

    /// Whether the value stayed literal here at all, as it stands, encoded or
    /// escaped. Nothing is blanked: a personal value must never slip through in
    /// a host, a field name or a formatted header.
    pub(super) fn holds_anywhere(&self, value: &str) -> bool {
        holds_secret(self.raw(), &[value.to_string()]) || held_loose(self.raw(), value)
    }
}

/// Collect all object keys, string values, and numbers from a parsed JSON value
/// so JSON escapes (such as `\u002b` -> `+`) are decoded before form/percent
/// normalization while never skipping JSON keys.
fn collect_json_atoms(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                out.push(k.clone());
                collect_json_atoms(v, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_atoms(item, out);
            }
        }
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Number(n) => out.push(n.to_string()),
        _ => {}
    }
}

/// Extract and JSON-unescape quoted string literals from text that may not be
/// valid JSON as a whole (for example when an unquoted `{{id}}` placeholder was
/// removed earlier).
fn unescape_json_string_literals(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        let mut escaped = false;
        while i < bytes.len() {
            if escaped {
                escaped = false;
            } else if bytes[i] == b'\\' {
                escaped = true;
            } else if bytes[i] == b'"' {
                if let Ok(decoded) = serde_json::from_str::<String>(&text[start..=i]) {
                    out.push(decoded);
                }
                i += 1;
                break;
            }
            i += 1;
        }
    }
    out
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

/// Whether `text` holds `value` anywhere, as it stands, encoded or decoded
/// (including JSON-unescape before form/percent decoding).
fn held_loose(text: &str, value: &str) -> bool {
    held_loose_depth(text, value, 0)
}

fn held_loose_depth(text: &str, value: &str, depth: u8) -> bool {
    if value.is_empty() {
        return false;
    }
    let encoded = urlencoding::encode(value).into_owned();
    let plus = encoded.replace("%20", "+");
    let escaped = serde_json::to_string(value).unwrap_or_default();
    let escaped = escaped.trim_matches('"');
    if text.contains(value)
        || text.contains(&encoded)
        || text.contains(&plus)
        || text.contains(escaped)
    {
        return true;
    }
    let decoded = decoded_forms(text);
    if decoded.iter().any(|d| d.contains(value)) {
        return true;
    }
    if depth >= 2 {
        return false;
    }
    let check_json = |candidate: &str| {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(candidate) {
            let mut atoms = Vec::new();
            collect_json_atoms(&parsed, &mut atoms);
            return atoms
                .iter()
                .any(|atom| held_loose_depth(atom, value, depth + 1));
        }
        if candidate.contains('\\') && candidate.contains('"') {
            return unescape_json_string_literals(candidate)
                .iter()
                .any(|atom| held_loose_depth(atom, value, depth + 1));
        }
        false
    };
    check_json(text) || decoded.iter().any(|d| check_json(d))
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
    fn url_host_and_placeholders_are_excluded_without_hiding_free_text() {
        assert_eq!(
            drop_url_host(&drop_placeholders(
                "https://news.app.test/api/search?q={{news}}&page=2"
            )),
            "/api/search?q=&page=2"
        );
        // Free text mentioning a URL preserves the text before the URL intact.
        assert_eq!(
            drop_url_host("call 555-0199 see https://x.test/help"),
            "call 555-0199 see https://x.test/help"
        );
        // Non-http schemes never hide a prefix.
        assert_eq!(
            drop_url_host("5550199+https://x.test/help"),
            "5550199+https://x.test/help"
        );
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
    fn a_typed_value_that_matches_the_site_host_label_saves() {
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
        let search = entry(
            "search",
            "https://news.app.test/api/search?q=news&page=2",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        );
        let flow = save(&r, &[search]).expect("the request host label is not residual data");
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

    #[test]
    fn a_typed_value_in_a_dynamic_form_or_query_key_refuses_to_save() {
        // Dynamic form key (including percent-encoded form).
        for form_body in ["filter[555-0199]=1", "filter%5B555%2D0199%5D=1"] {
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
            r.tag_now("post");
            let mut post = entry(
                "post",
                "https://app.test/api/submit",
                "Fetch",
                "application/json",
                r#"{"ok":true}"#,
            );
            post.method = "POST".to_string();
            post.request_headers.push((
                "Content-Type".to_string(),
                "application/x-www-form-urlencoded".to_string(),
            ));
            post.post_data = Some(form_body.to_string());
            let err = save(&r, &[post]).unwrap_err();
            assert!(err.contains("typed param q"), "{form_body}: {err}");
            assert!(!err.contains("555-0199"), "{form_body}: {err}");
        }

        // Dynamic query key.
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
        r.tag_now("get");
        let get = entry(
            "get",
            "https://app.test/api/search?filter%5B555-0199%5D=1",
            "Fetch",
            "application/json",
            r#"{"items":[]}"#,
        );
        let err = save(&r, &[get]).unwrap_err();
        assert!(err.contains("typed param q"), "{err}");
        assert!(!err.contains("555-0199"), "{err}");
    }

    #[test]
    fn an_unreached_alphabetic_typed_value_in_an_affixed_url_path_refuses_to_save() {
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
            &json!({ "action": "fill", "selector": "#q", "value": "alice" }),
            None,
            Some(&traits("text", "", "q")),
        );
        r.tag_now("profile");
        let profile = entry(
            "profile",
            "https://app.test/api/users/useralice/profile",
            "Fetch",
            "application/json",
            r#"{"ok":true}"#,
        );
        let err = save(&r, &[profile]).unwrap_err();
        assert!(err.contains("typed param q"), "{err}");
        assert!(err.contains("would remain literal"), "{err}");
        assert!(!err.contains("alice"), "{err}");
    }

    #[test]
    fn a_json_escaped_form_encoded_typed_value_refuses_to_save() {
        for body in [
            r#"{"params":"q=Jane\u002bDoe&hits=20"}"#,
            r#"{"params":"q=Jane\u002520Doe&hits=20"}"#,
            r#"{"q":"Jane Doe","params":"filter=Jane\u002bDoe"}"#,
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
                &json!({ "action": "fill", "selector": "#q", "value": "Jane Doe" }),
                None,
                Some(&traits("text", "", "q")),
            );
            r.tag_now("query");
            let mut query = entry(
                "query",
                "https://app.test/api/query",
                "Fetch",
                "application/json",
                r#"{"items":[]}"#,
            );
            query.method = "POST".to_string();
            query.post_data = Some(body.to_string());
            let err = save(&r, &[query]).unwrap_err();
            assert!(err.contains("typed param q"), "{body}: {err}");
            assert!(err.contains("would remain literal"), "{body}: {err}");
            assert!(!err.contains("Jane Doe"), "{body}: {err}");
        }
    }
}
