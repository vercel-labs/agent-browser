//! A session keeps the browser a flagged command launched.
//!
//! Issue #1299 reported that a `--headed` session lost its window on the next
//! CLI invocation: the daemon killed the whole Chrome tree and relaunched a
//! headless browser. The same repro with `--profile` looked healthy only
//! because the profile restored the page, while the pid still changed.
//!
//! These tests open a session with `--headed` and with `--profile`, then run
//! follow-up commands that omit the flags and check that they act on the
//! browser that is already running: same browser pid, same profile directory,
//! still headed, and the page the first command opened is still there. A
//! control test shows that a launch without the flags is headless, so the
//! headed assertions can actually tell the two launches apart.
//!
//! Chrome is resolved and validated before the suite runs, and a headed
//! session has to prove it owns a window from the page itself: a
//! chrome-headless-shell binary renamed to `chrome` carries no `--headless`
//! argument either, so the command line cannot tell the two apart.
//!
//! Displays and the headed tests:
//!
//! - Linux: the isolated environment has no `DISPLAY`, and agent-browser starts
//!   a private Xvfb for the browser, so Xvfb must be installed:
//!   `apt-get install -y xvfb`.
//! - macOS: the product does not start Xvfb there, so headed Chrome needs a
//!   logged-in graphical session. Run the suite in one.
//!
//! Run serially to avoid Chrome contention:
//!
//!   cargo test --test session_handoff_e2e -- --ignored --test-threads=1
#![cfg(unix)]

use serde_json::{json, Value};
use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// The CLI under test, built by Cargo for this integration target.
const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");

/// The product's cold start budget: profile preparation, the launch attempts,
/// and the first CDP commands all fit inside this window.
const LAUNCH_BUDGET: Duration = Duration::from_secs(30);

/// One CLI command's budget, so a wedged daemon fails the test instead of
/// hanging the run.
const COMMAND_BUDGET: Duration = Duration::from_secs(90);

/// How long a closed session has to release the processes it owned.
const EXIT_BUDGET: Duration = Duration::from_secs(10);

const PROCESS_POLL: Duration = Duration::from_millis(25);

/// Two pages a follow-up command can tell apart, so a relaunch that lands
/// back on `about:blank` (the #1299 symptom) fails the test.
const PAGE_ONE: &str = "data:text/html,<title>handoff one</title><h1>one</h1>";
const PAGE_TWO: &str = "data:text/html,<title>handoff two</title><h1>two</h1>";

/// An isolated CLI home: fresh HOME, TMPDIR, XDG directories, and socket
/// directory, with one session name so cleanup always targets this suite.
struct Sandbox {
    root: TempDir,
    session: String,
    chrome: PathBuf,
    closed: Cell<bool>,
}

