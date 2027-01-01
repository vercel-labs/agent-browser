//! Integration tests for `agent-browser doctor`.
//!
//! These tests spawn the real CLI binary via `env!("CARGO_BIN_EXE_*")` and
//! verify the doctor command produces sane output. They override
//! `AGENT_BROWSER_SOCKET_DIR` and `HOME` / `USERPROFILE` so the doctor
//! inspects a throwaway directory and never touches the user's real state.

use std::process::Command;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");

fn build_doctor_cmd(tmp: &TempDir, args: &[&str]) -> Command {
    let socket_dir = tmp.path().join("sockets");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&socket_dir).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .env("AGENT_BROWSER_SOCKET_DIR", &socket_dir)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        // Keep the launch test's skip-logic deterministic across hosts.
        .env_remove("AGENT_BROWSER_PROVIDER")
        .env_remove("AGENT_BROWSER_CDP")
        // Don't emit color codes into captured stdout.
        .env("NO_COLOR", "1");
    cmd
}

#[test]
fn doctor_offline_quick_json_emits_valid_payload() {
    let tmp = TempDir::new().unwrap();

    let output = build_doctor_cmd(&tmp, &["doctor", "--offline", "--quick", "--json"])
        .output()
        .expect("failed to invoke agent-browser doctor");

    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8(output.stdout).expect("stdout should be utf8");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    // Exit code 0 (all pass) or 1 (one or more fails) are both valid outcomes;
    // the doctor may legitimately report a failure on a host without Chrome.
    assert!(
        code == 0 || code == 1,
        "unexpected exit code {}\nstdout:\n{}\nstderr:\n{}",
        code,
        stdout,
        stderr,
    );

    let payload: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout was not JSON: {}\n---\n{}", e, stdout));

    assert!(payload.get("success").is_some(), "missing success field");
    assert!(payload.get("summary").is_some(), "missing summary field");
    assert!(payload.get("fixed").is_some(), "missing fixed field");

    let summary = &payload["summary"];
    assert!(summary["pass"].is_number());
    assert!(summary["warn"].is_number());
    assert!(summary["fail"].is_number());

    let checks = payload["checks"]
        .as_array()
        .expect("checks should be an array");
    assert!(!checks.is_empty(), "checks array should not be empty");

    // Every check must have a non-empty id / category / status / message.
    for c in checks {
        assert!(
            c["id"].as_str().is_some_and(|s| !s.is_empty()),
            "check missing id: {}",
            c
        );
        assert!(
            c["category"].as_str().is_some_and(|s| !s.is_empty()),
            "check missing category: {}",
            c
        );
        let status = c["status"].as_str().expect("status should be string");
        assert!(
            ["pass", "warn", "fail", "info"].contains(&status),
            "unexpected status {:?}",
            status
        );
        assert!(
            c["message"].as_str().is_some_and(|s| !s.is_empty()),
            "check missing message: {}",
            c
        );
    }

    // Check IDs must be unique now that providers / sessions / skipped-launch
    // states each carry their own ID suffix.
    let mut seen = std::collections::HashSet::new();
    for c in checks {
        let id = c["id"].as_str().unwrap();
        assert!(
            seen.insert(id.to_string()),
            "duplicate check id in JSON output: {}\nfull payload:\n{}",
            id,
            stdout
        );
    }
}

#[test]
fn doctor_help_describes_flags_and_examples() {
    let tmp = TempDir::new().unwrap();

    let output = build_doctor_cmd(&tmp, &["doctor", "--help"])
        .output()
        .expect("failed to invoke agent-browser doctor --help");

    assert!(
        output.status.success(),
        "doctor --help should exit 0; got {:?}",
        output.status
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout should be utf8");

    for needle in [
        "agent-browser doctor",
        "--offline",
        "--quick",
        "--fix",
        "--json",
        "Exit codes",
    ] {
        assert!(
            stdout.contains(needle),
            "doctor --help output missing {:?}\n---\n{}",
            needle,
            stdout
        );
    }
}

/// Run `doctor --offline --quick --json` with the provider variables cleared
/// and return the exit code plus the parsed payload.
fn run_provider_doctor(
    tmp: &TempDir,
    provider: &str,
    key_var: &str,
    key_value: Option<&str>,
) -> (i32, serde_json::Value) {
    let mut cmd = build_doctor_cmd(tmp, &["doctor", "--offline", "--quick", "--json"]);
    cmd.env("AGENT_BROWSER_PROVIDER", provider)
        .env_remove(key_var);
    if let Some(value) = key_value {
        cmd.env(key_var, value);
    }

    let output = cmd.output().expect("failed to invoke agent-browser doctor");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8(output.stdout).expect("stdout should be utf8");
    let payload: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout was not JSON: {}\n---\n{}", e, stdout));
    (code, payload)
}

fn doctor_check<'a>(payload: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    payload["checks"]
        .as_array()
        .expect("checks should be an array")
        .iter()
        .find(|c| c["id"] == id)
        .unwrap_or_else(|| {
            panic!(
                "missing {} in doctor output:\n{}",
                id,
                serde_json::to_string_pretty(payload).unwrap()
            )
        })
}

