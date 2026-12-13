#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tempfile::{Builder, TempDir};

const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");
const EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const CLEANED_ENV: [&str; 7] = [
    "AGENT_BROWSER_CDP",
    "AGENT_BROWSER_AUTO_CONNECT",
    "AGENT_BROWSER_PROVIDER",
    "AGENT_BROWSER_ENGINE",
    "AGENT_BROWSER_EXECUTABLE_PATH",
    "AGENT_BROWSER_NAMESPACE",
    "XDG_RUNTIME_DIR",
];

/// Runs the CLI against a short throwaway socket dir while keeping `HOME` so
/// host-installed Chrome for Testing caches remain discoverable.
struct Sandbox {
    temp: TempDir,
    socket_dir: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let temp = Builder::new().prefix("ab-life").tempdir_in("/tmp").unwrap();
        let socket_dir = temp.path().join("sock");
        fs::create_dir_all(&socket_dir).unwrap();
        Self { temp, socket_dir }
    }

    /// Builds an isolated CLI command, with `extra` overriding the cleaned environment.
    fn command(&self, args: &[&str], extra: &[(&str, &str)]) -> Command {
        let mut command = Command::new(BIN);
        command.args(args);
        for key in CLEANED_ENV {
            if !extra.iter().any(|(name, _)| *name == key) {
                command.env_remove(key);
            }
        }
        command
            .env("AGENT_BROWSER_SOCKET_DIR", &self.socket_dir)
            .env("NO_COLOR", "1");
        for (name, value) in extra {
            command.env(name, value);
        }
        command
    }

    /// Runs an isolated CLI command whose stdout the caller parses or prints.
    fn run(&self, args: &[&str]) -> Output {
        self.command(args, &[])
            .output()
            .expect("failed to run agent-browser")
    }
}

