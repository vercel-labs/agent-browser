use serde_json::Value;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");

struct TestServer {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !server_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut request = [0u8; 2048];
                        let read = stream.read(&mut request).unwrap_or(0);
                        let request = String::from_utf8_lossy(&request[..read]);
                        let path = request.split_whitespace().nth(1).unwrap_or("/");
                        let body = match path {
                            "/shared" => "shared",
                            "/mine" => "mine",
                            _ => "not found",
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Loopback socket address of the DevTools HTTP endpoint behind a browser WebSocket URL.
fn devtools_loopback_addr(ws_url: &str) -> SocketAddr {
    let authority = ws_url
        .strip_prefix("ws://")
        .or_else(|| ws_url.strip_prefix("wss://"))
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_else(|| panic!("invalid DevTools WebSocket URL: {ws_url}"));
    let addr: SocketAddr = if let Some(port) = authority.strip_prefix("localhost:") {
        let port: u16 = port
            .parse()
            .unwrap_or_else(|_| panic!("invalid DevTools port in {ws_url}"));
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    } else {
        authority
            .parse()
            .unwrap_or_else(|_| panic!("non-numeric DevTools host in {ws_url}"))
    };
    assert!(
        addr.ip().is_loopback(),
        "refusing non-loopback DevTools endpoint: {ws_url}"
    );
    addr
}

/// One bounded HTTP GET against a loopback Chrome DevTools endpoint.
fn devtools_get(addr: SocketAddr, path: &str) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|e| format!("connect {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| format!("set read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| format!("set write timeout: {e}"))?;
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .map_err(|e| format!("write {path}: {e}"))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("read headers {path}: {e}"))?;
        if n == 0 {
            return Err(format!("truncated HTTP headers for {path}"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&buf[..header_end])
        .map_err(|e| format!("non-UTF-8 headers for {path}: {e}"))?;
    let status = head.lines().next().unwrap_or_default();
    if !(status.starts_with("HTTP/1.1 200") || status.starts_with("HTTP/1.0 200")) {
        return Err(format!("non-200 DevTools response for {path}: {status}"));
    }
    let content_length = head.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse::<usize>().ok())
            .flatten()
    });
    if let Some(len) = content_length {
        while buf.len() - header_end < len {
            let n = stream
                .read(&mut chunk)
                .map_err(|e| format!("read body {path}: {e}"))?;
            if n == 0 {
                return Err(format!("truncated HTTP body for {path}"));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8(buf[header_end..header_end + len].to_vec())
            .map_err(|e| format!("non-UTF-8 body for {path}: {e}"))
    } else {
        stream
            .read_to_end(&mut buf)
            .map_err(|e| format!("read body {path}: {e}"))?;
        String::from_utf8(buf[header_end..].to_vec())
            .map_err(|e| format!("non-UTF-8 body for {path}: {e}"))
    }
}

/// Close a tab the way a user does in Chrome. A pinned tab resists
/// cross-session CLI closes, so the recovery path needs the browser side to do
/// it.
fn close_target_via_devtools(ws_url: &str, target_id: &str) {
    let addr = devtools_loopback_addr(ws_url);
    let body = devtools_get(addr, &format!("/json/close/{target_id}"))
        .expect("DevTools /json/close request failed");
    assert!(
        body.contains("Target is closing"),
        "unexpected DevTools close body: {body}"
    );
    // Wait until /json/list confirms the target is gone so the victim's next
    // command cannot race the close and see a stale tab.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_err = String::new();
    while Instant::now() < deadline {
        match devtools_get(addr, "/json/list")
            .and_then(|body| serde_json::from_str::<Vec<Value>>(&body).map_err(|e| e.to_string()))
        {
            Ok(targets) => {
                let present = targets
                    .iter()
                    .any(|t| t.get("id").and_then(Value::as_str) == Some(target_id));
                if !present {
                    return;
                }
            }
            Err(err) => last_err = err,
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("tab {target_id} never left /json/list (last error: {last_err})");
}

struct Sessions {
    socket_dir: TempDir,
    names: Vec<&'static str>,
}

impl Sessions {
    fn new() -> Self {
        Self {
            socket_dir: TempDir::new().unwrap(),
            names: vec!["pin-tab-cli-host", "pin-tab-cli-victim"],
        }
    }

    fn command(&self, session: &str) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.args(["--session", session])
            .env("AGENT_BROWSER_SOCKET_DIR", self.socket_dir.path())
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("AGENT_BROWSER_NAMESPACE")
            .env_remove("AGENT_BROWSER_PIN_TAB")
            .env_remove("AGENT_BROWSER_CDP")
            .env_remove("AGENT_BROWSER_AUTO_CONNECT")
            .env_remove("AGENT_BROWSER_PROVIDER")
            .env("NO_COLOR", "1");
        cmd
    }

    fn run_json(&self, session: &str, args: &[&str]) -> Value {
        let output = self
            .command(session)
            .args(args)
            .arg("--json")
            .output()
            .expect("failed to run agent-browser");
        assert!(
            output.status.success(),
            "command failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout was not JSON: {}\n{}",
                e,
                String::from_utf8_lossy(&output.stdout)
            )
        })
    }

    fn run_json_failure(&self, session: &str, args: &[&str]) -> Value {
        let output = self
            .command(session)
            .args(args)
            .arg("--json")
            .output()
            .expect("failed to run agent-browser");
        assert_eq!(
            output.status.code(),
            Some(1),
            "command unexpectedly succeeded or exited abnormally\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout was not JSON: {}\n{}",
                e,
                String::from_utf8_lossy(&output.stdout)
            )
        })
    }

    fn pid(&self, session: &str) -> String {
        std::fs::read_to_string(self.socket_dir.path().join(format!("{}.pid", session)))
            .unwrap()
            .trim()
            .to_string()
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        for session in &self.names {
            let _ = self.command(session).arg("close").output();
        }
    }
}

