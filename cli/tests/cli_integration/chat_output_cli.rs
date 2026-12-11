//! `chat` prints the reply in quiet mode and separates it from printed tool
//! calls.
//!
//! A local gateway answers the first request with text and one harmless tool
//! call, then the second request with the final reply. Nothing leaves the
//! machine.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::mpsc;
use std::time::Duration;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_agent-browser");
const FIRST_TEXT: &str = "Checking the session";
const FINAL_TEXT: &str = "All done";

fn run(home: &TempDir, gateway: &str, args: &[&str]) -> (Output, String, String) {
    let mut cmd = Command::new(BIN);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("AGENT_BROWSER_") {
            cmd.env_remove(key);
        }
    }
    cmd.env_remove("AI_GATEWAY_API_KEY")
        .env_remove("AI_GATEWAY_URL")
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("AGENT_BROWSER_SOCKET_DIR", home.path().join("sock"))
        .env("AGENT_BROWSER_SESSION", "chat-output")
        .env("AGENT_BROWSER_EXECUTABLE_PATH", "/nonexistent/chrome")
        .env("AI_GATEWAY_API_KEY", "test-key")
        .env("AI_GATEWAY_URL", gateway)
        .env("NO_COLOR", "1")
        .args(args);
    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    (output, stdout, stderr)
}

fn read_request(stream: &mut std::net::TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf).to_string();
        if let Some(split) = text.find("\r\n\r\n") {
            let length = text[..split]
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if buf.len() >= split + 4 + length {
                return;
            }
        }
    }
}

/// Serves two requests: text plus a tool call, then the final reply. Reports
/// how many requests it answered.
fn fake_gateway() -> (String, mpsc::Receiver<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut served = 0;
        while served < 2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            served += 1;
            read_request(&mut stream);
            let delta = if served == 1 {
                serde_json::json!({
                    "content": FIRST_TEXT,
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "agent_browser",
                            "arguments": serde_json::json!({
                                "command": "agent-browser close"
                            })
                            .to_string()
                        }
                    }]
                })
            } else {
                serde_json::json!({"content": FINAL_TEXT})
            };
            let body = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                serde_json::json!({"choices": [{"delta": delta}]})
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
        let _ = tx.send(served);
    });
    (url, rx)
}

fn assert_gateway_finished(served: mpsc::Receiver<usize>) {
    let served = served
        .recv_timeout(Duration::from_secs(10))
        .expect("gateway did not answer both requests");
    assert_eq!(served, 2);
}

#[test]
fn quiet_mode_prints_every_reply_segment_without_tool_calls() {
    let (url, served) = fake_gateway();
    let home = TempDir::new().unwrap();
    let (output, stdout, stderr) = run(&home, &url, &["chat", "-q", "go"]);
    assert_gateway_finished(served);
    assert!(output.status.success(), "{stdout}{stderr}");
    assert_eq!(stdout, format!("{FIRST_TEXT}\n{FINAL_TEXT}\n"));
    assert!(!stderr.contains("agent-browser close"), "{stderr}");
    assert!(stderr.trim().is_empty(), "{stderr}");
}

#[test]
fn normal_mode_prints_a_blank_line_before_the_final_reply() {
    let (url, served) = fake_gateway();
    let home = TempDir::new().unwrap();
    let (output, stdout, stderr) = run(&home, &url, &["chat", "go"]);
    assert_gateway_finished(served);
    assert!(output.status.success(), "{stdout}{stderr}");
    assert_eq!(stdout, format!("{FIRST_TEXT}\n\n{FINAL_TEXT}\n"));
    assert!(stderr.contains("> agent-browser close"), "{stderr}");
}
