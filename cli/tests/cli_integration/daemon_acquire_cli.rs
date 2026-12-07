#![cfg(unix)]

use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::{Builder, TempDir};

const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");
const TIMEOUT: Duration = Duration::from_secs(15);

fn socket_dir() -> TempDir {
    // Keep the path short: Unix socket paths are limited to ~104 bytes.
    Builder::new().prefix("ab-acq").tempdir_in("/tmp").unwrap()
}

fn command(dir: &Path, session: &str) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env("AGENT_BROWSER_SESSION", session)
        .env("AGENT_BROWSER_SOCKET_DIR", dir)
        .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", "0")
        .env_remove("AGENT_BROWSER_MAX_SESSIONS")
        .env_remove("AGENT_BROWSER_CDP")
        .env_remove("AGENT_BROWSER_AUTO_CONNECT")
        .env_remove("AGENT_BROWSER_PROVIDER")
        .env_remove("AGENT_BROWSER_NAMESPACE")
        .env_remove("XDG_RUNTIME_DIR");
    cmd
}

fn spawn_daemon(dir: &Path, session: &str) -> Child {
    command(dir, session)
        .env("AGENT_BROWSER_DAEMON", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn wait_for(cond: impl Fn() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < TIMEOUT, "timed out waiting for condition");
        thread::sleep(Duration::from_millis(20));
    }
}

fn kill_daemon(dir: &Path, session: &str) {
    if let Some(pid) = fs::read_to_string(dir.join(format!("{session}.pid")))
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
    {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

struct CappedSessions(TempDir);

impl CappedSessions {
    fn new() -> Self {
        Self(socket_dir())
    }

    fn command(&self, session: &str) -> Command {
        let mut cmd = command(self.0.path(), session);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("AGENT_BROWSER_") {
                cmd.env_remove(key);
            }
        }
        cmd.current_dir(self.0.path())
            .env("HOME", self.0.path())
            .env("AGENT_BROWSER_SESSION", session)
            .env("AGENT_BROWSER_SOCKET_DIR", self.0.path())
            .env("AGENT_BROWSER_MAX_SESSIONS", "1")
            .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", "60000")
            .env("NO_COLOR", "1");
        cmd
    }

    fn run(&self, session: &str, args: &[&str]) -> Output {
        self.command(session).args(args).output().unwrap()
    }

    fn pid(&self, session: &str) -> std::path::PathBuf {
        self.0.path().join(format!("{session}.pid"))
    }
}

impl Drop for CappedSessions {
    fn drop(&mut self) {
        if self.pid("dashboard").exists() {
            let _ = self.command("default").args(["dashboard", "stop"]).output();
        }
        let _ = self.command("default").args(["close", "--all"]).output();
    }
}

const CAPACITY_ERROR: &str = "Session limit reached (AGENT_BROWSER_MAX_SESSIONS=1)";
const INVALID_LIMIT_ERROR: &str = "AGENT_BROWSER_MAX_SESSIONS must be a positive integer";

fn assert_capacity_error(output: &Output) {
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(CAPACITY_ERROR), "{output:?}");
}

