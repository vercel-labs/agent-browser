//! Remembers that a session drives a browser agent-browser did not launch.
//!
//! `--cdp`, `--auto-connect` and `--provider` reach a daemon through the
//! environment of the command that starts it, not through the session. After a
//! daemon restart (an upgrade, a killed process) the next command names none
//! of them, so the session would launch a local browser and answer there
//! instead of the browser the caller attached to (#2780). A browser that
//! refuses the attach leaves the same gap, because the failed launch rolls the
//! connection setting back before the refusal is reported (#2976).
//!
//! Only how the session attached is persisted, never the endpoint or the
//! headers, which can carry credentials. A launch that would replace the
//! attachment is refused with [`ATTACH_REQUIRED_PREFIX`], unless the caller
//! resets the connection on purpose ([`LocalLaunch::Requested`]). `close`
//! clears the record, and so does a switch back to a local browser, which is
//! how a session stops driving the browser it attached to. Writes are atomic
//! (temp file + rename) and owner-only, like the tab binding.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::session_files::SessionFile;
use crate::session_settings::Connection;

/// Stable machine-readable prefix for "this session is attached to a browser
/// it does not launch".
pub const ATTACH_REQUIRED_PREFIX: &str = "attach_required:";

/// How a session attached to a browser it does not launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "via")]
pub enum AttachVia {
    Cdp,
    AutoConnect,
    Provider { name: String },
}

impl AttachVia {
    /// The flag that attached the session.
    fn flag(&self) -> &'static str {
        match self {
            AttachVia::Cdp => "--cdp",
            AttachVia::AutoConnect => "--auto-connect",
            AttachVia::Provider { .. } => "--provider",
        }
    }

    /// The flag that attaches the session the same way again, with its argument.
    fn usage(&self) -> String {
        match self {
            AttachVia::Cdp => "--cdp <endpoint>".to_string(),
            AttachVia::AutoConnect => "--auto-connect".to_string(),
            AttachVia::Provider { name } => format!("--provider {}", name),
        }
    }
}

/// Path of the attach record for a session.
pub fn record_path(session: &str) -> PathBuf {
    SessionFile::Attach.path(session)
}

/// The error for a command that would launch a local browser for a session
/// attached to another one. It names both ways out: attach again, or close the
/// session before starting a local browser.
pub fn attach_required_error(session: &str, via: &AttachVia) -> String {
    format!(
        "{} session '{}' was set up to attach with {}, so this command would launch a local browser \
         instead. Run it again with {} to attach, or `agent-browser --session {} close` to end the \
         session",
        ATTACH_REQUIRED_PREFIX,
        session,
        via.flag(),
        via.usage(),
        session
    )
}

/// Load the attach record of a session. `Ok(None)` means the session is not
/// recorded as attached; `Err` means a record exists but cannot be read, which
/// callers must not treat as "launched a local browser".
pub fn load(session: &str) -> Result<Option<AttachVia>, String> {
    let path = record_path(session);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "cannot read attach record {}: {}",
                path.display(),
                e
            ))
        }
    };
    serde_json::from_str(&raw).map(Some).map_err(|e| {
        format!(
            "corrupt attach record {}: {} — delete the file to reset it",
            path.display(),
            e
        )
    })
}

/// Persist the attach record of a session.
pub fn save(session: &str, via: &AttachVia) -> Result<(), String> {
    let path = record_path(session);
    let raw =
        serde_json::to_string(via).map_err(|e| format!("cannot serialize attach record: {}", e))?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create socket dir {}: {}", dir.display(), e))?;
    }
    let tmp = path.with_extension(format!("attach.tmp.{}", std::process::id()));
    let write_result = (|| -> Result<(), String> {
        let mut options = fs::OpenOptions::new();
        // `create_new` refuses to open a file that already exists, so a stale
        // temp file or a symlink planted at that name is never followed and
        // truncated. The name carries this process's pid, so a collision only
        // comes from a crashed earlier run; that file is dropped and ours is
        // created afresh.
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&tmp) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                fs::remove_file(&tmp).map_err(|e| {
                    format!("cannot remove stale attach temp {}: {}", tmp.display(), e)
                })?;
                options
                    .open(&tmp)
                    .map_err(|e| format!("cannot create attach record {}: {}", tmp.display(), e))?
            }
            Err(e) => {
                return Err(format!(
                    "cannot create attach record {}: {}",
                    tmp.display(),
                    e
                ))
            }
        };
        file.write_all(raw.as_bytes())
            .map_err(|e| format!("cannot write attach record {}: {}", tmp.display(), e))?;
        file.sync_all()
            .map_err(|e| format!("cannot sync attach record {}: {}", tmp.display(), e))?;
        drop(file);
        fs::rename(&tmp, &path).map_err(|e| {
            format!(
                "cannot rename attach record {} to {}: {}",
                tmp.display(),
                path.display(),
                e
            )
        })
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

