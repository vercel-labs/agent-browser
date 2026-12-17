//! Per-session files in the socket directory.
//!
//! Every file a session keeps next to its socket is declared here once,
//! together with whether it only describes a running daemon. Cleanup derives
//! its list from that, so a new file is removed by every cleanup path as soon
//! as it is declared.

use std::fs;
use std::path::{Path, PathBuf};

use crate::connection::get_socket_dir;

/// A file stored in the socket directory as `<session>.<extension>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionFile {
    /// Unix domain socket the daemon listens on (Unix only).
    Socket,
    /// TCP port the daemon listens on (Windows only).
    Port,
    /// Daemon pid. Also tells which daemon owns the other files.
    Pid,
    /// Version of the running daemon.
    Version,
    /// Fingerprint of the options the daemon was started with.
    Config,
    /// Work time for the parked command. No arguments or credentials.
    ConfirmationWork,
    /// Port of the stream server.
    Stream,
    /// Browser engine, read by dashboard discovery.
    Engine,
    /// Browser provider, read by dashboard discovery.
    Provider,
    /// Loaded extensions, read by dashboard discovery.
    Extensions,
    /// Tab binding. Survives daemon restarts on purpose (see `tab_binding`).
    Target,
    /// How the session attached to a browser it does not launch. Survives
    /// daemon restarts until `close` (see `attach_record`).
    Attach,
    /// Security settings (allowed domains, action policy, confirm actions).
    /// Survives daemon restarts until `close` (see `session_settings::store`).
    Settings,
    /// Marks a running daemon that a `close` started under the exemption from
    /// the session ceiling. Removed with the daemon, so the exemption ends
    /// when the daemon does.
    Exempt,
    /// Held while a running session is stopped and replaced, so a concurrent
    /// start counts the session as occupying its slot (see
    /// `connection::ensure_daemon_locked`). Transient, but it must survive the
    /// daemon files being cleared mid-restart.
    Restart,
    /// Debug log written when `AGENT_BROWSER_DEBUG` is set.
    Log,
    /// Held while a command starts, restarts or replaces the session's daemon.
    /// Never removed: unlinking a lock file lets a second holder in.
    /// Owner-only (0600) on Unix.
    Lock,
}

impl SessionFile {
    /// Every session file. Keep in sync when adding a variant.
    pub const ALL: &'static [SessionFile] = &[
        SessionFile::Socket,
        SessionFile::Port,
        SessionFile::Pid,
        SessionFile::Version,
        SessionFile::Config,
        SessionFile::ConfirmationWork,
        SessionFile::Stream,
        SessionFile::Engine,
        SessionFile::Provider,
        SessionFile::Extensions,
        SessionFile::Target,
        SessionFile::Attach,
        SessionFile::Settings,
        SessionFile::Exempt,
        SessionFile::Restart,
        SessionFile::Log,
        SessionFile::Lock,
    ];

    pub fn extension(self) -> &'static str {
        match self {
            SessionFile::Socket => "sock",
            SessionFile::Port => "port",
            SessionFile::Pid => "pid",
            SessionFile::Version => "version",
            SessionFile::Config => "config",
            SessionFile::ConfirmationWork => "confirmation-work",
            SessionFile::Stream => "stream",
            SessionFile::Engine => "engine",
            SessionFile::Provider => "provider",
            SessionFile::Extensions => "extensions",
            SessionFile::Target => "target",
            SessionFile::Attach => "attach",
            SessionFile::Settings => "settings",
            SessionFile::Exempt => "exempt",
            SessionFile::Restart => "restart",
            SessionFile::Log => "log",
            SessionFile::Lock => "lock",
        }
    }

    /// Whether the file only describes a running daemon and is removed with it.
    pub fn is_daemon_file(self) -> bool {
        match self {
            SessionFile::Socket
            | SessionFile::Port
            | SessionFile::Pid
            | SessionFile::Version
            | SessionFile::Config
            | SessionFile::ConfirmationWork
            | SessionFile::Stream
            | SessionFile::Engine
            | SessionFile::Provider
            | SessionFile::Extensions
            | SessionFile::Exempt => true,
            SessionFile::Target
            | SessionFile::Attach
            | SessionFile::Settings
            | SessionFile::Restart
            | SessionFile::Log
            | SessionFile::Lock => false,
        }
    }

    /// Path of this file for `session` in the socket directory.
    pub fn path(self, session: &str) -> PathBuf {
        self.path_in(&get_socket_dir(), session)
    }

    /// Path of this file for `session` in `dir`.
    pub fn path_in(self, dir: &Path, session: &str) -> PathBuf {
        dir.join(format!("{}.{}", session, self.extension()))
    }
}

/// Remove every daemon file of `session` in `dir`.
pub fn remove_daemon_files(dir: &Path, session: &str) {
    for file in SessionFile::ALL.iter().filter(|f| f.is_daemon_file()) {
        let _ = fs::remove_file(file.path_in(dir, session));
    }
}

/// Whether `<session>.pid` in `dir` holds `pid`.
pub fn owns_session(dir: &Path, session: &str, pid: u32) -> bool {
    fs::read_to_string(SessionFile::Pid.path_in(dir, session))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        == Some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_all_files(dir: &Path, session: &str) {
        for file in SessionFile::ALL {
            fs::write(file.path_in(dir, session), "x").unwrap();
        }
    }

    #[test]
    fn test_all_has_unique_extensions() {
        let mut extensions: Vec<_> = SessionFile::ALL.iter().map(|f| f.extension()).collect();
        extensions.sort_unstable();
        extensions.dedup();
        assert_eq!(extensions.len(), SessionFile::ALL.len());
    }

    #[test]
    fn test_remove_daemon_files_keeps_persistent_files() {
        let dir = tempfile::tempdir().unwrap();
        write_all_files(dir.path(), "s");
        remove_daemon_files(dir.path(), "s");
        let mut left: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "s.attach",
                "s.lock",
                "s.log",
                "s.restart",
                "s.settings",
                "s.target"
            ]
        );
        assert_eq!(
            fs::read_to_string(SessionFile::Target.path_in(dir.path(), "s")).unwrap(),
            "x"
        );
    }

    #[test]
    fn test_settings_file_is_persistent_and_named_after_session() {
        assert!(!SessionFile::Settings.is_daemon_file());
        let dir = Path::new("/d");
        assert_eq!(
            SessionFile::Settings.path_in(dir, "work"),
            Path::new("/d/work.settings")
        );
    }

    #[test]
    fn test_remove_daemon_files_leaves_other_sessions() {
        let dir = tempfile::tempdir().unwrap();
        write_all_files(dir.path(), "other");
        remove_daemon_files(dir.path(), "s");
        for file in SessionFile::ALL {
            assert!(file.path_in(dir.path(), "other").exists());
        }
    }

    #[test]
    fn test_owns_session_when_pid_matches() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(SessionFile::Pid.path_in(dir.path(), "s"), "4242").unwrap();
        assert!(owns_session(dir.path(), "s", 4242));
    }

    #[test]
    fn test_owns_session_false_for_newer_daemon() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(SessionFile::Pid.path_in(dir.path(), "s"), "5151\n").unwrap();
        assert!(!owns_session(dir.path(), "s", 4242));
    }

    #[test]
    fn test_owns_session_false_without_pid_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!owns_session(dir.path(), "s", 4242));
    }
}
