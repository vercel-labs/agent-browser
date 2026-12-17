//! Opt-in ceiling on how many session daemons may run in one socket directory.
//!
//! The daemon checks the ceiling itself, under a directory-wide admission lock
//! held from the count until the new daemon is visible (its pid and, on Unix,
//! its socket are published). Every way a daemon starts therefore goes through
//! the same check: the CLI, an MCP tool call (a CLI subprocess), or a direct
//! `AGENT_BROWSER_DAEMON=1` start.
//!
//! A session being replaced is never counted against its own replacement, and a
//! refused replacement leaves the running session alone. The CLI also refuses a
//! restart that would exceed the ceiling before it stops the daemon.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::color;
use crate::connection::{is_agent_browser_process, is_pid_alive, open_lock_file, try_lock_session};
use crate::session_files::{remove_daemon_files, SessionFile};
use crate::validation::{is_valid_session_name, sanitize_session_component};

/// Environment variable that carries the ceiling to the daemon.
pub(crate) const MAX_SESSIONS_ENV: &str = "AGENT_BROWSER_MAX_SESSIONS";

/// Environment variable that tells a daemon a `close` started it, so it is
/// exempt from the ceiling and records that with its `.exempt` file.
pub(crate) const CLOSE_EXEMPT_ENV: &str = "AGENT_BROWSER_CLOSE_EXEMPT";

/// Start of the message a daemon prints when it refuses to start at the ceiling.
pub(crate) const SESSION_LIMIT_PREFIX: &str = "Session limit reached";

/// Start of the message a daemon prints when another process holds the
/// admission lock for too long.
pub(crate) const ADMISSION_TIMEOUT_PREFIX: &str = "Timed out after";

/// Directory-wide lock every capped daemon start holds until it is visible.
const ADMISSION_LOCK_FILE: &str = ".admission.lock";

/// Well under the CLI's 5s readiness window, so the parent always shows this
/// failure instead of the generic "Daemon failed to start".
const ADMISSION_LOCK_TIMEOUT: Duration = Duration::from_secs(3);

/// How many session names the refusal message lists before it counts the rest.
const MAX_LISTED: usize = 10;

const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// How long a pid record counts on its own, before its daemon has published a
/// socket. A daemon writes its pid and version first and the socket a moment
/// later, so a fresh record is a start in progress; an older one with no
/// accepting socket is a pid the operating system handed to another process.
#[cfg(unix)]
const PID_RECORD_GRACE: Duration = Duration::from_secs(10);

/// Held from admission until the new daemon's pid (and, on Unix, its socket)
/// is published. Dropping it lets the next starter count this session.
#[derive(Debug)]
pub(crate) struct AdmissionGuard {
    _file: fs::File,
}

/// The ceiling the daemon was started with: a positive value caps, while
/// `0`, an unset variable, or a value that is not an integer means no ceiling.
/// An invalid value also warns, following the other flag and env values.
pub(crate) fn limit_from_env() -> Option<NonZeroUsize> {
    let raw = env::var(MAX_SESSIONS_ENV).ok()?;
    parse_limit(Some(raw), MAX_SESSIONS_ENV)
}

/// Parses a ceiling from flag, env, or config text. `0` is unlimited.
fn parse_limit(value: Option<String>, source: &str) -> Option<NonZeroUsize> {
    let raw = value?;
    match raw.trim().parse::<usize>() {
        Ok(0) => None,
        Ok(n) => NonZeroUsize::new(n),
        Err(_) => {
            eprintln!(
                "{} Invalid {} value: {}",
                color::warning_indicator(),
                source,
                raw
            );
            None
        }
    }
}

/// Reserves a slot for `session`, or returns the refusal to print. The caller
/// must have checked the ceiling before publishing anything about itself.
pub(crate) fn admit(
    dir: &Path,
    session: &str,
    limit: NonZeroUsize,
) -> Result<AdmissionGuard, String> {
    let guard = acquire_admission_lock(dir, ADMISSION_LOCK_TIMEOUT)?;
    let live = scan(dir, session, &is_live, true);
    if live.len() >= limit.get() {
        return Err(session_limit_message(limit.get(), &live));
    }
    Ok(AdmissionGuard { _file: guard })
}