#[test]
fn doctor_fails_for_a_selected_provider_without_a_usable_key() {
    let tmp = TempDir::new().unwrap();
    for (provider, key_var, key_value, check_id) in [
        (
            "browser-use",
            "BROWSER_USE_API_KEY",
            None,
            "providers.browseruse",
        ),
        (
            "browserbase",
            "BROWSERBASE_API_KEY",
            Some(""),
            "providers.browserbase",
        ),
    ] {
        let (code, payload) = run_provider_doctor(&tmp, provider, key_var, key_value);
        let entry = doctor_check(&payload, check_id);
        assert_eq!(
            entry["status"].as_str(),
            Some("fail"),
            "{} without a usable key must fail:\n{}",
            check_id,
            serde_json::to_string_pretty(&payload).unwrap()
        );
        assert!(
            entry["message"]
                .as_str()
                .is_some_and(|m| m.contains("not set")),
            "unexpected message for {}: {}",
            check_id,
            entry["message"]
        );
        // The guidance names the variable the user set, not the check id.
        let expected_fix = format!("set {} (or unset AGENT_BROWSER_PROVIDER)", key_var);
        assert_eq!(
            entry["fix"].as_str(),
            Some(expected_fix.as_str()),
            "unexpected fix for {}",
            check_id
        );
        assert_eq!(code, 1, "doctor must exit 1 when a check fails");
    }
}

#[test]
fn doctor_skips_the_gateway_probe_for_a_blank_key() {
    let tmp = TempDir::new().unwrap();
    // A loopback endpoint keeps a wrongly scheduled probe from reaching the
    // network: it would be reported as unreachable instead.
    let mut cmd = build_doctor_cmd(&tmp, &["doctor", "--quick", "--json"]);
    cmd.env("AI_GATEWAY_API_KEY", "   ")
        .env("AI_GATEWAY_URL", "http://127.0.0.1:9/gateway")
        .env_remove("BROWSER_USE_API_KEY");

    let output = cmd.output().expect("failed to invoke agent-browser doctor");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8(output.stdout).expect("stdout should be utf8");
    let payload: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout was not JSON: {}\n---\n{}", e, stdout));

    // The online run may legitimately fail a probe on a host without network.
    assert!(code == 0 || code == 1, "unexpected exit code {}", code);

    assert!(
        payload["checks"]
            .as_array()
            .expect("checks should be an array")
            .iter()
            .all(|c| c["id"] != "net.ai_gateway"),
        "a blank AI_GATEWAY_API_KEY must not schedule the gateway probe:\n{}",
        serde_json::to_string_pretty(&payload).unwrap()
    );

    let chat = doctor_check(&payload, "providers.chat");
    assert_eq!(
        chat["message"].as_str(),
        Some("AI_GATEWAY_API_KEY not set"),
        "unexpected message for providers.chat: {}",
        chat["message"]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_fix_closes_only_version_mismatched_daemons() {
    let tmp = TempDir::new().unwrap();
    let chrome = tmp
        .path()
        .join("home/.agent-browser/browsers/chrome-1.0.0.0");
    std::fs::create_dir_all(&chrome).unwrap();
    std::fs::write(chrome.join("chrome"), "").unwrap();
    let run = |args: &[&str]| -> serde_json::Value {
        let output = build_doctor_cmd(&tmp, args)
            .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", "60000")
            .output()
            .expect("failed to invoke agent-browser");
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"))
    };

    for session in ["live", "old"] {
        let started = run(&["--session", session, "--json", "stream", "status"]);
        assert_eq!(started["success"], true, "{started}");
    }
    std::fs::write(tmp.path().join("sockets/old.version"), "0.0.1").unwrap();

    let payload = run(&["doctor", "--offline", "--quick", "--fix", "--json"]);
    let listed = run(&["session", "list", "--json"]);
    run(&["--session", "live", "--json", "close"]);

    let fixed = payload["fixed"].as_array().unwrap();
    assert!(
        fixed.contains(&"Closed 1 version-mismatched daemon(s)".into()),
        "{payload}"
    );
    assert_eq!(listed["data"]["sessions"], serde_json::json!(["live"]));
}
