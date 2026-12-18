/// Check if a session name is valid (alphanumeric, hyphens, and underscores only)
pub fn is_valid_session_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
}

/// Convert arbitrary caller-provided text into a valid session-name component.
pub fn sanitize_session_component(value: &str) -> String {
    let mut out = String::new();
    let mut last_was_sep = false;

    for c in value.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase().filter(|c| c.is_alphanumeric()));
            last_was_sep = false;
        } else if c == '-' || c == '_' {
            if !out.is_empty() && !last_was_sep {
                out.push(c);
                last_was_sep = true;
            }
        } else if !out.is_empty() && !last_was_sep {
            out.push('-');
            last_was_sep = true;
        }
    }

    while out.ends_with(['-', '_']) {
        out.pop();
    }

    out
}

/// Generate error message for invalid session name
pub fn session_name_error(name: &str) -> String {
    format!(
        "Invalid session name '{}'. Only alphanumeric characters, hyphens, and underscores are allowed.",
        name
    )
}

/// Fixed diagnostic for rejected page headers. The raw payload is never echoed
/// because a `--headers` value can carry session tokens.
const HEADERS_SHAPE_ERROR: &str = "expected a JSON object whose values are strings";

fn headers_shape_error(context: &str) -> String {
    format!("Invalid {context}: {HEADERS_SHAPE_ERROR}")
}

/// Parses a `--headers` argument as a JSON object of string values.
pub fn parse_headers_json(raw: &str) -> Result<serde_json::Value, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| headers_shape_error("--headers value"))?;
    headers_from_value(&value).map_err(|_| headers_shape_error("--headers value"))?;
    Ok(value)
}

/// Converts a page-header payload into a request header map, rejecting any
/// member that is not a string instead of coercing or dropping it.
pub fn headers_from_value(
    value: &serde_json::Value,
) -> Result<std::collections::HashMap<String, String>, String> {
    let map = value
        .as_object()
        .ok_or_else(|| headers_shape_error("headers value"))?;
    let mut headers = std::collections::HashMap::with_capacity(map.len());
    for (name, value) in map {
        let text = value
            .as_str()
            .ok_or_else(|| headers_shape_error("headers value"))?;
        headers.insert(name.clone(), text.to_string());
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_name_validation_accepts_supported_names() {
        for name in ["default", "next-loop", "next_loop", "café-東京_7"] {
            assert!(is_valid_session_name(name), "{name}");
        }
    }

    #[test]
    fn session_name_validation_rejects_empty_and_spaces() {
        for name in ["", "bad name"] {
            assert!(!is_valid_session_name(name), "{name}");
        }
    }

    #[test]
    fn sanitize_session_component_accepts_dotted_capital_i() {
        for (input, expected) in [
            ("İstanbul", "istanbul"),
            (" --İSTANBUL__東京 ", "istanbul_東京"),
            ("Ångström-東京_7", "ångström-東京_7"),
        ] {
            let component = sanitize_session_component(input);
            assert_eq!(component, expected);
            assert!(is_valid_session_name(&component), "{input}: {component}");
        }
    }

    #[test]
    fn sanitized_alphanumeric_characters_remain_valid_session_components() {
        for code in 0..=char::MAX as u32 {
            let Some(c) = char::from_u32(code).filter(|c| c.is_alphanumeric()) else {
                continue;
            };
            let component = sanitize_session_component(&c.to_string());
            assert!(
                is_valid_session_name(&component),
                "U+{code:04X} produced invalid session component {component:?}"
            );
        }
    }

    #[test]
    fn sanitize_session_component_produces_valid_component() {
        let value = sanitize_session_component("Next Dev Loop: /Users/me/worktree!");

        assert_eq!(value, "next-dev-loop-users-me-worktree");
        assert!(is_valid_session_name(&value));
    }

    #[test]
    fn sanitize_session_component_trims_separators() {
        assert_eq!(sanitize_session_component(" --Agent__ "), "agent");
    }

    #[test]
    fn page_headers_reject_invalid_shapes_without_echoing_input() {
        let secret = "Bearer sk-live-secret-token";
        for raw in [
            format!(r#"{{"Authorization": {secret}}}"#),
            format!(r#""{secret}""#),
            format!(r#"["{secret}"]"#),
            format!(r#"{{"Authorization": "{secret}", "X-Count": 1}}"#),
        ] {
            let message = parse_headers_json(&raw).unwrap_err();
            assert!(!message.contains(secret), "{message}");
            assert!(message.contains("JSON object"), "{message}");
        }

        let valid = parse_headers_json(&format!(r#"{{"Authorization": "{secret}"}}"#)).unwrap();
        assert_eq!(valid["Authorization"], secret);
        let message = headers_from_value(&serde_json::json!({"X-Token": ["sekret"]})).unwrap_err();
        assert!(!message.contains("sekret"), "{message}");

        let headers = headers_from_value(&serde_json::json!({"X-Token": "ok"})).unwrap();
        assert_eq!(headers.get("X-Token").map(String::as_str), Some("ok"));
        assert!(headers_from_value(&serde_json::json!({}))
            .unwrap()
            .is_empty());
    }
}