/// Sessions counted as running in `dir`, with `exclude` left out. Dead
/// leftovers are reclaimed on the way.
pub(crate) fn live_sessions(dir: &Path, exclude: &str) -> Vec<String> {
    scan(dir, exclude, &is_live, true)
}

/// Takes the directory-wide admission lock for an advisory count, so it sees
/// the same set a starting daemon would. Dropping the guard releases it.
pub(crate) fn lock_admission(dir: &Path) -> Result<AdmissionGuard, String> {
    let file = acquire_admission_lock(dir, ADMISSION_LOCK_TIMEOUT)?;
    Ok(AdmissionGuard { _file: file })
}

/// Sorted names of the sessions that count as live in `dir`.
///
/// A candidate is a `<name>.restart` marker, a `<name>.pid`, or on Unix a
/// `<name>.sock`, whose name is a valid session name. A pid-only record must
/// also have a `.version` file: the standalone dashboard writes `dashboard.pid`
/// without one, while a session named `dashboard` is still counted. `probe`
/// decides liveness, so tests can run without real daemons.
fn scan(
    dir: &Path,
    exclude: &str,
    probe: &dyn Fn(&Path, &str) -> bool,
    reclaim: bool,
) -> Vec<String> {
    let mut candidates: BTreeSet<String> = BTreeSet::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let restart_suffix = format!(".{}", SessionFile::Restart.extension());
    for entry in entries.flatten() {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        // A `.restart` marker reserves its slot on its own: while a session is
        // replaced its daemon files are gone for a moment, so the marker is
        // the only record that the session is still there.
        if let Some(name) = file_name.strip_suffix(&restart_suffix) {
            if is_valid_session_name(name) && name != exclude {
                candidates.insert(name.to_string());
            }
            continue;
        }
        let name = if let Some(stem) = file_name.strip_suffix(".pid") {
            stem
        } else if cfg!(unix) {
            match file_name.strip_suffix(".sock") {
                Some(stem) => stem,
                None => continue,
            }
        } else {
            continue;
        };
        if !is_valid_session_name(name) || name == exclude {
            continue;
        }
        if has_pid_or_socket_record(dir, name) {
            candidates.insert(name.to_string());
        }
    }

    let mut live = Vec::new();
    for name in candidates {
        if probe(dir, &name) {
            live.push(name);
        } else if reclaim {
            reclaim_dead(dir, &name, probe);
        }
    }
    live
}

/// Whether `name` leaves a record an admission check can reason about: a live
/// socket path on Unix, or a pid record that also carries a version, which
/// excludes the standalone dashboard.
fn has_pid_or_socket_record(dir: &Path, name: &str) -> bool {
    if cfg!(unix) && SessionFile::Socket.path_in(dir, name).exists() {
        return true;
    }
    SessionFile::Pid.path_in(dir, name).exists() && SessionFile::Version.path_in(dir, name).exists()
}

/// Removes the daemon files of a dead session, unless a command for it holds
/// the session lock. Best effort: dead records are already not counted, so a
/// failure only costs a cleanup opportunity. Never unlinks the files of a
/// process that is still running: a stale record can name a pid the system
/// reused, and those files are all that ties the session to its daemon.
fn reclaim_dead(dir: &Path, name: &str, probe: &dyn Fn(&Path, &str) -> bool) {
    let Some(_lock) = try_lock_session(dir, name) else {
        return;
    };
    // Holding the lock means no CLI is replacing this session, so a marker
    // left behind is stale and its slot is free again.
    let _ = fs::remove_file(SessionFile::Restart.path_in(dir, name));
    if probe(dir, name) {
        return;
    }
    if running_record_pid(dir, name).is_some() {
        return;
    }
    remove_daemon_files(dir, name);
}

