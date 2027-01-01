#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const COMMANDS: &str = r#"[["stream","status"],["PUBLIC_SENTINEL"],["stream","status"]]"#;

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let fixture = Self(tempfile::tempdir().unwrap());
        std::fs::create_dir(fixture.0.path().join("s")).unwrap();
        fixture
    }

    fn run(&self, args: &[&str], input: &str, code: i32) -> Value {
        let output = self.run_raw(args, input, code);
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"))
    }

    fn run_raw(&self, args: &[&str], input: &str, code: i32) -> Output {
        let mut child = self.spawn(args);
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        output
    }

    fn spawn(&self, args: &[&str]) -> Child {
        let root = self.0.path();
        Command::new(env!("CARGO_BIN_EXE_agent-browser"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", root)
            .env("USERPROFILE", root)
            .env("TMPDIR", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("AGENT_BROWSER_SOCKET_DIR", root.join("s"))
            .env("AGENT_BROWSER_NO_VERSION_CHECK", "1")
            .env("NO_COLOR", "1")
            .current_dir(root)
            .args(["--session", "batch-test"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Runs with the given commands on stdin, failing instead of hanging when a
    /// batch item reads a file before the loop reaches it.
    fn run_with_deadline(&self, args: &[&str], input: &str, timeout: Duration) -> Output {
        let mut child = self.spawn(args);
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        wait_with_deadline(child, timeout, "batch blocked on an input file")
    }

    /// Runs with stdin held open and empty, so a parse that reads stdin blocks.
    fn run_with_open_stdin(&self, args: &[&str], timeout: Duration) -> Output {
        let mut child = self.spawn(args);
        let stdin = child.stdin.take();
        let output = wait_with_deadline(child, timeout, "batch blocked reading stdin");
        drop(stdin);
        output
    }
}

fn wait_with_deadline(mut child: Child, timeout: Duration, context: &str) -> Output {
    let deadline = Instant::now() + timeout;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("{context}: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(self.0.path().join("s/batch-test.pid")) {
            if let Ok(pid) = pid.trim().parse::<i32>() {
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
        }
    }
}

fn assert_identity(row: &Value, command: &Value, index: usize, omit: bool) {
    if omit {
        assert_eq!(row["index"], index);
        assert!(row.get("command").is_none(), "{row}");
    } else {
        assert_eq!(&row["command"], command);
        assert!(row.get("index").is_none(), "{row}");
    }
}

#[test]
fn batch_preserves_results_and_parse_errors_with_optional_command_omission() {
    let fixture = Fixture::new();
    let commands: Value = serde_json::from_str(COMMANDS).unwrap();
    for omit in [false, true] {
        for bail in [false, true] {
            let mut args = vec!["batch", "--json"];
            if omit {
                args.push("--omit-command");
            }
            if bail {
                args.push("--bail");
            }
            let rows = fixture.run(&args, &commands.to_string(), 1);
            assert_eq!(rows.as_array().unwrap().len(), if bail { 2 } else { 3 });
            for (index, row) in rows.as_array().unwrap().iter().enumerate() {
                assert_identity(row, &commands[index], index, omit);
                assert_eq!(row["success"], index != 1);
                if index == 1 {
                    assert_eq!(row["error"], "Unknown command: PUBLIC_SENTINEL");
                } else {
                    assert!(row["result"].is_object(), "{row}");
                    assert!(row["error"].is_null(), "{row}");
                }
            }
        }
        let mut args = vec!["batch", "--json"];
        if omit {
            args.push("--omit-command");
        }
        let success = fixture.run(&args, r#"[["stream","status"]]"#, 0);
        assert_identity(&success[0], &commands[0], 0, omit);
        assert_eq!(success[0]["success"], true);
        let mut args = vec![
            "batch",
            "--json",
            "stream 'status'",
            "'PUBLIC_SENTINEL with spaces'",
            "stream \"status\"",
        ];
        if omit {
            args.push("--omit-command");
        }
        let rows = fixture.run(&args, "", 1);
        assert_eq!(rows.as_array().unwrap().len(), 3);
        assert_identity(&rows[0], &commands[0], 0, omit);
        assert_identity(&rows[1], &json!(["PUBLIC_SENTINEL with spaces"]), 1, omit);
        assert_identity(&rows[2], &commands[2], 2, omit);
        assert_eq!(rows[0]["success"], true);
        assert_eq!(rows[2]["success"], true);
        assert_eq!(
            rows[1]["error"],
            "Unknown command: PUBLIC_SENTINEL with spaces"
        );
    }
}

#[test]
fn batch_rejects_item_global_flags_across_cli_and_mcp() {
    let commands = json!([
        ["stream", "status"],
        ["open", "--init-script", "/tmp/probe.js"],
        ["stream", "status"]
    ]);
    let mut expected_error: Option<String> = None;
    for mode in ["quoted", "stdin", "mcp"] {
        for bail in [false, true] {
            let fixture = Fixture::new();
            let rows = if mode == "mcp" {
                let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "agent_browser_batch", "arguments": {
                        "commands": commands, "session": "batch-test", "bail": bail}}});
                let response = fixture.run(&["mcp", "--tools", "all"], &format!("{request}\n"), 0);
                let result = &response["result"];
                assert_eq!(result["isError"], true, "{response}");
                assert_eq!(result["structuredContent"]["exitCode"], 1);
                result["structuredContent"]["response"].clone()
            } else {
                let mut args = vec!["batch", "--json"];
                if bail {
                    args.push("--bail");
                }
                if mode == "quoted" {
                    args.extend([
                        "stream status",
                        "open --init-script /tmp/probe.js",
                        "stream status",
                    ]);
                }
                fixture.run(&args, &commands.to_string(), 1)
            };
            let rows = rows.as_array().unwrap();
            assert_eq!(rows.len(), if bail { 2 } else { 3 }, "{mode}: {rows:?}");
            for (index, row) in rows.iter().enumerate() {
                assert_identity(row, &commands[index], index, false);
                assert_eq!(row["success"], index != 1, "{mode}: {row}");
            }
            let error = rows[1]["error"].as_str().unwrap();
            let lower = error.to_lowercase();
            assert!(
                lower.contains("global flags") || lower.contains("batch command"),
                "{mode}: {error}"
            );
            if let Some(expected) = &expected_error {
                assert_eq!(error, expected, "{mode}");
            } else {
                expected_error = Some(error.to_string());
            }
        }
    }

    let fixture = Fixture::new();
    for flag in ["--help", "-h", "--version", "-V"] {
        let commands = json!([["open", flag]]);
        let rows = fixture.run(&["batch", "--json"], &commands.to_string(), 1);
        assert_eq!(rows.as_array().unwrap().len(), 1, "{flag}: {rows}");
        assert_identity(&rows[0], &commands[0], 0, false);
        assert_eq!(rows[0]["success"], false, "{flag}: {rows}");
        assert_eq!(
            rows[0]["error"].as_str(),
            expected_error.as_deref(),
            "{flag}"
        );
    }
}

#[test]
#[ignore = "requires Chrome"]
fn e2e_batch_omits_fill_secret_from_cli_and_mcp_output() {
    const SECRET_VALUE: &str = "SECRET_VALUE";
    let fixture = Fixture::new();
    let executable = std::env::var("AGENT_BROWSER_EXECUTABLE_PATH").ok();
    let browser_args = std::env::var("AGENT_BROWSER_ARGS").ok();
    let mut args = vec![
        "open",
        "data:text/html,<input id=x>",
        "--engine",
        "chrome",
        "--json",
    ];
    for (flag, value) in [
        ("--executable-path", executable.as_deref()),
        ("--args", browser_args.as_deref()),
    ] {
        if let Some(value) = value {
            args.extend([flag, value]);
        }
    }
    assert_eq!(fixture.run(&args, "", 0)["success"], true);
    let commands = json!([["fill", "#x", SECRET_VALUE]]);
    for mcp in [false, true] {
        assert_eq!(
            fixture.run(&["fill", "#x", "", "--json"], "", 0)["success"],
            true
        );
        let mut args = vec!["batch", "--json", "--omit-command"];
        let input = if mcp {
            args = vec!["mcp", "--tools", "all"];
            let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "agent_browser_batch", "arguments": {
                    "commands": commands, "session": "batch-test", "omitCommand": true}}});
            format!("{request}\n")
        } else {
            commands.to_string()
        };
        let output = fixture.run_raw(&args, &input, 0);
        let raw = [output.stdout.as_slice(), output.stderr.as_slice()].concat();
        assert!(!String::from_utf8_lossy(&raw).contains(SECRET_VALUE));
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        let rows = if mcp {
            assert_eq!(response["result"]["isError"], false, "{response}");
            assert_eq!(response["result"]["structuredContent"]["exitCode"], 0);
            &response["result"]["structuredContent"]["response"]
        } else {
            &response
        };
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_identity(&rows[0], &commands[0], 0, true);
        assert_eq!(rows[0]["success"], true, "{rows}");
        let value = fixture.run(&["get", "value", "#x", "--json"], "", 0);
        assert_eq!(value["success"], true);
        assert_eq!(value["data"]["value"], SECRET_VALUE);
    }
    let commands = json!([
        ["fill", "#x", "--json"],
        ["get", "value", "#x"],
        ["type", "#x", "--clear", "--enable"],
        ["get", "value", "#x"]
    ]);
    let rows = fixture.run(&["batch", "--json", "--bail"], &commands.to_string(), 0);
    assert!(rows
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["success"] == true));
    assert_eq!(rows[1]["result"]["value"], "--json");
    assert_eq!(rows[3]["result"]["value"], "--enable");
    assert_eq!(fixture.run(&["close", "--json"], "", 0)["success"], true);
}

