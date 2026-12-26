//! A command that outlives the client's socket read timeout must not keep the
//! session (#1713).
//!
//! The daemon gives every command a deadline one second under the read timeout
//! the CLI waits with, so a command that is still running when the client would
//! give up is dropped and answered with `command_timeout`, and the next command
//! runs. Before that, the client timed out with EAGAIN, the daemon kept the
//! state lock behind a page that never answered, and the next command queued
//! behind it, which is how a wedged tab turned into a wedged session.
//!
//! A cut still owes the session the recovery it interrupted, so the run is
//! checked all the way through: the cut command reports the deadline, the
//! first command sent after it gets the recovery's `page_wedged` report, the
//! one after that runs, the same read works again once the browser answers,
//! and the session closes.
//!
//! The browser here is Obscura, stopped with SIGSTOP so it answers nothing:
//! a real CDP endpoint that goes silent mid-session, without a wedged Chrome
//! renderer or a request for wall-clock time.
//!
//!   OBSCURA_BIN=/absolute/path/to/obscura cargo test --test command_deadline \
//!       -- --ignored --test-threads=1
//!
//! The test name starts with `e2e` so CI's native E2E job, which runs the
//! ignored tests matching `test(e2e)` with `OBSCURA_BIN` set, runs it too.

#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::{Builder, TempDir};

const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");
const SESSION: &str = "deadline";

/// The CLI's socket read timeout for a command that carries no operation
/// timeout and starts no browser (`connection::read_timeout_for`). Every reply
/// below must arrive within it, close included, or a real client would already
/// have given up.
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// The daemon's deadline for such a command: one second under the client's.
const DAEMON_DEADLINE: Duration = Duration::from_secs(29);
const READY: Duration = Duration::from_secs(15);
/// A page the read returns content for.
const PAGE: &str = "data:text/html,<h1>hi</h1>";

/// A CDP browser the test can silence mid-session.
struct Browser {
    child: Child,
    port: u16,
}

impl Browser {
    fn start() -> Self {
        let bin = std::env::var("OBSCURA_BIN")
            .ok()
            .filter(|path| !path.trim().is_empty())
            .expect("OBSCURA_BIN must point at the obscura binary for this test");
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = Command::new(bin)
            .args(["serve", "-p", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to start obscura");
        let browser = Self { child, port };
        wait_until(READY, "obscura to answer /json/version", || {
            http_get(&format!("http://127.0.0.1:{}/json/version", browser.port))
                .is_some_and(|body| body.contains("webSocketDebuggerUrl"))
        });
        browser
    }

    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Stops the browser's event loop: its sockets accept the bytes and never
    /// answer, like a renderer that stopped responding.
    fn silence(&self) {
        signal(self.child.id(), libc::SIGSTOP);
    }

    fn revive(&self) {
        signal(self.child.id(), libc::SIGCONT);
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // A child that already exited must not panic on the way out.
        let _ = unsafe { libc::kill(self.child.id() as i32, libc::SIGCONT) };
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn signal(pid: u32, signal: i32) {
    let result = unsafe { libc::kill(pid as i32, signal) };
    assert_eq!(result, 0, "failed to send signal {signal} to {pid}");
}

/// A plain HTTP GET, for the readiness probe only.
fn http_get(url: &str) -> Option<String> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, "/".to_string()),
    };
    let mut stream = TcpStream::connect(authority).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut body = Vec::new();
    stream.read_to_end(&mut body).ok()?;
    String::from_utf8(body).ok()
}

struct Daemon {
    child: Child,
    dir: TempDir,
}

impl Daemon {
    fn start() -> Self {
        // Keep the path short: Unix socket paths are limited to ~104 bytes.
        let dir = Builder::new().prefix("ab-dl").tempdir_in("/tmp").unwrap();
        let child = Command::new(BIN)
            .env("AGENT_BROWSER_DAEMON", "1")
            .env("AGENT_BROWSER_SESSION", SESSION)
            .env("AGENT_BROWSER_SOCKET_DIR", dir.path())
            .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", "0")
            .env("AGENT_BROWSER_NO_VERSION_CHECK", "1")
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_CACHE_HOME", dir.path().join("cache"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env_remove("AGENT_BROWSER_CDP")
            .env_remove("AGENT_BROWSER_AUTO_CONNECT")
            .env_remove("AGENT_BROWSER_PROVIDER")
            .env_remove("AGENT_BROWSER_NAMESPACE")
            .env_remove("XDG_RUNTIME_DIR")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self { child, dir };
        wait_until(READY, "the daemon socket", || {
            daemon.path("sock").exists() && daemon.path("pid").exists()
        });
        daemon
    }

    fn path(&self, ext: &str) -> PathBuf {
        self.dir.path().join(format!("{SESSION}.{ext}"))
    }

