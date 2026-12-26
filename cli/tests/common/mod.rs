//! Shared helpers for CLI integration suites that launch a real browser.
//!
//! Every suite gets its own temporary HOME, TMPDIR, and daemon socket
//! directory, so tests never read or write a user profile, and leftovers from
//! one test cannot change another one's result.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// The CLI under test, built by Cargo for this integration target.
pub const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");

/// The product's cold start budget: profile preparation, the launch attempts,
/// and the first CDP commands all fit inside this window.
pub const COLD_START_BUDGET: Duration = Duration::from_secs(30);

/// A failed launch that Chrome itself aborts must report well before the cold
/// start budget, so a conflict never looks like a stalled start.
pub const FAIL_FAST_BUDGET: Duration = Duration::from_secs(10);

/// How long a suite waits for a process it told to close to actually exit.
pub const PROCESS_EXIT_BUDGET: Duration = Duration::from_secs(10);

const PROCESS_POLL: Duration = Duration::from_millis(25);

/// An isolated CLI home: fresh HOME, TMPDIR, XDG directories, and socket
/// directory, with one session name so cleanup always targets this suite.
pub struct Sandbox {
    root: TempDir,
    session: String,
}

impl Sandbox {
    pub fn new(session: &str) -> Self {
        // Keep the socket path short: Unix socket paths are limited to about
        // 104 bytes, and the daemon appends the session name.
        let root = tempfile::Builder::new()
            .prefix("ab-launch-")
            .tempdir_in("/tmp")
            .expect("create the sandbox directory");
        fs::create_dir_all(root.path().join("tmp")).expect("create sandbox TMPDIR");
        fs::create_dir_all(root.path().join("s")).expect("create sandbox socket directory");
        Self {
            root,
            session: session.to_string(),
        }
    }

    pub fn path(&self) -> &Path {
        self.root.path()
    }

    /// Creates (and returns) a directory inside the sandbox.
    pub fn dir(&self, name: &str) -> PathBuf {
        let path = self.root.path().join(name);
        fs::create_dir_all(&path).expect("create sandbox directory");
        path
    }

    /// A CLI command with a clean environment, in this sandbox and session.
    pub fn command(&self) -> Command {
        let mut cmd = self.isolated(Path::new(BIN));
        cmd.arg("--session").arg(&self.session);
        cmd
    }

    /// A browser command with the same isolated environment, so a browser the
    /// test starts itself cannot reach the user's profile, caches, or crash
    /// reports. It runs in its own process group, which lets cleanup signal the
    /// whole browser tree at once.
    pub fn browser_command(&self, chrome: &Path) -> Command {
        self.isolated(chrome)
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
            // Keep the daemon alive until the suite closes it explicitly.
            .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", "0")
            .env("NO_COLOR", "1")
            .current_dir(root)
            .process_group(0);
        cmd
    }

    /// Runs one CLI command and returns its output with the wall clock time it
    /// took, so a suite can assert on startup and failure deadlines.
    pub fn run(&self, args: &[&str]) -> (Output, Duration) {
        self.run_with_deadline(args, Duration::from_secs(90))
    }

    /// Runs one CLI command, failing loudly instead of hanging forever.
    pub fn run_with_deadline(&self, args: &[&str], deadline: Duration) -> (Output, Duration) {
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
                None if start.elapsed() >= deadline => {
                    panic_after_kill(child, args, deadline);
                }
                None => thread::sleep(PROCESS_POLL),
            }
        }
        let output = child.wait_with_output().expect("collect CLI output");
        (output, start.elapsed())
    }

    /// Runs one CLI command and parses its JSON response.
    pub fn json(&self, args: &[&str]) -> serde_json::Value {
        let (output, _) = self.run(args);
        json_output(&output)
    }

    /// Best effort close for teardown: no panic, bounded wait, and no output
    /// collection, so dropping a sandbox can never turn a failed assertion
    /// into an aborting double panic.
    fn quiet_close(&self) {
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
        let deadline = Instant::now() + Duration::from_secs(10);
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

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.quiet_close();
        let pid_file = self
            .root
            .path()
            .join("s")
            .join(format!("{}.pid", self.session));
        if let Some(pid) = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
        {
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            let start = Instant::now();
            while pid_exists(pid) && start.elapsed() < Duration::from_secs(3) {
                thread::sleep(PROCESS_POLL);
            }
            if pid_exists(pid) {
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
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

/// Parses a CLI JSON response, including both streams when the command failed
/// before printing JSON.
pub fn json_output(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("invalid JSON response ({error}): {}", describe(output)))
}

/// Both streams as text, for assertion messages.
pub fn describe(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).trim_end(),
        String::from_utf8_lossy(&output.stderr).trim_end()
    )
}

/// Waits for a condition that a closing browser or daemon must reach.
pub fn wait_for(what: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(
            start.elapsed() < timeout,
            "timed out after {timeout:?} waiting for {what}"
        );
        thread::sleep(PROCESS_POLL);
    }
}

/// Writes an executable helper script.
pub fn write_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("chmod {}: {error}", path.display()));
}

/// Whether the process still exists. Unlike a signal probe, a zombie counts
/// as existing, so a suite that requires reaping does not accept a zombie as
/// gone.
pub fn pid_exists(pid: u32) -> bool {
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
pub fn process_args(pid: u32) -> Option<String> {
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
pub fn processes_with(needle: &str) -> Vec<u32> {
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

/// The stable Chrome binary to launch. `AGENT_BROWSER_EXECUTABLE_PATH` wins,
/// then a system Chrome on PATH, then the cache `agent-browser install` fills.
pub fn real_chrome() -> Option<PathBuf> {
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
pub fn require_chrome() -> PathBuf {
    real_chrome().expect(
        "Chrome not found. Install it with `agent-browser install` or set AGENT_BROWSER_EXECUTABLE_PATH.",
    )
}

/// chrome-headless-shell has no profile singleton, so it cannot stand in for a
/// browser that refuses a profile already held by another Chrome.
pub fn require_full_chrome() -> PathBuf {
    let chrome = require_chrome();
    let name = chrome
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_lowercase();
    assert!(
        !name.contains("headless-shell"),
        "the profile-in-use test needs full Chrome or Chromium, not chrome-headless-shell: {}",
        chrome.display()
    );
    chrome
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
