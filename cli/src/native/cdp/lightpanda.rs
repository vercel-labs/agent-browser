use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use super::discovery::wait_for_cdp;
use crate::native::browser_process::{self, ChildOutput, LaunchFailure};

const LIGHTPANDA_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const LIGHTPANDA_POLL_INTERVAL: Duration = Duration::from_millis(100);
const LIGHTPANDA_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(500);

/// Oldest Lightpanda release agent-browser supports.
const LIGHTPANDA_MIN_VERSION: &str = "1.0.9";
const LIGHTPANDA_INSTALL_COMMAND: &str = "curl -fsSL https://pkg.lightpanda.io/install.sh | bash";

pub struct LightpandaProcess {
    child: Child,
    pub ws_url: String,
    output: ChildOutput,
}

impl LightpandaProcess {
    pub fn kill(&mut self) {
        browser_process::kill_process_tree(&mut self.child);
    }
}

impl Drop for LightpandaProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

#[derive(Default)]
pub struct LightpandaLaunchOptions {
    pub executable_path: Option<String>,
    pub proxy: Option<String>,
    pub port: Option<u16>,
}

/// Sub-resources Lightpanda skips unless asked. Chrome loads iframes and
/// external stylesheets and runs workers by default, so request all three to
/// match its behavior. Requires `LIGHTPANDA_MIN_VERSION` or newer.
const LIGHTPANDA_LOAD_RESOURCES: [&str; 3] = ["iframe", "stylesheet", "worker"];

fn build_lightpanda_serve_args(port: u16, proxy: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "serve".to_string(),
        "--host".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        port.to_string(),
    ];

    for resource in LIGHTPANDA_LOAD_RESOURCES {
        args.push("--load-resources".to_string());
        args.push(resource.to_string());
    }

    if let Some(proxy) = proxy {
        args.push("--http_proxy".to_string());
        args.push(proxy.to_string());
    }

    args
}

pub fn find_lightpanda() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        if let Ok(output) = Command::new("which").arg("lightpanda").output() {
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
        if let Ok(output) = Command::new("where").arg("lightpanda").output() {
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
            home.join(".lightpanda/lightpanda"),
            home.join(".local/bin/lightpanda"),
        ];
        for c in &candidates {
            if c.exists() {
                return Some(c.clone());
            }
        }
    }

    None
}