/// Default liveness: a Unix socket that accepts connections is authoritative
/// (so a daemon in another PID namespace still counts), a session whose CLI
/// holds the session lock across a restart keeps its slot, and a pid record
/// that names a live agent-browser process with a version counts too. The pid
/// arm keeps daemons that are wedged or have not published their socket yet.
fn is_live(dir: &Path, name: &str) -> bool {
    #[cfg(unix)]
    if std::os::unix::net::UnixStream::connect(SessionFile::Socket.path_in(dir, name)).is_ok() {
        return true;
    }
    if restart_in_progress(dir, name) {
        return true;
    }
    pid_record_is_live(dir, name)
}

/// Whether a CLI is replacing the session right now. The restarting CLI holds
/// the session lock for the whole window and leaves its `.restart` marker, so
/// a marker whose lock is free belongs to a restart that already ended.
fn restart_in_progress(dir: &Path, name: &str) -> bool {
    SessionFile::Restart.path_in(dir, name).exists() && try_lock_session(dir, name).is_none()
}

fn pid_record_is_live(dir: &Path, name: &str) -> bool {
    let pid_path = SessionFile::Pid.path_in(dir, name);
    let Some(pid) = read_record_pid(&pid_path) else {
        return false;
    };
    // A daemon is never this process or the process that started it, so a
    // record naming either was left by a daemon that has since died and had
    // its pid handed to us.
    if pid == std::process::id() || Some(pid) == parent_process_id() {
        return false;
    }
    if !SessionFile::Version.path_in(dir, name).exists() || !is_pid_alive(pid) {
        return false;
    }
    // A process that started after the record was written cannot be the daemon
    // that wrote it.
    #[cfg(windows)]
    if started_after(pid, &pid_path) {
        return false;
    }
    if !matches_daemon_image(pid) {
        return false;
    }
    // On Unix the caller already found the socket unreachable, so the record
    // only counts while its daemon may still be publishing that socket. Past
    // the grace, no socket means the pid belongs to something else.
    #[cfg(unix)]
    if !recent(&pid_path, PID_RECORD_GRACE) {
        return false;
    }
    true
}

fn read_record_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|pid| *pid > 0 && *pid <= i32::MAX as u32)
}

#[cfg(unix)]
fn parent_process_id() -> Option<u32> {
    Some(std::os::unix::process::parent_id()).filter(|pid| *pid > 0)
}

#[cfg(not(unix))]
fn parent_process_id() -> Option<u32> {
    None
}

/// Whether `path` was written less than `grace` ago. A timestamp in the future
/// (a skewed clock) counts as fresh.
#[cfg(unix)]
fn recent(path: &Path, grace: Duration) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .map(|written| {
            SystemTime::now()
                .duration_since(written)
                .unwrap_or_default()
        })
        .is_some_and(|age| age < grace)
}

/// Only require an image match where the platform can inspect process images.
fn matches_daemon_image(pid: u32) -> bool {
    !cfg!(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        windows
    )) || is_agent_browser_process(pid)
}

/// An explicit close must protect an unreachable daemon regardless of record
/// age, but a PID recycled by an unrelated process doesn't own the session.
pub(crate) fn recorded_daemon_is_running(dir: &Path, name: &str) -> bool {
    running_record_pid(dir, name).is_some_and(matches_daemon_image)
}

/// A zombie exited already, however long its parent takes to reap it.
fn running_record_pid(dir: &Path, name: &str) -> Option<u32> {
    let pid = read_record_pid(&SessionFile::Pid.path_in(dir, name))?;
    if pid == std::process::id() || Some(pid) == parent_process_id() {
        return None;
    }
    (is_pid_alive(pid) && !is_zombie(pid)).then_some(pid)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn is_zombie(pid: u32) -> bool {
    // The state is the first field after the executable name, which is in
    // parentheses and may itself contain spaces.
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next().map(str::to_owned))
        })
        .is_some_and(|state| state == "Z")
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn is_zombie(_pid: u32) -> bool {
    false
}

/// 100ns ticks between 1601 (FILETIME) and 1970 (Rust's `SystemTime`).
#[cfg(any(windows, test))]
const FILETIME_EPOCH_OFFSET: u64 = 116_444_736_000_000_000;

