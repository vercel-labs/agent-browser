//! The opt-in ceiling on concurrent session daemons.
//!
//! `stream status` starts a daemon without launching a browser, so these run
//! without Chrome. Each test owns a socket directory and a HOME, and clears the
//! inherited `AGENT_BROWSER_*` variables, so the cap comes only from what the
//! test passes.
#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::{Builder, TempDir};

const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");
const TIMEOUT: Duration = Duration::from_secs(20);
const LIMIT_PREFIX: &str = "Session limit reached";

struct Dir {
    tmp: TempDir,
}

impl Dir {
    /// Keep the path short: Unix socket paths are limited to about 104 bytes.
    fn new() -> Self {
        Self {
            tmp: Builder::new().prefix("ab-cap").tempdir_in("/tmp").unwrap(),
        }
    }

    fn sockets(&self) -> PathBuf {
        self.tmp.path().join("sockets")
    }

    /// A loaded round must not outlast its admitted daemons and see them idle
    /// out before the check. The fixture closes them; this limit is a backstop.
    fn command(&self, session: &str) -> Command {
        let mut cmd = Command::new(BIN);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("AGENT_BROWSER_") {
                cmd.env_remove(key);
            }
        }
        cmd.current_dir(self.tmp.path())
            .env("HOME", self.tmp.path())
            .env("AGENT_BROWSER_SOCKET_DIR", self.sockets())
            .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", "600000")
            .env("NO_COLOR", "1")
            .args(["--session", session]);
        cmd
    }

    fn home(&self) -> &Path {
        self.tmp.path()
    }

    /// Starts (or reuses) a daemon without launching a browser.
    fn start(&self, session: &str) -> Output {
        self.command(session)
            .args(["stream", "status"])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn start_with(&self, session: &str, extra: &[&str]) -> Output {
        self.command(session)
            .args(extra)
            .args(["stream", "status"])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn capped_start(&self, session: &str, cap: &str) -> Output {
        self.capped_start_with(session, cap, &[])
    }

    fn capped_start_with(&self, session: &str, cap: &str, extra: &[&str]) -> Output {
        let mut cmd = self.command(session);
        cmd.env("AGENT_BROWSER_MAX_SESSIONS", cap);
        cmd.args(extra)
            .args(["stream", "status"])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn pid(&self, session: &str) -> Option<u32> {
        read_pid(&self.sockets(), session)
    }

    fn wait_for_pid(&self, session: &str) -> u32 {
        wait_for(|| self.pid(session).is_some());
        self.pid(session).unwrap()
    }

    fn socket_accepts(&self, session: &str) -> bool {
        UnixStream::connect(self.sockets().join(format!("{session}.sock"))).is_ok()
    }

    fn close_all(&self) -> Output {
        self.command("cleanup")
            .args(["close", "--all"])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = self.close_all();
    }
}

fn read_pid(dir: &Path, session: &str) -> Option<u32> {
    fs::read_to_string(dir.join(format!("{session}.pid")))
        .ok()
        .and_then(|s| s.trim().parse().ok())
}

fn wait_for(cond: impl Fn() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(
            start.elapsed() < TIMEOUT,
            "timed out waiting for a condition"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_refused(output: &Output, quota: &str) {
    assert!(!output.status.success(), "{}", text(output));
    let dumped = text(output);
    assert!(dumped.contains(LIMIT_PREFIX), "{dumped}");
    assert!(dumped.contains(quota), "{dumped}");
    assert!(
        !dumped.contains("Daemon process exited during startup"),
        "an admission refusal is reported whole: {dumped}"
    );
}

fn kill(pid: u32, signal: i32) {
    assert_eq!(unsafe { libc::kill(pid as i32, signal) }, 0);
}

#[test]
fn uncapped_by_default_allows_many() {
    let dir = Dir::new();
    for name in ["one", "two", "three", "four"] {
        let out = dir.start(name);
        assert!(out.status.success(), "{}", text(&out));
    }
    for name in ["one", "two", "three", "four"] {
        assert!(dir.socket_accepts(name), "{name} is not listening");
    }
}

/// The TOCTOU proof: more starters than slots, all at once, repeatedly.
#[test]
fn parallel_cold_starts_admit_exactly_cap() {
    let dir = Dir::new();
    for round in 0..5 {
        fs::create_dir_all(dir.sockets()).unwrap();
        let barrier = std::sync::Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for index in 0..8 {
            let mut cmd = dir.command(&format!("r{round}n{index}"));
            cmd.env("AGENT_BROWSER_MAX_SESSIONS", "2");
            let stdout_path = dir.sockets().join(format!("r{round}n{index}.stdout"));
            let stderr_path = dir.sockets().join(format!("r{round}n{index}.stderr"));
            cmd.args(["stream", "status"])
                .stdin(Stdio::null())
                .stdout(Stdio::from(fs::File::create(&stdout_path).unwrap()))
                .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()));
            let barrier = barrier.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                let out = cmd.output().unwrap();
                Output {
                    status: out.status,
                    stdout: fs::read(&stdout_path).unwrap_or_default(),
                    stderr: fs::read(&stderr_path).unwrap_or_default(),
                }
            }));
        }
        let mut admitted = 0;
        let mut refused = 0;
        for handle in handles {
            let out = handle.join().unwrap();
            if out.status.success() {
                admitted += 1;
            } else {
                assert_refused(&out, "2 of 2");
                refused += 1;
            }
        }
        assert_eq!((admitted, refused), (2, 6), "round {round}");

        let mut listening = 0;
        let mut pids = 0;
        for entry in fs::read_dir(dir.sockets()).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".pid") {
                pids += 1;
            }
            if name.ends_with(".sock") && UnixStream::connect(entry.path()).is_ok() {
                listening += 1;
            }
        }
        assert_eq!(listening, 2, "round {round}");
        assert_eq!(pids, 2, "a refused starter left a pid record behind");

        dir.close_all();
    }
}

