use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use super::discovery::wait_for_cdp;
use crate::native::browser_process::{self, ChildOutput, LaunchFailure};

const BLOOD_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const BLOOD_POLL_INTERVAL: Duration = Duration::from_millis(100);
const BLOOD_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(500);

pub struct BloodProcess {
    child: Child,
    pub ws_url: String,
    output: ChildOutput,
}

impl BloodProcess {
    #[cfg(test)]
    pub(crate) fn for_test(mut child: Child, ws_url: String) -> Self {
        let output = ChildOutput::capture(&mut child);
        Self {
            child,
            ws_url,
            output,
        }
    }

    pub fn has_exited(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_some()
    }

    pub fn kill(&mut self) {
        browser_process::kill_process_tree(&mut self.child);
    }
}

impl Drop for BloodProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

#[derive(Default)]
pub struct BloodLaunchOptions {
    pub executable_path: Option<String>,
    pub proxy: Option<String>,
    pub proxy_bypass: Option<String>,
    pub ignore_https_errors: bool,
    pub user_agent: Option<String>,
    pub port: Option<u16>,
}

fn build_blood_serve_args(port: u16, options: &BloodLaunchOptions) -> Vec<String> {
    let mut args = vec![
        "serve".to_string(),
        "--cdp".to_string(),
        "--host=127.0.0.1".to_string(),
        format!("--port={port}"),
    ];

    if let Some(proxy) = options.proxy.as_deref() {
        args.push(format!("--proxy-server={proxy}"));
    }

    if let Some(bypass) = options.proxy_bypass.as_deref() {
        args.push(format!("--proxy-bypass-list={bypass}"));
    }

    if options.ignore_https_errors {
        args.push("--ignore-certificate-errors".to_string());
    }

    if let Some(user_agent) = options.user_agent.as_deref() {
        args.push(format!("--user-agent={user_agent}"));
    }

    args
}

pub fn find_blood() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("BLOOD_BROWSER_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    #[cfg(unix)]
    {
        if let Ok(output) = Command::new("which").arg("blood-browser").output() {
            if output.status.success() {
                let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !path.is_empty() {
                    return Some(PathBuf::from(path));
                }
            }
        }
    }

    #[cfg(windows)]
    {
        if let Ok(output) = Command::new("where").arg("blood-browser").output() {
            if output.status.success() {
                let path = String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !path.is_empty() {
                    return Some(PathBuf::from(path));
                }
            }
        }
    }

    if let Some(home) = std::env::home_dir() {
        let candidates = [
            home.join(".local/bin/blood-browser"),
            home.join(".blood-browser/blood-browser"),
        ];
        for c in &candidates {
            if c.exists() {
                return Some(c.clone());
            }
        }
    }

    #[cfg(unix)]
    {
        let system = PathBuf::from("/usr/local/bin/blood-browser");
        if system.exists() {
            return Some(system);
        }
    }

    None
}

pub async fn launch_blood(options: &BloodLaunchOptions) -> Result<BloodProcess, String> {
    let binary_path = match &options.executable_path {
        Some(p) => PathBuf::from(p),
        None => find_blood().ok_or(
            "engine_not_installed: Blood Browser not found. Install it from https://github.com/context-dot-dev/blood-browser or with npm i @context-dot-dev/blood-browser, or use --executable-path.",
        )?,
    };

    let (process, _) = browser_process::launch_with_fresh_port(options.port, |port| {
        launch_on_port(&binary_path, port, options)
    })
    .await?;
    Ok(process)
}