/// Serves one fixed page on a loopback port so a cookie can be read back for its origin.
struct LocalPage {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl LocalPage {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut request = [0u8; 1024];
                        let _ = stream.read(&mut request);
                        let body = "<title>lifetime</title>";
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self {
            port,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }
}

impl Drop for LocalPage {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Kills the recorded pids and process groups on drop so a panicking test leaves nothing behind.
struct KillOnDrop {
    targets: Vec<i32>,
}

impl KillOnDrop {
    fn new(targets: Vec<i32>) -> Self {
        Self { targets }
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for target in &self.targets {
            unsafe {
                libc::kill(*target, libc::SIGKILL);
            }
        }
    }
}

/// Returns the JSON envelope printed by a CLI run.
fn json_output(output: &Output, context: &str) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "{} did not print JSON: {}\n---\n{}\n--- stderr ---\n{}",
            context,
            e,
            stdout,
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// Asserts the CLI run exited 0 and reported success, returning its JSON envelope.
fn assert_success(output: &Output, context: &str) -> Value {
    let json = json_output(output, context);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{} exited {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        context,
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        json["success"], true,
        "{} did not succeed: {}",
        context, json
    );
    json
}

/// Reads the daemon pid the CLI wrote for `session`.
fn daemon_pid(socket_dir: &Path, session: &str) -> i32 {
    let path = socket_dir.join(format!("{session}.pid"));
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {}", path.display(), e));
    text.trim()
        .parse()
        .unwrap_or_else(|e| panic!("{} does not hold a pid: {}", path.display(), e))
}

/// Reads the Chrome pid from the profile's `SingletonLock` target, which Chrome names `<host>-<pid>`.
fn chrome_pid_from_profile(profile: &Path) -> i32 {
    let path = profile.join("SingletonLock");
    let target = fs::read_link(&path)
        .unwrap_or_else(|e| panic!("cannot read the {} symlink: {}", path.display(), e));
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_string();
    let (_, pid) = name
        .rsplit_once('-')
        .unwrap_or_else(|| panic!("SingletonLock target {} has no pid", name));
    pid.parse()
        .unwrap_or_else(|e| panic!("SingletonLock target {} has no pid: {}", name, e))
}

/// Whether a pid, or a process group when given a negative value, still exists.
fn process_exists(pid: i32) -> bool {
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Polls `done` until it returns true, giving up after `timeout`.
fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// Window, in seconds, a test cookie must stay valid for the profile reuse.
fn cookie_expiry() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the epoch")
        .as_secs() as i64
        + 3600
}

/// Reads the real Chrome path from the doctor's `chrome.installed` message.
fn installed_chrome_path(sandbox: &Sandbox) -> PathBuf {
    let output = sandbox.run(&["doctor", "--offline", "--quick", "--json"]);
    let json = json_output(&output, "doctor");
    let message = json["checks"]
        .as_array()
        .and_then(|checks| {
            checks
                .iter()
                .find(|check| check["id"] == "chrome.installed")
        })
        .and_then(|check| check["message"].as_str())
        .unwrap_or_else(|| panic!("doctor did not report chrome.installed: {}", json));
    let path = match message.rsplit_once(" at ") {
        Some((_, rest)) => rest
            .strip_suffix(" (version unknown)")
            .unwrap_or(rest)
            .to_string(),
        None => panic!("unexpected chrome.installed message: {}", message),
    };
    PathBuf::from(path)
}

/// Writes an executable wrapper that closes the inherited DevTools pipe descriptors.
fn fd_closing_wrapper(dir: &Path, chrome: &Path) -> PathBuf {
    let path = dir.join("chrome-fd-closing-wrapper.sh");
    let quoted = chrome.display().to_string().replace('\'', "'\\''");
    fs::write(
        &path,
        format!("#!/bin/sh\nexec '{quoted}' \"$@\" 3<&- 4<&-\n"),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

/// Proves Chrome exits with a SIGKILLed daemon, releasing the profile with its cookie flushed.
#[test]
#[ignore = "launches real Chrome and SIGKILLs the daemon; run serially"]
fn e2e_chrome_exits_and_flushes_profile_when_daemon_is_sigkilled() {
    let sandbox = Sandbox::new();
    let session = "lifetime";
    let profile = sandbox.temp.path().join("profile");
    fs::create_dir_all(&profile).unwrap();
    let profile_arg = profile.display().to_string();

    let open = sandbox.run(&[
        "--session",
        session,
        "--profile",
        &profile_arg,
        "open",
        "about:blank",
        "--json",
    ]);
    let opened = assert_success(&open, "profile launch");
    assert!(
        opened.get("warning").is_none_or(Value::is_null),
        "a pipe-tied Chrome must not report a lifetime warning: {}",
        opened
    );

    let daemon = daemon_pid(&sandbox.socket_dir, session);
    let chrome = chrome_pid_from_profile(&profile);
    let _kill_guard = KillOnDrop::new(vec![daemon, -chrome]);

    let expires = cookie_expiry().to_string();
    let set = sandbox.run(&[
        "--session",
        session,
        "cookies",
        "set",
        "life_key",
        "life_val",
        "--domain",
        "127.0.0.1",
        "--path",
        "/",
        "--expires",
        &expires,
        "--json",
    ]);
    assert_success(&set, "persistent cookie set");

    assert_eq!(
        unsafe { libc::kill(daemon, libc::SIGKILL) },
        0,
        "the daemon {} should accept SIGKILL",
        daemon
    );

    let exited = wait_until(EXIT_TIMEOUT, || {
        !process_exists(daemon) && !process_exists(-chrome)
    });
    assert!(
        exited,
        "daemon {} still alive: {}, Chrome group {} still alive: {} (waited {:?})",
        daemon,
        process_exists(daemon),
        chrome,
        process_exists(-chrome),
        EXIT_TIMEOUT
    );

    let page = LocalPage::start();
    let reopened = sandbox.run(&[
        "--session",
        session,
        "--profile",
        &profile_arg,
        "open",
        "about:blank",
        "--json",
    ]);
    assert_success(&reopened, "profile reuse after the daemon was killed");

    let url = page.url();
    let visited = sandbox.run(&["--session", session, "open", &url, "--json"]);
    assert_success(&visited, "navigation to the cookie origin");

    let cookies = sandbox.run(&["--session", session, "--json", "cookies", "get"]);
    let json = assert_success(&cookies, "cookie read");
    let list = json["data"]["cookies"]
        .as_array()
        .unwrap_or_else(|| panic!("no cookie list in the response: {}", json));
    let stored = list
        .iter()
        .find(|cookie| cookie["name"] == "life_key")
        .unwrap_or_else(|| panic!("life_key was not flushed to the profile: {}", json));
    assert_eq!(
        stored["value"], "life_val",
        "life_key changed across the daemon kill: {}",
        json
    );

    let closed = sandbox.run(&["--session", session, "close"]);
    assert_eq!(
        closed.status.code(),
        Some(0),
        "close failed: {:?}\n--- stderr ---\n{}",
        closed.status,
        String::from_utf8_lossy(&closed.stderr)
    );
}

/// Proves a wrapper that closes the pipe descriptors falls back with a visible warning.
#[test]
#[ignore = "launches real Chrome through a wrapper that closes the DevTools pipe; run serially"]
fn e2e_chrome_wrapper_closing_pipe_fds_falls_back_with_warning() {
    let sandbox = Sandbox::new();
    let session = "wrapper";
    let chrome = installed_chrome_path(&sandbox);
    let wrapper = fd_closing_wrapper(sandbox.temp.path(), &chrome);
    let wrapper_arg = wrapper.display().to_string();

    let open = sandbox.run(&[
        "--session",
        session,
        "--executable-path",
        &wrapper_arg,
        "open",
        "about:blank",
        "--json",
    ]);
    let opened = assert_success(&open, "wrapper launch");
    let warning = opened["warning"]
        .as_str()
        .unwrap_or_else(|| panic!("the fallback launch did not warn: {}", opened));
    assert!(
        warning.contains("idle CDP lifetime pipe"),
        "unexpected warning: {}",
        warning
    );
    assert!(
        warning.contains("file descriptors 3 and 4"),
        "unexpected warning: {}",
        warning
    );

    let closed = sandbox.run(&["--session", session, "close"]);
    assert_eq!(
        closed.status.code(),
        Some(0),
        "close failed: {:?}\n--- stderr ---\n{}",
        closed.status,
        String::from_utf8_lossy(&closed.stderr)
    );

    let output = sandbox
        .command(
            &["doctor", "--offline", "--json"],
            &[("AGENT_BROWSER_EXECUTABLE_PATH", &wrapper_arg)],
        )
        .output()
        .expect("failed to run agent-browser doctor");
    let json = json_output(&output, "doctor");
    assert_eq!(
        output.status.code(),
        Some(0),
        "doctor exited {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let checks = json["checks"]
        .as_array()
        .unwrap_or_else(|| panic!("doctor printed no checks: {}", json));
    let check = checks
        .iter()
        .find(|check| check["id"] == "launch.warning")
        .unwrap_or_else(|| panic!("doctor did not report launch.warning: {}", json));
    assert_eq!(check["status"], "warn", "unexpected status: {}", check);
    let message = check["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("idle CDP lifetime pipe"),
        "unexpected message: {}",
        message
    );
}