/// Remove the attach record of a session, so the next launch may start a local
/// browser (a `close` leaves the session free to do exactly that).
pub fn clear(session: &str) {
    let _ = fs::remove_file(record_path(session));
}

/// Sessions in the socket directory that keep an attach record. Read-only scan
/// of `{socket_dir}/*.attach`, used by `close --all` to end sessions whose
/// daemon is gone.
pub fn recorded_sessions() -> Vec<String> {
    let dir = crate::connection::get_socket_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut sessions: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".attach")
                .filter(|session| !session.is_empty())
                .map(str::to_string)
        })
        .collect();
    sessions.sort();
    sessions
}

/// Why a launch is for a local browser: the caller named no target at all, or
/// it reset the session's connection on purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalLaunch {
    /// The caller named no browser: the shape of a command that follows a
    /// daemon restart, which must not silently launch a local browser.
    Fallback,
    /// The caller reset the connection and means to switch back to a local
    /// browser (`--no-auto-connect`, `--cdp ""`, `-p ""`).
    Requested,
}

/// Whether a launch for `connection` would replace an attachment the session
/// made earlier. `Ok(())` allows the launch. A requested switch back to a local
/// browser is how a session stops being attached, so it is never refused;
/// only a fallback into a local browser is.
pub fn ensure_launch_keeps_attachment(
    session: &str,
    connection: &Connection,
    local: LocalLaunch,
) -> Result<(), String> {
    if !matches!(connection, Connection::Local) {
        return Ok(());
    }
    if local == LocalLaunch::Requested {
        // A requested switch back to a local browser ends the attachment, so
        // the record cannot stand in its way, readable or not.
        return Ok(());
    }
    match load(session)? {
        Some(via) => Err(attach_required_error(session, &via)),
        None => Ok(()),
    }
}