    fn wait_for_exit(&self) {
        let start = Instant::now();
        loop {
            let pid = std::fs::read_to_string(self.path("pid"))
                .ok()
                .and_then(|pid| pid.trim().parse::<i32>().ok());
            // The daemon removes its files before it exits, so a missing pid
            // file is the exit signal here.
            if pid.is_none() {
                return;
            }
            assert!(
                start.elapsed() < READY,
                "the daemon did not exit after close"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_until(limit: Duration, what: &str, cond: impl Fn() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(
            start.elapsed() < limit,
            "timed out after {limit:?} waiting for {what}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// One daemon connection: writes one request, reads one reply line.
struct Client {
    reader: BufReader<UnixStream>,
}

impl Client {
    fn open(daemon: &Daemon) -> Self {
        let stream = UnixStream::connect(daemon.path("sock")).unwrap();
        Self {
            reader: BufReader::new(stream),
        }
    }

    fn send(&mut self, cmd: Value) {
        let mut line = serde_json::to_string(&cmd).unwrap();
        line.push('\n');
        self.reader
            .get_mut()
            .write_all(line.as_bytes())
            .expect("failed to send the command");
    }

    /// Reads the reply, failing with the client's own read timeout as the
    /// reason when none arrives in time.
    fn reply(&mut self, limit: Duration) -> Value {
        self.try_reply(limit).unwrap_or_else(|| {
            panic!(
                "no reply within {limit:?}; a client waiting {CLIENT_READ_TIMEOUT:?} \
                 would have given up and the daemon would still hold the session"
            )
        })
    }

    /// The reply, or `None` when the daemon answers nothing within `limit`.
    fn try_reply(&mut self, limit: Duration) -> Option<Value> {
        self.reader.get_ref().set_read_timeout(Some(limit)).ok()?;
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => panic!("the daemon closed the connection with no reply"),
            Ok(_) => Some(
                serde_json::from_str(&line)
                    .unwrap_or_else(|e| panic!("reply is not JSON ({e}): {line:?}")),
            ),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                None
            }
            Err(e) => panic!("failed to read the reply: {e}"),
        }
    }
}

#[test]
#[ignore = "needs OBSCURA_BIN: starts a real browser and silences it"]
fn e2e_command_that_outlives_the_client_read_timeout_frees_the_session() {
    let browser = Browser::start();
    let daemon = Daemon::start();

    let mut attach = Client::open(&daemon);
    attach.send(json!({ "id": "attach", "action": "launch", "cdpUrl": browser.endpoint() }));
    let attached = attach.reply(READY);
    assert_eq!(attached["success"], true, "attach must succeed: {attached}");

    let mut page = Client::open(&daemon);
    page.send(json!({ "id": "page", "action": "navigate", "url": PAGE }));
    let navigated = page.reply(READY);
    assert_eq!(
        navigated["success"], true,
        "navigate must succeed: {navigated}"
    );

    // The same read works before the browser stops answering.
    let mut warm = Client::open(&daemon);
    warm.send(json!({ "id": "warm", "action": "read" }));
    let before = warm.reply(READY);
    assert_eq!(
        before["success"], true,
        "read must work before it hangs: {before}"
    );

    // The page stops answering. Every CDP call on this session now waits for
    // its own timeout, which is what the command deadline has to contain.
    browser.silence();

    let mut stuck = Client::open(&daemon);
    let started = Instant::now();
    stuck.send(json!({ "id": "stuck", "action": "read" }));

    // The CLI gives up at this budget; the daemon answers one second under it.
    let reply = stuck.reply(CLIENT_READ_TIMEOUT);
    let waited = started.elapsed();
    assert_eq!(
        reply["code"], "command_timeout",
        "the stuck command must report the deadline, not a browser error: {reply}"
    );
    assert_eq!(reply["success"], false, "a cut command fails: {reply}");
    assert_eq!(
        reply["id"], "stuck",
        "the reply answers the stuck command: {reply}"
    );
    assert!(
        waited >= DAEMON_DEADLINE && waited < CLIENT_READ_TIMEOUT,
        "the stuck command must be cut at the daemon's deadline, inside the client's read timeout: answered after {waited:?}"
    );

    // The session is free. The recovery the cut interrupted ran on its own
    // and found the page still silent; the first command after the cut gets
    // that report even though it carries a new id, instead of a warning on
    // some later reply.
    let mut after = Client::open(&daemon);
    after.send(json!({ "id": "after", "action": "session_info" }));
    let wedged = after.reply(CLIENT_READ_TIMEOUT);
    assert_eq!(
        wedged["code"], "page_wedged",
        "the first command after the cut must get the wedge report: {wedged}"
    );
    assert_eq!(wedged["id"], "after", "{wedged}");

    // Only that command: the next one runs, and so does the same read once the
    // browser answers again.
    let mut next = Client::open(&daemon);
    next.send(json!({ "id": "next", "action": "session_info" }));
    let info = next.reply(CLIENT_READ_TIMEOUT);
    assert_eq!(
        info["success"], true,
        "a command after the wedge report must run: {info}"
    );

    browser.revive();
    let mut recovered = Client::open(&daemon);
    recovered.send(json!({ "id": "recovered", "action": "read" }));
    let read = recovered.reply(READY);
    assert_eq!(
        read["success"], true,
        "the session still reads once the browser answers again: {read}"
    );

    // And the session closes.
    let mut closing = Client::open(&daemon);
    closing.send(json!({ "id": "close", "action": "close" }));
    let closed = closing.reply(CLIENT_READ_TIMEOUT);
    assert_eq!(closed["success"], true, "close must succeed: {closed}");
    assert_eq!(
        closed["data"]["closed"], true,
        "close reports the session closed: {closed}"
    );
    daemon.wait_for_exit();
}