#[test]
#[ignore = "requires Chrome"]
fn e2e_eval_preserves_unserializable_values_across_cli_and_mcp() {
    let fixture = Fixture::new();
    let executable = std::env::var("AGENT_BROWSER_EXECUTABLE_PATH").ok();
    let browser_args = std::env::var("AGENT_BROWSER_ARGS").ok();
    let mut open_args = vec![
        "open",
        "data:text/html,%3Ctitle%3EEval%20Test%3C/title%3E",
        "--engine",
        "chrome",
        "--json",
    ];
    for (flag, value) in [
        ("--executable-path", executable.as_deref()),
        ("--args", browser_args.as_deref()),
    ] {
        if let Some(value) = value {
            open_args.extend([flag, value]);
        }
    }
    assert_eq!(fixture.run(&open_args, "", 0)["success"], true);

    let mcp_eval = |script: &str| {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "agent_browser_eval", "arguments": {
                "script": script, "session": "batch-test"}}});
        fixture.run(&["mcp", "--tools", "all"], &format!("{request}\n"), 0)
    };

    for token in ["NaN", "Infinity", "-Infinity", "-0", "1n", "undefined"] {
        let cli = fixture.run(&["eval", "--stdin", "--json"], token, 0);
        assert_eq!(cli["data"]["result"], Value::Null, "{cli}");
        assert_eq!(cli["data"]["unserializable"], token, "{cli}");
        let plain = fixture.run_raw(&["eval", "--stdin"], token, 0).stdout;
        assert_eq!(String::from_utf8(plain).unwrap().trim(), token);

        let mcp = mcp_eval(token);
        let result = &mcp["result"];
        assert_eq!(result["isError"], false, "{mcp}");
        assert_eq!(result["structuredContent"]["response"], cli);
        assert_eq!(result["content"][0]["text"], token);
    }

    let null = fixture.run(&["eval", "--stdin", "--json"], "null", 0);
    assert_eq!(null["data"]["result"], Value::Null);
    assert!(null["data"].get("unserializable").is_none());
    let mcp_null = mcp_eval("null");
    assert_eq!(mcp_null["result"]["structuredContent"]["response"], null);
    assert_eq!(mcp_null["result"]["content"][0]["text"], "null");

    let ordinary_script = r#"({unserializable: "NaN"})"#;
    let ordinary = fixture.run(&["eval", "--stdin", "--json"], ordinary_script, 0);
    assert_eq!(ordinary["data"]["result"], json!({"unserializable": "NaN"}));
    assert!(ordinary["data"].get("unserializable").is_none());
    let ordinary_text = String::from_utf8(
        fixture
            .run_raw(&["eval", "--stdin"], ordinary_script, 0)
            .stdout,
    )
    .unwrap();
    assert!(ordinary_text.contains("\"unserializable\": \"NaN\""));
    let ordinary_mcp = mcp_eval(ordinary_script);
    assert_eq!(
        ordinary_mcp["result"]["structuredContent"]["response"],
        ordinary
    );
    assert!(ordinary_mcp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("\"unserializable\": \"NaN\""));

    let awaited = fixture.run(&["eval", "--stdin", "--json"], "Promise.resolve(1)", 0);
    assert_eq!(awaited["data"]["result"], 1);
    let awaited_mcp = mcp_eval("Promise.resolve(1)");
    assert_eq!(
        awaited_mcp["result"]["structuredContent"]["response"],
        awaited
    );
    assert_eq!(awaited_mcp["result"]["content"][0]["text"], "1");

    let exception = fixture.run(&["eval", "--stdin", "--json"], "throw new Error('boom')", 1);
    assert_eq!(exception["success"], false);
    assert!(exception["error"]
        .as_str()
        .unwrap()
        .contains("Evaluation error"));
    let exception_mcp = mcp_eval("throw new Error('boom')");
    assert_eq!(exception_mcp["result"]["isError"], true);
    assert_eq!(
        exception_mcp["result"]["structuredContent"]["response"],
        exception
    );
    assert!(exception_mcp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Evaluation error"));

    let title = fixture.run(&["get", "title", "--json"], "", 0);
    assert_eq!(title["data"]["title"], "Eval Test");
    assert_eq!(fixture.run(&["close", "--json"], "", 0)["success"], true);
}

