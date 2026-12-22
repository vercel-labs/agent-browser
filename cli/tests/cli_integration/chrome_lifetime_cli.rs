use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tempfile::Builder;

const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");
const CLEANED_ENV: [&str; 7] = [
    "AGENT_BROWSER_CDP",
    "AGENT_BROWSER_AUTO_CONNECT",
    "AGENT_BROWSER_PROVIDER",
    "AGENT_BROWSER_ENGINE",
    "AGENT_BROWSER_EXECUTABLE_PATH",
    "AGENT_BROWSER_NAMESPACE",
    "XDG_RUNTIME_DIR",
];

fn cli(socket_dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.args(args);
    for key in CLEANED_ENV {
        cmd.env_remove(key);
    }
    cmd.env("AGENT_BROWSER_SOCKET_DIR", socket_dir)
        .env("NO_COLOR", "1");
    cmd
}

fn run_json(mut cmd: Command, context: &str, check_success: bool) -> Value {
    let out = cmd.output().expect("failed to run agent-browser");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{context} exited {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    let json: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("{context} invalid JSON: {e}\nstdout:\n{stdout}\nstderr:\n{stderr}")
    });
    if check_success {
        assert_eq!(json["success"], true, "{context} failed: {json}");
    }
    json
}

fn start_local_page() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let mut buf = [0u8; 1024];
                    if matches!(stream.read(&mut buf), Ok(n) if n > 0) {
                        let body = "<title>lifetime</title>";
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    url
}

struct KillOnDrop(Vec<i32>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for &target in &self.0 {
            unsafe { libc::kill(target, libc::SIGKILL) };
        }
    }
}

struct CloseOnDrop<'a>(&'a Path, &'a str);

impl Drop for CloseOnDrop<'_> {
    fn drop(&mut self) {
        let _ = cli(self.0, &["--session", self.1, "close"]).output();
    }
}

fn process_exists(pid: i32) -> bool {
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    alive || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

fn chrome_pid_from_profile(profile: &Path) -> i32 {
    let target = fs::read_link(profile.join("SingletonLock")).unwrap();
    let name = target.file_name().and_then(|n| n.to_str()).unwrap();
    name.rsplit_once('-').unwrap().1.parse().unwrap()
}

fn installed_chrome_path(socket_dir: &Path) -> PathBuf {
    let json = run_json(
        cli(socket_dir, &["doctor", "--offline", "--quick", "--json"]),
        "doctor",
        false,
    );
    let msg = json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "chrome.installed")
        .and_then(|c| c["message"].as_str())
        .expect("chrome.installed missing");
    let (_, rest) = msg
        .rsplit_once(" at ")
        .expect("unexpected chrome.installed");
    PathBuf::from(rest.strip_suffix(" (version unknown)").unwrap_or(rest))
}

#[test]
#[ignore = "launches real Chrome and SIGKILLs the daemon; run serially"]
fn e2e_chrome_exits_and_flushes_profile_when_daemon_is_sigkilled() {
    let tmp = Builder::new().prefix("ab-life").tempdir_in("/tmp").unwrap();
    let sock = tmp.path().join("sock");
    let profile = tmp.path().join("profile");
    fs::create_dir_all(&sock).unwrap();
    fs::create_dir_all(&profile).unwrap();
    let profile_arg = profile.to_str().unwrap();
    let session = "lifetime";
    let _close_guard = CloseOnDrop(&sock, session);

    let opened = run_json(
        cli(
            &sock,
            &[
                "--session",
                session,
                "--profile",
                profile_arg,
                "open",
                "about:blank",
                "--json",
            ],
        ),
        "profile launch",
        true,
    );
    assert!(opened.get("warning").is_none_or(Value::is_null), "{opened}");

    let daemon: i32 = fs::read_to_string(sock.join(format!("{session}.pid")))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let chrome = chrome_pid_from_profile(&profile);
    let mut kill_guard = KillOnDrop(vec![daemon, -chrome]);

    let expires = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600)
        .to_string();
    run_json(
        cli(
            &sock,
            &[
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
            ],
        ),
        "cookie set",
        true,
    );

    assert_eq!(unsafe { libc::kill(daemon, libc::SIGKILL) }, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        kill_guard.0.retain(|&pid| process_exists(pid));
        if kill_guard.0.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "daemon {daemon} or Chrome {chrome} still alive"
        );
        thread::sleep(Duration::from_millis(25));
    }

    let url = start_local_page();
    run_json(
        cli(
            &sock,
            &[
                "--session",
                session,
                "--profile",
                profile_arg,
                "open",
                &url,
                "--json",
            ],
        ),
        "profile reuse",
        true,
    );

    let cookies = run_json(
        cli(&sock, &["--session", session, "--json", "cookies", "get"]),
        "cookie read",
        true,
    );
    assert!(
        cookies["data"]["cookies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "life_key" && c["value"] == "life_val"),
        "life_key missing after daemon SIGKILL: {cookies}"
    );
}

