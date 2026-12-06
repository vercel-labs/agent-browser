use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use crate::native::connect::Endpoint;
use crate::native::webdriver::client::WebDriverClient;
use crate::tls::TrustOptions;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

pub struct DriverProcess {
    child: Child,
    /// True when the browser was launched without a window.
    pub headless: bool,
}

impl DriverProcess {
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Whether the spawned driver has exited, so a command can stop before its own timeout.
    pub fn has_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }
}

impl Drop for DriverProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A desktop browser automated through a WebDriver server the daemon spawns
/// on this machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalDriver {
    Safari,
    Ladybird,
}

impl LocalDriver {
    /// Maps a lowercase `--provider` name to its local driver.
    pub fn from_provider(provider: &str) -> Option<Self> {
        match provider {
            "safari" => Some(Self::Safari),
            "ladybird" => Some(Self::Ladybird),
            _ => None,
        }
    }

    /// The provider name, which is also the engine name and WebDriver `browserName`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Safari => "safari",
            Self::Ladybird => "ladybird",
        }
    }

    /// The browser name used in user-facing messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::Safari => "Safari",
            Self::Ladybird => "Ladybird",
        }
    }

    fn find(self) -> Option<PathBuf> {
        let candidates: &[&str] = match self {
            Self::Safari => &["/usr/bin/safaridriver"],
            Self::Ladybird => &[
                "/opt/ladybird/bin/ladybird-driver",
                "/Applications/Ladybird.app/Contents/MacOS/ladybird-driver",
                "/opt/ladybird/bin/WebDriver",
                "/Applications/Ladybird.app/Contents/MacOS/WebDriver",
            ],
        };
        if let Some(path) = candidates.iter().map(PathBuf::from).find(|p| p.exists()) {
            return Some(path);
        }

        let which_path = |bin: &str| -> Option<PathBuf> {
            let output = Command::new("which").arg(bin).output().ok()?;
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            (output.status.success() && !path.is_empty()).then(|| PathBuf::from(path))
        };
        match self {
            Self::Safari => which_path("safaridriver"),
            Self::Ladybird => which_path("ladybird-driver").or_else(|| {
                let dir = which_path("ladybird")?.canonicalize().ok()?;
                let parent = dir.parent()?;
                ["ladybird-driver", "WebDriver"]
                    .into_iter()
                    .map(|name| parent.join(name))
                    .find(|p| p.exists())
            }),
        }
    }

    /// Spawns the browser's WebDriver server on `port` and waits for its
    /// status endpoint to report ready. `headless` applies to Ladybird only;
    /// Safari always runs headed.
    pub async fn launch(
        self,
        port: u16,
        headless: bool,
    ) -> Result<(DriverProcess, Endpoint), String> {
        let driver_path = self.find().ok_or(match self {
            Self::Safari => "safaridriver not found. Safari WebDriver requires macOS with Safari.",
            Self::Ladybird => {
                "Ladybird WebDriver not found. Install Ladybird from https://ladybird.org/download/"
            }
        })?;
        let endpoint = Endpoint::parse(&port.to_string(), Vec::new(), TrustOptions::default())?;

        let headless = headless && self == Self::Ladybird;
        let mut command = Command::new(&driver_path);
        command.arg("--port").arg(port.to_string());
        if headless {
            command.arg("--headless");
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to launch {} WebDriver: {}", self.label(), e))?;

        let mut process = DriverProcess { child, headless };
        tokio::select! {
            biased;
            exited = wait_for_exit(&mut process.child) => {
                process.kill();
                return match exited {
                    Ok(status) => Err(format!(
                        "{} WebDriver exited before it was ready ({status})",
                        self.label()
                    )),
                    Err(error) => Err(format!(
                        "Failed to check {} WebDriver process: {error}",
                        self.label()
                    )),
                };
            }
            ready = WebDriverClient::wait_until_ready(&endpoint, STARTUP_TIMEOUT) => {
                if let Err(error) = ready {
                    process.kill();
                    return Err(format!(
                        "{} WebDriver failed to start: {error}",
                        self.label()
                    ));
                }
            }
        }

        Ok((process, endpoint))
    }
}

async fn wait_for_exit(child: &mut Child) -> std::io::Result<std::process::ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => tokio::time::sleep(EXIT_POLL_INTERVAL).await,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_safaridriver() {
        // Only check on macOS
        if cfg!(target_os = "macos") {
            let result = LocalDriver::Safari.find();
            // Don't assert Some since it may not be enabled
            if let Some(path) = result {
                assert!(path.exists());
            }
        }
    }
}