#[test]
fn mcp_batch_typed_option_matches_cli_and_rejects_non_booleans() {
    let fixture = Fixture::new();
    let commands: Value = serde_json::from_str(COMMANDS).unwrap();
    for omit in [None, Some(false), Some(true)] {
        let mut arguments = json!({"commands": commands, "session": "batch-test", "bail": true});
        if let Some(value) = omit {
            arguments["omitCommand"] = json!(value);
        }
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "agent_browser_batch", "arguments": arguments}});
        let response = fixture.run(&["mcp", "--tools", "all"], &format!("{request}\n"), 0);
        let result = &response["result"];
        assert_eq!(result["isError"], true, "{response}");
        assert_eq!(result["structuredContent"]["exitCode"], 1);
        let rows = &result["structuredContent"]["response"];
        assert_eq!(rows.as_array().unwrap().len(), 2);
        assert_identity(&rows[0], &commands[0], 0, omit == Some(true));
        assert_identity(&rows[1], &commands[1], 1, omit == Some(true));
        assert_eq!(rows[0]["success"], true);
        assert_eq!(rows[1]["error"], "Unknown command: PUBLIC_SENTINEL");
    }
    let request = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "agent_browser_batch", "arguments": {
            "commands": commands, "omitCommand": "true"}}});
    let response = fixture.run(&["mcp", "--tools", "all"], &format!("{request}\n"), 0);
    assert_eq!(response["error"]["code"], -32602, "{response}");
    assert_eq!(
        response["error"]["message"],
        "omitCommand must be a boolean"
    );
}

