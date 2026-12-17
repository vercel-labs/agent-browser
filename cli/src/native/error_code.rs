//! Machine-readable codes the daemon attaches to a failed command.

const PRECONDITION_CODES: [&str; 6] = [
    "file_not_found",
    "not_file_input",
    "no_baseline",
    "baseline_mismatch",
    "no_har_recording",
    "unsupported_event_group",
];

pub(crate) const ENGINE_CODES: [&str; 8] = [
    "engine_not_installed",
    "engine_unsupported_version",
    "driver_not_installed",
    "driver_failed_to_start",
    "remote_automation_disabled",
    "unknown_engine",
    "unknown_provider",
    "action_unsupported",
];

const SESSION_CODES: [&str; 6] = [
    "tab_gone",
    "page_wedged",
    "attach_required",
    "auto_connect_discovery_timeout",
    "auto_connect_approval_timeout",
    "auto_connect_setup_timeout",
];

/// The code an error declares with a `<code>: ` prefix and a message after it.
pub(crate) fn declared_code(error: &str) -> Option<&'static str> {
    let (head, _) = error.split_once(": ")?;
    if error_missing(error) {
        return None;
    }
    PRECONDITION_CODES
        .iter()
        .chain(ENGINE_CODES.iter())
        .chain(SESSION_CODES.iter())
        .copied()
        .find(|code| *code == head)
}

/// The precondition code an error declares, for callers that only ask about those.
pub(crate) fn precondition_code(error: &str) -> Option<&'static str> {
    let (head, _) = error.split_once(": ")?;
    if error_missing(error) {
        return None;
    }
    PRECONDITION_CODES
        .iter()
        .copied()
        .find(|code| *code == head)
}

fn error_missing(error: &str) -> bool {
    error
        .split_once(": ")
        .is_some_and(|(_, message)| message.trim().is_empty())
}

/// Adds context to a failure without dropping the code it already carries.
pub(crate) fn wrap_preserving_code(prefix: &str, error: String) -> String {
    match declared_code(&error) {
        Some(code) => format!("{code}: {prefix}: {}", &error[code.len() + 2..]),
        None => format!("{prefix}: {error}"),
    }
}

/// Adds `code` to a message that does not carry one yet.
pub(crate) fn ensure_code(message: String, code: &str) -> String {
    if declared_code(&message).is_some() {
        message
    } else {
        format!("{code}: {message}")
    }
}

/// The failure for an engine binary the caller pointed at that does not exist.
pub(crate) fn engine_not_installed(label: &str, path: &std::path::Path) -> String {
    format!(
        "engine_not_installed: {label} not found at {}",
        path.display()
    )
}

/// The Safari failure reported when the driver refuses a session for it.
pub(crate) fn remote_automation_disabled() -> String {
    "remote_automation_disabled: Safari refused the session because Allow Remote Automation is off. Run 'safaridriver --enable' or enable Safari > Settings > Developer > Allow remote automation, then retry.".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_is_recognized_through_its_prefix() {
        for code in PRECONDITION_CODES
            .iter()
            .chain(ENGINE_CODES.iter())
            .chain(SESSION_CODES.iter())
        {
            let error = format!("{code}: something went wrong");

            assert_eq!(declared_code(&error), Some(*code), "{error}");
        }
    }

    #[test]
    fn a_code_without_a_message_is_not_a_code() {
        for error in ["unknown_engine: ", "unknown_engine:", "unknown_engine"] {
            assert_eq!(declared_code(error), None, "{error}");
        }
    }

    #[test]
    fn an_unlisted_prefix_is_not_a_code() {
        for error in [
            "webmcp_unsupported: no domain",
            "no such element: named",
            "",
        ] {
            assert_eq!(declared_code(error), None, "{error}");
        }
    }

    #[test]
    fn wrapping_keeps_the_code_in_front() {
        assert_eq!(
            wrap_preserving_code("Auto-launch failed", "unknown_engine: nope".to_string()),
            "unknown_engine: Auto-launch failed: nope"
        );
        assert_eq!(
            wrap_preserving_code("Provider failed", "boom".to_string()),
            "Provider failed: boom"
        );
    }

    #[test]
    fn a_missing_code_is_added_once() {
        assert_eq!(
            ensure_code("boom".to_string(), "driver_failed_to_start"),
            "driver_failed_to_start: boom"
        );
        assert_eq!(
            ensure_code(
                "engine_not_installed: gone".to_string(),
                "driver_failed_to_start"
            ),
            "engine_not_installed: gone"
        );
    }
}