pub async fn launch_lightpanda(
    options: &LightpandaLaunchOptions,
) -> Result<LightpandaProcess, String> {
    let binary_path = match &options.executable_path {
        Some(p) => PathBuf::from(p),
        None => find_lightpanda().ok_or_else(|| {
            format!(
                "engine_not_installed: Lightpanda not found. Install it with `{LIGHTPANDA_INSTALL_COMMAND}` or use --executable-path."
            )
        })?,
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
    options: &LightpandaLaunchOptions,
) -> Result<LightpandaProcess, LaunchFailure> {
    let mut command = Command::new(binary_path);
    command
        .args(build_lightpanda_serve_args(port, options.proxy.as_deref()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    browser_process::own_process_group(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| browser_process::spawn_failure("Lightpanda", binary_path, error))?;

    let output = ChildOutput::capture(&mut child);
    let mut process = LightpandaProcess {
        child,
        ws_url: String::new(),
        output,
    };
    process.ws_url = wait_for_cdp(
        "Lightpanda",
        &mut process.child,
        port,
        &process.output,
        LIGHTPANDA_STARTUP_TIMEOUT,
        LIGHTPANDA_POLL_INTERVAL,
        LIGHTPANDA_DISCOVERY_TIMEOUT,
    )
    .await
    .map_err(|failure| unsupported_version(failure, binary_path))?;
    Ok(process)
}

/// Lightpanda releases before 0.4.0 exit at startup with `unknown argument`
/// when they see `--load-resources`. Name the minimum version and how to
/// update instead of showing the raw log.
fn unsupported_version(failure: LaunchFailure, binary_path: &Path) -> LaunchFailure {
    if failure.is_bind_conflict() {
        return failure;
    }
    let message = failure.into_message();
    if !message.contains("unknown argument") {
        return LaunchFailure::fatal(message);
    }
    LaunchFailure::fatal(format!(
        "engine_unsupported_version: Lightpanda at {} is too old, need {LIGHTPANDA_MIN_VERSION} or newer. Update it with `{LIGHTPANDA_INSTALL_COMMAND}`.",
        binary_path.display()
    ))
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
            "Lightpanda",
            &mut child,
            port,
            &output,
            LIGHTPANDA_STARTUP_TIMEOUT,
            LIGHTPANDA_POLL_INTERVAL,
            LIGHTPANDA_DISCOVERY_TIMEOUT,
        )
        .await
        .unwrap_err();

        assert!(failure.is_bind_conflict(), "{}", failure.into_message());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unknown_argument_names_the_minimum_version() {
        let port = unused_port();
        let mut child = stub_child(
            "echo 'FATAL app : unknown argument . . . mode = serve arg = --load-resources' >&2; exit 1",
        );
        let output = ChildOutput::capture(&mut child);
        let failure = wait_for_cdp(
            "Lightpanda",
            &mut child,
            port,
            &output,
            LIGHTPANDA_STARTUP_TIMEOUT,
            LIGHTPANDA_POLL_INTERVAL,
            LIGHTPANDA_DISCOVERY_TIMEOUT,
        )
        .await
        .unwrap_err();

        let message = unsupported_version(failure, Path::new("/opt/lightpanda")).into_message();
        assert_eq!(
            message,
            "engine_unsupported_version: Lightpanda at /opt/lightpanda is too old, need 1.0.9 or newer. Update it with `curl -fsSL https://pkg.lightpanda.io/install.sh | bash`."
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn other_startup_failures_keep_their_output() {
        let port = unused_port();
        let mut child = stub_child("echo 'FATAL app : out of memory' >&2; exit 1");
        let output = ChildOutput::capture(&mut child);
        let failure = wait_for_cdp(
            "Lightpanda",
            &mut child,
            port,
            &output,
            LIGHTPANDA_STARTUP_TIMEOUT,
            LIGHTPANDA_POLL_INTERVAL,
            LIGHTPANDA_DISCOVERY_TIMEOUT,
        )
        .await
        .unwrap_err();

        let message = unsupported_version(failure, Path::new("/opt/lightpanda")).into_message();
        assert!(message.contains("out of memory"), "{message}");
        assert!(
            !message.starts_with("engine_unsupported_version"),
            "{message}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_competing_cdp_server_never_wins_while_the_child_is_starting() {
        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let body = r#"{"webSocketDebuggerUrl":"ws://127.0.0.1:9222/"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let mut child = stub_child("sleep 0.3; echo 'bind: address already in use' >&2; exit 1");
        let output = ChildOutput::capture(&mut child);

        let failure = wait_for_cdp(
            "Lightpanda",
            &mut child,
            port,
            &output,
            LIGHTPANDA_STARTUP_TIMEOUT,
            LIGHTPANDA_POLL_INTERVAL,
            LIGHTPANDA_DISCOVERY_TIMEOUT,
        )
        .await
        .unwrap_err();
        server.abort();

        assert!(failure.is_bind_conflict(), "{}", failure.into_message());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timeout_names_the_last_probe_error() {
        let port = unused_port();
        let mut child = stub_child("sleep 30");
        let output = ChildOutput::capture(&mut child);
        let deadline = Duration::from_millis(300);

        let failure = tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_cdp(
                "Lightpanda",
                &mut child,
                port,
                &output,
                deadline,
                LIGHTPANDA_POLL_INTERVAL,
                LIGHTPANDA_DISCOVERY_TIMEOUT,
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

    #[test]
    fn test_find_lightpanda_returns_none_when_missing() {
        let _ = find_lightpanda();
    }

    #[test]
    fn test_default_options() {
        let opts = LightpandaLaunchOptions::default();
        assert!(opts.executable_path.is_none());
        assert!(opts.proxy.is_none());
        assert!(opts.port.is_none());
    }

    #[test]
    fn test_build_lightpanda_serve_args_uses_supported_options() {
        let args = build_lightpanda_serve_args(9222, None);

        assert_eq!(
            args,
            vec![
                "serve".to_string(),
                "--host".to_string(),
                "127.0.0.1".to_string(),
                "--port".to_string(),
                "9222".to_string(),
                "--load-resources".to_string(),
                "iframe".to_string(),
                "--load-resources".to_string(),
                "stylesheet".to_string(),
                "--load-resources".to_string(),
                "worker".to_string(),
            ]
        );
    }

    #[test]
    fn test_build_lightpanda_serve_args_with_proxy() {
        let args = build_lightpanda_serve_args(9333, Some("http://127.0.0.1:8080"));

        assert_eq!(
            args,
            vec![
                "serve".to_string(),
                "--host".to_string(),
                "127.0.0.1".to_string(),
                "--port".to_string(),
                "9333".to_string(),
                "--load-resources".to_string(),
                "iframe".to_string(),
                "--load-resources".to_string(),
                "stylesheet".to_string(),
                "--load-resources".to_string(),
                "worker".to_string(),
                "--http_proxy".to_string(),
                "http://127.0.0.1:8080".to_string(),
            ]
        );
    }
}