/// `time` in Windows `FILETIME` ticks (100ns since 1601), sub-second part
/// included. A daemon writes its pid record after it was created, so the record
/// has to be compared at the precision the clock and the filesystem give it:
/// truncating to whole seconds would put a daemon created in the same second
/// after a record it actually wrote.
#[cfg(any(windows, test))]
fn record_ticks(time: SystemTime) -> u64 {
    let since_epoch = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    FILETIME_EPOCH_OFFSET
        + since_epoch.as_secs() * 10_000_000
        + u64::from(since_epoch.subsec_nanos()) / 100
}

/// Whether a process created at `created` (FILETIME ticks) started after the
/// pid record written at `record`.
#[cfg(any(windows, test))]
fn created_after_record(created: u64, record: SystemTime) -> bool {
    created > record_ticks(record)
}

/// Whether the process behind `pid` started after `record` was written, which
/// makes the record a reused pid rather than that process's own daemon.
#[cfg(windows)]
fn started_after(pid: u32, record: &Path) -> bool {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let Ok(record_time) = fs::metadata(record).and_then(|meta| meta.modified()) else {
        return false;
    };

    // SAFETY: the handle is closed before returning, and the FILETIME
    // pointers are to live locals that outlast the call.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle == 0 {
            return false;
        }
        let mut creation = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exit = creation;
        let mut kernel = creation;
        let mut user = creation;
        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        windows_sys::Win32::Foundation::CloseHandle(handle);
        if ok == 0 {
            return false;
        }
        let created = ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
        created_after_record(created, record_time)
    }
}

/// Opens `<dir>/.admission.lock` and takes it, waiting at most `timeout` for
/// another starter to release it.
fn acquire_admission_lock(dir: &Path, timeout: Duration) -> Result<fs::File, String> {
    let path = dir.join(ADMISSION_LOCK_FILE);
    let file = open_lock_file(&path)?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) => {
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return Err(admission_timeout_message(&path, timeout));
                }
                thread::sleep(LOCK_POLL_INTERVAL.min(remaining));
            }
            Err(fs::TryLockError::Error(e)) => {
                return Err(format!(
                    "Failed to lock session admission lock {}: {}",
                    path.display(),
                    e
                ))
            }
        }
    }
}

fn admission_timeout_message(path: &Path, timeout: Duration) -> String {
    format!(
        "{} {} waiting for the session admission lock {}. Another agent-browser process may be stuck starting a session; retry, or run `agent-browser close --all`.",
        ADMISSION_TIMEOUT_PREFIX,
        describe_duration(timeout),
        path.display()
    )
}

fn describe_duration(timeout: Duration) -> String {
    if timeout.subsec_millis() == 0 {
        format!("{}s", timeout.as_secs())
    } else {
        format!("{}ms", timeout.as_millis())
    }
}