/// Records how the session is connected to `connection`, including a refused
/// attach that must not fall back to a local browser.
pub fn record_connection(session: &str, connection: &Connection) -> Result<(), String> {
    let via = match connection {
        Connection::Local => {
            clear(session);
            return Ok(());
        }
        Connection::Cdp(_) => AttachVia::Cdp,
        Connection::AutoConnect => AttachVia::AutoConnect,
        Connection::Provider(name) => AttachVia::Provider { name: name.clone() },
    };
    save(session, &via)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::EnvGuard;

    fn with_socket_dir<F: FnOnce()>(f: F) {
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_NAMESPACE",
        ]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        guard.remove("XDG_RUNTIME_DIR");
        guard.remove("AGENT_BROWSER_NAMESPACE");
        f();
    }

    #[test]
    fn test_record_round_trip() {
        with_socket_dir(|| {
            assert_eq!(load("attached"), Ok(None));
            save("attached", &AttachVia::Cdp).unwrap();
            assert_eq!(load("attached"), Ok(Some(AttachVia::Cdp)));
            save(
                "attached",
                &AttachVia::Provider {
                    name: "kernel".into(),
                },
            )
            .unwrap();
            assert_eq!(
                load("attached"),
                Ok(Some(AttachVia::Provider {
                    name: "kernel".into()
                }))
            );
            clear("attached");
            assert_eq!(load("attached"), Ok(None));
        });
    }

    #[test]
    fn test_recorded_sessions_lists_only_attach_records() {
        with_socket_dir(|| {
            save("one", &AttachVia::Cdp).unwrap();
            save("two", &AttachVia::AutoConnect).unwrap();
            let dir = record_path("one").parent().unwrap().to_path_buf();
            fs::write(dir.join("other.pid"), "1").unwrap();
            assert_eq!(
                recorded_sessions(),
                vec!["one".to_string(), "two".to_string()]
            );
        });
    }

    #[test]
    fn test_record_keeps_no_endpoint_or_headers() {
        with_socket_dir(|| {
            save("secret", &AttachVia::Cdp).unwrap();
            let raw = fs::read_to_string(record_path("secret")).unwrap();
            assert!(!raw.contains("ws://"), "{raw}");
            assert!(!raw.contains("127.0.0.1"), "{raw}");
        });
    }

    #[test]
    fn test_random_record_is_an_error_not_a_local_session() {
        with_socket_dir(|| {
            let path = record_path("broken");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "{not json").unwrap();
            let err = load("broken").unwrap_err();
            assert!(err.contains("corrupt"), "{err}");
            assert!(ensure_launch_keeps_attachment(
                "broken",
                &Connection::Local,
                LocalLaunch::Fallback
            )
            .is_err());
            // A requested switch back to a local browser does not read the
            // record, so a corrupt one cannot block it.
            assert!(ensure_launch_keeps_attachment(
                "broken",
                &Connection::Local,
                LocalLaunch::Requested
            )
            .is_ok());
        });
    }

    #[test]
    fn test_save_sets_owner_only_permissions_and_leaves_no_temp_file() {
        with_socket_dir(|| {
            save("perms", &AttachVia::AutoConnect).unwrap();
            let dir = record_path("perms").parent().unwrap().to_path_buf();
            let leftovers: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
                .collect();
            assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(record_path("perms"))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600);
            }
        });
    }

    #[test]
    fn test_save_replaces_a_stale_temp_file() {
        with_socket_dir(|| {
            let tmp =
                record_path("stale").with_extension(format!("attach.tmp.{}", std::process::id()));
            fs::create_dir_all(tmp.parent().unwrap()).unwrap();
            // A crashed run with this pid left its temp file behind.
            fs::write(&tmp, "stale").unwrap();
            save("stale", &AttachVia::Cdp).unwrap();
            assert_eq!(load("stale"), Ok(Some(AttachVia::Cdp)));
            assert!(!tmp.exists(), "the temp file is renamed away");
        });
    }

    #[cfg(unix)]
    #[test]
    fn test_save_does_not_write_through_a_planted_symlink() {
        with_socket_dir(|| {
            let tmp =
                record_path("planted").with_extension(format!("attach.tmp.{}", std::process::id()));
            fs::create_dir_all(tmp.parent().unwrap()).unwrap();
            let victim = tmp.parent().unwrap().join("victim");
            fs::write(&victim, "untouched").unwrap();
            std::os::unix::fs::symlink(&victim, &tmp).unwrap();

            save("planted", &AttachVia::Cdp).unwrap();

            assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
            assert_eq!(load("planted"), Ok(Some(AttachVia::Cdp)));
        });
    }

    #[test]
    fn test_launch_is_allowed_only_without_an_attachment() {
        with_socket_dir(|| {
            assert!(
                ensure_launch_keeps_attachment("s", &Connection::Local, LocalLaunch::Fallback)
                    .is_ok()
            );
            save("s", &AttachVia::Cdp).unwrap();
            // The flag that attached the session still lets it attach.
            assert!(ensure_launch_keeps_attachment(
                "s",
                &Connection::Cdp("ws://127.0.0.1:1/x".into()),
                LocalLaunch::Fallback
            )
            .is_ok());
            assert!(ensure_launch_keeps_attachment(
                "s",
                &Connection::AutoConnect,
                LocalLaunch::Fallback
            )
            .is_ok());
            let err =
                ensure_launch_keeps_attachment("s", &Connection::Local, LocalLaunch::Fallback)
                    .unwrap_err();
            assert!(err.starts_with(ATTACH_REQUIRED_PREFIX), "{err}");
            assert!(err.contains("--cdp <endpoint>"), "{err}");
            assert!(err.contains("--session s close"), "{err}");
            // A close leaves the session free to launch a local browser.
            clear("s");
            assert!(
                ensure_launch_keeps_attachment("s", &Connection::Local, LocalLaunch::Fallback)
                    .is_ok()
            );
        });
    }

    /// A command that names no target after a daemon restart is refused, so it
    /// cannot drive a fresh local browser instead of the one it attached to.
    /// The documented way back to a local browser is an explicit reset, which
    /// is a switch the caller asked for and keeps the record's protection out
    /// of the way.
    #[test]
    fn a_requested_switch_to_local_is_not_refused_like_a_fallback() {
        with_socket_dir(|| {
            save("s", &AttachVia::AutoConnect).unwrap();
            let err =
                ensure_launch_keeps_attachment("s", &Connection::Local, LocalLaunch::Fallback)
                    .unwrap_err();
            assert!(err.starts_with(ATTACH_REQUIRED_PREFIX), "{err}");
            assert!(
                ensure_launch_keeps_attachment("s", &Connection::Local, LocalLaunch::Requested)
                    .is_ok(),
                "an explicit reset back to a local browser is allowed"
            );
            // The record still protects the session until the switch's launch
            // succeeds and clears it, so a failed switch keeps it.
            assert_eq!(load("s"), Ok(Some(AttachVia::AutoConnect)));
        });
    }

    #[test]
    fn test_recording_a_local_connection_forgets_the_attachment() {
        with_socket_dir(|| {
            save("s", &AttachVia::Cdp).unwrap();
            record_connection("s", &Connection::Local).unwrap();
            assert_eq!(load("s"), Ok(None));
            record_connection("s", &Connection::Provider("browserbase".into())).unwrap();
            assert_eq!(
                load("s"),
                Ok(Some(AttachVia::Provider {
                    name: "browserbase".into()
                }))
            );
        });
    }
}
