use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use super::discovery::wait_for_cdp;
use crate::native::browser_process::{self, ChildOutput, LaunchFailure, OrphanGuard};

const OBSCURA_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const OBSCURA_POLL_INTERVAL: Duration = Duration::from_millis(100);
const OBSCURA_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(500);

pub struct ObscuraProcess {
    child: Child,
    pub ws_url: String,
    output: ChildOutput,
    /// Stops the process tree if the daemon dies without stopping it.
    orphan_guard: Option<OrphanGuard>,
}

impl ObscuraProcess {
    #[cfg(test)]
    pub(crate) fn for_test(mut child: Child, ws_url: String) -> Self {
        let output = ChildOutput::capture(&mut child);
        Self {
            child,
            ws_url,
            output,
            orphan_guard: None,
        }
    }

    pub fn has_exited(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_some()
    }

    pub fn kill(&mut self) {
        browser_process::kill_process_tree(&mut self.child);
        if let Some(guard) = self.orphan_guard.as_mut() {
            guard.release();
        }
    }
}

impl Drop for ObscuraProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

#[derive(Default)]
pub struct ObscuraLaunchOptions {
    pub executable_path: Option<String>,
    pub proxy: Option<String>,
    pub port: Option<u16>,
    /// Run Obscura with `--stealth` (privacy-first consistent browser
    /// fingerprint and tracker blocking). Requires a stealth-enabled engine build.
    pub stealth: bool,
}

/// Obscura's stealth mode is opt-in via the `AGENT_BROWSER_OBSCURA_STEALTH`
/// environment variable. Accepts `1`, `true`, `yes`, or `on`.
pub fn stealth_from_env() -> bool {
    std::env::var("AGENT_BROWSER_OBSCURA_STEALTH")
        .map(|v| stealth_flag_enabled(&v))
        .unwrap_or(false)
}