impl Sandbox {
    fn new(session: &str, chrome: &Path) -> Self {
        // Keep the socket path short: Unix socket paths are limited to about
        // 104 bytes, and the daemon appends the session name.
        let root = tempfile::Builder::new()
            .prefix("ab-handoff-")
            .tempdir_in("/tmp")
            .expect("create the sandbox directory");
        fs::create_dir_all(root.path().join("tmp")).expect("create sandbox TMPDIR");
        fs::create_dir_all(root.path().join("s")).expect("create sandbox socket directory");
        Self {
            root,
            session: session.to_string(),
            chrome: chrome.to_path_buf(),
            closed: Cell::new(false),
        }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    /// Creates (and returns) a directory inside the sandbox.
    fn dir(&self, name: &str) -> PathBuf {
        let path = self.root.path().join(name);
        fs::create_dir_all(&path).expect("create sandbox directory");
        path
    }

    /// A CLI command with a clean environment, in this sandbox and session.
    fn command(&self) -> Command {
        let mut cmd = self.isolated(Path::new(BIN));
        cmd.arg("--session").arg(&self.session);
        cmd
    }

    fn isolated(&self, program: &Path) -> Command {
        use std::os::unix::process::CommandExt;
        let root = self.root.path();
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", root)
            .env("USERPROFILE", root)
            .env("TMPDIR", root.join("tmp"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("AGENT_BROWSER_SOCKET_DIR", root.join("s"))
            .env("AGENT_BROWSER_NO_VERSION_CHECK", "1")
            .env("AGENT_BROWSER_EXECUTABLE_PATH", &self.chrome)
            // Keep the daemon alive until the suite closes it explicitly.
            .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", "0")
            .env("NO_COLOR", "1")
            .current_dir(root)
            .process_group(0);
        cmd
    }

    /// Runs one CLI command, failing loudly instead of hanging forever.
    fn run(&self, args: &[&str]) -> Output {
        let start = Instant::now();
        let mut child = self
            .command()
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("failed to run {BIN}: {error}"));
        loop {
            match child.try_wait().expect("wait for the CLI process") {
                Some(_) => break,
                None if start.elapsed() >= COMMAND_BUDGET => {
                    panic_after_kill(child, args, COMMAND_BUDGET);
                }
                None => thread::sleep(PROCESS_POLL),
            }
        }
        child.wait_with_output().expect("collect CLI output")
    }

    /// Runs one CLI command and parses its JSON response.
    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        let command = args.join(" ");
        let response = serde_json::from_slice::<Value>(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "invalid JSON response to `agent-browser {command}` ({error}): {}",
                describe(&output)
            )
        });
        assert_success(&response, &command);
        response
    }

    /// Evaluates a script in the page and returns its string result.
    fn eval(&self, script: &str) -> String {
        let response = self.json(&["eval", script, "--json"]);
        match response["data"]["result"].as_str() {
            Some(result) => result.to_string(),
            None => panic!("`eval {script}` returned no string: {response}"),
        }
    }

    /// The daemon's pid, as the socket directory records it.
    fn daemon_pid(&self) -> u32 {
        let path = self.pid_file();
        let start = Instant::now();
        loop {
            if let Some(pid) = record_pid(&path) {
                return pid;
            }
            assert!(
                start.elapsed() < LAUNCH_BUDGET,
                "the daemon never wrote {}",
                path.display()
            );
            thread::sleep(PROCESS_POLL);
        }
    }

    fn pid_file(&self) -> PathBuf {
        self.path().join("s").join(format!("{}.pid", self.session))
    }

    /// Closes the session and proves every process it owned is gone. A leaked
    /// daemon, browser, Xvfb, or Chrome helper fails the test here instead of
    /// disappearing with the sandbox directory.
    fn close(&self) {
        self.closed.set(true);
        let owned = self.owned_processes();
        let response = self.json(&["close", "--json"]);
        assert_eq!(
            response["data"]["closed"],
            json!(true),
            "close did not report a closed session: {response}"
        );
        self.assert_released(&owned);
    }

    /// The processes the session owns right now: the daemon, its browser, the
    /// Xvfb it may have started, and Chrome's helpers. Identities are recorded
    /// before close, so cleanup is checked against these pids rather than only
    /// against processes that still mention the sandbox path (a zombie has an
    /// empty command line and would be missed).
    fn owned_processes(&self) -> Vec<OwnedProcess> {
        let marker = self.path().to_string_lossy().into_owned();
        let mut pids = processes_with(&marker);
        if let Some(pid) = record_pid(&self.pid_file()) {
            pids.push(pid);
        }
        pids.sort_unstable();
        pids.dedup();
        pids.into_iter()
            .map(|pid| OwnedProcess {
                pid,
                args: process_args(pid).unwrap_or_default(),
            })
            .collect()
    }

    /// Waits for every recorded process to exit, and fails with what is left.
    fn assert_released(&self, owned: &[OwnedProcess]) {
        let start = Instant::now();
        loop {
            let survivors: Vec<String> = owned
                .iter()
                .filter(|process| pid_exists(process.pid))
                .map(|process| format!("{} ({})", process.pid, preview(&process.args)))
                .collect();
            let marker = self.path().to_string_lossy().into_owned();
            let strays: Vec<String> = processes_with(&marker)
                .into_iter()
                .map(|pid| {
                    format!(
                        "{pid} ({})",
                        process_args(pid).unwrap_or_else(|| "no command line".to_string())
                    )
                })
                .collect();
            if survivors.is_empty() && strays.is_empty() {
                return;
            }
            assert!(
                start.elapsed() < EXIT_BUDGET,
                "close left the sandbox's processes running after {EXIT_BUDGET:?}: \
                 owned survivors {survivors:?}, processes still holding the sandbox {strays:?}"
            );
            thread::sleep(PROCESS_POLL);
        }
    }

    /// Best effort close for teardown: no panic, bounded wait, and no output
    /// collection, so dropping a sandbox can never turn a failed assertion
    /// into an aborting double panic.
    fn quiet_close(&self) {
        self.closed.set(true);
        let mut child = match self
            .command()
            .args(["close", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => return,
        };
        let deadline = Instant::now() + EXIT_BUDGET;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => thread::sleep(PROCESS_POLL),
                _ => {
                    let _ = child.kill();
                    unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
                    let _ = child.wait();
                    return;
                }
            }
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // A test that closed and verified its session needs no second close.
        // Unwinding, or a test that failed before closing, gets best effort
        // cleanup: no panic is allowed here.
        if !self.closed.get() {
            self.quiet_close();
        }
        if let Some(pid) = record_pid(&self.pid_file()) {
            if pid_exists(pid) {
                unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                // A SIGKILL is the only way to make sure a daemon that ignored
                // the graceful signal cannot outlive the sandbox.
                let start = Instant::now();
                while pid_exists(pid) && start.elapsed() < Duration::from_secs(3) {
                    thread::sleep(PROCESS_POLL);
                }
                if pid_exists(pid) {
                    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                }
            }
        }
        // A killed daemon cannot reap its browser tree, so drop anything else
        // still holding this sandbox path.
        let marker = self.root.path().to_string_lossy().into_owned();
        for _ in 0..100 {
            let leftovers = processes_with(&marker);
            if leftovers.is_empty() {
                return;
            }
            for pid in leftovers {
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
            thread::sleep(PROCESS_POLL);
        }
    }
}