#[test]
fn batch_rejects_an_unterminated_quote_without_printing_the_command() {
    let fixture = Fixture::new();
    let args = [
        "batch",
        "stream status",
        r#"set headers "{\"Authorization\":\"Bearer secret-token\"}"#,
    ];
    let expected = r#"Command 2: Unterminated " quote. Put text that contains an apostrophe in double quotes."#;

    let output = fixture.run_raw(&args, "", 1);
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.trim_end().ends_with(expected), "{stderr}");
    assert!(!stderr.contains("secret-token"), "{stderr}");

    let mut json_args = args.to_vec();
    json_args.insert(0, "--json");
    let result = fixture.run(&json_args, "", 1);
    assert_eq!(result["success"], false);
    assert_eq!(result["error"], expected);
}

#[test]
fn batch_send_error_preserves_identity_without_a_daemon_response() {
    let fixture = Fixture::new();
    let bootstrap = fixture.run(&["stream", "status", "--json"], "", 0);
    assert_eq!(bootstrap["success"], true);
    let sockets = fixture.0.path().join("s");
    assert!(sockets.join("batch-test.version").exists());
    assert!(sockets.join("batch-test.config").exists());
    let socket = sockets.join("batch-test.sock");
    std::fs::remove_file(&socket).unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    let server = std::thread::spawn(move || {
        let mut requests = 0;
        while requests < 2 {
            let (mut stream, _) = listener.accept().unwrap();
            // macOS rejects the timeout with EINVAL once a probe connection has already closed.
            if stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .is_err()
            {
                continue;
            }
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            if line.is_empty() {
                continue;
            }
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["action"], "stream_status");
            stream.write_all(b"INVALID_JSON\n").unwrap();
            requests += 1;
        }
    });
    let commands = json!([["stream", "status"]]);
    let rows = [false, true].map(|omit| {
        let mut args = vec!["batch", "--json"];
        if omit {
            args.push("--omit-command");
        }
        fixture.run(&args, &commands.to_string(), 1)
    });
    for (omit, rows) in [false, true].into_iter().zip(rows) {
        assert_eq!(rows.as_array().unwrap().len(), 1);
        let row = &rows[0];
        assert_identity(row, &commands[0], 0, omit);
        assert_eq!(row["success"], false);
        assert!(
            row["error"].as_str().unwrap().contains("Invalid response:"),
            "{row}"
        );
        assert!(row.get("result").is_none(), "{row}");
    }
    server.join().unwrap();
}