#[test]
fn json_error_has_session_limit_type() {
    let dir = Dir::new();
    assert!(dir.capped_start("alpha", "1").status.success());
    let mut cmd = dir.command("beta");
    cmd.env("AGENT_BROWSER_MAX_SESSIONS", "1");
    let out = cmd.args(["--json", "stream", "status"]).output().unwrap();

    assert!(!out.status.success(), "{}", text(&out));
    let response: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(response["success"], false, "{response}");
    assert_eq!(response["type"], "session_limit", "{response}");
    let error = response["error"].as_str().unwrap();
    assert!(error.starts_with(LIMIT_PREFIX), "{error}");
    assert!(error.contains("1 of 1"), "{error}");
    assert!(!error.contains("Daemon process exited"), "{error}");
}

#[test]
fn warm_sessions_stay_usable_at_cap() {
    let dir = Dir::new();
    assert!(dir.capped_start("warm", "1").status.success());
    let pid = dir.wait_for_pid("warm");

    for _ in 0..3 {
        let out = dir.capped_start("warm", "1");
        assert!(out.status.success(), "{}", text(&out));
    }
    assert_eq!(dir.pid("warm"), Some(pid));
    assert!(dir.socket_accepts("warm"));
}

/// A replacement is slot neutral: the session being replaced is not counted
/// against its own successor.
#[test]
fn replacement_at_cap_is_slot_neutral() {
    let dir = Dir::new();
    assert!(dir.capped_start("swap", "1").status.success());
    let first = dir.wait_for_pid("swap");

    let out = dir.capped_start_with("swap", "1", &["--debug"]);
    assert!(out.status.success(), "{}", text(&out));

    let second = dir.wait_for_pid("swap");
    assert_ne!(second, first, "the daemon was restarted");
    assert!(dir.socket_accepts("swap"));
    assert_refused(&dir.capped_start("other", "1"), "1 of 1");
}

/// An over-cap replacement is refused before the old daemon is stopped.
#[test]
fn over_cap_replacement_is_refused_without_stopping() {
    let dir = Dir::new();
    assert!(dir.start("alpha").status.success());
    assert!(dir.start("beta").status.success());
    let pid = dir.wait_for_pid("alpha");

    let out = dir.capped_start_with("alpha", "1", &["--debug"]);

    assert!(!out.status.success(), "{}", text(&out));
    let dumped = text(&out);
    assert!(dumped.contains(LIMIT_PREFIX), "{dumped}");
    assert!(dumped.contains("was left as is"), "{dumped}");
    assert_eq!(dir.pid("alpha"), Some(pid));
    assert!(dir.socket_accepts("alpha"));
    assert!(
        unsafe { libc::kill(pid as i32, 0) } == 0,
        "the running daemon must not be stopped"
    );
}

