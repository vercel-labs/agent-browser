//! The daemon enforces the action categories the security guide documents.
//!
//! `AGENT_BROWSER_EXECUTABLE_PATH` points nowhere, so a command the policy
//! allows gets past the gate and fails at launch with a different message than
//! a denial. Protocol actions the CLI has no verb for are sent straight to the
//! daemon socket.
#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");
const SESSION: &str = "policy";
const DENIED: &str = "denied by policy";
const LAUNCH_FAILED: &str = "Auto-launch failed";
const DOCS_POLICY: &str =
    r#"{"default":"deny","allow":["navigate","snapshot","click","scroll","wait","get"]}"#;

struct Session {
    tmp: TempDir,
    policy: PathBuf,
}

impl Session {
    fn new(policy_json: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        let policy = tmp.path().join("policy.json");
        fs::write(&policy, policy_json).unwrap();
        Self { tmp, policy }
    }

    /// The policy named on the command line, run from the session directory.
    fn command(&self, extra: &[&str], args: &[&str]) -> Output {
        self.command_at(self.tmp.path(), true, extra, args)
    }

    /// Runs the same command without naming the policy, as a later invocation
    /// that relies on the settings the session kept does.
    fn command_without_policy(&self, extra: &[&str], args: &[&str]) -> Output {
        self.command_at(self.tmp.path(), false, extra, args)
    }