#[test]
fn errors_content_boundaries_skip_empty_results() {
    let fixture = Fixture::new();
    let bootstrap = fixture.run(&["stream", "status", "--json"], "", 0);
    assert_eq!(bootstrap["success"], true);
    let pid_file = fixture.0.path().join("s/batch-test.pid");
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    std::fs::remove_file(pid_file).unwrap();
    let socket = fixture.0.path().join("s/batch-test.sock");
    std::fs::remove_file(&socket).unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        for errors in [
            json!([]),
            json!([{ "text": "first error" }, { "text": "second error" }]),
            json!([]),
            json!([]),
        ] {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for an errors request"
                );
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(err) => panic!("failed to accept errors request: {err}"),
                };
                stream.set_nonblocking(false).unwrap();
                if stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .is_err()
                {
                    continue;
                }
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                if line.is_empty() {
                    continue;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["action"], "errors");
                writeln!(
                    stream,
                    "{}",
                    json!({ "success": true, "data": { "errors": errors } })
                )
                .unwrap();
                break;
            }
        }
    });

    let empty = fixture.run_raw(&["errors", "--content-boundaries"], "", 0);
    assert!(empty.stdout.is_empty(), "{empty:?}");

    let populated = fixture.run_raw(&["errors", "--content-boundaries"], "", 0);
    let output = std::str::from_utf8(&populated.stdout).unwrap();
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines.len(), 4, "{output}");
    assert!(
        lines[0].starts_with("--- AGENT_BROWSER_PAGE_CONTENT "),
        "{output}"
    );
    let nonce = lines[0]
        .split_whitespace()
        .find_map(|part| part.strip_prefix("nonce="))
        .unwrap();
    assert!(lines[1].contains("first error"), "{output}");
    assert!(lines[2].contains("second error"), "{output}");
    assert_eq!(
        lines[3],
        format!("--- END_AGENT_BROWSER_PAGE_CONTENT nonce={nonce} ---")
    );

    let json = fixture.run(&["errors", "--content-boundaries", "--json"], "", 0);
    assert_eq!(json["data"]["errors"], json!([]));
    assert!(json["_boundary"].is_object(), "{json}");

    let mcp = fixture.run(
        &[
            "mcp",
            "call",
            "agent_browser_errors",
            r#"{"session":"batch-test"}"#,
        ],
        "",
        0,
    );
    assert_eq!(mcp["isError"], false, "{mcp}");
    assert_eq!(
        mcp["structuredContent"]["response"]["data"]["errors"],
        json!([])
    );
    server.join().unwrap();
}