async fn launch_on_port(
    binary_path: &Path,
    port: u16,
    options: &BloodLaunchOptions,
) -> Result<BloodProcess, LaunchFailure> {
    let mut command = Command::new(binary_path);
    command
        .args(build_blood_serve_args(port, options))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    browser_process::own_process_group(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| browser_process::spawn_failure("Blood", binary_path, error))?;

    let output = ChildOutput::capture(&mut child);
    let mut process = BloodProcess {
        child,
        ws_url: String::new(),
        output,
    };
    process.ws_url = wait_for_cdp(
        "Blood",
        &mut process.child,
        port,
        &process.output,
        BLOOD_STARTUP_TIMEOUT,
        BLOOD_POLL_INTERVAL,
        BLOOD_DISCOVERY_TIMEOUT,
    )
    .await?;
    Ok(process)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener as TokioTcpListener;

    fn unused_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[cfg(unix)]
    fn stub_child(script: &str) -> Child {
        Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_competing_cdp_server_never_hides_a_dead_child() {
        let port = unused_port();
        let listener = TokioTcpListener::bind(("127.0.0.1", port)).await.unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let body = r#"{"webSocketDebuggerUrl":"ws://127.0.0.1:9222/"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let mut child = stub_child("echo 'bind: address already in use' >&2; exit 1");
        while child.try_wait().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let output = ChildOutput::capture(&mut child);

        let failure = wait_for_cdp(
            "Blood",
            &mut child,
            port,
            &output,
            BLOOD_STARTUP_TIMEOUT,
            BLOOD_POLL_INTERVAL,
            BLOOD_DISCOVERY_TIMEOUT,
        )
        .await
        .unwrap_err();

        assert!(failure.is_bind_conflict(), "{}", failure.into_message());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timeout_names_the_last_probe_error() {
        let port = unused_port();
        let mut child = stub_child("sleep 5");
        let output = ChildOutput::capture(&mut child);

        let failure = wait_for_cdp(
            "Blood",
            &mut child,
            port,
            &output,
            Duration::from_millis(150),
            Duration::from_millis(25),
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        let _ = child.kill();
        let _ = child.wait();

        let message = failure.into_message();
        assert!(
            message.contains("Timed out after")
                && message.contains("waiting for Blood CDP endpoint"),
            "unexpected timeout message: {}",
            message
        );
        assert!(
            message.contains("Last probe error:"),
            "timeout should include the last probe error: {}",
            message
        );
    }

    #[tokio::test]
    async fn missing_explicit_binary_reports_launch_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist-blood-browser");
        let err = launch_blood(&BloodLaunchOptions {
            executable_path: Some(missing.to_string_lossy().into_owned()),
            ..Default::default()
        })
        .await
        .err()
        .expect("missing explicit binary should fail");

        assert!(
            err.contains("engine_not_installed: Blood not found at"),
            "unexpected error: {}",
            err
        );
        assert!(
            err.contains("does-not-exist-blood-browser"),
            "error should name the missing binary: {}",
            err
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_blood_launch_reaps_child() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let script = dir.path().join("slow-blood.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho $$ > '{}'\nsleep 30\n", pid_file.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let options = BloodLaunchOptions {
            executable_path: Some(script.to_string_lossy().into_owned()),
            port: Some(unused_port()),
            ..Default::default()
        };

        let handle = tokio::spawn(async move { launch_blood(&options).await });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let pid: i32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    break pid;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "stub Blood process never started"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        handle.abort();
        let _ = handle.await;

        let kill_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                break;
            }
            assert!(
                tokio::time::Instant::now() < kill_deadline,
                "cancelled launch leaked Blood child pid {pid}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn test_default_options() {
        let opts = BloodLaunchOptions::default();
        assert!(opts.executable_path.is_none());
        assert!(opts.proxy.is_none());
        assert!(opts.proxy_bypass.is_none());
        assert!(!opts.ignore_https_errors);
        assert!(opts.user_agent.is_none());
        assert!(opts.port.is_none());
    }

    #[test]
    fn test_build_blood_serve_args_minimal() {
        let args = build_blood_serve_args(9222, &BloodLaunchOptions::default());

        assert_eq!(
            args,
            vec![
                "serve".to_string(),
                "--cdp".to_string(),
                "--host=127.0.0.1".to_string(),
                "--port=9222".to_string(),
            ]
        );
    }

    #[test]
    fn test_build_blood_serve_args_with_options() {
        let opts = BloodLaunchOptions {
            proxy: Some("http://127.0.0.1:8080".to_string()),
            proxy_bypass: Some("localhost,127.0.0.1".to_string()),
            ignore_https_errors: true,
            user_agent: Some("CustomAgent/1.0".to_string()),
            ..Default::default()
        };
        let args = build_blood_serve_args(9333, &opts);

        assert_eq!(
            args,
            vec![
                "serve".to_string(),
                "--cdp".to_string(),
                "--host=127.0.0.1".to_string(),
                "--port=9333".to_string(),
                "--proxy-server=http://127.0.0.1:8080".to_string(),
                "--proxy-bypass-list=localhost,127.0.0.1".to_string(),
                "--ignore-certificate-errors".to_string(),
                "--user-agent=CustomAgent/1.0".to_string(),
            ]
        );
    }
}