/// A process the sandbox's session owns, recorded before close.
struct OwnedProcess {
    pid: u32,
    args: String,
}

/// Reads a pid record, treating a missing or unparsable file as no record.
fn record_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
}

/// A Chrome browser process, not one of its helpers.
struct Browser {
    pid: u32,
    args: String,
}

impl Browser {
    fn user_data_dir(&self) -> Option<&str> {
        self.args
            .split_whitespace()
            .find_map(|arg| arg.strip_prefix("--user-data-dir="))
    }

    /// `--headless=new` is the launch's own flag, so its absence is what a
    /// headed launch looks like on the command line. A chrome-headless-shell
    /// binary renamed to `chrome` shows no `--headless` either, so the headed
    /// tests also check the page itself with `assert_headed_window`.
    fn headed(&self) -> bool {
        !self.args.contains("--headless")
    }
}

/// Every Chrome browser process started inside the sandbox. Chrome helpers
/// carry `--type=` and the profile path too, so they are filtered out.
fn browsers(sandbox: &Sandbox) -> Vec<Browser> {
    let marker = sandbox.path().to_string_lossy().into_owned();
    processes_with(&marker)
        .into_iter()
        .filter_map(|pid| process_args(pid).map(|args| Browser { pid, args }))
        .filter(|browser| {
            browser.args.contains("--user-data-dir=") && !browser.args.contains("--type=")
        })
        .collect()
}

/// The one browser the sandbox's session is running.
fn browser(sandbox: &Sandbox) -> Browser {
    let found = browsers(sandbox);
    assert_eq!(
        found.len(),
        1,
        "expected one browser in the sandbox, found {}: {:?}",
        found.len(),
        found
            .iter()
            .map(|browser| (browser.pid, preview(&browser.args)))
            .collect::<Vec<_>>()
    );
    found.into_iter().next().expect("one browser")
}

/// Asserts the follow-up command talked to `before`, not a replacement: a
/// relaunch shows up as a new pid, and #1299's relaunch also dropped the
/// profile directory or headed mode.
fn assert_same_browser(before: &Browser, after: &Browser, command: &str) {
    assert_eq!(
        after.pid,
        before.pid,
        "`agent-browser {command}` replaced the browser (pid {} -> {}): {}",
        before.pid,
        after.pid,
        preview(&after.args)
    );
    assert_eq!(
        after.user_data_dir(),
        before.user_data_dir(),
        "`agent-browser {command}` changed the profile directory"
    );
    assert_eq!(
        after.headed(),
        before.headed(),
        "`agent-browser {command}` changed the window mode: {}",
        preview(&after.args)
    );
}