#[test]
fn crashed_daemon_slot_is_reclaimed() {
    let dir = Dir::new();
    assert!(dir.capped_start("alpha", "1").status.success());
    let pid = dir.wait_for_pid("alpha");
    // A killed daemon can linger unreaped; admission judges it by the image
    // name and the socket, not by the pid alone, so it is already dead here.
    kill(pid, libc::SIGKILL);

    let out = dir.capped_start("beta", "1");

    assert!(out.status.success(), "{}", text(&out));
    for extension in ["pid", "sock", "version"] {
        assert!(
            !dir.sockets().join(format!("alpha.{extension}")).exists(),
            "alpha.{extension} was not reclaimed"
        );
    }
}

/// A live pid that is not an agent-browser daemon must not hold a slot.
#[test]
fn reused_pid_record_is_not_counted() {
    let dir = Dir::new();
    fs::create_dir_all(dir.sockets()).unwrap();
    let mut sleeper = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    fs::write(dir.sockets().join("ghost.pid"), sleeper.id().to_string()).unwrap();
    fs::write(
        dir.sockets().join("ghost.version"),
        env!("CARGO_PKG_VERSION"),
    )
    .unwrap();

    let out = dir.capped_start("alpha", "1");

    assert!(out.status.success(), "{}", text(&out));
    let _ = sleeper.kill();
    let _ = sleeper.wait();
}

/// A socket that accepts counts even without a pid record, the way a daemon in
/// another PID namespace does.
#[test]
fn foreign_namespace_socket_counts() {
    let dir = Dir::new();
    fs::create_dir_all(dir.sockets()).unwrap();
    let _listener =
        std::os::unix::net::UnixListener::bind(dir.sockets().join("fake.sock")).unwrap();

    let out = dir.capped_start("alpha", "1");

    assert_refused(&out, "1 of 1");
    assert!(text(&out).contains("Running: fake"), "{}", text(&out));
}

#[test]
fn teardown_frees_slot() {
    let dir = Dir::new();

    // close
    assert!(dir.capped_start("one", "1").status.success());
    assert!(dir
        .command("one")
        .arg("close")
        .output()
        .unwrap()
        .status
        .success());
    wait_for(|| dir.pid("one").is_none());
    assert!(dir.capped_start("two", "1").status.success());
    assert!(dir
        .command("two")
        .arg("close")
        .output()
        .unwrap()
        .status
        .success());
    wait_for(|| dir.pid("two").is_none());

    // idle timeout
    let mut cmd = dir.command("three");
    cmd.env("AGENT_BROWSER_MAX_SESSIONS", "1")
        .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", "500");
    assert!(cmd
        .arg("stream")
        .arg("status")
        .output()
        .unwrap()
        .status
        .success());
    wait_for(|| dir.pid("three").is_none());
    assert!(dir.capped_start("four", "1").status.success());
    assert!(dir
        .command("four")
        .arg("close")
        .output()
        .unwrap()
        .status
        .success());
    wait_for(|| dir.pid("four").is_none());

    // SIGTERM
    assert!(dir.capped_start("five", "1").status.success());
    let pid = dir.wait_for_pid("five");
    kill(pid, libc::SIGTERM);
    // A daemon that the signal ends before it installs its handler exits
    // without the cleanup that removes its files, so the pid file can outlive
    // the process. Either way the next start reclaims what is left.
    wait_for(|| dir.pid("five").is_none() || !pid_is_running(pid));
    assert!(dir.capped_start("six", "1").status.success());
}

