// This fixture redirects Linux Chrome discovery into a temporary HOME.
// Other platforms require isolated discovery paths before enabling this test.
#![cfg(target_os = "linux")]

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;

const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");
const SESSION: &str = "auto-connect-lifecycle";
const RECOVERY_TAG: &str = "AUTO_CONNECT_RECOVERY_TRIGGER_7F3A";

const ISOLATION: &[&str] = &["-Urn", "--pid", "--fork", "--mount-proc"];

// Called after fork. Open the child's own proc files only after unshare,
// and submit each mapping in a single write as required by the kernel.
fn write_mapping(path: &std::ffi::CStr, value: &[u8]) -> std::io::Result<()> {
    use std::os::fd::FromRawFd;

    // SAFETY: path is NUL-terminated and the new descriptor has one owner.
    let mut file = unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd == -1 {
            return Err(std::io::Error::last_os_error());
        }
        fs::File::from_raw_fd(fd)
    };
    if file.write(value)? != value.len() {
        return Err(std::io::Error::from_raw_os_error(libc::EIO));
    }
    Ok(())
}

fn setup_namespaces(uid_map: &[u8], gid_map: &[u8]) -> std::io::Result<()> {
    let flags = libc::CLONE_NEWUSER | libc::CLONE_NEWNET | libc::CLONE_NEWPID | libc::CLONE_NEWNS;
    // SAFETY: this runs only in the single-threaded probe child.
    if unsafe { libc::unshare(flags) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    write_mapping(c"/proc/self/uid_map", uid_map)?;
    // Like unshare -r, continue to gid_map on kernels without setgroups.
    if let Err(error) = write_mapping(c"/proc/self/setgroups", b"deny") {
        if error.raw_os_error() != Some(libc::ENOENT) {
            return Err(error);
        }
    }
    write_mapping(c"/proc/self/gid_map", gid_map)
}

// Some runners permit unshare(2) but deny the root mapping that -r needs.
// A private close-on-exec pipe distinguishes a refusal in the setup hook
// from a failure to spawn or execute the helper, even for the same errno.
fn namespace_probe() -> (std::process::Command, std::io::PipeReader) {
    use std::os::unix::process::CommandExt;

    let (reader, mut refused) = std::io::pipe().expect("create namespace probe pipe");
    let mut probe = std::process::Command::new("/bin/true");
    // SAFETY: get the caller's effective IDs before entering the namespace.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let uid_map = format!("0 {uid} 1");
    let gid_map = format!("0 {gid} 1");
    // SAFETY: only the child changes namespaces. Prepare the strings before
    // fork so the hook needs no locks or allocation before exec.
    unsafe {
        probe.pre_exec(move || {
            let result = setup_namespaces(uid_map.as_bytes(), gid_map.as_bytes());
            if let Err(error) = &result {
                if matches!(error.raw_os_error(), Some(libc::EPERM | libc::ENOSYS)) {
                    refused.write_all(&[1])?;
                }
            }
            result
        });
    }
    (probe, reader)
}

fn namespaces_available() -> bool {
    run_probe(namespace_probe()).expect("namespace probe failed")
}

fn run_probe(
    (mut command, refused): (std::process::Command, std::io::PipeReader),
) -> std::io::Result<bool> {
    let result = command.status();
    drop(command); // Close the parent's copy of the writer before reading.
    probe_result(result, refused)
}

fn probe_result(
    result: std::io::Result<std::process::ExitStatus>,
    mut refused: impl std::io::Read,
) -> std::io::Result<bool> {
    if result.is_err() && refused.read(&mut [0])? == 1 {
        return Ok(false);
    }
    let status = result?;
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "namespace helper failed: {status}"
        )));
    }
    Ok(true)
}

#[test]
fn failure_to_execute_the_probe_is_not_a_namespace_refusal() {
    for errno in [libc::EPERM, libc::ENOSYS] {
        let error = std::io::Error::from_raw_os_error(errno);
        assert_eq!(
            probe_result(Err(error), std::io::empty())
                .unwrap_err()
                .raw_os_error(),
            Some(errno)
        );
    }
}