fn stealth_flag_enabled(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn build_obscura_serve_args(port: u16, proxy: Option<&str>, stealth: bool) -> Vec<String> {
    let mut args = vec![
        "serve".to_string(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        port.to_string(),
    ];

    if let Some(proxy) = proxy {
        args.push("--proxy".to_string());
        args.push(proxy.to_string());
    }

    if stealth {
        args.push("--stealth".to_string());
    }

    args
}

pub fn find_obscura() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        if let Ok(output) = Command::new("which").arg("obscura").output() {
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
        if let Ok(output) = Command::new("where").arg("obscura").output() {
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
            home.join(".obscura/obscura"),
            home.join(".local/bin/obscura"),
            home.join(".cargo/bin/obscura"),
        ];
        for c in &candidates {
            if c.exists() {
                return Some(c.clone());
            }
        }
    }

    None
}

pub async fn launch_obscura(options: &ObscuraLaunchOptions) -> Result<ObscuraProcess, String> {
    let binary_path = match &options.executable_path {
        Some(p) => PathBuf::from(p),
        None => find_obscura().ok_or(
            "engine_not_installed: Obscura not found. Install it from https://github.com/h4ckf0r0day/obscura or use --executable-path.",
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
    options: &ObscuraLaunchOptions,
) -> Result<ObscuraProcess, LaunchFailure> {
    let mut command = Command::new(binary_path);
    command
        .args(build_obscura_serve_args(
            port,
            options.proxy.as_deref(),
            options.stealth,
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    browser_process::own_process_group(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| browser_process::spawn_failure("Obscura", binary_path, error))?;

    let orphan_guard = OrphanGuard::attach(&child);
    let output = ChildOutput::capture(&mut child);
    let mut process = ObscuraProcess {
        child,
        ws_url: String::new(),
        output,
        orphan_guard,
    };
    process.ws_url = wait_for_cdp(
        "Obscura",
        &mut process.child,
        port,
        &process.output,
        OBSCURA_STARTUP_TIMEOUT,
        OBSCURA_POLL_INTERVAL,
        OBSCURA_DISCOVERY_TIMEOUT,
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
            "Obscura",
            &mut child,
            port,
            &output,
            OBSCURA_STARTUP_TIMEOUT,
            OBSCURA_POLL_INTERVAL,
            OBSCURA_DISCOVERY_TIMEOUT,
        )
        .await
        .unwrap_err();

        assert!(failure.is_bind_conflict(), "{}", failure.into_message());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timeout_names_the_last_probe_error() {
        let port = unused_port();
        let mut child = stub_child("sleep 30");
        let output = ChildOutput::capture(&mut child);

        let failure = tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_cdp(
                "Obscura",
                &mut child,
                port,
                &output,
                Duration::from_millis(300),
                OBSCURA_POLL_INTERVAL,
                OBSCURA_DISCOVERY_TIMEOUT,
            ),
        )
        .await
        .expect("the wait must return before the outer timeout")
        .unwrap_err();

        let message = failure.into_message();
        assert!(message.contains("Timed out after 300ms"), "{message}");
        assert!(
            message.contains("Failed to connect to CDP")
                || message.contains("Timeout connecting to CDP")
                || message.contains("CDP discovery exceeded the startup deadline"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn missing_explicit_binary_reports_launch_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = launch_obscura(&ObscuraLaunchOptions {
            executable_path: Some(
                dir.path()
                    .join("missing-obscura")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ..Default::default()
        })
        .await
        .err()
        .expect("missing explicit executable must fail");
        assert!(error.contains("engine_not_installed"), "{error}");
        assert!(error.contains("missing-obscura"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_obscura_launch_reaps_child() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("obscura");
        let pid_path = dir.path().join("pid");
        std::fs::write(
            &executable,
            format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 60\n",
                pid_path.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let options = ObscuraLaunchOptions {
            executable_path: Some(executable.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let mut launch = Box::pin(launch_obscura(&options));
        tokio::select! {
            _ = &mut launch => panic!("fixture must not become ready"),
            _ = async {
                while !pid_path.exists() || std::fs::read_to_string(&pid_path).unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        let pid: i32 = std::fs::read_to_string(&pid_path).unwrap().parse().unwrap();
        drop(launch);
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn test_default_options() {
        let opts = ObscuraLaunchOptions::default();
        assert!(opts.executable_path.is_none());
        assert!(opts.proxy.is_none());
        assert!(opts.port.is_none());
        assert!(!opts.stealth);
    }

    #[test]
    fn test_build_obscura_serve_args_minimal() {
        let args = build_obscura_serve_args(9222, None, false);

        assert_eq!(
            args,
            vec![
                "serve".to_string(),
                "--host".to_string(),
                "127.0.0.1".to_string(),
                "--port".to_string(),
                "9222".to_string(),
            ]
        );
    }

    #[test]
    fn test_build_obscura_serve_args_with_proxy() {
        let args = build_obscura_serve_args(9333, Some("http://127.0.0.1:8080"), false);

        assert_eq!(
            args,
            vec![
                "serve".to_string(),
                "--host".to_string(),
                "127.0.0.1".to_string(),
                "--port".to_string(),
                "9333".to_string(),
                "--proxy".to_string(),
                "http://127.0.0.1:8080".to_string(),
            ]
        );
    }

    #[test]
    fn test_build_obscura_serve_args_with_stealth() {
        let args = build_obscura_serve_args(9222, None, true);

        assert_eq!(
            args,
            vec![
                "serve".to_string(),
                "--host".to_string(),
                "127.0.0.1".to_string(),
                "--port".to_string(),
                "9222".to_string(),
                "--stealth".to_string(),
            ]
        );
    }

    #[test]
    fn test_stealth_flag_enabled_parsing() {
        for v in ["1", "true", "TRUE", "yes", "on", " on "] {
            assert!(stealth_flag_enabled(v), "{v:?} should enable stealth");
        }
        for v in ["0", "false", "no", "off", ""] {
            assert!(!stealth_flag_enabled(v), "{v:?} should not enable stealth");
        }
    }
}