/// Whether a pid still names a running process.
fn pid_is_running(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// A close is exempt from the cap: refusing it would block the cleanup a user
/// needs to get back under the cap.
#[test]
fn close_is_exempt_at_cap() {
    let dir = Dir::new();
    let policy = dir.home().join("deny-close.json");
    fs::write(&policy, r#"{"deny":["close"]}"#).unwrap();
    assert!(dir
        .capped_start_with("kept", "1", &["--action-policy", policy.to_str().unwrap()])
        .status
        .success());
    let kept_pid = dir.wait_for_pid("kept");
    let settings = dir.sockets().join("kept.settings");
    let stored = fs::read_to_string(&settings).unwrap();
    // The policy survives only the stored settings, so stop the daemon the way
    // a crash would.
    kill(kept_pid, libc::SIGKILL);

    assert!(dir.capped_start("working", "1").status.success());

    let mut cmd = dir.command("kept");
    cmd.env("AGENT_BROWSER_MAX_SESSIONS", "1");
    let out = cmd.arg("close").output().unwrap();

    let dumped = text(&out);
    assert!(!out.status.success(), "{dumped}");
    assert!(dumped.contains("denied by policy"), "{dumped}");
    assert!(!dumped.contains(LIMIT_PREFIX), "{dumped}");
    // The daemon started only to answer the close is gone again.
    wait_for(|| dir.pid("kept").is_none());
    assert!(dir.pid("working").is_some(), "the capped session is intact");
    assert_eq!(fs::read_to_string(&settings).unwrap(), stored);
}

#[test]
fn close_all_processes_orphaned_settings_at_cap() {
    let dir = Dir::new();
    let policy = dir.home().join("deny-close.json");
    fs::write(&policy, r#"{"deny":["close"]}"#).unwrap();
    assert!(dir
        .capped_start_with("kept", "1", &["--action-policy", policy.to_str().unwrap()])
        .status
        .success());
    let pid = dir.wait_for_pid("kept");
    kill(pid, libc::SIGKILL);
    assert!(dir.capped_start("working", "1").status.success());

    let out = dir.close_all();

    let dumped = text(&out);
    assert!(dumped.contains("kept"), "{dumped}");
    assert!(!dumped.contains(LIMIT_PREFIX), "{dumped}");
    assert!(
        dir.sockets().join("kept.settings").exists(),
        "a denied close clears nothing"
    );
}

#[test]
fn admission_lock_timeout_is_reported() {
    use std::fs::File;

    let dir = Dir::new();
    fs::create_dir_all(dir.sockets()).unwrap();
    let held = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.sockets().join(".admission.lock"))
        .unwrap();
    held.lock().unwrap();

    let start = Instant::now();
    let out = dir.capped_start("blocked", "1");
    let elapsed = start.elapsed();

    let dumped = text(&out);
    assert!(!out.status.success(), "{dumped}");
    assert!(
        dumped.contains("Timed out after 3s waiting for the session admission lock"),
        "{dumped}"
    );
    assert!(!dumped.contains(LIMIT_PREFIX), "{dumped}");
    assert!(
        elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(7),
        "{elapsed:?}"
    );
    assert!(
        dir.pid("blocked").is_none(),
        "a refused start publishes nothing"
    );

    // An uncapped start never takes the admission lock.
    assert!(dir.start("uncapped").status.success());
}

#[test]
fn cap_sources_flag_env_config() {
    // Flag alone.
    let dir = Dir::new();
    assert!(dir
        .start_with("one", &["--max-sessions", "1"])
        .status
        .success());
    assert_refused(&dir.start_with("two", &["--max-sessions", "1"]), "1 of 1");

    // Config alone.
    let dir = Dir::new();
    let config = dir.home().join("cap.json");
    fs::write(&config, r#"{"maxSessions": 1}"#).unwrap();
    let with_config = |session: &str| {
        let mut cmd = dir.command(session);
        cmd.env("AGENT_BROWSER_CONFIG", &config);
        cmd.args(["stream", "status"])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    assert!(with_config("one").status.success());
    assert_refused(&with_config("two"), "1 of 1");

    // Env 0 overrides a config ceiling.
    let dir = Dir::new();
    let config = dir.home().join("cap.json");
    fs::write(&config, r#"{"maxSessions": 1}"#).unwrap();
    let unlimited = |session: &str| {
        let mut cmd = dir.command(session);
        cmd.env("AGENT_BROWSER_CONFIG", &config)
            .env("AGENT_BROWSER_MAX_SESSIONS", "0");
        cmd.args(["stream", "status"])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    assert!(unlimited("one").status.success());
    assert!(unlimited("two").status.success());

    // Flag 2 overrides env 1.
    let dir = Dir::new();
    let mut cmd = dir.command("one");
    cmd.env("AGENT_BROWSER_MAX_SESSIONS", "1");
    assert!(cmd
        .args(["--max-sessions", "2", "stream", "status"])
        .output()
        .unwrap()
        .status
        .success());
    let mut cmd = dir.command("two");
    cmd.env("AGENT_BROWSER_MAX_SESSIONS", "1");
    assert!(cmd
        .args(["--max-sessions", "2", "stream", "status"])
        .output()
        .unwrap()
        .status
        .success());
    let mut cmd = dir.command("three");
    cmd.env("AGENT_BROWSER_MAX_SESSIONS", "1");
    let out = cmd
        .args(["--max-sessions", "2", "stream", "status"])
        .output()
        .unwrap();
    assert_refused(&out, "2 of 2");
}

#[test]
fn namespaces_are_capped_separately() {
    let dir = Dir::new();
    assert!(dir.capped_start("here", "1").status.success());

    let mut cmd = dir.command("there");
    cmd.env("AGENT_BROWSER_MAX_SESSIONS", "1")
        .env("AGENT_BROWSER_NAMESPACE", "elsewhere");
    let out = cmd.args(["stream", "status"]).output().unwrap();

    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn standalone_dashboard_not_counted() {
    let dir = Dir::new();
    fs::create_dir_all(dir.sockets()).unwrap();
    fs::write(
        dir.sockets().join("dashboard.pid"),
        std::process::id().to_string(),
    )
    .unwrap();

    let out = dir.capped_start("alpha", "1");

    assert!(out.status.success(), "{}", text(&out));
}

/// A refused start leaves nothing of the session behind, its settings file
/// included: the settings it was given must not outlive the refusal.
#[test]
fn refused_start_stores_no_settings() {
    let dir = Dir::new();
    let policy = dir.home().join("deny-close.json");
    fs::write(&policy, r#"{"deny":["close"]}"#).unwrap();
    assert!(dir.capped_start("alpha", "1").status.success());

    let out = dir.capped_start_with("gamma", "1", &["--action-policy", policy.to_str().unwrap()]);

    assert_refused(&out, "1 of 1");
    for extension in ["pid", "sock", "tmp", "version", "config", "settings"] {
        assert!(
            !dir.sockets().join(format!("gamma.{extension}")).exists(),
            "a refused start left gamma.{extension} behind"
        );
    }
}

/// A close that parks for a confirmation leaves the daemon it started running.
/// That daemon is exempt from the cap, but the exemption ends with the next
/// command: it is refused while the cap is full, never reused uncapped.
#[test]
fn close_exemption_is_refused_at_the_cap() {
    let dir = Dir::new();
    assert!(dir.capped_start("worker", "1").status.success());

    let out = parked_close(&dir);

    let dumped = text(&out);
    assert!(out.status.success(), "{dumped}");
    let response: Value = serde_json::from_slice(&out.stdout).expect("json response");
    assert_eq!(response["data"]["confirmation_required"], true, "{dumped}");
    assert!(
        dir.socket_accepts("parked"),
        "the parked close keeps its daemon"
    );
    assert!(
        dir.sockets().join("parked.exempt").exists(),
        "the daemon records the exemption"
    );

    let out = dir.capped_start("parked", "1");

    assert_refused(&out, "1 of 1");
    assert!(text(&out).contains("Running: worker"), "{}", text(&out));
    assert!(
        dir.sockets().join("parked.exempt").exists(),
        "a refused command clears nothing"
    );
    stop_parked(&dir, "parked");
}

/// The exemption ends as soon as the session fits under the cap again.
#[test]
fn close_exemption_is_cleared_when_the_session_fits() {
    let dir = Dir::new();
    assert!(parked_close(&dir).status.success());
    assert!(dir.sockets().join("parked.exempt").exists());

    let out = dir.capped_start("parked", "1");

    assert!(out.status.success(), "{}", text(&out));
    assert!(
        !dir.sockets().join("parked.exempt").exists(),
        "the exemption is cleared"
    );
    // The session is capped again: it holds the only slot.
    assert_refused(&dir.capped_start("other", "1"), "1 of 1");
    stop_parked(&dir, "parked");
}

/// A close parked for a confirmation must always be completable: the `confirm`
/// runs against the exempt daemon the close started, so a cap that another
/// session filled in the meantime must not refuse it.
#[test]
fn parked_close_confirmation_completes_at_the_cap() {
    let dir = Dir::new();
    assert!(dir.capped_start("worker", "1").status.success());

    let out = parked_close(&dir);
    let dumped = text(&out);
    let response: Value = serde_json::from_slice(&out.stdout).expect("json response");
    assert_eq!(response["data"]["confirmation_required"], true, "{dumped}");
    let confirmation = response["data"]["confirmation_id"]
        .as_str()
        .expect("confirmation id")
        .to_string();

    let mut cmd = dir.command("parked");
    cmd.env("AGENT_BROWSER_MAX_SESSIONS", "1");
    let out = cmd
        .args(["--json", "confirm", &confirmation])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(out.status.success(), "{}", text(&out));
    assert!(!text(&out).contains(LIMIT_PREFIX), "{}", text(&out));
    wait_for(|| !dir.socket_accepts("parked"));
    assert!(
        dir.pid("parked").is_none(),
        "the confirmed close stopped the exempt daemon"
    );
    assert!(!dir.sockets().join("parked.exempt").exists());
    assert!(
        dir.socket_accepts("worker"),
        "the session that holds the cap slot is untouched"
    );
}

/// Declining a parked close happens the same way: the `deny` reaches the exempt
/// daemon that parked it even while the cap is full.
#[test]
fn parked_close_denial_completes_at_the_cap() {
    let dir = Dir::new();
    assert!(dir.capped_start("worker", "1").status.success());

    let out = parked_close(&dir);
    let response: Value = serde_json::from_slice(&out.stdout).expect("json response");
    let confirmation = response["data"]["confirmation_id"]
        .as_str()
        .expect("confirmation id")
        .to_string();

    let mut cmd = dir.command("parked");
    cmd.env("AGENT_BROWSER_MAX_SESSIONS", "1");
    let out = cmd
        .args(["--json", "deny", &confirmation])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(out.status.success(), "{}", text(&out));
    assert!(!text(&out).contains(LIMIT_PREFIX), "{}", text(&out));
    assert!(
        dir.socket_accepts("parked"),
        "a denied close leaves the session running"
    );
    stop_parked(&dir, "parked");
}

/// While a session is replaced its daemon files are gone for a moment and its
/// `.restart` marker stands in for it, so another session's start counts it.
#[test]
fn restart_marker_reserves_the_slot() {
    use std::fs::File;

    let dir = Dir::new();
    fs::create_dir_all(dir.sockets()).unwrap();
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.sockets().join("swap.lock"))
        .unwrap();
    lock.lock().unwrap();
    fs::write(dir.sockets().join("swap.restart"), "1").unwrap();

    let out = dir.capped_start("other", "1");

    assert_refused(&out, "1 of 1");
    assert!(text(&out).contains("Running: swap"), "{}", text(&out));
    assert!(dir.sockets().join("swap.restart").exists());

    // The restart is over: its marker holds no slot and is reclaimed.
    drop(lock);
    let out = dir.capped_start("other", "1");
    assert!(out.status.success(), "{}", text(&out));
    assert!(!dir.sockets().join("swap.restart").exists());
}

/// A start that races a restart of another session never takes the slot the
/// restart reserved, so the restart keeps its session instead of losing it.
#[test]
fn concurrent_start_during_restart_keeps_the_session() {
    let dir = Arc::new(Dir::new());
    assert!(dir.capped_start("swap", "1").status.success());
    let before = dir.wait_for_pid("swap");

    let start = {
        let dir = Arc::clone(&dir);
        thread::spawn(move || dir.capped_start("other", "1"))
    };
    let restart = dir.capped_start_with("swap", "1", &["--debug"]);
    let other = start.join().unwrap();

    assert!(restart.status.success(), "{}", text(&restart));
    assert!(!other.status.success(), "{}", text(&other));
    assert!(text(&other).contains(LIMIT_PREFIX), "{}", text(&other));
    assert_ne!(
        dir.wait_for_pid("swap"),
        before,
        "the session was replaced, not lost"
    );
    assert!(dir.socket_accepts("swap"));
    assert!(!dir.sockets().join("swap.restart").exists());
    assert!(dir.pid("other").is_none());
}

/// A close that asks for confirmation parks, and the daemon it started stays.
fn parked_close(dir: &Dir) -> Output {
    dir.command("parked")
        .env("AGENT_BROWSER_MAX_SESSIONS", "1")
        .args(["--json", "--confirm-actions", "close", "close"])
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Stops a session whose stored settings park every close, so the test leaves
/// no daemon behind. Cleanup only: it never fails the test.
fn stop_parked(dir: &Dir, session: &str) {
    let Some(pid) = dir.pid(session) else {
        return;
    };
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        unsafe {
            libc::kill(pid as i32, signal);
        }
        for _ in 0..6 {
            if dir.pid(session).is_none() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}
