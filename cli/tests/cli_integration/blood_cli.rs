use std::process::Command;

fn run_cli(args: &[&str], extra_env: &[(&str, &str)]) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agent-browser"));
    cmd.args(args)
        .env("HOME", dir.path())
        .env("AGENT_BROWSER_SOCKET_DIR", dir.path())
        .env("AGENT_BROWSER_SESSION", "blood-cli-test")
        .env_remove("AGENT_BROWSER_CDP")
        .env_remove("AGENT_BROWSER_AUTO_CONNECT")
        .env_remove("AGENT_BROWSER_PROVIDER")
        .env_remove("AGENT_BROWSER_ENGINE")
        .env_remove("AGENT_BROWSER_EXECUTABLE_PATH")
        .env_remove("BLOOD_BROWSER_PATH");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run agent-browser binary")
}

#[test]
fn help_lists_blood_engine() {
    let output = run_cli(&["--help"], &[]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("blood"),
        "expected --help to mention blood engine:\n{stdout}"
    );
    assert!(
        stdout.contains("BLOOD_BROWSER_PATH"),
        "expected --help to mention BLOOD_BROWSER_PATH:\n{stdout}"
    );
}

#[test]
fn blood_rejects_headed_mode() {
    let output = run_cli(
        &[
            "--engine",
            "blood",
            "--headed",
            "open",
            "http://127.0.0.1:1/",
        ],
        &[],
    );
    assert!(!output.status.success());
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("Headed mode is not supported with Blood"),
        "unexpected output:\n{combined}"
    );
}

#[test]
fn blood_rejects_custom_chrome_args() {
    let output = run_cli(
        &[
            "--engine",
            "blood",
            "--args",
            "--no-sandbox",
            "open",
            "http://127.0.0.1:1/",
        ],
        &[],
    );
    assert!(!output.status.success());
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("Custom Chrome arguments (--args) are not supported with Blood"),
        "unexpected output:\n{combined}"
    );
}

#[test]
fn blood_rejects_ca_cert() {
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("ca.pem");
    std::fs::write(&cert, "dummy").unwrap();
    let output = run_cli(
        &[
            "--engine",
            "blood",
            "--ca-cert",
            cert.to_str().unwrap(),
            "open",
            "http://127.0.0.1:1/",
        ],
        &[],
    );
    assert!(!output.status.success());
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("--ca-cert is supported only with the Chrome engine")
            || combined.contains("--ca-cert is not supported with Blood"),
        "unexpected output:\n{combined}"
    );
}

#[test]
fn blood_missing_explicit_binary_reports_launch_error() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing-blood-browser");
    let output = run_cli(
        &[
            "--engine",
            "blood",
            "--executable-path",
            missing.to_str().unwrap(),
            "open",
            "http://127.0.0.1:1/",
        ],
        &[],
    );
    assert!(!output.status.success());
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("engine_not_installed") || combined.contains("Blood not found"),
        "unexpected output:\n{combined}"
    );
}
