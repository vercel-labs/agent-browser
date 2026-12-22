use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use super::discovery::wait_for_cdp;
use crate::native::browser_process::{self, ChildOutput, LaunchFailure};

const DITING_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const DITING_POLL_INTERVAL: Duration = Duration::from_millis(100);
const DITING_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(500);

pub struct DitingProcess {
    child: Child,
    pub ws_url: String,
    output: ChildOutput,
}

impl DitingProcess {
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

impl Drop for DitingProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

#[derive(Default)]
pub struct DitingLaunchOptions {
    pub executable_path: Option<String>,
    pub proxy: Option<String>,
    pub port: Option<u16>,
    pub profile: Option<String>,
    pub allow_file_access: bool,
    pub hide_scrollbars: bool,
    /// Permit fetches to loopback and private network ranges (`--allow-private-network`).
    pub allow_private_network: bool,
}

/// Private-network access for Diting is opt-in via the
/// `DITING_ALLOW_PRIVATE_NETWORK` environment variable. Accepts `1`, `true`,
/// `yes`, or `on`.
pub fn allow_private_network_from_env() -> bool {
    std::env::var("DITING_ALLOW_PRIVATE_NETWORK")
        .map(|v| flag_enabled(&v))
        .unwrap_or(false)
}

fn flag_enabled(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn build_diting_args(
    allow_file_access: bool,
    hide_scrollbars: bool,
    allow_private_network: bool,
) -> Vec<String> {
    let mut args = Vec::new();
    if allow_private_network {
        args.push("--allow-private-network".to_string());
    }
    if allow_file_access {
        args.push("--allow-file-access".to_string());
    }
    if hide_scrollbars {
        args.push("--hide-scrollbars".to_string());
    }
    args
}

fn build_diting_env(
    port: u16,
    proxy: Option<&str>,
    profile: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut env = vec![
        ("DITING_BIND", format!("127.0.0.1:{port}")),
        ("DITING_NO_PLUGINS", "1".to_string()),
    ];

    match proxy {
        Some(p) => env.push(("DITING_PROXY", p.to_string())),
        // Disable auto-probing local proxy ports when no proxy was requested.
        None => env.push(("DITING_PROXY", "none".to_string())),
    }

    match profile {
        Some(dir) => env.push(("DITING_COOKIE_STORE_DIR", dir.to_string())),
        None => env.push(("DITING_EPHEMERAL", "1".to_string())),
    }

    env
}

pub fn find_diting() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        if let Ok(output) = Command::new("which").arg("diting").output() {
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
        if let Ok(output) = Command::new("where").arg("diting").output() {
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
        let bin_name = if cfg!(windows) {
            "diting.exe"
        } else {
            "diting"
        };
        let candidates = [
            home.join(".diting").join(bin_name),
            home.join(".local/bin").join(bin_name),
            home.join(".cargo/bin").join(bin_name),
        ];
        for c in &candidates {
            if c.exists() {
                return Some(c.clone());
            }
        }
    }

    None
}

pub async fn launch_diting(options: &DitingLaunchOptions) -> Result<DitingProcess, String> {
    let binary_path = match &options.executable_path {
        Some(p) => PathBuf::from(p),
        None => find_diting().ok_or(
            "engine_not_installed: Diting not found. Install it from https://github.com/yinnho/diting or use --executable-path.",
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
    options: &DitingLaunchOptions,
) -> Result<DitingProcess, LaunchFailure> {
    let mut command = Command::new(binary_path);
    command
        .args(build_diting_args(
            options.allow_file_access,
            options.hide_scrollbars,
            options.allow_private_network,
        ))
        .envs(build_diting_env(
            port,
            options.proxy.as_deref(),
            options.profile.as_deref(),
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if options.profile.is_some() {
        // Explicit profile directory must not inherit DITING_EPHEMERAL from the parent environment.
        command.env_remove("DITING_EPHEMERAL");
    } else {
        command.env_remove("DITING_COOKIE_STORE_DIR");
    }
    browser_process::own_process_group(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| browser_process::spawn_failure("Diting", binary_path, error))?;

    let output = ChildOutput::capture(&mut child);
    let mut process = DitingProcess {
        child,
        ws_url: String::new(),
        output,
    };
    process.ws_url = wait_for_cdp(
        "Diting",
        &mut process.child,
        port,
        &process.output,
        DITING_STARTUP_TIMEOUT,
        DITING_POLL_INTERVAL,
        DITING_DISCOVERY_TIMEOUT,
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
            "Diting",
            &mut child,
            port,
            &output,
            DITING_STARTUP_TIMEOUT,
            DITING_POLL_INTERVAL,
            DITING_DISCOVERY_TIMEOUT,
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
                "Diting",
                &mut child,
                port,
                &output,
                Duration::from_millis(300),
                DITING_POLL_INTERVAL,
                DITING_DISCOVERY_TIMEOUT,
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
        let error = launch_diting(&DitingLaunchOptions {
            executable_path: Some(
                dir.path()
                    .join("missing-diting")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ..Default::default()
        })
        .await
        .err()
        .expect("missing explicit executable must fail");
        assert!(error.contains("engine_not_installed"), "{error}");
        assert!(error.contains("missing-diting"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_diting_launch_reaps_child() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("diting");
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
        let options = DitingLaunchOptions {
            executable_path: Some(executable.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let mut launch = Box::pin(launch_diting(&options));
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
        let opts = DitingLaunchOptions::default();
        assert!(opts.executable_path.is_none());
        assert!(opts.proxy.is_none());
        assert!(opts.port.is_none());
        assert!(opts.profile.is_none());
        assert!(!opts.allow_file_access);
        assert!(!opts.hide_scrollbars);
        assert!(!opts.allow_private_network);
    }

    #[test]
    fn test_build_diting_args_minimal() {
        let args = build_diting_args(false, false, false);
        assert!(args.is_empty());
    }

    #[test]
    fn test_build_diting_args_all_flags() {
        let args = build_diting_args(true, true, true);
        assert_eq!(
            args,
            vec![
                "--allow-private-network".to_string(),
                "--allow-file-access".to_string(),
                "--hide-scrollbars".to_string(),
            ]
        );
    }

    #[test]
    fn test_build_diting_env_ephemeral_without_proxy() {
        let env = build_diting_env(9226, None, None);
        assert_eq!(
            env,
            vec![
                ("DITING_BIND", "127.0.0.1:9226".to_string()),
                ("DITING_NO_PLUGINS", "1".to_string()),
                ("DITING_PROXY", "none".to_string()),
                ("DITING_EPHEMERAL", "1".to_string()),
            ]
        );
    }

    #[test]
    fn test_build_diting_env_with_proxy_and_profile() {
        let env = build_diting_env(
            9333,
            Some("http://127.0.0.1:8080"),
            Some("/tmp/diting-profile"),
        );
        assert_eq!(
            env,
            vec![
                ("DITING_BIND", "127.0.0.1:9333".to_string()),
                ("DITING_NO_PLUGINS", "1".to_string()),
                ("DITING_PROXY", "http://127.0.0.1:8080".to_string()),
                ("DITING_COOKIE_STORE_DIR", "/tmp/diting-profile".to_string()),
            ]
        );
    }

    #[test]
    fn test_allow_private_network_flag_parsing() {
        for v in ["1", "true", "TRUE", "yes", "on", " on "] {
            assert!(flag_enabled(v), "{v:?} should enable flag");
        }
        for v in ["0", "false", "no", "off", ""] {
            assert!(!flag_enabled(v), "{v:?} should not enable flag");
        }
    }
}