#[test]
fn batch_reads_an_import_file_only_when_the_loop_reaches_that_item() {
    for observe in [false, true] {
        let fixture = Fixture::new();
        // A FIFO blocks on open until a writer appears, so an item parsed before
        // the loop reaches it would hang the whole batch.
        let fifo = fixture.0.path().join("cookies.json");
        let fifo_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(
            unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) },
            0,
            "mkfifo failed for {fifo:?}"
        );
        let commands = json!([
            ["PUBLIC_SENTINEL"],
            ["cookies", "set", "--curl", fifo.to_str().unwrap()]
        ]);
        let mut args = vec!["batch", "--json", "--bail"];
        if observe {
            args.push("--observe");
        }

        let output =
            fixture.run_with_deadline(&args, &commands.to_string(), Duration::from_secs(30));

        assert_eq!(
            output.status.code(),
            Some(1),
            "observe={observe}: {output:?}"
        );
        let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            rows.as_array().unwrap().len(),
            1,
            "observe={observe}: {rows}"
        );
        assert_eq!(rows[0]["error"], "Unknown command: PUBLIC_SENTINEL");
    }
}

#[test]
fn batch_does_not_read_stdin_before_an_earlier_item_runs() {
    for observe in [false, true] {
        let fixture = Fixture::new();
        // stdin stays open and empty for the whole run, so a batch item parsed
        // ahead of the loop would block on `eval --stdin`.
        let mut args = vec![
            "batch",
            "--json",
            "--bail",
            "PUBLIC_SENTINEL",
            "eval --stdin",
        ];
        if observe {
            args.push("--observe");
        }

        let output = fixture.run_with_open_stdin(&args, Duration::from_secs(30));

        assert_eq!(
            output.status.code(),
            Some(1),
            "observe={observe}: {output:?}"
        );
        let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            rows.as_array().unwrap().len(),
            1,
            "observe={observe}: {rows}"
        );
        assert_eq!(rows[0]["error"], "Unknown command: PUBLIC_SENTINEL");
    }
}

#[test]
fn batch_items_print_their_parse_notices() {
    let fixture = Fixture::new();
    let output = fixture.run_raw(
        &["--annotate", "batch", "--json"],
        r#"[["PUBLIC_SENTINEL"]]"#,
        1,
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("--annotate only applies to the screenshot command"),
        "{stderr}"
    );

    let bootstrap = fixture.run(&["stream", "status", "--json"], "", 0);
    assert_eq!(bootstrap["success"], true);
    let sockets = fixture.0.path().join("s");
    let socket = sockets.join("batch-test.sock");
    std::fs::remove_file(&socket).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for a screenshot request"
            );
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut line = String::new();
            // Liveness probes connect and close without a request.
            if BufReader::new(&stream).read_line(&mut line).is_err() || line.is_empty() {
                continue;
            }
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["action"], "screenshot");
            assert_eq!(request["quality"], 50);
            stream
                .write_all(b"{\"success\":true,\"data\":{}}\n")
                .unwrap();
            break;
        }
    });
    let commands = json!([["screenshot", "shot.png"]]);
    let output = fixture.run_raw(
        &["--screenshot-quality", "50", "batch", "--json"],
        &commands.to_string(),
        0,
    );
    server.join().unwrap();
    let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows[0]["success"], true, "{rows}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("--screenshot-quality is ignored for PNG"),
        "{stderr}"
    );
}