#[test]
fn helper_exit_cannot_signal_unavailable_namespaces() {
    use std::os::unix::process::ExitStatusExt;
    let status = std::process::ExitStatus::from_raw(77 << 8);
    assert!(probe_result(Ok(status), std::io::empty()).is_err());
}

#[test]
fn namespace_probe_maps_the_caller_to_root_like_unshare_r() {
    use std::os::unix::process::CommandExt;

    let (mut probe, refused) = namespace_probe();
    // SAFETY: this second hook only calls async-signal-safe functions.
    unsafe {
        probe.pre_exec(|| {
            if libc::geteuid() != 0 || libc::getegid() != 0 {
                return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
            }
            Ok(())
        });
    }
    if !run_probe((probe, refused)).expect("probe did not map uid and gid to root") {
        eprintln!("skipped: unprivileged user and network namespaces unavailable");
    }
}

// A private PID namespace reaps detached daemons when the test exits.
fn run_isolated(program: &std::ffi::OsStr, args: &[&str]) -> Result<(), std::process::Output> {
    let output = std::process::Command::new("unshare")
        .args(ISOLATION)
        .args(["sh", "-c", "ip link set lo up && exec \"$@\"", "sh"])
        .arg(program)
        .args(args)
        .env(
            "AGENT_BROWSER_TEST_PARENT_NET",
            fs::read_link("/proc/self/ns/net").unwrap(),
        )
        .output()
        .expect("lifecycle tests require unshare and ip for browser isolation");
    if output.status.success() {
        Ok(())
    } else {
        Err(output)
    }
}

// Auto-connect also probes common ports. Never run against the host network.
fn run_in_private_network(test_name: &str) -> bool {
    if let (1, Some(parent_namespace)) = (
        std::process::id(),
        std::env::var_os("AGENT_BROWSER_TEST_PARENT_NET"),
    ) {
        let namespace = fs::read_link("/proc/self/ns/net").unwrap();
        assert_ne!(namespace.as_os_str(), parent_namespace);
        return false;
    }
    if !namespaces_available() {
        eprintln!("skipped {test_name}: unprivileged user and network namespaces unavailable");
        return true;
    }
    if let Err(output) = run_isolated(
        std::env::current_exe().unwrap().as_os_str(),
        &["--exact", test_name, "--nocapture"],
    ) {
        panic!(
            "isolated lifecycle test {test_name} failed ({})\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    true
}

#[test]
fn isolated_child_failure_is_not_mistaken_for_unavailable_namespaces() {
    if !namespaces_available() {
        eprintln!("skipped: unprivileged user and network namespaces unavailable");
        return;
    }
    let output = run_isolated(
        "sh".as_ref(),
        &[
            "-c",
            "printf child-started; echo 'Operation not permitted' >&2; exit 42",
        ],
    )
    .unwrap_err();
    assert_eq!(output.stdout, b"child-started", "the fixture did not run");
    assert_eq!(output.status.code(), Some(42));
}

#[derive(Clone)]
struct FakeTarget {
    id: String,
    url: String,
}

#[derive(Clone, Copy)]
enum SecondConnectionBehavior {
    StallTargetSetup,
    DelayTargetSetup(Duration),
}

struct RecoveryPlan {
    tagged_expression: String,
    second_connection: SecondConnectionBehavior,
    disconnected: AtomicBool,
}

struct FakeCdpServer {
    port: u16,
    stall_handshake: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    recovery: Option<Arc<RecoveryPlan>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FakeCdpServer {
    fn start() -> Self {
        Self::start_with_recovery(None)
    }

    /// Every connection is accepted but never answered, so the WebSocket
    /// upgrade does not complete, like Chrome holding the handshake while its
    /// remote-debugging approval prompt is open.
    fn start_stalled_handshake() -> Self {
        let server = Self::start_with_recovery(None);
        server.stall_handshake.store(true, Ordering::SeqCst);
        server
    }

    fn start_recovery(tagged_expression: &str, behavior: SecondConnectionBehavior) -> Self {
        Self::start_with_recovery(Some(RecoveryPlan {
            tagged_expression: tagged_expression.to_string(),
            second_connection: behavior,
            disconnected: AtomicBool::new(false),
        }))
    }

    fn start_with_recovery(recovery: Option<RecoveryPlan>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stall_handshake = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(AtomicUsize::new(0));
        let recovery = recovery.map(Arc::new);
        let targets = Arc::new(Mutex::new(vec![FakeTarget {
            id: "page-1".to_string(),
            url: "about:blank".to_string(),
        }]));
        let server_stop = Arc::clone(&stop);
        let server_connections = Arc::clone(&connections);
        let server_targets = Arc::clone(&targets);
        let server_recovery = recovery.clone();
        let server_stall = Arc::clone(&stall_handshake);
        let thread = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();

                while !server_stop.load(Ordering::Relaxed) {
                    let accepted =
                        tokio::time::timeout(Duration::from_millis(100), listener.accept()).await;
                    let Ok(Ok((stream, _))) = accepted else {
                        continue;
                    };
                    let targets = Arc::clone(&server_targets);
                    let connections = Arc::clone(&server_connections);
                    let recovery = server_recovery.clone();
                    if server_stall.load(Ordering::SeqCst) {
                        // Keep the socket open without answering the upgrade
                        // until the server stops.
                        tokio::spawn(async move {
                            let _stream = stream;
                            std::future::pending::<()>().await;
                        });
                        continue;
                    }
                    tokio::spawn(async move {
                        serve_connection(stream, targets, connections, recovery).await;
                    });
                }
            });
        });

        Self {
            port,
            stall_handshake,
            stop,
            connections,
            recovery,
            thread: Some(thread),
        }
    }

    fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn wait_for_disconnect(&self) {
        let Some(recovery) = self.recovery.as_ref() else {
            return;
        };
        for _ in 0..100 {
            if recovery.disconnected.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(20));
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("fixture did not abort the tagged CDP WebSocket");
    }
}

