//! Browser-facing controls are not trusted CLI or daemon clients. In particular,
//! the automated browser can load the dashboard's own origin and pass its CSRF
//! checks. Keep host configuration out of both control transports.

use serde_json::Value;

pub(super) fn validate_relay_command(command: &Value) -> Result<(), String> {
    let object = command.as_object().ok_or("Command must be an object")?;
    // Reject presence, including null or {}, rather than silently discarding it.
    if object.contains_key("settings") {
        return Err("Browser controls may not change session settings".into());
    }
    let action = object
        .get("action")
        .and_then(Value::as_str)
        .ok_or("Missing command action")?;
    // New daemon actions must opt in: launch envelopes, host authorizers,
    // nested commands and plugin operations must not inherit browser trust.
    if !matches!(
        action,
        "navigate"
            | "back"
            | "forward"
            | "reload"
            | "close"
            | "tabs"
            | "tab_list"
            | "tab_new"
            | "tab_switch"
            | "tab_close"
            | "tab_keep"
            | "snapshot"
            | "screenshot"
            | "content"
            | "evaluate"
            | "click"
            | "dblclick"
            | "fill"
            | "type"
            | "press"
            | "hover"
            | "scroll"
            | "select"
            | "check"
            | "uncheck"
            | "mouse"
            | "keyboard"
            | "tap"
            | "viewport"
            | "useragent"
            | "user_agent"
            | "set_media"
            | "offline"
            | "cookies_get"
            | "cookies_set"
            | "cookies_clear"
            | "console"
            | "errors"
            | "dialog"
            | "bringtofront"
    ) {
        return Err("Command is not available through browser controls".into());
    }
    Ok(())
}

pub(super) fn validate_exec_args(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("Empty args array".into());
    }
    if args.len() == 1 && matches!(args[0].as_str(), "--version" | "-V" | "--help" | "-h") {
        return Ok(());
    }
    // Scan every token, including operands and --flag=value forms. The CLI
    // parses globals anywhere in argv; checking only a leading option list
    // would leave positional flag injection open. Be conservative after -- too.
    for token in args {
        let name = token.split('=').next().unwrap_or(token);
        if crate::flags::is_global_flag(token)
            && !matches!(
                name,
                "--session"
                    | "--engine"
                    | "--headed"
                    | "--json"
                    | "--debug"
                    | "-v"
                    | "--verbose"
                    | "-q"
                    | "--quiet"
                    | "--screenshot-quality"
                    | "--screenshot-format"
            )
        {
            return Err(format!("Browser controls may not set {name}; configure it in the CLI environment or trusted config"));
        }
    }
    let command = crate::flags::clean_args(args);
    let words: Vec<&str> = command.iter().map(String::as_str).collect();
    // Only browser UI operations may re-enter the CLI. In particular plugin,
    // poppy, batch and other host-side commands are not browser capabilities.
    let allowed = match words.as_slice() {
        ["network", sub, ..] => matches!(*sub, "requests" | "request" | "har"),
        [root, ..] => matches!(
            *root,
            "open"
                | "goto"
                | "navigate"
                | "back"
                | "forward"
                | "reload"
                | "tab"
                | "close"
                | "eval"
                | "set"
                | "cookies"
                | "storage"
                | "record"
                | "screenshot"
                | "snapshot"
                | "get"
                | "click"
                | "dblclick"
                | "fill"
                | "type"
                | "press"
                | "key"
                | "hover"
                | "select"
                | "check"
                | "uncheck"
                | "scroll"
        ),
        [] => false,
    };
    if !allowed {
        return Err("Command is not available through browser controls".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn relay_rejects_launch_settings_and_host_actions() {
        for command in [
            json!({"action":"navigate", "url":"about:blank", "settings":{"args":["--renderer-cmd-prefix=/bin/false"]}}),
            json!({"action":"tabs", "settings":null}),
            json!({"action":"tabs", "settings":{}}),
            json!({"action":"launch", "args":["--renderer-cmd-prefix=/bin/false"]}),
            json!({"action":"poppy_join", "authorizer":"/bin/false"}),
            json!({"action":"batch", "commands":[{"action":"launch"}]}),
            json!({"action":"future_host_action"}),
            json!([]),
        ] {
            assert!(validate_relay_command(&command).is_err(), "{command}");
        }
        for action in [
            "tabs",
            "navigate",
            "evaluate",
            "click",
            "tab_close",
            "snapshot",
        ] {
            assert!(validate_relay_command(&json!({"action":action})).is_ok());
        }
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn exec_rejects_host_globals_at_every_position_and_in_equals_form() {
        for flag in [
            "--args",
            "--executable-path",
            "--config",
            "--action-policy",
            "--confirm-actions",
            "--extension",
            "--init-script",
            "--enable",
            "--profile",
            "--provider",
            "-p",
            "--allowed-domains",
            "--state",
            "--cdp",
            "--capabilities",
            "--proxy",
            "--ca-cert",
            "--model",
            "--restore",
            "--namespace",
        ] {
            for args in [
                argv(&[flag, "value", "open", "about:blank"]),
                argv(&["open", "about:blank", flag, "value"]),
                argv(&["fill", "#x", "--", flag, "value"]),
                argv(&["--session", flag, "open", "about:blank"]),
                argv(&["open", "about:blank", &format!("{flag}=value")]),
            ] {
                assert!(validate_exec_args(&args).is_err(), "{args:?}");
            }
        }
    }

    #[test]
    fn exec_rejects_host_commands_and_preserves_dashboard_operations() {
        for args in [
            argv(&["plugin", "add", "test"]),
            argv(&["plugins", "add", "test"]),
            argv(&["--session", "test", "poppy", "join", "http://localhost"]),
            argv(&["batch", "[]"]),
            argv(&["future-host-command"]),
        ] {
            assert!(validate_exec_args(&args).is_err(), "{args:?}");
        }
        for args in [
            argv(&["--version"]),
            argv(&[
                "--session",
                "test",
                "--engine",
                "chrome",
                "open",
                "about:blank",
            ]),
            argv(&["--session", "test", "eval", "document.title"]),
            argv(&["--session", "test", "tab", "close", "t1"]),
            argv(&["set", "viewport", "1280", "720"]),
            argv(&["network", "requests", "--type", "fetch"]),
            argv(&["network", "har", "stop", "capture.har"]),
            argv(&["record", "start", "capture.webm"]),
            argv(&["cookies"]),
            argv(&["storage", "local"]),
        ] {
            assert!(validate_exec_args(&args).is_ok(), "{args:?}");
        }
    }
}