#[test]
#[ignore]
fn e2e_cdp_url_ignores_provider_configuration() {
    let sessions = Sessions::new();
    let output = sessions
        .command("pin-tab-cli-victim")
        .env("AGENT_BROWSER_PROVIDER", "metadata-invalid-provider")
        .env("AGENT_BROWSER_PLUGINS", "[]")
        .env_remove("AGENT_BROWSER_CDP")
        .env_remove("AGENT_BROWSER_AUTO_CONNECT")
        .args(["--json", "get", "cdp-url"])
        .output()
        .unwrap();
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();

    assert_eq!(output.status.code(), Some(1), "{response}");
    assert_eq!(response["error"], "Browser not launched");
}

#[test]
#[ignore]
fn e2e_cdp_url_batches_ignore_launch_configuration() {
    for launch_args in [
        vec!["-p", "metadata-invalid-provider"],
        vec!["--headed", "--executable-path", "/not/a/browser"],
    ] {
        for stdin in [false, true] {
            let sessions = Sessions::new();
            let mut command = sessions.command("pin-tab-cli-victim");
            command
                .env_remove("AGENT_BROWSER_PROVIDER")
                .env_remove("AGENT_BROWSER_CDP")
                .env_remove("AGENT_BROWSER_AUTO_CONNECT")
                .env("AGENT_BROWSER_PLUGINS", "[]")
                .args(&launch_args)
                .args(["--json", "batch"]);
            if stdin {
                command.stdin(std::process::Stdio::piped());
            } else {
                command.arg("get cdp-url");
            }
            command.stdout(std::process::Stdio::piped());
            command.stderr(std::process::Stdio::piped());
            let mut child = command.spawn().unwrap();
            if stdin {
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(b"[[\"get\",\"cdp-url\"]]")
                    .unwrap();
            }
            let output = child.wait_with_output().unwrap();
            let response: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(output.status.code(), Some(1), "{response}");
            assert_eq!(response[0]["error"], "Browser not launched", "{response}");
        }
    }
}

#[test]
#[ignore]
fn e2e_cdp_url_mcp_batch_ignores_provider_configuration() {
    let sessions = Sessions::new();
    let output = sessions
        .command("pin-tab-cli-victim")
        .env("AGENT_BROWSER_PROVIDER", "metadata-invalid-provider")
        .env("AGENT_BROWSER_PLUGINS", "[]")
        .env_remove("AGENT_BROWSER_CDP")
        .env_remove("AGENT_BROWSER_AUTO_CONNECT")
        .args([
            "mcp",
            "call",
            "agent_browser_batch",
            r#"{"session":"pin-tab-cli-victim","commands":[["get","cdp-url"]]}"#,
        ])
        .output()
        .unwrap();
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["isError"], true, "{response}");
    assert_eq!(
        response["structuredContent"]["response"][0]["error"], "Browser not launched",
        "{response}"
    );
}