/// The headed browser owns a real window. The page must report Chrome rather
/// than the headless target, and on Linux it must be drawing on the Xvfb
/// screen the product started for it, which a headless browser never uses.
fn assert_headed_window(sandbox: &Sandbox) {
    let user_agent = sandbox.eval("navigator.userAgent");
    assert!(
        user_agent.contains("Chrome/") && !user_agent.contains("HeadlessChrome"),
        "the headed browser does not own a window, it reports itself as headless: {user_agent}"
    );
    #[cfg(target_os = "linux")]
    {
        let screen = sandbox.eval("[window.screen.width, window.screen.height].join('x')");
        let (width, height) = xvfb_screen(sandbox);
        assert_eq!(
            screen,
            format!("{width}x{height}"),
            "the headed browser is not on the display the product started for it"
        );
    }
}

/// The screen the sandbox's own Xvfb serves, from its `-screen <number>
/// <width>x<height>x<depth>` argument.
#[cfg(target_os = "linux")]
fn xvfb_screen(sandbox: &Sandbox) -> (u32, u32) {
    let marker = sandbox.path().to_string_lossy().into_owned();
    for pid in processes_with(&marker) {
        let Some(args) = process_args(pid) else {
            continue;
        };
        if !args.contains("Xvfb") {
            continue;
        }
        let tokens: Vec<&str> = args.split_whitespace().collect();
        let Some(index) = tokens.iter().position(|token| *token == "-screen") else {
            continue;
        };
        let Some(spec) = tokens.get(index + 2) else {
            continue;
        };
        let mut parts = spec.split('x');
        if let (Some(width), Some(height)) = (parts.next(), parts.next()) {
            if let (Ok(width), Ok(height)) = (width.parse(), height.parse()) {
                return (width, height);
            }
        }
    }
    panic!("the headed launch did not start an Xvfb for this sandbox");
}

fn assert_success(response: &Value, command: &str) {
    assert_eq!(
        response["success"],
        json!(true),
        "`agent-browser {command}` failed: {response}"
    );
}

/// A follow-up command reports a reused browser and no relaunch.
fn assert_reused(response: &Value, command: &str) {
    let lifecycle = &response["data"]["lifecycle"];
    assert_eq!(
        lifecycle["relaunchedBrowser"],
        json!(false),
        "`agent-browser {command}` relaunched the browser: {response}"
    );
    assert_eq!(
        lifecycle["reused"],
        json!(true),
        "`agent-browser {command}` did not reuse the running browser: {response}"
    );
}

/// Runs the commands that omit the flags, checking each one reused the
/// browser `opened`, and that the page is where the last command left it.
fn follow_up_unflagged(sandbox: &Sandbox, opened: &Browser) {
    let commands: [(&[&str], Option<&str>); 3] = [
        (&["get", "url", "--json"], Some(PAGE_ONE)),
        (&["open", PAGE_TWO, "--json"], None),
        (&["get", "url", "--json"], Some(PAGE_TWO)),
    ];
    for (args, expected_url) in commands {
        let command = args.join(" ");
        let response = sandbox.json(args);
        assert_reused(&response, &command);
        assert_same_browser(opened, &browser(sandbox), &command);
        if let Some(expected) = expected_url {
            assert_eq!(
                response["data"]["url"],
                json!(expected),
                "`agent-browser {command}` lost the page the session was showing: {response}"
            );
        }
    }
}

fn describe(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).trim_end(),
        String::from_utf8_lossy(&output.stderr).trim_end()
    )
}

fn preview(args: &str) -> String {
    const LIMIT: usize = 240;
    match args.char_indices().nth(LIMIT) {
        Some((cut, _)) => format!("{}...", &args[..cut]),
        None => args.to_string(),
    }
}

/// Whether the process still exists. Unlike a signal probe, a zombie counts
/// as existing, so the suite does not accept one as gone.
fn pid_exists(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        match Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "pid="])
            .output()
        {
            Ok(output) => !String::from_utf8_lossy(&output.stdout).trim().is_empty(),
            Err(_) => false,
        }
    }
}

