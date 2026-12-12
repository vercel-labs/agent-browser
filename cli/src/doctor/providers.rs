//! Check remote browser providers: API key presence for Browserless,
//! Browserbase, Browser Use, Kernel, AgentCore (AWS), Appium for iOS, Safari
//! on macOS, and the AI Gateway chat key. Info-level unless the provider is
//! selected via `AGENT_BROWSER_PROVIDER`.

use std::env;

use super::helpers::{env_var_present, which_exists};
use super::{Check, Status};

/// Map a configured provider name to the id of the check it selects. The
/// runtime matches built-in providers exactly and treats anything else as a
/// plugin name, so only the documented `browser-use` alias is folded onto the
/// `browseruse` check id; an id like `browser-base` stays a plugin name.
fn selected_provider_id(name: &str) -> String {
    match name.trim().to_lowercase().as_str() {
        "browser-use" => "browseruse".to_string(),
        other => other.to_string(),
    }
}

pub(super) fn check(checks: &mut Vec<Check>) {
    let category = "Providers";

    let active = env::var("AGENT_BROWSER_PROVIDER").ok();
    let normalized = active
        .as_ref()
        .map(|s| selected_provider_id(s))
        .unwrap_or_default();

    let active_status = |provider: &str, ok: bool| -> Status {
        if normalized == provider {
            if ok {
                Status::Pass
            } else {
                Status::Fail
            }
        } else {
            Status::Info
        }
    };

    let providers: &[(&str, &[&str], &str)] = &[
        ("browserless", &["BROWSERLESS_API_KEY"], "Browserless"),
        ("browserbase", &["BROWSERBASE_API_KEY"], "Browserbase"),
        ("browseruse", &["BROWSER_USE_API_KEY"], "Browser Use"),
        ("kernel", &["KERNEL_API_KEY"], "Kernel"),
    ];

    for (id, env_keys, label) in providers {
        let present = env_keys.iter().any(|k| env_var_present(k));
        let provider_id = *id;
        let status = active_status(provider_id, present);
        let msg = if present {
            format!("{}: API key present", label)
        } else {
            format!("{}: {} not set", label, env_keys.join(" / "))
        };
        let mut check = Check::new(format!("providers.{}", provider_id), category, status, msg);
        if status == Status::Fail {
            check = check.with_fix(format!(
                "set {} (or unset AGENT_BROWSER_PROVIDER)",
                env_keys.first().copied().unwrap_or("")
            ));
        }
        checks.push(check);
    }

    let aws_present = env_var_present("AWS_ACCESS_KEY_ID")
        || env_var_present("AWS_PROFILE")
        || env_var_present("AWS_SESSION_TOKEN");
    let agentcore_status = active_status("agentcore", aws_present);
    let mut agentcore_check = Check::new(
        "providers.agentcore",
        category,
        agentcore_status,
        if aws_present {
            "AgentCore: AWS credentials resolvable".to_string()
        } else {
            "AgentCore: no AWS credentials in env (AWS_ACCESS_KEY_ID / AWS_PROFILE)".to_string()
        },
    );
    if agentcore_status == Status::Fail {
        agentcore_check = agentcore_check
            .with_fix("export AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY or AWS_PROFILE");
    }
    checks.push(agentcore_check);

    if normalized == "ios" {
        if which_exists("appium") {
            checks.push(Check::new(
                "providers.ios",
                category,
                Status::Pass,
                "iOS: appium binary on PATH",
            ));
        } else {
            checks.push(
                Check::new(
                    "providers.ios",
                    category,
                    Status::Fail,
                    "iOS: appium binary not found on PATH",
                )
                .with_fix("npm install -g appium && appium driver install xcuitest"),
            );
        }
    }

    if cfg!(target_os = "macos") {
        let safari = normalized == "safari";
        let status = |installed: bool| {
            if safari && !installed {
                Status::Fail
            } else if safari {
                Status::Pass
            } else {
                Status::Info
            }
        };
        let mut check = match crate::native::webdriver::driver::LocalDriver::Safari.find() {
            Some(path) => Check::new(
                "providers.safari",
                category,
                status(true),
                format!(
                    "Safari: safaridriver at {}; Allow Remote Automation is checked at launch",
                    path.display()
                ),
            ),
            None => Check::new(
                "providers.safari",
                category,
                status(false),
                "Safari: safaridriver not found",
            ),
        };
        if safari && check.status == Status::Fail {
            check = check.with_fix(
                "safaridriver ships with macOS; run 'safaridriver --enable' to allow automation",
            );
        }
        checks.push(check);
    }

    let gateway_key_present = env_var_present("AI_GATEWAY_API_KEY");
    let atlas_key_present = env_var_present("ATLASCLOUD_API_KEY");
    if gateway_key_present || atlas_key_present {
        let name = if gateway_key_present {
            "AI_GATEWAY_API_KEY"
        } else {
            "ATLASCLOUD_API_KEY"
        };
        checks.push(Check::new(
            "providers.chat",
            category,
            Status::Info,
            format!("{} present (chat enabled)", name),
        ));
    } else {
        checks.push(
            Check::new(
                "providers.chat",
                category,
                Status::Info,
                "AI_GATEWAY_API_KEY or ATLASCLOUD_API_KEY not set",
            )
            .with_fix("export AI_GATEWAY_API_KEY=gw_..."),
        );
    }

    if let Some(active) = active {
        checks.push(Check::new(
            "providers.active",
            category,
            Status::Info,
            format!("AGENT_BROWSER_PROVIDER = {}", active),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::EnvGuard;

    /// Every variable this module reads; each test starts from all of them
    /// cleared, so the result does not depend on the host environment.
    const VARS: &[&str] = &[
        "AGENT_BROWSER_PROVIDER",
        "BROWSERLESS_API_KEY",
        "BROWSERBASE_API_KEY",
        "BROWSER_USE_API_KEY",
        "KERNEL_API_KEY",
        "AI_GATEWAY_API_KEY",
        "ATLASCLOUD_API_KEY",
        "AWS_ACCESS_KEY_ID",
        "AWS_PROFILE",
        "AWS_SESSION_TOKEN",
    ];

    fn run_check(apply: impl FnOnce(&EnvGuard)) -> Vec<Check> {
        let guard = EnvGuard::new(VARS);
        for name in VARS {
            guard.remove(name);
        }
        apply(&guard);
        let mut checks = Vec::new();
        check(&mut checks);
        checks
    }

    fn find<'a>(checks: &'a [Check], id: &str) -> &'a Check {
        checks
            .iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("missing check {}", id))
    }

    #[test]
    fn hyphenated_browser_use_provider_without_key_fails() {
        let checks = run_check(|env| env.set("AGENT_BROWSER_PROVIDER", "browser-use"));
        let browser_use = find(&checks, "providers.browseruse");
        assert_eq!(browser_use.status, Status::Fail);
        assert_eq!(
            browser_use.message,
            "Browser Use: BROWSER_USE_API_KEY not set"
        );
        // The guidance names the variable as the user set it, not the
        // internal `browseruse` check id.
        assert_eq!(
            browser_use.fix.as_deref(),
            Some("set BROWSER_USE_API_KEY (or unset AGENT_BROWSER_PROVIDER)")
        );
        // Providers that are not selected stay informational.
        assert_eq!(find(&checks, "providers.browserbase").status, Status::Info);
    }

    #[test]
    fn hyphenated_browser_use_provider_with_key_passes() {
        let checks = run_check(|env| {
            env.set("AGENT_BROWSER_PROVIDER", "browser-use");
            env.set("BROWSER_USE_API_KEY", "bu_test");
        });
        assert_eq!(find(&checks, "providers.browseruse").status, Status::Pass);
    }

    #[test]
    fn legacy_browser_use_id_still_matches() {
        let checks = run_check(|env| env.set("AGENT_BROWSER_PROVIDER", "BrowserUse"));
        assert_eq!(find(&checks, "providers.browseruse").status, Status::Fail);
    }

    #[test]
    fn plugin_name_with_a_dash_does_not_select_a_builtin_check() {
        // The runtime treats `browser-base` as a plugin name, not as the
        // built-in browserbase provider, so it must not select that check.
        let checks = run_check(|env| {
            env.set("AGENT_BROWSER_PROVIDER", "browser-base");
            env.set("BROWSERBASE_API_KEY", "bb_test");
        });
        assert_eq!(find(&checks, "providers.browserbase").status, Status::Info);

        let checks = run_check(|env| env.set("AGENT_BROWSER_PROVIDER", "browser-base"));
        assert_eq!(find(&checks, "providers.browserbase").status, Status::Info);
    }

    #[test]
    fn empty_or_blank_browser_use_key_counts_as_unset() {
        for value in ["", "   "] {
            let checks = run_check(|env| {
                env.set("AGENT_BROWSER_PROVIDER", "browser-use");
                env.set("BROWSER_USE_API_KEY", value);
            });
            assert_eq!(
                find(&checks, "providers.browseruse").status,
                Status::Fail,
                "key {:?} must not count as present",
                value
            );
        }
    }

    #[test]
    fn empty_browserbase_key_is_not_present() {
        let checks = run_check(|env| {
            env.set("AGENT_BROWSER_PROVIDER", "browserbase");
            env.set("BROWSERBASE_API_KEY", "");
        });
        let browserbase = find(&checks, "providers.browserbase");
        assert_eq!(browserbase.status, Status::Fail);
        assert_eq!(
            browserbase.message,
            "Browserbase: BROWSERBASE_API_KEY not set"
        );
    }

    #[test]
    fn blank_aws_and_chat_keys_count_as_unset() {
        let checks = run_check(|env| {
            env.set("AGENT_BROWSER_PROVIDER", "agentcore");
            env.set("AWS_PROFILE", " ");
            env.set("AI_GATEWAY_API_KEY", "");
            env.set("ATLASCLOUD_API_KEY", " ");
        });
        assert_eq!(find(&checks, "providers.agentcore").status, Status::Fail);
        let chat = find(&checks, "providers.chat");
        assert_eq!(chat.status, Status::Info);
        // The chat command reads the key itself, so doctor only reports that
        // no usable key is configured.
        assert_eq!(
            chat.message,
            "AI_GATEWAY_API_KEY or ATLASCLOUD_API_KEY not set"
        );
        assert_eq!(
            chat.fix.as_deref(),
            Some("export AI_GATEWAY_API_KEY=gw_...")
        );
    }

    #[test]
    fn atlas_cloud_key_enables_chat_only_when_gateway_key_is_unset() {
        let checks = run_check(|env| env.set("ATLASCLOUD_API_KEY", "atlas_test"));
        let chat = find(&checks, "providers.chat");
        assert_eq!(chat.message, "ATLASCLOUD_API_KEY present (chat enabled)");

        let checks = run_check(|env| {
            env.set("AI_GATEWAY_API_KEY", "gw_test");
            env.set("ATLASCLOUD_API_KEY", "atlas_test");
        });
        let chat = find(&checks, "providers.chat");
        assert_eq!(chat.message, "AI_GATEWAY_API_KEY present (chat enabled)");
    }
}
