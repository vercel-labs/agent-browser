//! End to end coverage for launching and closing Chrome: a cold start stays
//! inside the startup budget, the endpoint is found on stderr when Chrome
//! publishes no `DevToolsActivePort` file (snap-style packaging), a profile
//! locked by another Chrome fails fast with an error that names the conflict,
//! and close reaps the launched browser without leaving a process behind.

#![cfg(unix)]

mod common;

use common::{
    describe, json_output, pid_exists, process_args, processes_with, require_chrome,
    require_full_chrome, wait_for, write_script, Sandbox, COLD_START_BUDGET, FAIL_FAST_BUDGET,
    PROCESS_EXIT_BUDGET,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// A cold start means a fresh browser: no daemon, no profile, and no
/// `DevToolsActivePort` file left by an earlier run. It must finish within the
/// budget the client sizes its timeouts from.
#[test]
#[ignore = "requires Chrome"]
fn cold_start_finishes_within_the_startup_budget() {
    let chrome = require_chrome();
    let sandbox = Sandbox::new("cold");
    let chrome = chrome.to_str().expect("Chrome path is not valid UTF-8");

    let (output, elapsed) = sandbox.run(&[
        "open",
        "about:blank",
        "--engine",
        "chrome",
        "--executable-path",
        chrome,
        "--json",
    ]);
    let response = json_output(&output);
    assert_eq!(
        response["success"],
        true,
        "cold start failed: {}",
        describe(&output)
    );
    let launch = &response["data"]["lifecycle"]["effectiveLaunch"];
    assert_eq!(launch["browserLaunched"], true, "{response}");
    assert_eq!(
        response["data"]["lifecycle"]["launched"], true,
        "{response}"
    );
    assert_eq!(response["data"]["lifecycle"]["reused"], false, "{response}");
    assert!(
        elapsed <= COLD_START_BUDGET,
        "cold start took {elapsed:?}, over the {COLD_START_BUDGET:?} startup budget: {}",
        describe(&output)
    );

    let closed = sandbox.json(&["close", "--json"]);
    assert_eq!(closed["success"], true, "{closed}");
}

/// Snap-packaged Chrome ignores `--user-data-dir` and writes
/// `DevToolsActivePort` in its own private directory, so the only place the
/// endpoint appears is the `DevTools listening on` line on stderr. This helper
/// reproduces that layout: Chrome runs against a hidden profile, and the
/// wrapper forwards the endpoint it found there on stderr. The launcher's own
/// profile directory never receives the file.
#[test]
#[ignore = "requires Chrome"]
fn endpoint_is_discovered_from_stderr_without_an_active_port_file() {
    let chrome = require_chrome();
    let sandbox = Sandbox::new("stderr");
    let chrome = chrome.to_str().expect("Chrome path is not valid UTF-8");
    let hidden = sandbox.dir("hidden-profile");
    let args_dump = sandbox.path().join("wrapper-args.txt");
    let wrapper = sandbox.dir("bin").join("snap-chrome");

    write_script(
        &wrapper,
        &format!(
            r#"#!/bin/sh
hidden='{hidden}'
printf '%s\n' "$@" > '{args}'
rm -rf "$hidden"
mkdir -p "$hidden"
'{chrome}' --headless=new --no-sandbox --remote-debugging-port=0 --user-data-dir="$hidden" about:blank >/dev/null 2>&1 &
child=$!
trap 'kill -TERM "$child" 2>/dev/null' EXIT TERM INT
tries=0
while [ ! -s "$hidden/DevToolsActivePort" ]; do
  tries=$((tries + 1))
  if [ "$tries" -gt 400 ]; then
    exit 1
  fi
  sleep 0.05
done
port=$(sed -n 1p "$hidden/DevToolsActivePort")
ws_path=$(sed -n 2p "$hidden/DevToolsActivePort")
printf 'DevTools listening on ws://127.0.0.1:%s%s\n' "$port" "$ws_path" >&2
wait "$child"
"#,
            hidden = hidden.display(),
            args = args_dump.display(),
            chrome = chrome,
        ),
    );

    let (output, elapsed) = sandbox.run(&[
        "open",
        "about:blank",
        "--engine",
        "chrome",
        "--executable-path",
        wrapper.to_str().expect("wrapper path is not valid UTF-8"),
        "--json",
    ]);
    let response = json_output(&output);
    assert_eq!(
        response["success"],
        true,
        "the launcher did not discover the stderr endpoint: {}",
        describe(&output)
    );
    assert!(
        elapsed <= COLD_START_BUDGET,
        "stderr discovery took {elapsed:?}, over the {COLD_START_BUDGET:?} startup budget"
    );

    // The wrapper ran and forwarded an endpoint that Chrome published in its
    // hidden profile.
    let forwarded = fs::read_to_string(&args_dump).expect("the wrapper was not invoked");
    assert!(
        hidden.join("DevToolsActivePort").is_file(),
        "Chrome never published an endpoint in the hidden profile"
    );

    // The launcher watched its own profile directory, and no endpoint file was
    // ever written there, so the URL it connected to came from stderr.
    let launcher_profile = forwarded
        .lines()
        .find_map(|arg| arg.strip_prefix("--user-data-dir="))
        .expect("the launcher passed no --user-data-dir to Chrome");
    assert!(
        !Path::new(launcher_profile)
            .join("DevToolsActivePort")
            .exists(),
        "the launcher profile contains DevToolsActivePort, so this test does not prove stderr discovery"
    );

    // A working connection proves the forwarded URL, not just the launch, was
    // used.
    let url = sandbox.json(&["get", "url", "--json"]);
    assert_eq!(url["success"], true, "{url}");
    assert_eq!(url["data"]["url"], "about:blank", "{url}");

    let closed = sandbox.json(&["close", "--json"]);
    assert_eq!(closed["success"], true, "{closed}");
}

/// A profile already held by another Chrome cannot be launched a second time.
/// Chrome aborts immediately, and the CLI must surface that conflict fast,
/// naming the profile, instead of waiting out the startup budget.
#[test]
#[ignore = "requires Chrome"]
fn profile_in_use_fails_fast_with_a_clear_error() {
    let chrome = require_full_chrome();
    let sandbox = Sandbox::new("inuse");
    let profile = sandbox.dir("profile");
    let profile_exe = chrome.to_str().expect("Chrome path is not valid UTF-8");

    // The owner shares the sandbox HOME, XDG, and TMPDIR, so its crash reports
    // and cache stay inside the sandbox, and it runs in its own process group
    // so stop() can signal the whole tree.
    let mut command = sandbox.browser_command(&chrome);
    command
        .arg("--headless=new")
        .arg("--no-sandbox")
        .arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let owner = command
        .spawn()
        .expect("start the Chrome that holds the profile");
    let mut owner = ChromeOwner::new(owner, sandbox.path());

    wait_for(
        "the profile owner to publish its endpoint",
        Duration::from_secs(20),
        || profile.join("DevToolsActivePort").is_file(),
    );
    // The second launch must meet a held singleton lock, not just a published
    // endpoint. The lock target is `<hostname>-<pid>`.
    let lock = profile.join("SingletonLock");
    wait_for(
        "the profile owner to hold SingletonLock",
        Duration::from_secs(20),
        || fs::symlink_metadata(&lock).is_ok(),
    );
    let holder = fs::read_link(&lock)
        .expect("read SingletonLock")
        .to_string_lossy()
        .rsplit_once('-')
        .and_then(|(_, pid)| pid.parse::<u32>().ok())
        .expect("SingletonLock does not name the owning pid");
    assert!(
        pid_exists(holder),
        "SingletonLock names pid {holder}, which is not running"
    );
    assert_eq!(
        holder,
        owner.pid(),
        "SingletonLock belongs to another process"
    );

    let (output, elapsed) = sandbox.run(&[
        "open",
        "about:blank",
        "--engine",
        "chrome",
        "--executable-path",
        profile_exe,
        "--profile",
        profile.to_str().expect("profile path is not valid UTF-8"),
        "--json",
    ]);
    let response = json_output(&output);
    assert_eq!(
        response["success"],
        false,
        "a locked profile must not open: {}",
        describe(&output)
    );
    let error = response["error"].as_str().unwrap_or_default();
    let lower = error.to_lowercase();
    assert!(
        lower.contains("profile") || lower.contains("existing browser session"),
        "the error does not explain the profile conflict: {error}"
    );
    assert!(
        error.contains(profile.to_str().unwrap())
            || error.contains("SingletonLock")
            || lower.contains("existing browser session"),
        "the error does not point at the locked profile: {error}"
    );
    assert!(
        elapsed < FAIL_FAST_BUDGET,
        "the profile conflict took {elapsed:?} to report, expected under {FAIL_FAST_BUDGET:?}: \
         {error}"
    );
    assert!(
        !output.status.success(),
        "a failed launch must exit nonzero"
    );
    assert!(
        owner
            .child
            .try_wait()
            .expect("check the profile owner")
            .is_none(),
        "the failed launch killed the Chrome that owns the profile"
    );

    owner.stop();
}

/// Close sends Browser.close and reaps the process tree it started. The helper
/// execs Chrome so the recorded pid is Chrome itself, and the profile path
/// from the launcher's own arguments identifies every helper process.
#[test]
#[ignore = "requires Chrome"]
fn close_reaps_chrome_without_leaving_a_process_behind() {
    let chrome = require_chrome();
    let sandbox = Sandbox::new("reap");
    let chrome = chrome.to_str().expect("Chrome path is not valid UTF-8");
    let pid_file = sandbox.path().join("chrome.pid");
    let args_dump = sandbox.path().join("chrome-args.txt");
    let wrapper = sandbox.dir("bin").join("pid-chrome");

    write_script(
        &wrapper,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$$" > '{pid}'
printf '%s\n' "$@" > '{args}'
exec '{chrome}' "$@"
"#,
            pid = pid_file.display(),
            args = args_dump.display(),
            chrome = chrome,
        ),
    );

    let (output, _) = sandbox.run(&[
        "open",
        "about:blank",
        "--engine",
        "chrome",
        "--executable-path",
        wrapper.to_str().expect("wrapper path is not valid UTF-8"),
        "--json",
    ]);
    let response = json_output(&output);
    assert_eq!(response["success"], true, "{}", describe(&output));

    let pid: u32 = fs::read_to_string(&pid_file)
        .expect("the launcher did not start the wrapper")
        .trim()
        .parse()
        .expect("the wrapper pid is not a number");
    assert!(pid_exists(pid), "Chrome {pid} is not running after open");
    let forwarded = fs::read_to_string(&args_dump).expect("the wrapper recorded no arguments");
    let profile = forwarded
        .lines()
        .find_map(|arg| arg.strip_prefix("--user-data-dir="))
        .expect("the launcher passed no --user-data-dir to Chrome")
        .to_string();
    assert!(
        process_args(pid).is_some_and(|args| args.contains(&profile)),
        "Chrome {pid} does not own the launcher profile {profile}"
    );

    let closed = sandbox.json(&["close", "--json"]);
    assert_eq!(closed["success"], true, "{closed}");

    // A zombie still has a pid, so wait for the pid itself to disappear, not
    // just for the process to stop running.
    wait_for(
        "Chrome to be reaped after close",
        PROCESS_EXIT_BUDGET,
        || !pid_exists(pid),
    );
    wait_for(
        "every process using the launcher profile to exit",
        PROCESS_EXIT_BUDGET,
        || processes_with(&profile).is_empty(),
    );
    // Helpers such as the crashpad handler point at the sandbox cache instead
    // of the profile, so the sandbox root finds the rest of the tree.
    let sandbox_root = sandbox.path().to_string_lossy().into_owned();
    wait_for(
        "every helper owned by the launcher to exit",
        PROCESS_EXIT_BUDGET,
        || processes_with(&sandbox_root).is_empty(),
    );
}

/// A Chrome that a test starts to hold a profile. It shares the sandbox
/// environment and runs in its own process group, so stop() signals the whole
/// tree (crashpad, zygote, renderers) and not just the browser process.
struct ChromeOwner {
    child: Child,
    pgid: i32,
    sandbox_root: PathBuf,
}

impl ChromeOwner {
    fn new(child: Child, sandbox_root: &Path) -> Self {
        Self {
            pgid: child.id() as i32,
            child,
            sandbox_root: sandbox_root.to_path_buf(),
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn stop(&mut self) {
        if unsafe { libc::kill(-self.pgid, 0) } == 0 {
            unsafe { libc::killpg(self.pgid, libc::SIGTERM) };
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        if unsafe { libc::kill(-self.pgid, 0) } == 0 {
            unsafe { libc::killpg(self.pgid, libc::SIGKILL) };
        }

        let marker = self.sandbox_root.to_string_lossy().into_owned();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let leftovers = processes_with(&marker);
            if leftovers.is_empty() || Instant::now() >= deadline {
                return;
            }
            for pid in leftovers {
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for ChromeOwner {
    fn drop(&mut self) {
        self.stop();
    }
}