/// The full command line of a process, or `None` when it already exited.
fn process_args(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let args: Vec<String> = raw
            .split(|byte| *byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect();
        (!args.is_empty()).then(|| args.join(" "))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let output = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "command="])
            .output()
            .ok()?;
        let command = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!command.is_empty()).then_some(command)
    }
}

/// Every live process whose command line contains `needle`.
fn processes_with(needle: &str) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut pids = Vec::new();
        let Ok(entries) = fs::read_dir("/proc") else {
            return pids;
        };
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
            else {
                continue;
            };
            if pid == std::process::id() {
                continue;
            }
            if process_args(pid).is_some_and(|args| args.contains(needle)) {
                pids.push(pid);
            }
        }
        pids
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut pids = Vec::new();
        let Ok(output) = Command::new("ps")
            .args(["-A", "-o", "pid=,command="])
            .output()
        else {
            return pids;
        };
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let line = line.trim_start();
            let Some((pid, command)) = line.split_once(char::is_whitespace) else {
                continue;
            };
            let Ok(pid) = pid.parse::<u32>() else {
                continue;
            };
            if pid != std::process::id() && command.contains(needle) {
                pids.push(pid);
            }
        }
        pids
    }
}

/// The Chrome binary to launch. `AGENT_BROWSER_EXECUTABLE_PATH` wins, then a
/// system Chrome on PATH, then the cache `agent-browser install` fills.
fn real_chrome() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("AGENT_BROWSER_EXECUTABLE_PATH") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }

    let names = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "chrome",
    ];
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let app = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        let path = PathBuf::from(app);
        if path.is_file() {
            return Some(path);
        }
    }

    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    find_chrome_under(&home.join(".agent-browser").join("browsers"), 0)
}

/// Returns the Chrome binary. An ignored suite that asks for Chrome must not
/// pass without it, so a missing browser is a failure with the fix in the
/// message.
fn require_chrome() -> PathBuf {
    real_chrome().expect(
        "Chrome not found. Install it with `agent-browser install` or set AGENT_BROWSER_EXECUTABLE_PATH.",
    )
}

/// Returns the resolved Chrome binary, validated as a browser that can open a
/// window. A name check alone is not enough: a symlink named `chrome` can point
/// at chrome-headless-shell, whose own `--version` also says Chrome for
/// Testing. Resolving the path catches the symlink, and the suite's page level
/// checks catch a headless-shell copied to a neutral path.
fn require_full_chrome() -> PathBuf {
    let chrome = require_chrome();
    let resolved = fs::canonicalize(&chrome)
        .unwrap_or_else(|error| panic!("resolve the Chrome path {}: {error}", chrome.display()));
    let path = resolved.to_string_lossy().to_lowercase();
    assert!(
        !path.contains("headless-shell") && !path.contains("headless_shell"),
        "the headed handoff tests need a full Chrome or Chromium, and chrome-headless-shell cannot open a window: {}",
        resolved.display()
    );

    let output = Command::new(&resolved)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| panic!("run {} --version: {error}", resolved.display()));
    let version = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .trim()
    .to_string();
    assert!(
        output.status.success(),
        "{} --version failed: {version}",
        resolved.display()
    );
    let lowered = version.to_lowercase();
    assert!(
        !lowered.contains("headless"),
        "the headed handoff tests need a browser that can open a window, not a headless build: {version}"
    );
    assert!(
        lowered.contains("chrome") || lowered.contains("chromium"),
        "{} is not a Chrome or Chromium build: {version}",
        resolved.display()
    );
    resolved
}

/// Headed Chrome needs a display. On Linux the isolated environment has no
/// `DISPLAY`, so the product starts a private Xvfb, which must be installed.
/// macOS has no Xvfb in the product, so headed Chrome uses the graphical
/// session the suite runs in and there is nothing to install.
fn require_headed_display() {
    #[cfg(target_os = "linux")]
    {
        let installed = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).any(|dir| dir.join("Xvfb").is_file()))
            .unwrap_or(false);
        assert!(
            installed,
            "the headed handoff tests need Xvfb for the browser's display: apt-get install -y xvfb"
        );
    }
}

fn find_chrome_under(dir: &Path, depth: usize) -> Option<PathBuf> {
    if depth > 4 {
        return None;
    }
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() {
            if let Some(found) = find_chrome_under(&path, depth + 1) {
                return Some(found);
            }
        } else if (name == "chrome" || name == "Google Chrome for Testing") && path.is_file() {
            return Some(path);
        }
    }
    None
}