/// The refusal shown at the ceiling. Three lines, ASCII only, and small enough
/// that the CLI never truncates it.
pub(crate) fn session_limit_message(limit: usize, live: &[String]) -> String {
    let mut names = live.to_vec();
    names.sort();
    let mut listed = names
        .iter()
        .take(MAX_LISTED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > MAX_LISTED {
        listed.push_str(&format!(", and {} more", names.len() - MAX_LISTED));
    }
    let close_command = match env::var("AGENT_BROWSER_NAMESPACE").ok() {
        Some(namespace) if !sanitize_session_component(&namespace).is_empty() => format!(
            "agent-browser --namespace {} --session <name> close",
            sanitize_session_component(&namespace)
        ),
        _ => "agent-browser --session <name> close".to_string(),
    };
    format!(
        "{prefix}: {count} of {limit} sessions are running (max sessions: {limit}).\n\
         Running: {listed}\n\
         Close one with `{close_command}` (or `agent-browser close --all`), or raise the limit with --max-sessions, {env_name}, or \"maxSessions\" in ~/.agent-browser/config.json (0 means unlimited).",
        prefix = SESSION_LIMIT_PREFIX,
        count = names.len(),
        env_name = MAX_SESSIONS_ENV,
    )
}

/// Whether a daemon start failed because the ceiling was reached.
pub(crate) fn is_session_limit(error: &str) -> bool {
    error.contains(SESSION_LIMIT_PREFIX)
}

/// Whether a daemon start failed because another process held the admission
/// lock for too long.
pub(crate) fn is_admission_timeout(error: &str) -> bool {
    error.contains("waiting for the session admission lock")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::EnvGuard;

    fn touch(dir: &Path, name: &str) {
        fs::write(dir.join(name), b"").unwrap();
    }

    /// Liveness for tests: a `<name>.live` marker in the directory.
    fn marker_probe(dir: &Path, name: &str) -> bool {
        dir.join(format!("{name}.live")).exists()
    }

    #[test]
    fn limit_from_env_reads_only_positive_values() {
        let guard = EnvGuard::new(&[MAX_SESSIONS_ENV]);
        guard.remove(MAX_SESSIONS_ENV);
        assert_eq!(limit_from_env(), None);

        guard.set(MAX_SESSIONS_ENV, "0");
        assert_eq!(limit_from_env(), None);

        guard.set(MAX_SESSIONS_ENV, "3");
        assert_eq!(limit_from_env().map(NonZeroUsize::get), Some(3));

        for invalid in ["-1", "abc", "", "9999999999999999999999"] {
            guard.set(MAX_SESSIONS_ENV, invalid);
            assert_eq!(limit_from_env(), None, "{invalid}");
        }
    }

    #[test]
    fn scan_excludes_self() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a", "b", "self"] {
            touch(dir.path(), &format!("{name}.pid"));
            touch(dir.path(), &format!("{name}.version"));
            touch(dir.path(), &format!("{name}.live"));
        }
        assert_eq!(
            scan(dir.path(), "self", &marker_probe, false),
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn scan_ignores_invalid_names_and_liveness_free_files() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "b.live");
        touch(dir.path(), "b.pid");
        touch(dir.path(), "b.version");
        touch(dir.path(), ".admission.lock");
        touch(dir.path(), "x.y.pid");
        touch(dir.path(), ".pid");
        // The standalone dashboard: pid and no version.
        touch(dir.path(), "dashboard.pid");
        touch(dir.path(), "dashboard.live");
        assert_eq!(
            scan(dir.path(), "self", &marker_probe, false),
            vec!["b".to_string()]
        );

        // A session literally named dashboard is counted once it has a version.
        touch(dir.path(), "dashboard.version");
        assert_eq!(
            scan(dir.path(), "self", &marker_probe, false),
            vec!["b".to_string(), "dashboard".to_string()]
        );
    }

    #[test]
    fn scan_reclaims_dead_entries_but_keeps_persistent_files() {
        let dir = tempfile::tempdir().unwrap();
        for extension in [
            "pid", "sock", "version", "config", "exempt", "restart", "settings", "target",
            "attach", "lock",
        ] {
            touch(dir.path(), &format!("ghost.{extension}"));
        }
        assert!(scan(dir.path(), "self", &marker_probe, true).is_empty());
        for extension in ["settings", "target", "attach", "lock"] {
            assert!(
                dir.path().join(format!("ghost.{extension}")).exists(),
                "{} must survive reclamation",
                extension
            );
        }
        for extension in ["pid", "sock", "version", "config", "exempt", "restart"] {
            assert!(
                !dir.path().join(format!("ghost.{extension}")).exists(),
                "{} must be removed with the dead daemon",
                extension
            );
        }
    }

    #[test]
    fn scan_skips_reclaim_when_session_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        for extension in ["pid", "sock", "version"] {
            touch(dir.path(), &format!("ghost.{extension}"));
        }
        let lock = open_lock_file(&SessionFile::Lock.path_in(dir.path(), "ghost")).unwrap();
        lock.lock().unwrap();

        assert!(scan(dir.path(), "self", &marker_probe, true).is_empty());
        assert!(dir.path().join("ghost.pid").exists());
        assert!(dir.path().join("ghost.sock").exists());
        assert!(dir.path().join("ghost.version").exists());
    }

    /// Ages a file, so a pid record looks older than the startup grace.
    #[cfg(target_os = "linux")]
    fn age(path: &Path, by: Duration) {
        use std::os::unix::ffi::OsStrExt;

        let written = SystemTime::now() - by;
        let secs = written
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as libc::time_t;
        let times = [
            libc::timespec {
                tv_sec: secs,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: secs,
                tv_nsec: 0,
            },
        ];
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0, "age {}", path.to_string_lossy());
    }

    /// A pid record written in the same second as its daemon's creation still
    /// postdates that creation: the comparison keeps sub-second precision, so a
    /// daemon is not taken for a reused pid only because both fall in the same
    /// second.
    #[test]
    fn pid_record_keeps_sub_second_precision() {
        let second = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // The daemon was created at T.200s and wrote its record at T.500s.
        let record = second + Duration::from_millis(500);
        assert_eq!(
            record_ticks(second + Duration::from_millis(200)) / 10_000_000,
            record_ticks(record) / 10_000_000,
            "both fall in one whole second, the precision the old comparison truncated to"
        );
        assert!(
            !created_after_record(record_ticks(second + Duration::from_millis(200)), record),
            "a daemon created before its record is that record's daemon"
        );
        assert!(
            !created_after_record(record_ticks(record), record),
            "a creation and a record in the same tick are the same daemon"
        );
        // A pid handed to a process started at T.800s is a reused one.
        assert!(
            created_after_record(record_ticks(second + Duration::from_millis(800)), record),
            "a process created after the record is not its daemon"
        );
        assert!(
            created_after_record(record_ticks(second + Duration::from_secs(1)), record),
            "a creation in the next second is after the record"
        );
    }

    /// A record naming this process was left by a daemon whose pid the system
    /// handed to us: it must never hold a slot.
    #[test]
    fn pid_record_naming_this_process_is_not_live() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            SessionFile::Pid.path_in(dir.path(), "ghost"),
            std::process::id().to_string(),
        )
        .unwrap();
        touch(dir.path(), "ghost.version");

        assert!(!is_live(dir.path(), "ghost"));
        assert!(scan(dir.path(), "self", &is_live, true).is_empty());
        assert!(
            !SessionFile::Pid.path_in(dir.path(), "ghost").exists(),
            "the reused record is reclaimed"
        );
    }

    /// A record naming a live agent-browser process that is not this session's
    /// daemon holds a slot only while a start could still be publishing its
    /// socket; past the grace it is a reused pid.
    #[cfg(target_os = "linux")]
    #[test]
    fn pid_record_naming_a_reused_agent_browser_pid_is_not_live() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("agent-browser-ghost");
        fs::copy("/bin/sleep", &exe).unwrap();
        let mut ghost = std::process::Command::new(&exe).arg("30").spawn().unwrap();
        let pid_path = SessionFile::Pid.path_in(dir.path(), "ghost");
        fs::write(&pid_path, ghost.id().to_string()).unwrap();
        touch(dir.path(), "ghost.version");

        // Fresh: the daemon writes its pid before the socket it publishes a
        // moment later, so the record counts during the start.
        assert!(is_live(dir.path(), "ghost"));

        age(&pid_path, PID_RECORD_GRACE + Duration::from_secs(1));
        assert!(!is_live(dir.path(), "ghost"));

        // Its files stay: the process is alive and is not this session's
        // daemon, so nothing here may unlink what ties the session to one.
        assert!(scan(dir.path(), "self", &is_live, true).is_empty());
        assert!(pid_path.exists(), "a live pid's files are never unlinked");

        let _ = ghost.kill();
        let _ = ghost.wait();
    }

    /// A restart reserves its slot with a marker while its CLI holds the
    /// session lock, so a concurrent start cannot take the slot in the window
    /// where the old daemon is gone and the new one is not visible yet.
    #[test]
    fn restart_marker_with_a_held_session_lock_occupies_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let lock = open_lock_file(&SessionFile::Lock.path_in(dir.path(), "swap")).unwrap();
        lock.lock().unwrap();
        touch(dir.path(), "swap.restart");

        assert_eq!(
            scan(dir.path(), "new", &is_live, true),
            vec!["swap".to_string()]
        );
        assert!(dir.path().join("swap.restart").exists());
    }

    /// With the lock free again the restart is over: the marker holds no slot
    /// and is reclaimed.
    #[test]
    fn stale_restart_marker_is_not_counted_and_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "swap.restart");

        assert!(scan(dir.path(), "new", &is_live, true).is_empty());
        assert!(!dir.path().join("swap.restart").exists());
    }

    #[test]
    fn admit_rejects_at_limit_and_lists_sessions() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["gamma", "alpha", "beta", "delta"] {
            touch(dir.path(), &format!("{name}.pid"));
            touch(dir.path(), &format!("{name}.version"));
            touch(dir.path(), &format!("{name}.live"));
        }
        let live = scan(dir.path(), "self", &marker_probe, false);
        assert_eq!(live, vec!["alpha", "beta", "delta", "gamma"]);

        let message = session_limit_message(4, &live);
        assert!(message.starts_with(SESSION_LIMIT_PREFIX), "{message}");
        assert!(message.contains("4 of 4"), "{message}");
        assert!(
            message.contains("Running: alpha, beta, delta, gamma"),
            "{message}"
        );
        assert!(is_session_limit(&message));
        assert!(!is_admission_timeout(&message));

        let many: Vec<String> = (0..12).map(|n| format!("s{n:02}")).collect();
        let truncated = session_limit_message(12, &many);
        assert!(truncated.contains(", and 2 more"), "{truncated}");
        assert!(!truncated.contains("s11"), "{truncated}");
    }

    /// A live socket counts even without a pid record, the way a daemon in
    /// another PID namespace does.
    #[cfg(unix)]
    #[test]
    fn admit_refuses_when_a_foreign_socket_accepts() {
        let dir = tempfile::tempdir().unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(dir.path().join("fake.sock"))
            .expect("bind a socket without a pid record");

        let error = admit(dir.path(), "new", NonZeroUsize::new(1).unwrap()).unwrap_err();
        assert!(error.contains(SESSION_LIMIT_PREFIX), "{error}");
        assert!(error.contains("Running: fake"), "{error}");
    }

    #[test]
    fn admit_takes_a_slot_under_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        assert!(admit(dir.path(), "a", NonZeroUsize::new(2).unwrap()).is_ok());
    }

    #[test]
    fn admit_times_out_when_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let held = open_lock_file(&dir.path().join(ADMISSION_LOCK_FILE)).unwrap();
        held.lock().unwrap();

        let start = Instant::now();
        let error = acquire_admission_lock(dir.path(), Duration::from_millis(200)).unwrap_err();
        let elapsed = start.elapsed();

        assert!(
            error.contains("waiting for the session admission lock"),
            "{error}"
        );
        assert!(is_admission_timeout(&error));
        assert!(!is_session_limit(&error));
        assert!(
            elapsed >= Duration::from_millis(200) && elapsed < Duration::from_millis(700),
            "{elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn admission_lock_refuses_a_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        touch(dir.path(), "target");
        symlink(&target, dir.path().join(ADMISSION_LOCK_FILE)).unwrap();

        let error = acquire_admission_lock(dir.path(), ADMISSION_LOCK_TIMEOUT).unwrap_err();
        assert!(error.contains("symbolic link"), "{error}");
        assert_eq!(fs::read(&target).unwrap(), b"");
    }

    #[cfg(unix)]
    #[test]
    fn admission_lock_refuses_a_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join(ADMISSION_LOCK_FILE);
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());

        let error = acquire_admission_lock(dir.path(), ADMISSION_LOCK_TIMEOUT).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn session_limit_message_is_short_and_ascii() {
        let live: Vec<String> = (0..4).map(|n| format!("s{n}")).collect();
        let message = session_limit_message(4, &live);
        assert!(message.is_ascii(), "{message}");
        assert!(message.len() < 1024, "{}", message.len());
        assert_eq!(message.lines().count(), 3, "{message}");
    }
}
