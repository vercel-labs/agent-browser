//! Check security posture: encryption key presence / permissions, saved
//! state file age, and the optional action policy file.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use super::{Check, Status};
use crate::native::policy::ActionPolicy;
use crate::native::state::{get_sessions_dir, get_state_dir};

pub(super) fn check(checks: &mut Vec<Check>, action_policy: Option<&str>) {
    let category = "Security";

    let key_env = env::var("AGENT_BROWSER_ENCRYPTION_KEY").ok();
    let key_file = get_state_dir().join(".encryption-key");
    if let Some(hex) = &key_env {
        if hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            checks.push(Check::new(
                "security.encryption_key",
                category,
                Status::Pass,
                "AGENT_BROWSER_ENCRYPTION_KEY set (64-char hex)",
            ));
        } else {
            checks.push(
                Check::new(
                    "security.encryption_key",
                    category,
                    Status::Fail,
                    "AGENT_BROWSER_ENCRYPTION_KEY is not a 64-char hex string",
                )
                .with_fix("export AGENT_BROWSER_ENCRYPTION_KEY=$(openssl rand -hex 32)"),
            );
        }
    } else if key_file.exists() {
        let mut msg = format!("Encryption key file present: {}", key_file.display());
        let mut status = Status::Pass;
        let mut fix: Option<String> = None;
        #[cfg(unix)]
        if let Ok(meta) = fs::metadata(&key_file) {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                status = Status::Warn;
                msg = format!(
                    "Encryption key file is too permissive ({:o}): {}",
                    mode,
                    key_file.display()
                );
                fix = Some(format!("chmod 600 {}", key_file.display()));
            }
        }
        let mut check = Check::new("security.encryption_key", category, status, msg);
        if let Some(f) = fix {
            check = check.with_fix(f);
        }
        checks.push(check);
    } else {
        checks.push(
            Check::new(
                "security.encryption_key",
                category,
                Status::Info,
                "No encryption key set (will be auto-generated on first auth save)",
            )
            .with_fix("export AGENT_BROWSER_ENCRYPTION_KEY=$(openssl rand -hex 32)"),
        );
    }

    let sessions_dir = get_sessions_dir();
    if sessions_dir.exists() {
        let expire_days = env::var("AGENT_BROWSER_STATE_EXPIRE_DAYS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(30);
        let cutoff = SystemTime::now()
            .checked_sub(Duration::from_secs(expire_days * 86_400))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut total = 0usize;
        let mut old = 0usize;
        if let Ok(entries) = fs::read_dir(&sessions_dir) {
            for entry in entries.flatten() {
                if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    total += 1;
                    if let Ok(meta) = entry.metadata() {
                        if let Ok(modified) = meta.modified() {
                            if modified < cutoff {
                                old += 1;
                            }
                        }
                    }
                }
            }
        }
        if total == 0 {
            checks.push(Check::new(
                "security.state_count",
                category,
                Status::Info,
                "No saved state files",
            ));
        } else if old > 0 {
            checks.push(
                Check::new(
                    "security.state_count",
                    category,
                    Status::Warn,
                    format!(
                        "{} state file(s) older than {} days ({} total)",
                        old, expire_days, total
                    ),
                )
                .with_fix(format!(
                    "agent-browser state clean --older-than {}",
                    expire_days
                )),
            );
        } else {
            checks.push(Check::new(
                "security.state_count",
                category,
                Status::Pass,
                format!("{} saved state file(s)", total),
            ));
        }
    }

    if let Some(policy_path) = configured_policy_path(action_policy, |name| env::var(name).ok()) {
        checks.push(check_action_policy_path(&policy_path));
    }
}

fn configured_policy_path(
    action_policy: Option<&str>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    action_policy
        .map(str::to_string)
        .or_else(|| lookup("AGENT_BROWSER_ACTION_POLICY"))
        .or_else(|| lookup("AGENT_BROWSER_POLICY"))
}

fn check_action_policy_path(policy_path: &str) -> Check {
    let category = "Security";
    let p = PathBuf::from(policy_path);
    if !p.exists() {
        return Check::new(
            "security.action_policy",
            category,
            Status::Fail,
            format!(
                "AGENT_BROWSER_ACTION_POLICY points to missing file: {}",
                policy_path
            ),
        )
        .with_fix("update or unset AGENT_BROWSER_ACTION_POLICY");
    }
    match ActionPolicy::load(policy_path) {
        Ok(_) => Check::new(
            "security.action_policy",
            category,
            Status::Pass,
            format!("Action policy: {}", policy_path),
        ),
        Err(e) => Check::new(
            "security.action_policy",
            category,
            Status::Fail,
            format!("Action policy: {}: {}", policy_path, e),
        )
        .with_fix(format!("edit {}", policy_path)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_policy_unknown_key_fails_doctor() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("policy.json");
        fs::write(&file, r#"{"default":"allow","dney":["click"]}"#).unwrap();

        let policy_check = check_action_policy_path(file.to_str().unwrap());
        assert_eq!(policy_check.status, Status::Fail);
        assert!(policy_check.message.contains("unknown field"));
    }

    #[test]
    fn legacy_policy_env_fallback_matches_seed() {
        let legacy =
            |name: &str| (name == "AGENT_BROWSER_POLICY").then(|| "legacy.json".to_string());
        assert_eq!(
            configured_policy_path(None, legacy).as_deref(),
            Some("legacy.json")
        );
        let both = |name: &str| match name {
            "AGENT_BROWSER_ACTION_POLICY" => Some("new.json".to_string()),
            "AGENT_BROWSER_POLICY" => Some("old.json".to_string()),
            _ => None,
        };
        assert_eq!(
            configured_policy_path(None, both).as_deref(),
            Some("new.json")
        );
    }
}