/// Reports a command that outlived its deadline. The child was started in its
/// own process group, so the whole tree is killed, and output collection is
/// bounded: a helper holding the pipes can delay the report but not hang it.
fn panic_after_kill(mut child: Child, args: &[&str], deadline: Duration) -> ! {
    let pgid = child.id() as i32;
    let _ = child.kill();
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(output)) => panic!(
            "`agent-browser {}` did not finish within {deadline:?}: {}",
            args.join(" "),
            describe(&output)
        ),
        _ => panic!(
            "`agent-browser {}` did not finish within {deadline:?}; killed the process group \
             and stopped collecting output",
            args.join(" ")
        ),
    }
}

#[test]
#[ignore = "requires Chrome"]
fn headed_session_keeps_its_browser_for_unflagged_commands() {
    require_headed_display();
    let chrome = require_full_chrome();
    let sandbox = Sandbox::new("headed-handoff", &chrome);

    sandbox.json(&["open", PAGE_ONE, "--headed", "--json"]);
    let opened = browser(&sandbox);
    assert!(
        opened.headed(),
        "--headed launched a browser with a headless flag: {}",
        preview(&opened.args)
    );
    assert_headed_window(&sandbox);
    let daemon = sandbox.daemon_pid();

    follow_up_unflagged(&sandbox, &opened);

    assert_eq!(
        sandbox.daemon_pid(),
        daemon,
        "a follow-up command restarted the daemon"
    );
    assert_headed_window(&sandbox);
    sandbox.close();
}

#[test]
#[ignore = "requires Chrome"]
fn profile_session_keeps_its_browser_for_unflagged_commands() {
    let chrome = require_full_chrome();
    let sandbox = Sandbox::new("profile-handoff", &chrome);
    let profile = sandbox.dir("profile");
    let profile_arg = profile.to_string_lossy().into_owned();

    sandbox.json(&["open", PAGE_ONE, "--profile", &profile_arg, "--json"]);
    let opened = browser(&sandbox);
    assert_eq!(
        opened.user_data_dir(),
        Some(profile_arg.as_str()),
        "--profile did not become the browser's profile directory: {}",
        preview(&opened.args)
    );

    follow_up_unflagged(&sandbox, &opened);
    sandbox.close();
}

#[test]
#[ignore = "requires Chrome"]
fn headed_profile_session_keeps_its_browser_for_unflagged_commands() {
    require_headed_display();
    let chrome = require_full_chrome();
    let sandbox = Sandbox::new("headed-profile-handoff", &chrome);
    let profile = sandbox.dir("profile");
    let profile_arg = profile.to_string_lossy().into_owned();

    sandbox.json(&[
        "open",
        PAGE_ONE,
        "--headed",
        "--profile",
        &profile_arg,
        "--json",
    ]);
    let opened = browser(&sandbox);
    assert!(
        opened.headed(),
        "--headed launched a browser with a headless flag: {}",
        preview(&opened.args)
    );
    assert_eq!(
        opened.user_data_dir(),
        Some(profile_arg.as_str()),
        "--profile did not become the browser's profile directory: {}",
        preview(&opened.args)
    );
    assert_headed_window(&sandbox);

    follow_up_unflagged(&sandbox, &opened);
    sandbox.close();
}

/// The control: a session opened without the flags is headless, so the headed
/// assertions above can actually tell the two launches apart on this machine
/// instead of passing vacuously.
#[test]
#[ignore = "requires Chrome"]
fn a_session_opened_without_flags_launches_headless() {
    let chrome = require_full_chrome();
    let sandbox = Sandbox::new("headless-control", &chrome);

    sandbox.json(&["open", PAGE_ONE, "--json"]);
    let opened = browser(&sandbox);
    assert!(
        !opened.headed(),
        "a session without --headed launched a browser with no headless flag: {}",
        preview(&opened.args)
    );
    let user_agent = sandbox.eval("navigator.userAgent");
    assert!(
        user_agent.contains("HeadlessChrome"),
        "a session without --headed did not report a headless browser: {user_agent}"
    );
    sandbox.close();
}
