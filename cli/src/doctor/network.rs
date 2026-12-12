//! Probe reachability of the Chrome for Testing CDN, AI Gateway (if
//! configured), and the currently-selected provider endpoint. Each probe
//! has a 3-second timeout.

use std::env;
use std::time::{Duration, Instant};

use super::helpers::env_var_present;
use super::{Check, Status};

pub(super) fn check(checks: &mut Vec<Check>) {
    let category = "Network";

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            checks.push(Check::new(
                "net.runtime",
                category,
                Status::Fail,
                format!("Could not start tokio runtime for probes: {}", e),
            ));
            return;
        }
    };

    let trust = crate::tls::process_options();
    let client =
        match crate::tls::apply_to_reqwest(reqwest::Client::builder(), &trust).and_then(|builder| {
            builder
                .user_agent(format!("agent-browser/{}", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(3))
                .connect_timeout(Duration::from_secs(3))
                .build()
                .map_err(|e| e.to_string())
        }) {
            Ok(c) => c,
            Err(e) => {
                checks.push(Check::new(
                    "net.client",
                    category,
                    Status::Fail,
                    format!("Could not build HTTP client: {}", e),
                ));
                return;
            }
        };

    checks.push(Check::new(
        "net.trust_store",
        category,
        Status::Info,
        format!("TLS roots: {}", crate::tls::describe(&trust)),
    ));

    let chrome_url =
        "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";
    probe_url(
        &rt,
        &client,
        checks,
        category,
        "net.chrome_cdn",
        chrome_url,
        "Chrome for Testing CDN",
    );

    if let Some(url) = ai_gateway_probe_url() {
        probe_url(
            &rt,
            &client,
            checks,
            category,
            "net.ai_gateway",
            &url,
            "AI Gateway",
        );
    }

    if let Ok(provider) = env::var("AGENT_BROWSER_PROVIDER") {
        let url: Option<String> = match provider.to_lowercase().as_str() {
            "browserbase" => Some("https://api.browserbase.com".to_string()),
            "browserless" => Some(
                env::var("BROWSERLESS_API_URL")
                    .unwrap_or_else(|_| "https://production-sfo.browserless.io".to_string()),
            ),
            "browseruse" | "browser-use" => Some("https://api.browser-use.com".to_string()),
            "kernel" => Some(
                env::var("KERNEL_ENDPOINT")
                    .unwrap_or_else(|_| "https://api.onkernel.com".to_string()),
            ),
            _ => None,
        };
        if let Some(url) = url {
            probe_url(
                &rt,
                &client,
                checks,
                category,
                "net.provider",
                &url,
                &format!("Provider {}", provider),
            );
        }
    }
}

/// Endpoint the AI Gateway probe targets, or `None` when no usable key is
/// configured. A blank key counts as unset, matching the provider report, so it
/// does not schedule a probe that is guaranteed to fail.
/// Chat uses Atlas Cloud only when the AI Gateway key is unset and an Atlas
/// Cloud key is set, so the probe follows the same selection.
fn ai_gateway_probe_url() -> Option<String> {
    if env_var_present("AI_GATEWAY_API_KEY") {
        return Some(
            env::var("AI_GATEWAY_URL")
                .unwrap_or_else(|_| "https://ai-gateway.vercel.sh".to_string()),
        );
    }
    if env_var_present("ATLASCLOUD_API_KEY") {
        return Some(
            env::var("ATLASCLOUD_API_BASE")
                .unwrap_or_else(|_| "https://api.atlascloud.ai".to_string()),
        );
    }
    None
}

fn probe_url(
    rt: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    checks: &mut Vec<Check>,
    category: &'static str,
    id: &'static str,
    url: &str,
    label: &str,
) {
    let started = Instant::now();
    let result = rt.block_on(async { client.head(url).send().await });
    let elapsed_ms = started.elapsed().as_millis();
    match result {
        Ok(resp) => {
            let status = resp.status();
            if status.is_success() || status.is_redirection() || status.as_u16() == 405 {
                checks.push(Check::new(
                    id,
                    category,
                    Status::Pass,
                    format!(
                        "{} reachable ({}ms, HTTP {})",
                        label,
                        elapsed_ms,
                        status.as_u16()
                    ),
                ));
            } else {
                checks.push(Check::new(
                    id,
                    category,
                    Status::Warn,
                    format!(
                        "{} returned HTTP {} after {}ms",
                        label,
                        status.as_u16(),
                        elapsed_ms
                    ),
                ));
            }
        }
        Err(e) => {
            checks.push(
                Check::new(
                    id,
                    category,
                    Status::Fail,
                    format!("{} unreachable after {}ms: {}", label, elapsed_ms, e),
                )
                .with_fix("check network connectivity / firewall / proxy settings"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::EnvGuard;

    const VARS: &[&str] = &[
        "AI_GATEWAY_API_KEY",
        "AI_GATEWAY_URL",
        "ATLASCLOUD_API_KEY",
        "ATLASCLOUD_API_BASE",
    ];

    /// A missing, empty, or whitespace-only key must not schedule a probe, so
    /// the network report agrees with the provider report that chat is unset.
    #[test]
    fn blank_gateway_key_does_not_schedule_the_probe() {
        for value in [None, Some(""), Some("   ")] {
            let guard = EnvGuard::new(VARS);
            guard.remove("AI_GATEWAY_URL");
            guard.remove("ATLASCLOUD_API_KEY");
            match value {
                Some(v) => guard.set("AI_GATEWAY_API_KEY", v),
                None => guard.remove("AI_GATEWAY_API_KEY"),
            }
            assert_eq!(
                ai_gateway_probe_url(),
                None,
                "key {:?} must not schedule the AI Gateway probe",
                value
            );
        }
    }

    #[test]
    fn present_gateway_key_schedules_the_probe_at_the_configured_url() {
        let guard = EnvGuard::new(VARS);
        guard.set("AI_GATEWAY_API_KEY", "gw_test");
        guard.set("ATLASCLOUD_API_KEY", "atlas_test");
        guard.set("AI_GATEWAY_URL", "http://127.0.0.1:9/gateway");
        assert_eq!(
            ai_gateway_probe_url().as_deref(),
            Some("http://127.0.0.1:9/gateway")
        );
    }

    #[test]
    fn atlas_cloud_key_alone_schedules_the_probe_at_the_atlas_base() {
        let guard = EnvGuard::new(VARS);
        guard.remove("AI_GATEWAY_API_KEY");
        guard.remove("AI_GATEWAY_URL");
        guard.set("ATLASCLOUD_API_KEY", "atlas_test");
        guard.remove("ATLASCLOUD_API_BASE");
        assert_eq!(
            ai_gateway_probe_url().as_deref(),
            Some("https://api.atlascloud.ai")
        );
        guard.set("ATLASCLOUD_API_BASE", "http://127.0.0.1:9/atlas");
        assert_eq!(
            ai_gateway_probe_url().as_deref(),
            Some("http://127.0.0.1:9/atlas")
        );
        guard.set("ATLASCLOUD_API_KEY", " ");
        assert_eq!(ai_gateway_probe_url(), None);
    }
}