#[test]
#[ignore]
fn e2e_external_cdp_disconnect_retires_daemon_and_keeps_attachment() {
    let sessions = Sessions::new();
    let host = "pin-tab-cli-host";
    let victim = "pin-tab-cli-victim";

    sessions.run_json(host, &["open", "data:text/html,<title>metadata</title>"]);
    let cdp = sessions.run_json(host, &["get", "cdp-url"]);
    let ws_url = cdp["data"]["cdpUrl"].as_str().unwrap();
    sessions.run_json(victim, &["--cdp", ws_url, "get", "url"]);
    let attached = sessions.run_json(victim, &["get", "cdp-url"]);
    assert_eq!(attached["data"]["cdpUrl"], ws_url);
    let file = |ext: &str| sessions.socket_dir.path().join(format!("{victim}.{ext}"));
    let attach = std::fs::read(file("attach")).unwrap();
    let target = std::fs::read(file("target")).unwrap();
    assert!(file("pid").exists());
    #[cfg(unix)]
    assert!(file("sock").exists());

    sessions.run_json(host, &["close"]);
    let start = Instant::now();
    while file("pid").exists() || file("sock").exists() {
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "daemon still running"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(std::fs::read(file("attach")).unwrap(), attach);
    assert_eq!(std::fs::read(file("target")).unwrap(), target);

    let response = sessions.run_json_failure(victim, &["get", "cdp-url"]);
    assert_eq!(response["error"], "Browser not launched");
}

#[test]
#[ignore]
fn e2e_cdp_pin_tab_precedes_attach_in_existing_daemon() {
    let server = TestServer::start();
    let sessions = Sessions::new();
    let host = "pin-tab-cli-host";
    let victim = "pin-tab-cli-victim";
    let shared_url = server.url("/shared");
    let mine_url = server.url("/mine");

    sessions.run_json(host, &["open", &shared_url]);
    let cdp = sessions.run_json(host, &["get", "cdp-url"]);
    let ws_url = cdp["data"]["cdpUrl"].as_str().unwrap();

    sessions.run_json(victim, &["stream", "status"]);
    let pid_before = sessions.pid(victim);
    assert!(!sessions
        .socket_dir
        .path()
        .join(format!("{}.target", victim))
        .exists());

    sessions.run_json(victim, &["--cdp", ws_url, "--pin-tab", "open", &mine_url]);

    assert_eq!(sessions.pid(victim), pid_before);
    let tabs = sessions.run_json(host, &["tab", "list"]);
    let tabs = tabs["data"]["tabs"].as_array().unwrap();
    let shared = tabs
        .iter()
        .find(|tab| tab["url"] == shared_url)
        .expect("shared target should remain unchanged");
    let mine = tabs
        .iter()
        .find(|tab| tab["url"] == mine_url)
        .expect("pinned session should navigate a distinct target");
    assert_ne!(shared["targetId"], mine["targetId"]);

    let binding: Value = serde_json::from_str(
        &std::fs::read_to_string(
            sessions
                .socket_dir
                .path()
                .join(format!("{}.target", victim)),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(binding["pinned"], true);
    assert_eq!(binding["targetId"], mine["targetId"]);
}

#[test]
#[ignore]
fn e2e_tab_gone_exposes_safe_recovery_data_in_cli_and_batch() {
    let server = TestServer::start();
    let sessions = Sessions::new();
    let host = "pin-tab-cli-host";
    let victim = "pin-tab-cli-victim";
    let shared_url = server.url("/shared");
    let safe_url = server.url("/mine");
    let navigated_url = format!("{}?token=secret#fragment", safe_url);

    sessions.run_json(host, &["open", &shared_url]);
    let cdp = sessions.run_json(host, &["get", "cdp-url"]);
    let ws_url = cdp["data"]["cdpUrl"].as_str().unwrap();
    sessions.run_json(
        victim,
        &["--cdp", ws_url, "--pin-tab", "open", &navigated_url],
    );

    let binding: Value = serde_json::from_str(
        &std::fs::read_to_string(
            sessions
                .socket_dir
                .path()
                .join(format!("{}.target", victim)),
        )
        .unwrap(),
    )
    .unwrap();
    let target_id = binding["targetId"].as_str().unwrap();
    assert_eq!(binding["url"], safe_url);

    // While the victim holds the live pin, another session cannot close it.
    let locked = sessions.run_json_failure(host, &["tab", "close", target_id]);
    assert!(
        locked["error"]
            .as_str()
            .unwrap_or_default()
            .starts_with("tab_locked:"),
        "{locked}"
    );

    // A user closing the tab in Chrome is what a pin cannot prevent.
    close_target_via_devtools(ws_url, target_id);

    let single = sessions.run_json_failure(victim, &["get", "url"]);
    assert_eq!(single["code"], "tab_gone");
    assert_eq!(single["data"]["targetId"], target_id);
    assert_eq!(single["data"]["lastUrl"], safe_url);

    let batch = sessions.run_json_failure(victim, &["batch", "get url"]);
    assert_eq!(batch[0]["code"], "tab_gone");
    assert_eq!(batch[0]["result"]["targetId"], target_id);
    assert_eq!(batch[0]["result"]["lastUrl"], safe_url);
}