#[test]
fn session_cap_serializes_cold_starts_and_keeps_warm_sessions_usable() {
    let sessions = CappedSessions::new();
    let start = |session| {
        sessions
            .command(session)
            .args(["stream", "status"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let a = start("first");
    let b = start("second");
    let a = a.wait_with_output().unwrap();
    let b = b.wait_with_output().unwrap();
    let (winner, loser, refusal) = match (a.status.success(), b.status.success()) {
        (true, false) => ("first", "second", b),
        (false, true) => ("second", "first", a),
        _ => panic!("expected exactly one successful start: {a:?}, {b:?}"),
    };
    assert_capacity_error(&refusal);
    assert!(!sessions.pid(loser).exists());

    let pid = fs::read_to_string(sessions.pid(winner)).unwrap();
    let output = sessions.run(winner, &["stream", "status"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read_to_string(sessions.pid(winner)).unwrap(), pid);

    let output = sessions.run(winner, &["close"]);
    assert!(output.status.success(), "{output:?}");
    wait_for(|| !sessions.pid(winner).exists());
    let output = sessions.run(loser, &["stream", "status"]);
    assert!(output.status.success(), "{output:?}");
    assert!(sessions.pid(loser).exists());
}

#[test]
fn session_cap_is_opt_in_and_validated_only_for_daemon_startup() {
    let sessions = CappedSessions::new();
    for session in ["first", "second"] {
        let output = sessions
            .command(session)
            .env_remove("AGENT_BROWSER_MAX_SESSIONS")
            .args(["stream", "status"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    for value in ["", "0", "-1", "abc", "999999999999999999999999999"] {
        for (session, warm) in [("first", true), ("cold", false)] {
            let output = sessions
                .command(session)
                .env("AGENT_BROWSER_MAX_SESSIONS", value)
                .args(["stream", "status"])
                .output()
                .unwrap();
            assert_eq!(output.status.success(), warm, "{value:?}: {output:?}");
            if !warm {
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains(INVALID_LIMIT_ERROR),
                    "{value:?}: {output:?}"
                );
                assert!(!sessions.pid(session).exists());
            }
        }
    }
    assert_capacity_error(&sessions.run("cold", &["stream", "status"]));
}

#[test]
fn session_cap_does_not_clean_stale_pid_records_or_count_the_dashboard() {
    let sessions = CappedSessions::new();
    let dead = Command::new("/usr/bin/true").spawn().unwrap();
    let dead_pid = dead.id().to_string();
    assert!(dead.wait_with_output().unwrap().status.success());
    let records: [(&str, &[u8]); 6] = [
        ("dead", dead_pid.as_bytes()),
        ("malformed", b"malformed"),
        ("invalid-utf8", b"\xff"),
        ("out-of-range", b"4294967295"),
        ("zero", b"0"),
        ("dashboard", b"1"),
    ];
    for (session, contents) in records {
        fs::write(sessions.pid(session), contents).unwrap();
    }
    let output = sessions.run("first", &["stream", "status"]);
    assert!(output.status.success(), "{output:?}");
    for (session, contents) in records {
        assert_eq!(fs::read(sessions.pid(session)).unwrap(), contents);
    }
    assert_capacity_error(&sessions.run("second", &["stream", "status"]));
}

#[test]
fn session_cap_counts_daemons_named_dashboard() {
    let sessions = CappedSessions::new();
    for name in ["dashboard", "Dashboard"] {
        let output = sessions.run(name, &["stream", "status"]);
        assert!(output.status.success(), "{output:?}");
        assert_capacity_error(&sessions.run("another", &["stream", "status"]));
        let output = sessions.run(name, &["close"]);
        assert!(output.status.success(), "{output:?}");
        wait_for(|| !sessions.pid(name).exists());
    }
}

#[test]
fn session_cap_keeps_dashboard_and_same_named_session_from_overwriting_each_other() {
    let sessions = CappedSessions::new();
    let port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap();
    let port_arg = port.port().to_string();
    let start = ["dashboard", "start", "--port", &port_arg];

    let output = sessions.run("default", &start);
    assert!(output.status.success(), "{output:?}");
    wait_for(|| std::net::TcpStream::connect(port).is_ok());
    let dashboard_pid = fs::read(sessions.pid("dashboard")).unwrap();
    let config_path = sessions.0.path().join("dashboard.config");
    let dashboard_config = fs::read(&config_path).unwrap();
    for name in ["dashboard", "Dashboard"] {
        if !sessions.pid(name).exists() {
            // A case-sensitive directory gives this spelling its own files.
            continue;
        }
        let output = sessions.run(name, &["stream", "status"]);
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("shares its files with the running dashboard"),
            "{output:?}"
        );
        assert_eq!(fs::read(sessions.pid("dashboard")).unwrap(), dashboard_pid);
        assert_eq!(fs::read(&config_path).unwrap(), dashboard_config);
    }
    let output = sessions.run("browser", &["stream", "status"]);
    assert!(output.status.success(), "{output:?}");
    let output = sessions.run("browser", &["close"]);
    assert!(output.status.success(), "{output:?}");
    let output = sessions.run("default", &["dashboard", "stop"]);
    assert!(output.status.success(), "{output:?}");

    let output = sessions.run("dashboard", &["stream", "status"]);
    assert!(output.status.success(), "{output:?}");
    let session_pid = fs::read(sessions.pid("dashboard")).unwrap();
    let output = sessions.run("default", &start);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("shares its files with the running session"),
        "{output:?}"
    );
    let output = sessions.run("default", &["dashboard", "stop", "--json"]);
    assert!(output.status.success(), "{output:?}");
    let stopped: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(stopped["data"]["stopped"], false);
    assert_eq!(fs::read(sessions.pid("dashboard")).unwrap(), session_pid);
    let output = sessions.run("dashboard", &["stream", "status"]);
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn session_cap_inventory_cleanup_skips_an_in_flight_daemon_start() {
    let sessions = CappedSessions::new();
    let starting = fs::File::create_new(sessions.0.path().join("starting.lock")).unwrap();
    starting.lock().unwrap();
    let pid_path = sessions.pid("starting");
    fs::write(&pid_path, "malformed").unwrap();

    let output = sessions.run("default", &["session", "list"]);
    assert!(output.status.success(), "{output:?}");
    assert!(pid_path.exists());

    drop(starting);
    let output = sessions.run("default", &["session", "list"]);
    assert!(output.status.success(), "{output:?}");
    assert!(!pid_path.exists());
}

#[test]
fn session_cap_readmits_daemon_replacements() {
    let sessions = CappedSessions::new();
    for session in ["first", "second"] {
        let output = sessions
            .command(session)
            .env_remove("AGENT_BROWSER_MAX_SESSIONS")
            .args(["stream", "status"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    // Changing debug mode requires replacing the running daemon. An existing
    // daemon that needs no replacement is still usable at the lower limit.
    assert_capacity_error(&sessions.run("first", &["--debug", "stream", "status"]));
    assert!(!sessions.pid("first").exists());
    let output = sessions.run("second", &["stream", "status"]);
    assert!(output.status.success(), "{output:?}");
    let output = sessions.run("default", &["close", "--all"]);
    assert!(output.status.success(), "{output:?}");
    wait_for(|| !sessions.pid("second").exists());
}

#[test]
fn session_cap_applies_separately_to_each_namespace() {
    let sessions = CappedSessions::new();
    let run = |namespace, session, args: &[&str]| {
        sessions
            .command(session)
            .env("AGENT_BROWSER_NAMESPACE", namespace)
            .args(args)
            .output()
            .unwrap()
    };
    let first = run("one", "first", &["stream", "status"]);
    let second = run("two", "second", &["stream", "status"]);
    let refused = run("one", "third", &["stream", "status"]);
    for output in [
        first,
        second,
        run("one", "first", &["close"]),
        run("two", "second", &["close"]),
    ] {
        assert!(output.status.success(), "{output:?}");
    }
    assert_capacity_error(&refused);
}

#[test]
fn session_cap_releases_the_slot_and_cleans_files_after_startup_failure() {
    let sessions = CappedSessions::new();
    let socket = sessions.0.path().join("broken.sock");
    fs::create_dir(&socket).unwrap();
    let failed = sessions.run("broken", &["stream", "status"]);
    assert!(!failed.status.success(), "{failed:?}");
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("Failed to publish socket"),
        "{failed:?}"
    );
    assert!(socket.is_dir());
    for file in ["broken.pid", "broken.version", "broken.tmp"] {
        assert!(!sessions.0.path().join(file).exists(), "left {file}");
    }
    let output = sessions.run("replacement", &["stream", "status"]);
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn session_cap_keeps_stored_policy_when_a_cold_close_is_refused() {
    let sessions = CappedSessions::new();
    let policy = sessions.0.path().join("policy.json");
    fs::write(&policy, r#"{"deny":["close"]}"#).unwrap();
    let mut protected = sessions
        .command("protected")
        .env("AGENT_BROWSER_DAEMON", "1")
        .env("AGENT_BROWSER_ACTION_POLICY", &policy)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for(|| UnixStream::connect(sessions.0.path().join("protected.sock")).is_ok());
    let stored_path = sessions.0.path().join("protected.settings");
    let stored = fs::read(&stored_path).unwrap();
    protected.kill().unwrap();
    protected.wait().unwrap();

    let output = sessions.run("working", &["stream", "status"]);
    assert!(output.status.success(), "{output:?}");
    assert_capacity_error(&sessions.run("protected", &["close"]));
    assert_eq!(fs::read(&stored_path).unwrap(), stored);
    assert!(!sessions.pid("protected").exists());

    let output = sessions.run("working", &["close"]);
    assert!(output.status.success(), "{output:?}");
    wait_for(|| !sessions.pid("working").exists());
    let denied = sessions.run("protected", &["close"]);
    assert!(!denied.status.success(), "{denied:?}");
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("denied by policy"),
        "{denied:?}"
    );
    assert_eq!(fs::read(&stored_path).unwrap(), stored);
    kill_daemon(sessions.0.path(), "protected");
    fs::remove_file(stored_path).unwrap();
}

/// A daemon that loses the bind to a live one exits and leaves that daemon's
/// pid and socket in place.
#[test]
fn second_daemon_for_a_session_leaves_the_first_one_alone() {
    let dir = socket_dir();
    let sock = dir.path().join("acq.sock");
    let pid_file = dir.path().join("acq.pid");

    let mut first = spawn_daemon(dir.path(), "acq");
    wait_for(|| sock.exists() && pid_file.exists());
    wait_for(|| UnixStream::connect(&sock).is_ok());
    let first_pid = first.id().to_string();
    assert_eq!(fs::read_to_string(&pid_file).unwrap().trim(), first_pid);

    let mut second = spawn_daemon(dir.path(), "acq");
    let start = Instant::now();
    let status = loop {
        if let Some(status) = second.try_wait().unwrap() {
            break Some(status);
        }
        if start.elapsed() > TIMEOUT {
            let _ = second.kill();
            let _ = second.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };

    assert!(
        status.is_some_and(|s| !s.success()),
        "second daemon must exit instead of taking over the session"
    );
    assert_eq!(
        fs::read_to_string(&pid_file).unwrap().trim(),
        first_pid,
        "second daemon overwrote the pid file"
    );
    assert!(
        UnixStream::connect(&sock).is_ok(),
        "first daemon lost its socket"
    );
    assert!(
        first.try_wait().unwrap().is_none(),
        "first daemon must keep running"
    );

    let _ = first.kill();
    let _ = first.wait();
}

/// Two commands that start the same session at once both end up on one daemon.
#[test]
fn concurrent_first_commands_share_one_daemon() {
    let dir = socket_dir();

    for round in 0..16 {
        let session = format!("race{round}");
        let run = || {
            let mut cmd = command(dir.path(), &session);
            cmd.args(["get", "cdp-url"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            cmd.spawn().unwrap()
        };
        let a = run();
        let b = run();
        for child in [a, b] {
            let out = child.wait_with_output().unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                !text.contains("Daemon") && !text.contains("daemon"),
                "round {round}: {text}"
            );
        }
        kill_daemon(dir.path(), &session);
    }
}