impl Drop for FakeCdpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

async fn serve_connection(
    stream: tokio::net::TcpStream,
    targets: Arc<Mutex<Vec<FakeTarget>>>,
    connections: Arc<AtomicUsize>,
    recovery: Option<Arc<RecoveryPlan>>,
) {
    let mut ws = match tokio_tungstenite::accept_async(stream).await {
        Ok(ws) => ws,
        Err(_error) => {
            // The private network namespace keeps common-port discovery
            // probes isolated from any browser outside this fixture.
            return;
        }
    };
    let connection_number = connections.fetch_add(1, Ordering::SeqCst) + 1;

    while let Some(Ok(message)) = ws.next().await {
        match message {
            Message::Text(text) => {
                let request: Value =
                    serde_json::from_str(text.as_ref()).expect("invalid CDP request");
                let id = request.get("id").expect("missing CDP request id");
                let method = request["method"].as_str().expect("missing CDP method");
                if connection_number == 2 && method == "Target.setDiscoverTargets" {
                    if let Some(recovery) = recovery.as_ref() {
                        match recovery.second_connection {
                            SecondConnectionBehavior::StallTargetSetup => {
                                std::future::pending::<()>().await;
                            }
                            SecondConnectionBehavior::DelayTargetSetup(delay) => {
                                tokio::time::sleep(delay).await;
                            }
                        }
                    }
                }
                let is_tagged_evaluation = method == "Runtime.evaluate"
                    && request
                        .get("params")
                        .and_then(|params| params.get("expression"))
                        .and_then(Value::as_str)
                        == recovery
                            .as_ref()
                            .map(|plan| plan.tagged_expression.as_str());
                let abort_after_response = connection_number == 1 && is_tagged_evaluation;
                let result = fake_cdp_result(method, &request, &targets);
                let response = json!({"id": id, "result": result});
                if ws.send(Message::Text(response.to_string())).await.is_err() {
                    break;
                }
                if abort_after_response {
                    // The tagged evaluation response is complete. Abort the
                    // accepted WebSocket itself so the daemon's next command
                    // observes a dead connection.
                    let _ = ws.close(None).await;
                    if let Some(recovery) = recovery.as_ref() {
                        recovery.disconnected.store(true, Ordering::SeqCst);
                    }
                    return;
                }
            }
            Message::Ping(payload) => {
                if ws.send(Message::Pong(payload)).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

fn fake_cdp_result(method: &str, request: &Value, targets: &Arc<Mutex<Vec<FakeTarget>>>) -> Value {
    match method {
        "Target.getTargets" => {
            let targets = targets.lock().unwrap();
            json!({
                "targetInfos": targets.iter().map(|target| json!({
                    "targetId": target.id,
                    "type": "page",
                    "title": "",
                    "url": target.url,
                    "attached": false,
                })).collect::<Vec<_>>()
            })
        }
        "Target.createTarget" => {
            let mut targets = targets.lock().unwrap();
            let id = format!("page-{}", targets.len() + 1);
            targets.push(FakeTarget {
                id: id.clone(),
                url: "about:blank".to_string(),
            });
            json!({"targetId": id})
        }
        "Target.attachToTarget" => {
            let target_id = request
                .get("params")
                .and_then(|params| params.get("targetId"))
                .and_then(Value::as_str)
                .unwrap_or("page-1");
            json!({"sessionId": format!("session-{}", target_id)})
        }
        "Runtime.evaluate" => json!({
            "result": {
                "type": "number",
                "value": 1,
            }
        }),
        _ => json!({}),
    }
}

struct Harness {
    server: Option<FakeCdpServer>,
    home: TempDir,
    socket_dir: TempDir,
}

impl Harness {
    fn new() -> Self {
        Self::with_server(FakeCdpServer::start())
    }

    fn new_recovery(tagged_expression: &str, behavior: SecondConnectionBehavior) -> Self {
        Self::with_server(FakeCdpServer::start_recovery(tagged_expression, behavior))
    }

    fn with_server(server: FakeCdpServer) -> Self {
        let home = TempDir::new().unwrap();
        let chrome_dir = home.path().join(".config/chromium");
        fs::create_dir_all(&chrome_dir).unwrap();
        fs::write(
            chrome_dir.join("DevToolsActivePort"),
            format!("{}\n/devtools/browser/test-browser\n", server.port),
        )
        .unwrap();

        Self {
            server: Some(server),
            home,
            socket_dir: TempDir::new().unwrap(),
        }
    }

    /// A command with only the environment this fixture sets. Clearing the
    /// inherited environment keeps caller settings such as
    /// AGENT_BROWSER_DEBUG or AGENT_BROWSER_ALLOWED_DOMAINS, a config file, or
    /// a proxy from changing the daemon or the browser connection.
    fn command(&self, timeout: Option<&str>) -> std::process::Command {
        let mut command = std::process::Command::new(BIN);
        command
            .env_clear()
            .current_dir(self.home.path())
            .env("HOME", self.home.path())
            .env("AGENT_BROWSER_SOCKET_DIR", self.socket_dir.path())
            .env("NO_COLOR", "1");
        if let Some(timeout) = timeout {
            command.env("AGENT_BROWSER_AUTO_CONNECT_TIMEOUT", timeout);
        }
        command
    }

    fn run_command(
        &self,
        timeout: Option<&str>,
        args: &[&str],
        stdin_body: Option<&str>,
    ) -> std::process::Output {
        let mut command = self.command(timeout);
        command
            .args(["--session", SESSION])
            .args(args)
            .arg("--json");
        if let Some(stdin_body) = stdin_body {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("failed to run agent-browser");
            child
                .stdin
                .take()
                .expect("agent-browser stdin was not piped")
                .write_all(stdin_body.as_bytes())
                .expect("failed to write agent-browser stdin");
            return child
                .wait_with_output()
                .expect("failed to wait for agent-browser");
        }
        command.output().expect("failed to run agent-browser")
    }

    fn response(output: &std::process::Output) -> Value {
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "stdout was not JSON: {}\n{}",
                error,
                String::from_utf8_lossy(&output.stdout)
            )
        })
    }

    fn run(&self, timeout: Option<&str>, args: &[&str]) -> Value {
        let output = self.run_command(timeout, args, None);
        assert!(
            output.status.success(),
            "command failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Self::response(&output)
    }

    fn run_failure(&self, timeout: Option<&str>, args: &[&str]) -> Value {
        let output = self.run_command(timeout, args, None);
        assert!(
            !output.status.success(),
            "command unexpectedly succeeded\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Self::response(&output)
    }

    fn run_batch(&self, timeout: Option<&str>, input: &str) -> Value {
        let output = self.run_command(timeout, &["batch"], Some(input));
        assert!(
            output.status.success(),
            "batch command failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Self::response(&output)
    }

    fn pid(&self) -> u32 {
        fs::read_to_string(self.socket_dir.path().join(format!("{}.pid", SESSION)))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    fn daemon_env(&self, key: &str) -> Option<String> {
        let pid = self.pid();
        fs::read(format!("/proc/{pid}/environ"))
            .ok()?
            .split(|byte| *byte == 0)
            .find_map(|entry| {
                let entry = std::str::from_utf8(entry).ok()?;
                entry
                    .strip_prefix(&format!("{key}="))
                    .map(ToString::to_string)
            })
    }

    fn binding(&self) -> Value {
        serde_json::from_str(
            &fs::read_to_string(self.socket_dir.path().join(format!("{}.target", SESSION)))
                .unwrap(),
        )
        .unwrap()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self
            .command(None)
            .args(["--session", SESSION, "close", "--json"])
            .output();
        self.server.take();
    }
}

#[test]
fn auto_connect_reuses_daemon_and_cdp_connection_across_timeout_changes() {
    if run_in_private_network(
        "auto_connect_reuses_daemon_and_cdp_connection_across_timeout_changes",
    ) {
        return;
    }
    let harness = Harness::new();

    harness.run(Some("60000"), &["--auto-connect", "--pin-tab", "tab", "t1"]);
    let first_pid = harness.pid();
    assert_eq!(harness.binding()["pinned"], true);
    assert_eq!(harness.server.as_ref().unwrap().connection_count(), 1);

    harness.run(Some("60000"), &["--auto-connect", "eval", "document.title"]);
    assert_eq!(
        harness.pid(),
        first_pid,
        "stable options should reuse the daemon"
    );
    assert_eq!(harness.server.as_ref().unwrap().connection_count(), 1);

    harness.run(None, &["--auto-connect", "eval", "document.title"]);
    assert_eq!(
        harness.pid(),
        first_pid,
        "omitting the per-connect timeout should not restart the daemon"
    );
    assert_eq!(harness.server.as_ref().unwrap().connection_count(), 1);

    harness.run(Some("30000"), &["--auto-connect", "eval", "document.title"]);
    assert_eq!(
        harness.pid(),
        first_pid,
        "changing the per-connect timeout should not restart the daemon"
    );
    assert_eq!(harness.server.as_ref().unwrap().connection_count(), 1);
    assert_eq!(
        harness.binding()["pinned"],
        true,
        "pin-tab must remain sticky when omitted"
    );

    // Control: `--debug` is the one daemon-owned option that still restarts
    // the daemon, so this run proves the PID checks above can see a restart.
    harness.run(
        Some("30000"),
        &["--auto-connect", "--debug", "eval", "document.title"],
    );
    assert_ne!(
        harness.pid(),
        first_pid,
        "changing daemon-owned debug output must restart the daemon"
    );
    assert_eq!(harness.server.as_ref().unwrap().connection_count(), 2);
}

#[test]
fn auto_connect_recovery_uses_current_timeout_without_auto_connect_flag() {
    if run_in_private_network(
        "auto_connect_recovery_uses_current_timeout_without_auto_connect_flag",
    ) {
        return;
    }
    let harness = Harness::new_recovery(RECOVERY_TAG, SecondConnectionBehavior::StallTargetSetup);

    harness.run(Some("1200"), &["--auto-connect", "eval", RECOVERY_TAG]);
    harness.server.as_ref().unwrap().wait_for_disconnect();
    let first_pid = harness.pid();
    // The daemon learns auto-connect from the command's settings, not its
    // environment (#2871); the recovery below proves it kept that mode.
    assert_eq!(
        harness.daemon_env("AGENT_BROWSER_AUTO_CONNECT_TIMEOUT"),
        Some("1200".to_string())
    );
    assert_eq!(harness.server.as_ref().unwrap().connection_count(), 1);

    let response = harness.run_failure(Some("180"), &["eval", "1"]);
    assert_eq!(harness.pid(), first_pid, "recovery must keep the daemon");
    assert_eq!(
        harness.server.as_ref().unwrap().connection_count(),
        2,
        "recovery must open a second CDP WebSocket"
    );
    assert!(
        response["error"]
            .as_str()
            .is_some_and(|error| error.contains("timed out after 180ms")),
        "unexpected recovery error: {}",
        response
    );

    // The stalled attempt is discarded. A later command retries implicit
    // recovery and succeeds on the fixture's normal third connection.
    harness.run(Some("500"), &["eval", "1"]);
    assert_eq!(harness.pid(), first_pid);
    assert_eq!(harness.server.as_ref().unwrap().connection_count(), 3);
}

#[test]
fn omitted_timeout_uses_default_for_implicit_recovery() {
    if run_in_private_network("omitted_timeout_uses_default_for_implicit_recovery") {
        return;
    }
    let harness = Harness::new_recovery(
        RECOVERY_TAG,
        SecondConnectionBehavior::DelayTargetSetup(Duration::from_millis(400)),
    );

    harness.run(Some("200"), &["--auto-connect", "eval", RECOVERY_TAG]);
    harness.server.as_ref().unwrap().wait_for_disconnect();
    let started = std::time::Instant::now();
    harness.run(None, &["eval", "1"]);
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "recovery completed before the delayed setup, so the timeout budget was not exercised"
    );
    assert_eq!(harness.server.as_ref().unwrap().connection_count(), 2);
}

#[test]
fn omitted_timeout_is_propagated_through_batch_recovery() {
    if run_in_private_network("omitted_timeout_is_propagated_through_batch_recovery") {
        return;
    }
    let harness = Harness::new_recovery(
        RECOVERY_TAG,
        SecondConnectionBehavior::DelayTargetSetup(Duration::from_millis(400)),
    );

    harness.run(Some("200"), &["--auto-connect", "eval", RECOVERY_TAG]);
    harness.server.as_ref().unwrap().wait_for_disconnect();
    let result = harness.run_batch(None, r#"[["eval", "1"]]"#);
    assert_eq!(result[0]["success"], true);
    assert_eq!(harness.server.as_ref().unwrap().connection_count(), 2);
}

#[test]
fn auto_connect_approval_timeout_reaches_the_cli_with_guidance() {
    if run_in_private_network("auto_connect_approval_timeout_reaches_the_cli_with_guidance") {
        return;
    }
    let harness = Harness::with_server(FakeCdpServer::start_stalled_handshake());
    let endpoint = format!("127.0.0.1:{}", harness.server.as_ref().unwrap().port);

    let response = harness.run_failure(Some("300"), &["--auto-connect", "eval", "1"]);
    assert!(
        response["error"].as_str().is_some_and(|error| {
            error.contains("remote-debugging approval")
                && error.contains(&endpoint)
                && error.contains("Approve the prompt in Chrome and retry")
        }),
        "the CLI response must keep the approval guidance: {}",
        response
    );
}