/// The test process holds the lock, so no Chrome is needed: the refusal comes
/// before one would be spawned.
#[test]
fn a_busy_profile_is_refused_without_touching_it_or_leaving_a_daemon() {
    let tmp = Builder::new().prefix("ab-busy").tempdir_in("/tmp").unwrap();
    let sock = tmp.path().join("sock");
    let profile = tmp.path().join("profile");
    fs::create_dir_all(&sock).unwrap();
    fs::create_dir_all(&profile).unwrap();
    let port_file = profile.join("DevToolsActivePort");
    fs::write(&port_file, "9222\n/devtools/browser/owner\n").unwrap();
    let mut lock = fs::File::create(profile.join(".agent-browser.lock")).unwrap();
    lock.try_lock().unwrap();
    let owner = std::process::id();
    write!(
        lock,
        r#"{{"session":"owner","daemon_pid":{owner},"chrome_pid":null}}"#
    )
    .unwrap();

    let out = cli(
        &sock,
        &[
            "--session",
            "second",
            "--profile",
            profile.to_str().unwrap(),
            "--executable-path",
            "/usr/bin/true",
            "open",
            "about:blank",
            "--json",
        ],
    )
    .output()
    .unwrap();

    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["code"], "profile_busy", "{json}");
    let error = json["error"].as_str().unwrap();
    assert!(
        error.contains(&format!("session 'owner' (daemon pid {owner})")),
        "{error}"
    );
    assert!(port_file.exists());
    assert!(!sock.join("second.pid").exists());
    assert!(!sock.join("second.sock").exists());
}

#[test]
#[ignore = "launches real Chrome through a wrapper that closes the DevTools pipe; run serially"]
fn e2e_chrome_wrapper_closing_pipe_fds_falls_back_with_warning() {
    let tmp = Builder::new().prefix("ab-life").tempdir_in("/tmp").unwrap();
    let sock = tmp.path().join("sock");
    fs::create_dir_all(&sock).unwrap();
    let session = "wrapper";

    let chrome = installed_chrome_path(&sock);
    let wrapper = tmp.path().join("wrap.sh");
    let quoted = chrome.display().to_string().replace('\'', "'\\''");
    fs::write(
        &wrapper,
        format!("#!/bin/sh\nexec '{quoted}' \"$@\" 3<&- 4<&-\n"),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let wrapper_arg = wrapper.to_str().unwrap();

    let _close_guard = CloseOnDrop(&sock, session);
    let opened = run_json(
        cli(
            &sock,
            &[
                "--session",
                session,
                "--executable-path",
                wrapper_arg,
                "open",
                "about:blank",
                "--json",
            ],
        ),
        "wrapper launch",
        true,
    );
    let warning = opened["warning"].as_str().expect("fallback must warn");
    assert!(
        warning.contains("idle CDP lifetime pipe") && warning.contains("file descriptors 3 and 4"),
        "unexpected warning: {warning}"
    );
    drop(_close_guard);

    let mut doctor_cmd = cli(&sock, &["doctor", "--offline", "--json"]);
    doctor_cmd.env("AGENT_BROWSER_EXECUTABLE_PATH", wrapper_arg);
    let doctor = run_json(doctor_cmd, "doctor", false);
    let check = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "launch.warning")
        .unwrap_or_else(|| panic!("launch.warning missing: {doctor}"));
    assert_eq!(check["status"], "warn");
    assert!(check["message"]
        .as_str()
        .unwrap_or_default()
        .contains("idle CDP lifetime pipe"));
}
