use serde_json::{json, Value};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use super::backend::whole;
use crate::native::connect::Endpoint;
use crate::native::webdriver::client::WebDriverClient;
use crate::tls::TrustOptions;

const APPIUM_DEFAULT_PORT: u16 = 4723;
const APPIUM_STARTUP_TIMEOUT_SECS: u64 = 30;
const STATUS_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub struct AppiumManager {
    /// The server this manager started, or `None` when it attached to one it does not own.
    appium_process: Option<Child>,
    pub device_udid: Option<String>,
}

impl AppiumManager {
    /// Connects to a running Appium server or starts one, returning the server
    /// endpoint so the caller can open the WebDriver session.
    pub async fn connect_or_launch(device_udid: Option<&str>) -> Result<(Self, Endpoint), String> {
        let port = APPIUM_DEFAULT_PORT;
        let endpoint = Endpoint::parse(&port.to_string(), Vec::new(), TrustOptions::default())?;

        let startup_timeout = Duration::from_secs(APPIUM_STARTUP_TIMEOUT_SECS);
        if let Ok(Ok(_)) =
            tokio::time::timeout(STATUS_PROBE_TIMEOUT, WebDriverClient::status(&endpoint)).await
        {
            WebDriverClient::wait_until_ready(&endpoint, startup_timeout)
                .await
                .map_err(|error| format!("driver_failed_to_start: Appium is not ready: {error}"))?;
            return Ok((
                Self {
                    appium_process: None,
                    device_udid: device_udid.map(String::from),
                },
                endpoint,
            ));
        }

        let child = launch_appium(port)?;
        let mut manager = Self {
            appium_process: Some(child),
            device_udid: device_udid.map(String::from),
        };
        if let Err(error) = WebDriverClient::wait_until_ready(&endpoint, startup_timeout).await {
            manager.kill_process();
            return Err(format!(
                "driver_failed_to_start: Appium failed to become ready: {error}"
            ));
        }

        Ok((manager, endpoint))
    }

    pub fn build_ios_capabilities(
        device_udid: Option<&str>,
        device_name: Option<&str>,
        platform_version: Option<&str>,
    ) -> Value {
        let mut caps = json!({
            "platformName": "iOS",
            "appium:automationName": "XCUITest",
            "browserName": "Safari",
            "appium:noReset": true,
        });

        if let Some(name) = device_name {
            caps["appium:deviceName"] = json!(name);
        } else {
            caps["appium:deviceName"] = json!("iPhone");
        }

        if let Some(ver) = platform_version {
            caps["appium:platformVersion"] = json!(ver);
        }

        if let Some(udid) = device_udid {
            caps["appium:udid"] = json!(udid);
        }

        caps
    }

    pub async fn tap(client: &WebDriverClient, x: f64, y: f64) -> Result<(), String> {
        let (x, y) = (whole(x)?, whole(y)?);
        let actions = json!({
            "actions": [{
                "type": "pointer",
                "id": "finger1",
                "parameters": { "pointerType": "touch" },
                "actions": [
                    { "type": "pointerMove", "duration": 0, "x": x, "y": y },
                    { "type": "pointerDown", "button": 0 },
                    { "type": "pause", "duration": 100 },
                    { "type": "pointerUp", "button": 0 },
                ]
            }]
        });
        client.execute_actions(&actions).await
    }

    pub async fn swipe(
        client: &WebDriverClient,
        start_x: f64,
        start_y: f64,
        end_x: f64,
        end_y: f64,
        duration_ms: u64,
    ) -> Result<(), String> {
        let start = (whole(start_x)?, whole(start_y)?);
        let end = (whole(end_x)?, whole(end_y)?);
        let actions = json!({
            "actions": [{
                "type": "pointer",
                "id": "finger1",
                "parameters": { "pointerType": "touch" },
                "actions": [
                    { "type": "pointerMove", "duration": 0, "x": start.0, "y": start.1 },
                    { "type": "pointerDown", "button": 0 },
                    { "type": "pointerMove", "duration": duration_ms, "x": end.0, "y": end.1 },
                    { "type": "pointerUp", "button": 0 },
                ]
            }]
        });
        client.execute_actions(&actions).await
    }

    fn kill_process(&mut self) {
        if let Some(mut child) = self.appium_process.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Whether this manager started the Appium server it talks to.
    pub fn owns_process(&self) -> bool {
        self.appium_process.is_some()
    }

    /// Whether the Appium server this manager started has exited. An attached server is never ours.
    pub fn has_exited(&mut self) -> bool {
        match self.appium_process.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(Some(_))),
            None => false,
        }
    }
}

impl Drop for AppiumManager {
    fn drop(&mut self) {
        self.kill_process();
    }
}

fn launch_appium(port: u16) -> Result<Child, String> {
    // Try npx appium first, then direct appium
    let result = Command::new("npx")
        .args(["appium", "--relaxed-security", "--port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();

    match result {
        Ok(child) => Ok(child),
        Err(_) => Command::new("appium")
            .args(["--relaxed-security", "--port", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => {
                    "driver_not_installed: Appium not found. Install it with: npm install -g appium"
                        .to_string()
                }
                _ => format!("driver_failed_to_start: Failed to launch Appium: {error}"),
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_appium_constants() {
        assert_eq!(APPIUM_DEFAULT_PORT, 4723);
        assert_eq!(APPIUM_STARTUP_TIMEOUT_SECS, 30);
    }

    #[test]
    fn test_ios_capabilities_use_vendor_prefix() {
        let caps = AppiumManager::build_ios_capabilities(
            Some("TEST-UDID-123"),
            Some("iPhone 16 Pro"),
            Some("18.5"),
        );

        // W3C standard capabilities must NOT have vendor prefix
        assert!(caps.get("platformName").is_some());
        assert!(caps.get("browserName").is_some());

        // Non-standard capabilities MUST have appium: vendor prefix
        assert!(caps.get("appium:automationName").is_some());
        assert!(caps.get("appium:noReset").is_some());
        assert!(caps.get("appium:deviceName").is_some());
        assert!(caps.get("appium:platformVersion").is_some());
        assert!(caps.get("appium:udid").is_some());

        // Must NOT have unprefixed non-standard capabilities
        assert!(caps.get("automationName").is_none());
        assert!(caps.get("noReset").is_none());
        assert!(caps.get("deviceName").is_none());
        assert!(caps.get("udid").is_none());
    }
}
