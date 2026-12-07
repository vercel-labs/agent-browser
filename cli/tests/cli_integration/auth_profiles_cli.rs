//! `auth save`, `show`, `delete` and `list` read and write profile files, so
//! they must not start a daemon (and with it an active session) when none is
//! running. A running daemon, or a rule only a daemon enforces, still answers
//! them. `read` starts a daemon without a browser, so these run without Chrome.
#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");
const SESSION: &str = "profiles";

struct Session {
    tmp: TempDir,
}

impl Session {
    fn new() -> Self {
        Self {
            tmp: TempDir::new().unwrap(),
        }
    }

    fn dir(&self) -> PathBuf {
        self.tmp.path().join("sockets")
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(BIN);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("AGENT_BROWSER_") {
                cmd.env_remove(key);
            }
        }
        cmd.current_dir(self.tmp.path())
            .env("HOME", self.tmp.path())
            .env("AGENT_BROWSER_SOCKET_DIR", self.dir())
            .env("NO_COLOR", "1")
            .args(["--session", SESSION]);
        cmd
    }

    fn output(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn save(&self, name: &str) -> Output {
        let mut child = self
            .command()
            .args([
                "auth",
                "save",
                name,
                "--url",
                "https://example.com/login",
                "--username",
                "user",
                "--password-stdin",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"pass\n").unwrap();
        child.wait_with_output().unwrap()
    }

    fn daemon_running(&self) -> bool {
        let pid = self.dir().join(format!("{SESSION}.pid"));
        let sock = self.dir().join(format!("{SESSION}.sock"));
        pid.exists() || sock.exists()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.command().arg("close").output();
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn auth_profile_commands_do_not_start_a_daemon() {
    let session = Session::new();

    let out = session.save("site");
    assert!(out.status.success(), "{}", text(&out));
    assert!(!session.daemon_running(), "auth save started a daemon");

    let out = session.output(&["auth", "list"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("site"), "{}", text(&out));
    assert!(!session.daemon_running(), "auth list started a daemon");

    let out = session.output(&["auth", "show", "site"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("example.com"), "{}", text(&out));
    assert!(!session.daemon_running(), "auth show started a daemon");

    let out = session.output(&["auth", "delete", "site"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!session.daemon_running(), "auth delete started a daemon");

    let out = session.output(&["auth", "delete", "site"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("not found"), "{}", text(&out));
    assert!(
        !session.daemon_running(),
        "a failed auth delete started a daemon"
    );

    // `--help` has never needed one either.
    let out = session.output(&["auth", "--help"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!session.daemon_running(), "auth --help started a daemon");
}

#[test]
fn a_running_daemon_still_answers_auth_profile_commands() {
    let session = Session::new();
    session.output(&["read", "http://127.0.0.1:1/", "--timeout", "1000"]);
    assert!(
        session.daemon_running(),
        "read should leave a daemon running"
    );
    let pid = fs::read_to_string(session.dir().join(format!("{SESSION}.pid"))).unwrap();

    let out = session.save("site");
    assert!(out.status.success(), "{}", text(&out));
    let out = session.output(&["auth", "list"]);
    assert!(text(&out).contains("site"), "{}", text(&out));

    assert_eq!(
        fs::read_to_string(session.dir().join(format!("{SESSION}.pid"))).unwrap(),
        pid,
        "the running daemon was replaced"
    );
}

#[test]
fn an_auth_command_with_an_action_policy_does_not_take_the_no_daemon_shortcut() {
    let session = Session::new();
    assert!(session.save("site").status.success());
    let policy = session.tmp.path().join("deny-auth-delete.json");
    fs::write(&policy, r#"{"deny":["auth_delete"]}"#).unwrap();

    let out = session.output(&[
        "--action-policy",
        policy.to_str().unwrap(),
        "auth",
        "delete",
        "site",
    ]);

    let out_text = text(&out);
    assert!(!out.status.success(), "{out_text}");
    assert!(out_text.contains("denied by policy"), "{out_text}");
    let out = session.output(&["auth", "show", "site"]);
    assert!(
        out.status.success(),
        "the denied delete removed the profile: {}",
        text(&out)
    );
}