    fn command_at(&self, dir: &Path, with_policy: bool, extra: &[&str], args: &[&str]) -> Output {
        let mut cmd = Command::new(BIN);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("AGENT_BROWSER_") {
                cmd.env_remove(key);
            }
        }
        cmd.current_dir(dir)
            .env("HOME", self.tmp.path())
            .env("AGENT_BROWSER_SOCKET_DIR", self.tmp.path().join("sock"))
            .env("AGENT_BROWSER_SESSION", SESSION)
            .env("AGENT_BROWSER_EXECUTABLE_PATH", "/nonexistent/chrome")
            .env("NO_COLOR", "1")
            .args(["--json"]);
        if with_policy {
            cmd.arg("--action-policy").arg(&self.policy);
        }
        cmd.args(extra).args(args).output().unwrap()
    }

    /// One request and response line on the daemon socket, without the CLI's
    /// parser in the way.
    fn send(&self, request: Value) -> String {
        let socket = self.tmp.path().join("sock").join(format!("{SESSION}.sock"));
        let mut stream = UnixStream::connect(&socket)
            .unwrap_or_else(|e| panic!("no daemon at {}: {e}", socket.display()));
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        writeln!(stream, "{request}").unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        line
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn documented_categories_decide_cli_commands() {
    let session = Session::new(DOCS_POLICY);
    for args in [
        &["get", "title"][..],
        &["get", "url"][..],
        &["back"][..],
        &["dblclick", "@e1"][..],
        &["scrollintoview", "@e1"][..],
    ] {
        let out = text(&session.command(&[], args));
        assert!(!out.contains(DENIED), "{args:?}: {out}");
        assert!(out.contains(LAUNCH_FAILED), "{args:?}: {out}");
    }
    for args in [
        &["eval", "1+1"][..],
        &["fill", "@e1", "text"][..],
        &["cookies", "get"][..],
    ] {
        let out = text(&session.command(&[], args));
        assert!(out.contains(DENIED), "{args:?}: {out}");
    }
    let out = text(&session.command(&[], &["eval", "1+1"]));
    assert!(
        out.contains("Action 'evaluate' denied by policy"),
        "the eval category covers evaluate: {out}"
    );
}

#[test]
fn documented_categories_decide_protocol_actions() {
    let session = Session::new(DOCS_POLICY);
    // An allowed command starts the daemon under the stored policy.
    let out = text(&session.command(&[], &["get", "title"]));
    assert!(out.contains(LAUNCH_FAILED), "{out}");

    for action in ["evalhandle", "addinitscript"] {
        let response = session.send(json!({ "id": "raw", "action": action, "script": "1" }));
        assert!(
            response.contains(DENIED),
            "{action} is in the eval category: {response}"
        );
    }
    for (action, extra) in [
        ("dblclick", json!({ "selector": "@e1" })),
        (
            "getbyrole",
            json!({ "role": "button", "subaction": "click" }),
        ),
    ] {
        let mut request = extra;
        request["id"] = json!("raw");
        request["action"] = json!(action);
        let response = session.send(request);
        assert!(!response.contains(DENIED), "{action}: {response}");
        assert!(
            response.contains("Auto-launch failed"),
            "{action}: {response}"
        );
    }
}

#[test]
fn confirm_categories_gate_cli_commands() {
    let session = Session::new(r#"{"default":"allow"}"#);
    let out = text(&session.command(&["--confirm-actions", "get"], &["get", "title"]));
    assert!(out.contains("\"confirmation_required\":true"), "{out}");
    assert!(out.contains("\"action\":\"title\""), "{out}");

    let session = Session::new(r#"{"default":"allow"}"#);
    let out = text(&session.command(&["--confirm-actions", "eval"], &["eval", "1+1"]));
    assert!(out.contains("\"confirmation_required\":true"), "{out}");
    assert!(
        out.contains("\"action\":\"evaluate\""),
        "the eval category covers evaluate: {out}"
    );
}

#[test]
fn eval_gates_script_waits() {
    let session = Session::new(r#"{"default":"allow","deny":["eval"]}"#);
    let out = text(&session.command(&[], &["wait", "--fn", "window.ready"]));
    assert!(
        out.contains("Action 'evaluate' denied by policy"),
        "wait --fn runs page script: {out}"
    );
    let response = session.send(json!({
        "id": "raw",
        "action": "waitforfunction",
        "expression": "window.ready",
        "timeout": 50
    }));
    assert!(
        response.contains("Action 'evaluate' denied by policy"),
        "waitforfunction runs page script: {response}"
    );

    // Every wait that does not run page script stays a wait.
    for args in [
        &["wait", "50"][..],
        &["wait", "h1"][..],
        &["wait", "--text", "Welcome"][..],
        &["wait", "--load", "networkidle"][..],
        &["wait", "--url", "**/dashboard"][..],
    ] {
        let out = text(&session.command(&[], args));
        assert!(!out.contains(DENIED), "{args:?}: {out}");
        assert!(out.contains(LAUNCH_FAILED), "{args:?}: {out}");
    }
}

#[test]
fn the_restrictive_docs_policy_denies_script_waits() {
    let session = Session::new(DOCS_POLICY);
    let out = text(&session.command(
        &[],
        &["wait", "--fn", "document.readyState === \"complete\""],
    ));
    assert!(
        out.contains("Action 'evaluate' denied by policy"),
        "the wait category alone must not allow page script: {out}"
    );
    let out = text(&session.command(&[], &["wait", "h1"]));
    assert!(out.contains(LAUNCH_FAILED), "{out}");
}

#[test]
fn confirm_actions_eval_parks_script_waits() {
    let session = Session::new(r#"{"default":"allow"}"#);
    let out = text(&session.command(
        &["--confirm-actions", "eval"],
        &["wait", "--fn", "window.ready"],
    ));
    assert!(out.contains("\"confirmation_required\":true"), "{out}");
    assert!(
        out.contains("\"action\":\"evaluate\""),
        "the parked action is the script wait: {out}"
    );
}

#[test]
fn navigate_gates_a_recording_that_starts_on_a_url() {
    let session = Session::new(r#"{"default":"allow","deny":["navigate"]}"#);
    for take in ["start", "restart"] {
        let out =
            text(&session.command(&[], &["record", take, "take.webm", "https://example.com"]));
        assert!(
            out.contains("Action 'navigate' denied by policy"),
            "record {take} on a URL navigates: {out}"
        );

        let out = text(&session.command(&[], &["record", take, "take.webm"]));
        assert!(!out.contains(DENIED), "record {take} without a URL: {out}");
        assert!(out.contains(LAUNCH_FAILED), "{out}");
    }
}

#[test]
fn keyboard_variants_follow_their_categories() {
    let key_event = || {
        json!({
            "id": "raw",
            "action": "keyboard",
            "eventType": "keyDown",
            "key": "Enter"
        })
    };

    // Raw key events interact with the page; typing text fills it.
    let session = Session::new(r#"{"default":"allow","deny":["interact"]}"#);
    let out = text(&session.command(&[], &["keyboard", "type", "hello"]));
    assert!(!out.contains(DENIED), "keyboard type fills: {out}");
    assert!(out.contains(LAUNCH_FAILED), "{out}");
    let response = session.send(key_event());
    assert!(
        response.contains("Action 'keyboard_key' denied by policy"),
        "{response}"
    );

    let session = Session::new(r#"{"default":"deny","allow":["fill"]}"#);
    let out = text(&session.command(&[], &["keyboard", "type", "hello"]));
    assert!(out.contains(LAUNCH_FAILED), "fill covers typing: {out}");
    let response = session.send(key_event());
    assert!(
        response.contains("Action 'keyboard_key' denied by policy"),
        "{response}"
    );

    // A keyboard entry still covers both variants.
    let session = Session::new(r#"{"default":"allow","deny":["keyboard"]}"#);
    let out = text(&session.command(&[], &["keyboard", "type", "hello"]));
    assert!(
        out.contains("Action 'keyboard_type' denied by policy"),
        "{out}"
    );
    let response = session.send(key_event());
    assert!(
        response.contains("Action 'keyboard_key' denied by policy"),
        "{response}"
    );

    let session = Session::new(r#"{"default":"allow"}"#);
    let out = text(&session.command(
        &["--confirm-actions", "interact"],
        &["keyboard", "type", "hello"],
    ));
    assert!(
        out.contains(LAUNCH_FAILED),
        "typing needs no interact confirmation: {out}"
    );
}

#[test]
fn state_file_commands_respect_the_gates() {
    // A deny on the state category covers the file operations the CLI would
    // otherwise run by itself.
    let session = Session::new(r#"{"default":"allow","deny":["state"]}"#);
    let out = text(&session.command(&[], &["state", "list"]));
    assert!(
        out.contains("Action 'state_list' denied by policy"),
        "{out}"
    );

    // A policy that allows the category keeps the command working.
    let session = Session::new(r#"{"default":"allow"}"#);
    let out = text(&session.command(&[], &["state", "list"]));
    assert!(out.contains("\"success\":true"), "{out}");
    assert!(!out.contains(DENIED), "{out}");

    let session = Session::new(r#"{"default":"allow"}"#);
    let out = text(&session.command(&["--confirm-actions", "state"], &["state", "list"]));
    assert!(out.contains("\"confirmation_required\":true"), "{out}");
    assert!(out.contains("\"action\":\"state_list\""), "{out}");
}

#[test]
fn state_show_resolves_a_relative_path_against_the_caller() {
    let session = Session::new(r#"{"default":"allow"}"#);
    let daemon_dir = session.tmp.path().join("daemon");
    let caller_dir = session.tmp.path().join("caller");
    fs::create_dir_all(&daemon_dir).unwrap();
    fs::create_dir_all(&caller_dir).unwrap();
    fs::write(
        caller_dir.join("state.json"),
        r#"{"cookies":[{"name":"sid","value":"abc","domain":".example.com","path":"/"}],"origins":[]}"#,
    )
    .unwrap();

    // The daemon starts and keeps running from another directory.
    let out = text(&session.command_at(&daemon_dir, true, &[], &["state", "list"]));
    assert!(out.contains("\"success\":true"), "{out}");

    // `./state.json` names the caller's file, not one under the daemon's
    // working directory.
    let out = text(&session.command_at(&caller_dir, true, &[], &["state", "show", "./state.json"]));
    assert!(out.contains("\"success\":true"), "{out}");
    assert!(out.contains("\"cookieCount\":1"), "{out}");
}

#[test]
fn state_show_follows_symlinks_before_parent_components() {
    let session = Session::new(r#"{"default":"allow"}"#);
    let daemon_dir = session.tmp.path().join("daemon");
    let caller_dir = session.tmp.path().join("caller");
    fs::create_dir_all(&daemon_dir).unwrap();
    fs::create_dir_all(caller_dir.join("sub").join("nested")).unwrap();

    // `link` points at `sub/nested`, so `link/../target.json` names
    // `sub/target.json` once the kernel resolves it. The file at the caller's
    // top level holds no cookies, so a lexically collapsed path shows.
    std::os::unix::fs::symlink("sub/nested", caller_dir.join("link")).unwrap();
    fs::write(
        caller_dir.join("sub").join("target.json"),
        r#"{"cookies":[{"name":"sid","value":"abc","domain":".example.com","path":"/"}],"origins":[]}"#,
    )
    .unwrap();
    fs::write(
        caller_dir.join("target.json"),
        r#"{"cookies":[],"origins":[]}"#,
    )
    .unwrap();

    // The daemon starts and keeps running from another directory.
    let out = text(&session.command_at(&daemon_dir, true, &[], &["state", "list"]));
    assert!(out.contains("\"success\":true"), "{out}");

    let out = text(&session.command_at(
        &caller_dir,
        true,
        &[],
        &["state", "show", "link/../target.json"],
    ));
    assert!(out.contains("\"success\":true"), "{out}");
    assert!(
        out.contains("link/../target.json"),
        "the daemon reads the path as the caller named it: {out}"
    );
    assert!(
        out.contains("\"cookieCount\":1"),
        "`link/../target.json` resolves to sub/target.json: {out}"
    );
}

#[test]
fn state_commands_follow_a_policy_kept_by_the_session() {
    // A deny stored with the session still reaches the daemon on a later
    // state command that repeats none of the flags.
    let session = Session::new(r#"{"default":"allow","deny":["state"]}"#);
    let out = text(&session.command(&[], &["state", "list"]));
    assert!(out.contains(DENIED), "{out}");

    let out = text(&session.command_without_policy(&[], &["state", "list"]));
    assert!(
        out.contains(DENIED),
        "the session's policy must gate a state command that names no policy: {out}"
    );

    // The same holds for a confirmation rule.
    let session = Session::new(r#"{"default":"allow"}"#);
    let out = text(&session.command(&["--confirm-actions", "state"], &["state", "list"]));
    assert!(out.contains("\"confirmation_required\":true"), "{out}");

    let out = text(&session.command_without_policy(&[], &["state", "list"]));
    assert!(
        out.contains("\"confirmation_required\":true"),
        "the session's confirmation rule must gate a state command that names none: {out}"
    );
}

/// Unknown keys in the policy file fail closed, denying commands with the parse error while `close` still runs.
#[test]
fn unknown_policy_keys_fail_closed() {
    for policy in [
        r#"{"default":"allow","origin":{"https://pay.example":{"deny":["fill"]}}}"#,
        r#"{"origins":{"https://pay.example":{"denyy":["fill"]}}}"#,
    ] {
        let session = Session::new(policy);
        let out = text(&session.command(&[], &["open", "https://example.com"]));
        assert!(out.contains(DENIED), "{policy}: {out}");
        assert!(out.contains("unknown field"), "{policy}: {out}");
        assert!(out.contains("failed to load"), "{policy}: {out}");

        let out = text(&session.command(&[], &["close"]));
        assert!(
            !out.contains(DENIED),
            "{policy}: close must stay allowed: {out}"
        );
        assert!(out.contains("\"closed\":true"), "{policy}: {out}");
    }
}

/// An origin pattern carrying a path is invalid and fails closed like any other load error.
#[test]
fn invalid_origin_pattern_fails_closed() {
    let session = Session::new(r#"{"origins":{"https://pay.example/checkout":{"deny":["fill"]}}}"#);
    let out = text(&session.command(&[], &["open", "https://example.com"]));
    assert!(out.contains(DENIED), "{out}");
    assert!(out.contains("invalid origin pattern"), "{out}");
    assert!(out.contains("https://pay.example/checkout"), "{out}");

    let out = text(&session.command(&[], &["close"]));
    assert!(!out.contains(DENIED), "close must stay allowed: {out}");
    assert!(out.contains("\"closed\":true"), "{out}");
}

/// An origin rule that denies navigation only blocks URLs on that origin.
#[test]
fn origin_scoped_navigate_decides_by_url_origin() {
    let session = Session::new(r#"{"origins":{"https://pay.example":{"deny":["navigate"]}}}"#);
    let out = text(&session.command(&[], &["open", "https://pay.example/card"]));
    assert!(out.contains(DENIED), "{out}");
    assert!(out.contains("https://pay.example"), "{out}");

    let out = text(&session.command(&[], &["open", "https://shop.example/cart"]));
    assert!(!out.contains(DENIED), "{out}");
    assert!(out.contains(LAUNCH_FAILED), "{out}");
}
