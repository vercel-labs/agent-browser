use crate::session_files::{owns_session, remove_daemon_files, SessionFile};
use crate::validation::{is_valid_session_name, sanitize_session_component};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::net::UnixStream;

#[cfg(windows)]
use windows_sys::Win32::Foundation::CloseHandle;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

pub(crate) const INTERNAL_DAEMON_SHUTDOWN_ACTION: &str = "__agent_browser_internal_shutdown";

#[derive(Serialize)]
#[allow(dead_code)]
pub struct Request {
    pub id: String,
    pub action: String,
    #[serde(flatten)]
    pub extra: Value,
}

#[derive(Deserialize, Serialize, Default)]
pub struct Response {
    pub success: bool,
    pub data: Option<Value>,
    pub error: Option<String>,
    /// Machine-readable error code for select failures (e.g. `tab_gone`
    /// when a pinned session's bound tab no longer exists).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Step number under which a `--capture flow` session recorded the command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded: Option<Value>,
}

#[allow(dead_code)]
pub enum Connection {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.read(buf),
            Connection::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.write(buf),
            Connection::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.flush(),
            Connection::Tcp(s) => s.flush(),
        }
    }
}

impl Connection {
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.set_read_timeout(dur),
            Connection::Tcp(s) => s.set_read_timeout(dur),
        }
    }

    pub fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.set_write_timeout(dur),
            Connection::Tcp(s) => s.set_write_timeout(dur),
        }
    }
}

/// Get the base directory for socket/pid files.
/// Priority: AGENT_BROWSER_SOCKET_DIR > XDG_RUNTIME_DIR > ~/.agent-browser > tmpdir
pub fn get_socket_dir() -> PathBuf {
    // 1. Explicit override (ignore empty string)
    let base = if let Ok(dir) = env::var("AGENT_BROWSER_SOCKET_DIR") {
        if !dir.is_empty() {
            PathBuf::from(dir)
        } else if let Ok(runtime_dir) = env::var("XDG_RUNTIME_DIR") {
            if !runtime_dir.is_empty() {
                PathBuf::from(runtime_dir).join("agent-browser")
            } else if let Some(home) = std::env::home_dir() {
                home.join(".agent-browser")
            } else {
                env::temp_dir().join("agent-browser")
            }
        } else if let Some(home) = std::env::home_dir() {
            home.join(".agent-browser")
        } else {
            env::temp_dir().join("agent-browser")
        }
    } else if let Ok(runtime_dir) = env::var("XDG_RUNTIME_DIR") {
        if !runtime_dir.is_empty() {
            PathBuf::from(runtime_dir).join("agent-browser")
        } else if let Some(home) = std::env::home_dir() {
            home.join(".agent-browser")
        } else {
            env::temp_dir().join("agent-browser")
        }
    } else if let Some(home) = std::env::home_dir() {
        home.join(".agent-browser")
    } else {
        env::temp_dir().join("agent-browser")
    };

    if let Ok(namespace) = env::var("AGENT_BROWSER_NAMESPACE") {
        let namespace = sanitize_session_component(&namespace);
        if !namespace.is_empty() {
            return base.join("namespaces").join(namespace).join("run");
        }
    }

    base
}

#[cfg(unix)]
fn get_socket_path(session: &str) -> PathBuf {
    SessionFile::Socket.path(session)
}

fn get_pid_path(session: &str) -> PathBuf {
    SessionFile::Pid.path(session)
}

fn get_version_path(session: &str) -> PathBuf {
    SessionFile::Version.path(session)
}

fn get_config_path(session: &str) -> PathBuf {
    SessionFile::Config.path(session)
}

/// Clean up the stale daemon files of a session
pub fn cleanup_stale_files(session: &str) {
    remove_daemon_files(&get_socket_dir(), session);
}

/// Returns whether a process with the given PID is currently alive.
///
/// On unix, EPERM (process exists but we can't signal it) counts as alive
/// so we don't mis-clean a live daemon owned by a different uid. Only ESRCH
/// ("no such process") is treated as dead.
pub fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    unsafe {
        if libc::kill(pid as i32, 0) == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(windows)]
    unsafe {
        // An exited process can still be opened while any handle to it is
        // open, so check that it has not exited.
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle == 0 {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        ok && code == windows_sys::Win32::Foundation::STILL_ACTIVE as u32
    }
}

/// Returns true only when the process image name starts with "agent-browser" (case-insensitive), and false when it cannot be determined.
/// Another agent-browser process that reuses the PID still passes.
pub fn is_agent_browser_process(pid: u32) -> bool {
    let path: Option<String>;
    #[cfg(target_os = "linux")]
    {
        path = fs::read_link(format!("/proc/{}/exe", pid))
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
    }
    #[cfg(target_os = "macos")]
    {
        let mut buf = vec![0u8; 4096];
        let n =
            unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr() as *mut libc::c_void, 4096) };
        path = if n > 0 {
            Some(String::from_utf8_lossy(&buf[..n as usize]).into_owned())
        } else {
            None
        };
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
        path = unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle == 0 {
                None
            } else {
                let mut buf = [0u16; 1024];
                let mut len = buf.len() as u32;
                let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
                CloseHandle(handle);
                if ok != 0 {
                    Some(String::from_utf16_lossy(&buf[..len as usize]))
                } else {
                    None
                }
            }
        };
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = pid;
        path = None;
    }
    path.and_then(|p| {
        p.rsplit(['/', '\\'])
            .next()
            .map(|n| n.to_ascii_lowercase().starts_with("agent-browser"))
    })
    .unwrap_or(false)
}

/// A currently-running daemon session discovered by [`walk_daemons`].
#[derive(Debug, Clone)]
pub struct ActiveSession {
    pub name: String,
    pub pid: u32,
    /// Contents of the session's `.version` file if present and non-empty.
    pub version: Option<String>,
}

/// Why a session's sidecar files were cleaned up during a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanReason {
    /// The `.pid` file referenced a process that no longer exists.
    ProcessGone,
    /// The `.pid` file could not be parsed as a PID.
    UnreadablePidFile,
    /// A `.sock` file had no corresponding `.pid` file (unix only).
    OrphanedSocket,
    /// The `dashboard.pid` referenced a process that no longer exists.
    DashboardGone,
}

/// A session whose sidecar files were removed as a side effect of a walk.
#[derive(Debug, Clone)]
pub struct CleanedSession {
    pub name: String,
    pub reason: CleanReason,
}

/// Information about the standalone dashboard process, if any.
#[derive(Debug, Clone, Copy)]
pub struct DashboardInfo {
    pub pid: u32,
    pub alive: bool,
}

/// Snapshot of daemon state under [`get_socket_dir()`] after a walk. Stale
/// sidecar files are cleaned up as a side effect and recorded in `cleaned`.
#[derive(Debug, Default)]
pub struct DaemonInventory {
    pub sessions: Vec<ActiveSession>,
    pub cleaned: Vec<CleanedSession>,
    pub dashboard: Option<DashboardInfo>,
}

/// Read the session's `.version` sidecar if present and non-empty.
pub fn read_session_version(session: &str) -> Option<String> {
    let path = SessionFile::Version.path(session);
    fs::read_to_string(&path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Walk the socket directory and classify each `.pid` / `.sock` entry.
///
/// - Live daemons go into `sessions` with their `.version` file contents.
/// - Stale entries (process gone, unreadable pid, orphaned `.sock`) are
///   cleaned via [`cleanup_stale_files`] and recorded in `cleaned`.
/// - `dashboard.pid` lands in `dashboard` with liveness info; if the
///   process is gone, the pid file is removed and a `DashboardGone` entry
///   is added to `cleaned`.
///
/// If the socket directory doesn't exist, returns an empty inventory with
/// no side effects.
pub fn walk_daemons() -> DaemonInventory {
    let socket_dir = get_socket_dir();
    let mut inventory = DaemonInventory::default();

    let entries = match fs::read_dir(&socket_dir) {
        Ok(e) => e,
        Err(_) => return inventory,
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();

        if let Some(session) = name
            .strip_suffix(".pid")
            .filter(|session| is_standalone_dashboard_record(&socket_dir, session).unwrap_or(false))
        {
            if let Ok(s) = fs::read_to_string(entry.path()) {
                if let Ok(pid) = s.trim().parse::<u32>() {
                    let alive = is_pid_alive(pid);
                    inventory.dashboard = Some(DashboardInfo { pid, alive });
                    if !alive
                        && clean_inventory_session(&socket_dir, session, CleanReason::DashboardGone)
                    {
                        inventory.cleaned.push(CleanedSession {
                            name: "dashboard".to_string(),
                            reason: CleanReason::DashboardGone,
                        });
                    }
                }
            }
            continue;
        }

        let session_name = match name.strip_suffix(".pid") {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => continue,
        };

        let pid = match fs::read_to_string(entry.path())
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            Some(p) => p,
            None => {
                if clean_inventory_session(
                    &socket_dir,
                    &session_name,
                    CleanReason::UnreadablePidFile,
                ) {
                    inventory.cleaned.push(CleanedSession {
                        name: session_name,
                        reason: CleanReason::UnreadablePidFile,
                    });
                }
                continue;
            }
        };

        if !is_pid_alive(pid) {
            if clean_inventory_session(&socket_dir, &session_name, CleanReason::ProcessGone) {
                inventory.cleaned.push(CleanedSession {
                    name: session_name,
                    reason: CleanReason::ProcessGone,
                });
            }
            continue;
        }

        let version = read_session_version(&session_name);
        inventory.sessions.push(ActiveSession {
            name: session_name,
            pid,
            version,
        });
    }

    // Orphaned .sock files without a corresponding .pid (unix only).
    #[cfg(unix)]
    if let Ok(entries) = fs::read_dir(&socket_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(session_name) = name.strip_suffix(".sock") {
                if session_name.is_empty() {
                    continue;
                }
                let pid_path = SessionFile::Pid.path_in(&socket_dir, session_name);
                if !pid_path.exists()
                    && clean_inventory_session(
                        &socket_dir,
                        session_name,
                        CleanReason::OrphanedSocket,
                    )
                {
                    inventory.cleaned.push(CleanedSession {
                        name: session_name.to_string(),
                        reason: CleanReason::OrphanedSocket,
                    });
                }
            }
        }
    }

    inventory
}

/// A stale observation can outlive a concurrent start of the same session.
/// Recheck after claiming its spawn lock, and leave in-flight starts alone.
fn clean_inventory_session(socket_dir: &Path, session: &str, reason: CleanReason) -> bool {
    let Some(_lock) = try_lock_session(socket_dir, session) else {
        return false;
    };

    let pid_path = SessionFile::Pid.path_in(socket_dir, session);
    if reason == CleanReason::OrphanedSocket && pid_path.exists() {
        return false;
    }
    let live_pid = fs::read_to_string(&pid_path)
        .ok()
        .and_then(|pid| pid.trim().parse().ok())
        .is_some_and(is_pid_alive);
    if live_pid {
        return false;
    }
    if reason == CleanReason::DashboardGone {
        if !is_standalone_dashboard_record(socket_dir, session).unwrap_or(false) {
            return false;
        }
        let _ = fs::remove_file(pid_path);
        let _ = fs::remove_file(SessionFile::Config.path_in(socket_dir, session));
    } else {
        remove_daemon_files(socket_dir, session);
    }
    true
}

/// A session may itself be named `dashboard`. It publishes a version record
/// before releasing the admission lock, which the standalone dashboard lacks.
pub(crate) fn is_standalone_dashboard_record(
    socket_dir: &Path,
    session: &str,
) -> std::io::Result<bool> {
    Ok(session.eq_ignore_ascii_case("dashboard")
        && !SessionFile::Version
            .path_in(socket_dir, session)
            .try_exists()?)
}

/// The standalone dashboard and an identically named session share legacy
/// sidecar names. A live dashboard keeps those files until it stops.
pub(crate) fn ensure_no_dashboard_conflict(socket_dir: &Path, session: &str) -> Result<(), String> {
    if is_standalone_dashboard_record(socket_dir, session)
        .map_err(|e| format!("Failed to check dashboard state: {e}"))?
        && fs::read_to_string(SessionFile::Pid.path_in(socket_dir, session))
            .ok()
            .and_then(|pid| pid.trim().parse::<u32>().ok())
            .filter(|pid| *pid != 0)
            .is_some_and(is_pid_alive)
    {
        return Err(format!(
            "Session '{session}' shares its files with the running dashboard. Choose another session name or run `agent-browser dashboard stop`."
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn get_port_path(session: &str) -> PathBuf {
    SessionFile::Port.path(session)
}

#[cfg(windows)]
fn port_identity_for_session(session: &str) -> String {
    if let Ok(namespace) = env::var("AGENT_BROWSER_NAMESPACE") {
        let namespace = sanitize_session_component(&namespace);
        if !namespace.is_empty() {
            return format!("{}:{}", namespace, session);
        }
    }
    session.to_string()
}

#[cfg(windows)]
pub fn get_port_for_session(session: &str) -> u16 {
    let mut hash: i32 = 0;
    for c in port_identity_for_session(session).chars() {
        hash = ((hash << 5).wrapping_sub(hash)).wrapping_add(c as i32);
    }
    // Correct logic: first take absolute modulo, then cast to u16
    // Using unsigned_abs() to safely handle i32::MIN
    49152 + ((hash.unsigned_abs() as u32 % 16383) as u16)
}

/// Read the actual daemon port from the `.port` file written by the daemon.
/// There is no hash-derived fallback: the hash ignores the socket directory,
/// so before this session's daemon writes its file that port can belong to
/// another daemon with the same session name.
#[cfg(windows)]
pub fn resolve_port(session: &str) -> Option<u16> {
    fs::read_to_string(get_port_path(session))
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
}

pub fn daemon_ready(session: &str) -> bool {
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        UnixStream::connect(&socket_path).is_ok()
    }
    #[cfg(windows)]
    {
        resolve_port(session).is_some_and(|port| {
            TcpStream::connect_timeout(
                &format!("127.0.0.1:{}", port).parse().unwrap(),
                Duration::from_millis(50),
            )
            .is_ok()
        })
    }
}

/// Result of ensure_daemon indicating whether a new daemon was started
pub struct DaemonResult {
    /// True if we connected to an existing daemon, false if we started a new one
    pub already_running: bool,
    /// True if an existing daemon was intentionally restarted to satisfy
    /// current daemon-only configuration.
    pub restarted: bool,
}

/// Options forwarded to the daemon process as environment variables.
/// Note: `confirm_interactive` is intentionally absent -- it is a CLI-side
/// UX concern (prompting the user on stdin) and not a daemon configuration.
/// The daemon only needs `confirm_actions` to gate action categories.
pub struct DaemonOptions<'a> {
    pub headed: bool,
    pub debug: bool,
    pub executable_path: Option<&'a str>,
    pub extensions: &'a [String],
    pub init_scripts: &'a [String],
    pub enable: &'a [String],
    pub args: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    pub proxy: Option<&'a str>,
    pub proxy_bypass: Option<&'a str>,
    pub proxy_username: Option<&'a str>,
    pub proxy_password: Option<&'a str>,
    pub ignore_https_errors: bool,
    pub allow_file_access: bool,
    pub hide_scrollbars: bool,
    pub webgpu: bool,
    pub smooth_scrolling: bool,
    pub profile: Option<&'a str>,
    pub state: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub device: Option<&'a str>,
    pub session_name: Option<&'a str>,
    pub restore_save: Option<&'a str>,
    pub restore_check_url: Option<&'a str>,
    pub restore_check_text: Option<&'a str>,
    pub restore_check_fn: Option<&'a str>,
    pub download_path: Option<&'a str>,
    pub allowed_domains: Option<&'a [String]>,
    pub action_policy: Option<&'a str>,
    pub confirm_actions: Option<&'a str>,
    pub engine: Option<&'a str>,
    pub auto_connect: bool,
    pub pin_tab: bool,
    pub idle_timeout: Option<&'a str>,
    pub default_timeout: Option<u64>,
    pub cdp: Option<&'a str>,
    pub cdp_headers: Option<&'a str>,
    pub no_auto_dialog: bool,
    pub plugins: Option<&'a str>,
}

impl DaemonOptions<'static> {
    /// No option set: what a daemon started only to close its session needs.
    pub fn bare() -> Self {
        DaemonOptions {
            headed: false,
            debug: false,
            executable_path: None,
            extensions: &[],
            init_scripts: &[],
            enable: &[],
            args: None,
            user_agent: None,
            proxy: None,
            proxy_bypass: None,
            proxy_username: None,
            proxy_password: None,
            ignore_https_errors: false,
            allow_file_access: false,
            hide_scrollbars: true,
            webgpu: false,
            smooth_scrolling: false,
            profile: None,
            state: None,
            provider: None,
            device: None,
            session_name: None,
            restore_save: None,
            restore_check_url: None,
            restore_check_text: None,
            restore_check_fn: None,
            download_path: None,
            allowed_domains: None,
            action_policy: None,
            confirm_actions: None,
            engine: None,
            auto_connect: false,
            pin_tab: false,
            idle_timeout: None,
            default_timeout: None,
            cdp: None,
            cdp_headers: None,
            no_auto_dialog: false,
            plugins: None,
        }
    }
}

fn apply_daemon_env(cmd: &mut Command, session: &str, opts: &DaemonOptions) {
    cmd.env("AGENT_BROWSER_DAEMON", "1")
        .env("AGENT_BROWSER_SESSION", session);

    if opts.headed {
        cmd.env("AGENT_BROWSER_HEADED", "1");
    }
    if opts.debug {
        cmd.env("AGENT_BROWSER_DEBUG", "1");
    }
    if let Some(path) = opts.executable_path {
        cmd.env("AGENT_BROWSER_EXECUTABLE_PATH", path);
    }
    if !opts.extensions.is_empty() {
        cmd.env("AGENT_BROWSER_EXTENSIONS", opts.extensions.join(","));
    }
    if !opts.init_scripts.is_empty() {
        cmd.env("AGENT_BROWSER_INIT_SCRIPTS", opts.init_scripts.join(","));
    }
    if !opts.enable.is_empty() {
        cmd.env("AGENT_BROWSER_ENABLE", opts.enable.join(","));
    }
    if let Some(a) = opts.args {
        cmd.env("AGENT_BROWSER_ARGS", a);
    }
    if let Some(ua) = opts.user_agent {
        cmd.env("AGENT_BROWSER_USER_AGENT", ua);
    }
    if let Some(p) = opts.proxy {
        cmd.env("AGENT_BROWSER_PROXY", p);
        for (name, value) in [
            ("AGENT_BROWSER_PROXY_USERNAME", opts.proxy_username),
            ("AGENT_BROWSER_PROXY_PASSWORD", opts.proxy_password),
        ] {
            if let Some(value) = value {
                cmd.env(name, value);
            } else {
                cmd.env_remove(name);
            }
        }
    }
    if let Some(pb) = opts.proxy_bypass {
        cmd.env("AGENT_BROWSER_PROXY_BYPASS", pb);
    }
    if opts.ignore_https_errors {
        cmd.env("AGENT_BROWSER_IGNORE_HTTPS_ERRORS", "1");
    }
    if opts.allow_file_access {
        cmd.env("AGENT_BROWSER_ALLOW_FILE_ACCESS", "1");
    }
    cmd.env(
        "AGENT_BROWSER_HIDE_SCROLLBARS",
        if opts.hide_scrollbars { "1" } else { "0" },
    );
    if opts.webgpu {
        cmd.env("AGENT_BROWSER_WEBGPU", "1");
    }
    if opts.smooth_scrolling {
        cmd.env("AGENT_BROWSER_SMOOTH_SCROLLING", "1");
    }
    if let Some(prof) = opts.profile {
        cmd.env("AGENT_BROWSER_PROFILE", prof);
    }
    if let Some(st) = opts.state {
        cmd.env("AGENT_BROWSER_STATE", st);
    }
    if let Some(p) = opts.provider {
        cmd.env("AGENT_BROWSER_PROVIDER", p);
    }
    if let Some(d) = opts.device {
        cmd.env("AGENT_BROWSER_IOS_DEVICE", d);
    }
    if let Some(sn) = opts.session_name {
        cmd.env("AGENT_BROWSER_SESSION_NAME", sn);
    }
    if let Some(policy) = opts.restore_save {
        cmd.env("AGENT_BROWSER_RESTORE_SAVE", policy);
    }
    if let Some(check) = opts.restore_check_url {
        cmd.env("AGENT_BROWSER_RESTORE_CHECK_URL", check);
    }
    if let Some(check) = opts.restore_check_text {
        cmd.env("AGENT_BROWSER_RESTORE_CHECK_TEXT", check);
    }
    if let Some(check) = opts.restore_check_fn {
        cmd.env("AGENT_BROWSER_RESTORE_CHECK_FN", check);
    }
    if let Some(dp) = opts.download_path {
        cmd.env("AGENT_BROWSER_DOWNLOAD_PATH", dp);
    }
    if let Some(ad) = opts.allowed_domains {
        cmd.env("AGENT_BROWSER_ALLOWED_DOMAINS", ad.join(","));
    } else if crate::native::network::check_allowed_domains_env().is_err() {
        // Only a command that cannot run a browser gets this far with an
        // unusable list (the others stop earlier); the daemon it starts would
        // refuse to boot on it.
        cmd.env_remove("AGENT_BROWSER_ALLOWED_DOMAINS");
    }
    if let Some(ap) = opts.action_policy {
        cmd.env("AGENT_BROWSER_ACTION_POLICY", ap);
    }
    if let Some(ca) = opts.confirm_actions {
        cmd.env("AGENT_BROWSER_CONFIRM_ACTIONS", ca);
    }
    if let Some(engine) = opts.engine {
        cmd.env("AGENT_BROWSER_ENGINE", engine);
    }
    if opts.auto_connect {
        cmd.env("AGENT_BROWSER_AUTO_CONNECT", "1");
    }
    if opts.pin_tab {
        cmd.env("AGENT_BROWSER_PIN_TAB", "1");
    }
    if let Some(idle) = opts.idle_timeout {
        cmd.env("AGENT_BROWSER_IDLE_TIMEOUT_MS", idle);
    }
    if let Some(timeout) = opts.default_timeout {
        cmd.env("AGENT_BROWSER_DEFAULT_TIMEOUT", timeout.to_string());
    }
    if let Some(cdp) = opts.cdp {
        cmd.env("AGENT_BROWSER_CDP", cdp);
    }
    if let Some(headers) = opts.cdp_headers {
        cmd.env("AGENT_BROWSER_CDP_HEADERS", headers);
    }
    if opts.no_auto_dialog {
        cmd.env("AGENT_BROWSER_NO_AUTO_DIALOG", "1");
    }
    if let Some(plugins) = opts.plugins {
        cmd.env("AGENT_BROWSER_PLUGINS", plugins);
    }
}

fn daemon_config_fingerprint(opts: &DaemonOptions) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    opts.debug.hash(&mut hasher);
    opts.action_policy.hash(&mut hasher);
    opts.confirm_actions.hash(&mut hasher);
    opts.idle_timeout.hash(&mut hasher);
    opts.default_timeout.hash(&mut hasher);
    opts.no_auto_dialog.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Daemon-owned options as written to `<session>.config`. The daemon reads
/// these from env at startup, so changing one requires a restart.
fn daemon_config_json(opts: &DaemonOptions) -> String {
    json!({
        "debug": opts.debug,
        "action_policy": opts.action_policy,
        "confirm_actions": opts.confirm_actions,
        "idle_timeout": opts.idle_timeout,
        "default_timeout": opts.default_timeout,
        "no_auto_dialog": opts.no_auto_dialog,
    })
    .to_string()
}

/// Whether the running daemon's stored config satisfies this invocation.
/// Only `debug` needs a restart: it redirects the daemon's stderr at startup.
/// Every other option is a session setting the daemon applies in place when
/// the command carries it.
fn daemon_config_compatible(stored: &str, opts: &DaemonOptions) -> bool {
    let Ok(stored) = serde_json::from_str::<Value>(stored) else {
        // Config from an older CLI is a bare hash: compare it exactly.
        return stored.trim() == daemon_config_fingerprint(opts);
    };
    stored.get("debug") == Some(&Value::Bool(opts.debug))
}

/// Default timeout the session's running daemon was started with, so a
/// command that omits it waits on the client as long as the daemon does.
pub fn running_daemon_default_timeout(session: &str) -> Option<u64> {
    let stored = fs::read_to_string(get_config_path(session)).ok()?;
    serde_json::from_str::<Value>(&stored)
        .ok()?
        .get("default_timeout")?
        .as_u64()
}

/// Records a default timeout changed while the daemon runs, so a command that
/// omits the flag waits on the client as long as the daemon now does. `None`
/// removes it. A missing or legacy config is left alone.
pub fn record_daemon_default_timeout(session: &str, timeout: Option<u64>) {
    let path = get_config_path(session);
    let Ok(stored) = fs::read_to_string(&path) else {
        return;
    };
    let Ok(Value::Object(mut config)) = serde_json::from_str::<Value>(&stored) else {
        return;
    };
    match timeout {
        Some(ms) => config.insert("default_timeout".to_string(), json!(ms)),
        None => config.remove("default_timeout"),
    };
    let _ = fs::write(&path, Value::Object(config).to_string());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonConfigStatus {
    Matches,
    Missing,
    Different,
}

fn daemon_config_status(session: &str, opts: &DaemonOptions) -> DaemonConfigStatus {
    match fs::read_to_string(get_config_path(session)) {
        Ok(stored) if daemon_config_compatible(&stored, opts) => DaemonConfigStatus::Matches,
        Ok(_) => DaemonConfigStatus::Different,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DaemonConfigStatus::Missing,
        Err(_) => DaemonConfigStatus::Different,
    }
}

fn daemon_config_matches(session: &str, opts: &DaemonOptions) -> bool {
    daemon_config_status(session, opts) == DaemonConfigStatus::Matches
}

fn write_daemon_config(session: &str, opts: &DaemonOptions) {
    let _ = fs::write(get_config_path(session), daemon_config_json(opts));
}

fn daemon_pid_matches(session: &str, expected_pid: u32) -> bool {
    fs::read_to_string(get_pid_path(session))
        .ok()
        .and_then(|pid| pid.trim().parse::<u32>().ok())
        == Some(expected_pid)
}

fn ready_spawned_daemon_result(
    session: &str,
    opts: &DaemonOptions,
    spawned_pid: Option<u32>,
    restarted: bool,
) -> Option<DaemonResult> {
    if spawned_pid.is_some_and(|pid| daemon_pid_matches(session, pid)) {
        write_daemon_config(session, opts);
        return Some(DaemonResult {
            already_running: false,
            restarted,
        });
    }

    if daemon_config_matches(session, opts) {
        return Some(DaemonResult {
            already_running: true,
            restarted,
        });
    }

    None
}

fn ready_existing_daemon_result(
    session: &str,
    opts: &DaemonOptions,
    timeout: Duration,
) -> Option<DaemonResult> {
    match daemon_config_status(session, opts) {
        DaemonConfigStatus::Matches => Some(DaemonResult {
            already_running: true,
            restarted: false,
        }),
        DaemonConfigStatus::Missing => {
            if wait_for_matching_ready_daemon(session, opts, timeout) {
                Some(DaemonResult {
                    already_running: true,
                    restarted: false,
                })
            } else {
                None
            }
        }
        DaemonConfigStatus::Different => None,
    }
}

fn wait_for_matching_ready_daemon(session: &str, opts: &DaemonOptions, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if daemon_config_matches(session, opts) {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    daemon_config_matches(session, opts)
}

fn concurrent_daemon_config_error(session: &str) -> String {
    format!(
        "A daemon for session '{}' started concurrently with different daemon configuration. Retry the command so agent-browser can restart it with the requested configuration.",
        session
    )
}

/// Check if the running daemon's version matches this CLI binary.
/// Returns false when the version file is missing — an unversioned daemon
/// is most likely a stale leftover from before version tracking was added
/// (or from the Node.js era), and silently reusing it is the exact bug
/// this check exists to prevent. The one-time cost of an unnecessary
/// restart on the first upgrade is preferable to silent failures.
fn daemon_version_matches(session: &str) -> bool {
    let version_path = get_version_path(session);
    match fs::read_to_string(&version_path) {
        Ok(v) => v.trim() == env!("CARGO_PKG_VERSION"),
        Err(_) => false,
    }
}

/// Kill a running daemon by reading its PID file and sending a kill signal.
fn kill_stale_daemon(session: &str) {
    // Remove the socket first so no new connections reach the old daemon
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        let _ = fs::remove_file(&socket_path);
    }

    let pid_path = get_pid_path(session);
    if let Ok(pid_str) = fs::read_to_string(&pid_path) {
        if let Some(pid) = pid_str
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|p| is_agent_browser_process(*p))
        {
            #[cfg(unix)]
            {
                unsafe {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
                // Wait up to 1s for graceful shutdown, then force-kill
                for _ in 0..10 {
                    thread::sleep(Duration::from_millis(100));
                    if unsafe { libc::kill(pid as i32, 0) } != 0 {
                        break;
                    }
                }
                // Force-kill if still alive
                if unsafe { libc::kill(pid as i32, 0) } == 0 {
                    unsafe {
                        libc::kill(pid as i32, libc::SIGKILL);
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
            #[cfg(windows)]
            {
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/F"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                thread::sleep(Duration::from_millis(500));
            }
        }
    }

    // Clean up leftover files regardless
    cleanup_stale_files(session);
}

fn wait_for_daemon_exit(session: &str, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if !daemon_ready(session) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    !daemon_ready(session)
}

fn request_graceful_daemon_shutdown(session: &str) -> bool {
    let close_cmd = json!({
        "id": "restart-close",
        "action": INTERNAL_DAEMON_SHUTDOWN_ACTION
    });

    match send_command(close_cmd, session) {
        Ok(resp) if resp.success => wait_for_daemon_exit(session, Duration::from_secs(5)),
        _ => false,
    }
}

fn stop_existing_daemon_for_restart(session: &str) {
    if !request_graceful_daemon_shutdown(session) {
        kill_stale_daemon(session);
    }
}

/// Stops a session's daemon without a `close`, so the session's stored
/// settings stay, the same way a restart stops it.
pub fn stop_daemon(session: &str) {
    stop_existing_daemon_for_restart(session);
}

/// Marks this process's stdout and stderr non-inheritable so a detached child cannot hold a reader's pipes open.
#[cfg(windows)]
pub(crate) fn prevent_stdio_handle_inheritance() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT};

    for handle in [
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ] {
        if !handle.is_null() {
            unsafe { SetHandleInformation(handle as HANDLE, HANDLE_FLAG_INHERIT, 0) };
        }
    }
}

/// Exclusive hold on a session's `.lock` file, released when dropped or when
/// the process exits. The file is opened close-on-exec, so a spawned daemon
/// does not keep the lock. On Unix the file is owner-only (0600).
pub(crate) struct SpawnLock {
    _file: fs::File,
}

impl SpawnLock {
    pub(crate) fn acquire(session: &str) -> Result<Self, String> {
        let socket_dir = get_socket_dir();
        fs::create_dir_all(&socket_dir)
            .map_err(|e| format!("Failed to create socket directory: {}", e))?;
        let path = SessionFile::Lock.path_in(&socket_dir, session);
        let file = open_lock_file(&path)?;
        file.lock()
            .map_err(|e| format!("Failed to lock session {}: {}", session, e))?;
        Ok(Self { _file: file })
    }
}

fn try_lock_session(socket_dir: &Path, session: &str) -> Option<fs::File> {
    let lock = open_lock_file(&SessionFile::Lock.path_in(socket_dir, session)).ok()?;
    lock.try_lock().ok()?;
    Some(lock)
}

/// A concurrent caller may be replacing this daemon under the spawn lock.
/// It cleans the old files itself before publishing the replacement.
pub(crate) fn cleanup_finished_session(socket_dir: &Path, session: &str, pid: u32) {
    let Some(_lock) = try_lock_session(socket_dir, session) else {
        return;
    };
    if owns_session(socket_dir, session, pid) {
        remove_daemon_files(socket_dir, session);
    }
}

/// Checks the opt-in session limit and holds the directory's admission lock
/// until the caller publishes its PID. Like a spawn lock, the lock file stays
/// in place so concurrent processes always lock the same file.
pub(crate) fn lock_session_capacity(socket_dir: &Path) -> Result<Option<fs::File>, String> {
    const LIMIT_ENV: &str = "AGENT_BROWSER_MAX_SESSIONS";
    let invalid_limit = || format!("{LIMIT_ENV} must be a positive integer");
    let limit = match env::var(LIMIT_ENV) {
        Ok(raw) => raw
            .parse::<std::num::NonZeroUsize>()
            .map_err(|_| invalid_limit())?
            .get(),
        Err(env::VarError::NotPresent) => return Ok(None),
        Err(env::VarError::NotUnicode(_)) => return Err(invalid_limit()),
    };

    let path = socket_dir.join(".session-capacity.lock");
    let lock = open_lock_file(&path)?;
    lock.lock().map_err(|e| {
        format!(
            "Failed to lock session capacity in {}: {e}",
            socket_dir.display()
        )
    })?;
    let active = count_live_session_pids(socket_dir).map_err(|e| {
        format!(
            "Failed to count active sessions in {}: {e}",
            socket_dir.display()
        )
    })?;
    if active >= limit {
        return Err(format!(
            "Session limit reached ({LIMIT_ENV}={limit}). Run `agent-browser session list` to find a session, then `agent-browser --session <name> close` to free a slot."
        ));
    }
    Ok(Some(lock))
}

/// Counts PID records without cleaning sidecars that another daemon can own.
fn count_live_session_pids(socket_dir: &Path) -> std::io::Result<usize> {
    let mut active = 0;
    for entry in fs::read_dir(socket_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(session) = name.to_str().and_then(|name| name.strip_suffix(".pid")) else {
            continue;
        };
        if !is_valid_session_name(session) || is_standalone_dashboard_record(socket_dir, session)? {
            continue;
        }
        let record = match read_pid_record(&entry) {
            Ok(record) => record,
            // A daemon can shut down while the directory is being read.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let Some(pid) = record
            .as_deref()
            .and_then(|record| std::str::from_utf8(record).ok())
            .and_then(|record| record.trim().parse::<u32>().ok())
            .filter(|pid| *pid != 0)
        else {
            continue;
        };
        #[cfg(unix)]
        if i32::try_from(pid).is_err() {
            continue;
        }
        if is_pid_alive(pid) {
            active += 1;
        }
    }
    Ok(active)
}

fn read_pid_record(entry: &fs::DirEntry) -> std::io::Result<Option<Vec<u8>>> {
    if !entry.file_type()?.is_file() {
        return Ok(None);
    }
    fs::read(entry.path()).map(Some)
}

/// Opens the lock file without following a symlink. On Unix the file must be
/// a regular file owned by the current user; a wider mode left by an earlier
/// version is narrowed to 0600 through the open descriptor.
fn open_lock_file(path: &Path) -> Result<fs::File, String> {
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return format!(
                "Refusing session lock {}: it is a symbolic link",
                path.display()
            );
        }
        format!("Failed to open session lock {}: {}", path.display(), e)
    })?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        let meta = file
            .metadata()
            .map_err(|e| format!("Failed to inspect session lock {}: {e}", path.display()))?;
        if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!(
                "Refusing session lock {}: it is not a regular file",
                path.display()
            ));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let meta = file
            .metadata()
            .map_err(|e| format!("Failed to inspect session lock {}: {}", path.display(), e))?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if !meta.is_file() {
            return Err(format!(
                "Refusing session lock {}: it is not a regular file",
                path.display()
            ));
        }
        if meta.uid() != euid {
            return Err(format!(
                "Refusing session lock {}: it is owned by uid {}, not the current user",
                path.display(),
                meta.uid()
            ));
        }
        if meta.mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|e| {
                    format!("Failed to restrict session lock {}: {}", path.display(), e)
                })?;
        }
    }
    Ok(file)
}

/// Whether a `close` has nothing to do: the session has no daemon to answer it
/// and keeps no stored settings, which only a daemon can enforce. Holding the
/// spawn lock makes the answer final, so a daemon another command starts at the
/// same moment is not missed (issue #2709).
///
/// `cleanup` runs while that lock is still held, for callers that end the
/// session in place. A daemon cannot start between the decision and the cleanup,
/// so it never finds the tab binding and attach record already gone.
pub fn close_without_daemon<F>(session: &str, cleanup: F) -> Result<bool, String>
where
    F: FnOnce(),
{
    let _lock = SpawnLock::acquire(session)?;
    if daemon_ready(session) || crate::session_settings::has_stored(session) {
        return Ok(false);
    }
    cleanup();
    Ok(true)
}

/// Returns a ready daemon for the session, starting one if needed. Callers for
/// the same session take turns, so one that arrives while another is starting
/// the daemon attaches to it.
pub fn ensure_daemon(session: &str, opts: &DaemonOptions) -> Result<DaemonResult, String> {
    let _lock = SpawnLock::acquire(session)?;
    ensure_daemon_locked(session, opts)
}

fn ensure_daemon_locked(session: &str, opts: &DaemonOptions) -> Result<DaemonResult, String> {
    let socket_dir = get_socket_dir();
    ensure_no_dashboard_conflict(&socket_dir, session)?;
    let mut restarted = false;

    // Socket connectivity is the sole liveness check — no PID check — so
    // callers in a different PID namespace (e.g. unshare) can still reuse
    // an existing daemon they can reach over the socket.
    //
    // No settle-sleep here: this runs on every CLI invocation, so a fixed
    // delay would tax every command (a 150ms sleep used to dominate warm
    // command latency). The rare race where the daemon exits right after
    // this check is handled at request time: callers respawn via
    // ensure_daemon when the request fails with daemon_unreachable().
    if daemon_ready(session) {
        // Check version: if the running daemon is from a different CLI
        // version (e.g. after an upgrade), kill it and start a fresh one.
        if !daemon_version_matches(session) {
            eprintln!(
                "{} Daemon version mismatch detected, restarting...",
                crate::color::warning_indicator()
            );
            stop_existing_daemon_for_restart(session);
            restarted = true;
            // Fall through to spawn a new daemon below
        } else {
            match ready_existing_daemon_result(session, opts, Duration::from_secs(1)) {
                Some(result) => return Ok(result),
                None => {
                    stop_existing_daemon_for_restart(session);
                    restarted = true;
                }
            }
        }
    }

    // Clean up any stale socket/pid files before starting fresh
    cleanup_stale_files(session);

    // Ensure socket directory exists
    if !socket_dir.exists() {
        fs::create_dir_all(&socket_dir)
            .map_err(|e| format!("Failed to create socket directory: {}", e))?;
    }

    // Pre-flight check: Validate socket path length (Unix limit is 104 bytes including null terminator)
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        let path_len = socket_path.as_os_str().len();
        if path_len > 103 {
            return Err(format!(
                "Session name '{}' is too long. Socket path would be {} bytes (max 103).\n\
                 Use a shorter session name or set AGENT_BROWSER_SOCKET_DIR to a shorter path.",
                session, path_len
            ));
        }
    }

    // Pre-flight check: Verify socket directory is writable
    {
        let test_file = socket_dir.join(".write_test");
        match fs::write(&test_file, b"") {
            Ok(_) => {
                let _ = fs::remove_file(&test_file);
            }
            Err(e) => {
                return Err(format!(
                    "Socket directory '{}' is not writable: {}",
                    socket_dir.display(),
                    e
                ));
            }
        }
    }

    let exe_path = env::current_exe().map_err(|e| e.to_string())?;
    let exe_path = exe_path.canonicalize().unwrap_or(exe_path);

    #[allow(unused_assignments)]
    let mut daemon_child: Option<std::process::Child> = None;

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        let mut cmd = Command::new(&exe_path);
        cmd.env("AGENT_BROWSER_DAEMON", "1");
        apply_daemon_env(&mut cmd, session, opts);

        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }

        daemon_child = Some(
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("Failed to start daemon: {}", e))?,
        );
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        prevent_stdio_handle_inheritance();

        let mut cmd = Command::new(&exe_path);
        cmd.env("AGENT_BROWSER_DAEMON", "1");
        apply_daemon_env(&mut cmd, session, opts);

        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        const DETACHED_PROCESS: u32 = 0x00000008;

        daemon_child = Some(
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("Failed to start daemon: {}", e))?,
        );
    }

    let spawned_pid = daemon_child.as_ref().map(|child| child.id());

    for _ in 0..50 {
        if daemon_ready(session) {
            if let Some(result) = ready_spawned_daemon_result(session, opts, spawned_pid, restarted)
            {
                return Ok(result);
            }
            if wait_for_matching_ready_daemon(session, opts, Duration::from_secs(1)) {
                return Ok(DaemonResult {
                    already_running: true,
                    restarted,
                });
            }
            return Err(concurrent_daemon_config_error(session));
        }

        // Detect early daemon exit and surface the real error from stderr
        if let Some(ref mut child) = daemon_child {
            if let Ok(Some(_)) = child.try_wait() {
                let mut stderr_output = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut stderr_output);
                }
                let stderr_trimmed = stderr_output.trim();

                // If the daemon failed because another instance won the bind
                // race ("Address already in use"), check whether that winner is
                // now accepting connections and piggyback on it.
                if stderr_trimmed.contains("Address already in use")
                    || stderr_trimmed.contains("Failed to bind")
                {
                    thread::sleep(Duration::from_millis(200));
                    if daemon_ready(session) {
                        if wait_for_matching_ready_daemon(session, opts, Duration::from_secs(1)) {
                            return Ok(DaemonResult {
                                already_running: true,
                                restarted,
                            });
                        }
                        return Err(concurrent_daemon_config_error(session));
                    }
                }

                if !stderr_trimmed.is_empty() {
                    let msg = if stderr_trimmed.len() > 500 {
                        let mut end = 500;
                        while !stderr_trimmed.is_char_boundary(end) {
                            end -= 1;
                        }
                        &stderr_trimmed[..end]
                    } else {
                        stderr_trimmed
                    };
                    return Err(format!("Daemon process exited during startup:\n{}", msg));
                }
                return Err(
                    "Daemon process exited during startup with no error output. \
                     Re-run with --debug for more details."
                        .to_string(),
                );
            }
        }

        thread::sleep(Duration::from_millis(100));
    }

    // The daemon never became reachable; do not leave it running unattended.
    if let Some(mut child) = daemon_child {
        let _ = child.kill();
        let _ = child.wait();
        if spawned_pid.is_some_and(|pid| owns_session(&socket_dir, session, pid)) {
            remove_daemon_files(&socket_dir, session);
        }
    }

    #[cfg(unix)]
    let endpoint_info = format!("socket: {}", SessionFile::Socket.path(session).display());
    #[cfg(windows)]
    let endpoint_info = match resolve_port(session) {
        Some(port) => format!("port: 127.0.0.1:{}", port),
        None => format!("no port file in {}", get_socket_dir().display()),
    };

    Err(format!("Daemon failed to start ({})", endpoint_info))
}

fn connect(session: &str) -> Result<Connection, String> {
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        UnixStream::connect(&socket_path)
            .map(Connection::Unix)
            .map_err(|e| format!("Failed to connect: {}", e))
    }
    #[cfg(windows)]
    {
        let port = resolve_port(session)
            .ok_or_else(|| "Failed to connect: daemon has not written its port".to_string())?;
        TcpStream::connect(format!("127.0.0.1:{}", port))
            .map(Connection::Tcp)
            .map_err(|e| format!("Failed to connect: {}", e))
    }
}

/// Failure of a single request attempt, split by whether the daemon may have
/// received the request.
#[derive(Debug)]
enum SendError {
    /// Connecting failed, or the write failed before any byte was accepted.
    NotSent(String),
    /// At least part of the request was written, then the write, the read, or
    /// response parsing failed. The daemon may already have executed it.
    OutcomeUnknown(String),
}

/// Actions that only read state, so re-sending one after a lost response
/// cannot change the page. Anything not listed is treated as mutating.
const READ_ONLY_ACTIONS: &[&str] = &[
    "url",
    "title",
    "snapshot",
    "gettext",
    "getattribute",
    "isvisible",
    "isenabled",
    "ischecked",
    "boundingbox",
    "innerhtml",
    "inputvalue",
    "count",
    "styles",
    "cookies_get",
    "storage_get",
    "tab_list",
    "cdp_url",
    "stream_status",
];

fn is_read_only(cmd: &Value) -> bool {
    cmd.get("action")
        .and_then(Value::as_str)
        .is_some_and(|action| READ_ONLY_ACTIONS.contains(&action))
}

pub fn send_command(cmd: Value, session: &str) -> Result<Response, String> {
    send_with_retry(is_read_only(&cmd), || send_command_once(&cmd, session))
}

/// Retry transient errors (EAGAIN/EWOULDBLOCK/connection issues). Once a
/// request was written, only read-only actions are re-sent; a mutating one
/// (click, fill, eval, navigation) could otherwise run twice, so it fails with
/// code `outcome_unknown` instead.
fn send_with_retry(
    read_only: bool,
    mut send_once: impl FnMut() -> Result<Response, SendError>,
) -> Result<Response, String> {
    const MAX_RETRIES: u32 = 5;
    const RETRY_DELAY_MS: u64 = 200;

    let mut last_error = String::new();

    for attempt in 0..MAX_RETRIES {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(RETRY_DELAY_MS * (attempt as u64)));
        }

        let e = match send_once() {
            Ok(response) => return Ok(response),
            Err(SendError::OutcomeUnknown(e)) if !read_only => {
                return Ok(Response {
                    success: false,
                    error: Some(format!(
                        "{} (the command reached the daemon but no response came back; \
                         it may or may not have run, so it was not retried)",
                        e
                    )),
                    code: Some("outcome_unknown".to_string()),
                    ..Default::default()
                });
            }
            Err(SendError::OutcomeUnknown(e)) | Err(SendError::NotSent(e)) => e,
        };
        if !is_transient_error(&e) {
            return Err(e);
        }
        last_error = e;
    }

    Err(format!(
        "{} (after {} retries - daemon may be busy or unresponsive)",
        last_error, MAX_RETRIES
    ))
}

/// Check if an error is transient and worth retrying against the SAME daemon.
/// Transient errors include:
/// - EAGAIN/EWOULDBLOCK (os error 35 on macOS, 11 on Linux)
/// - EOF errors (daemon closed connection before responding)
/// - Connection reset/broken pipe (daemon crashed or restarting)
///
/// Connection refused / missing socket are NOT transient: no daemon is
/// listening, so backing off cannot help. Callers use daemon_unreachable()
/// to respawn via ensure_daemon and retry once instead.
fn is_transient_error(error: &str) -> bool {
    has_os_error(error, 35) // EAGAIN on macOS
        || has_os_error(error, 11) // EAGAIN on Linux
        || error.contains("WouldBlock")
        || error.contains("Resource temporarily unavailable")
        || error.contains("EOF")
        || error.contains("line 1 column 0") // Empty JSON response
        || error.contains("Connection reset")
        || error.contains("Broken pipe")
        || has_os_error(error, 54) // Connection reset by peer (macOS)
        || has_os_error(error, 104) // Connection reset by peer (Linux)
        || has_os_error(error, 10054) // Connection reset by peer (Windows)
}

/// True when the error means no daemon is listening on the session socket
/// (exited or never started), as opposed to a live-but-busy daemon. The
/// remedy is a respawn through ensure_daemon, not a retry.
pub fn daemon_unreachable(error: &str) -> bool {
    error.contains("Failed to connect")
        || has_os_error(error, 2) // No such file or directory (socket gone)
        || has_os_error(error, 61) // Connection refused (macOS)
        || has_os_error(error, 111) // Connection refused (Linux)
        || has_os_error(error, 10061) // Connection refused (Windows)
}

/// Exact `(os error N)` match. Bare substring checks like "os error 11"
/// also matched "os error 111" (connection refused on Linux), which made
/// EAGAIN handling swallow refused connections.
fn has_os_error(error: &str, code: u32) -> bool {
    error.contains(&format!("(os error {})", code))
}

/// Socket read timeout for one request. Ordinary commands get a 30s floor.
/// Commands carrying an operation timeout (the wait family, which
/// parse_command stamps with AGENT_BROWSER_DEFAULT_TIMEOUT when no explicit
/// --timeout is given) get that timeout plus margin, so the daemon can report
/// a proper operation timeout instead of the client dying with EAGAIN at 30s
/// and a mutating command failing with outcome_unknown while it still runs.
///
/// The env var is deliberately NOT consulted here. Reading it would apply a
/// long wait budget to every command, so a genuinely hung daemon on a simple
/// `url`/`title`/`snapshot` call would take the full budget to surface
/// instead of 30s. Only commands that actually carry a `timeout` field get
/// the extended budget, and that field is set client-side per invocation,
/// avoiding the daemon's spawn-time env snapshot drifting from the client.
pub(crate) fn read_timeout_for(cmd: &Value) -> Duration {
    let mut op_ms = cmd.get("timeout").and_then(|v| v.as_u64()).unwrap_or(0);
    if cmd.get("action").and_then(Value::as_str) == Some("mousemove") {
        op_ms = op_ms.max(cmd.get("duration").and_then(Value::as_u64).unwrap_or(0));
    }
    Duration::from_millis(op_ms.saturating_add(10_000).max(30_000))
}

fn send_command_once(cmd: &Value, session: &str) -> Result<Response, SendError> {
    let mut json_str = serde_json::to_string(cmd).map_err(|e| SendError::NotSent(e.to_string()))?;
    json_str.push('\n');

    let stream = connect(session).map_err(SendError::NotSent)?;

    stream.set_read_timeout(Some(read_timeout_for(cmd))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();

    exchange(stream, json_str.as_bytes())
}

/// Write one request line and read one response line. Unlike write_all, the
/// write loop tracks whether any byte was accepted, which decides whether a
/// failure is safe to retry.
fn exchange<S: Read + Write>(mut stream: S, request: &[u8]) -> Result<Response, SendError> {
    let mut written = 0;
    while written < request.len() {
        let err = match stream.write(&request[written..]) {
            Ok(0) => std::io::Error::from(std::io::ErrorKind::WriteZero),
            Ok(n) => {
                written += n;
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => e,
        };
        let msg = format!("Failed to send: {}", err);
        return Err(if written == 0 {
            SendError::NotSent(msg)
        } else {
            SendError::OutcomeUnknown(msg)
        });
    }

    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    reader
        .read_line(&mut response_line)
        .map_err(|e| SendError::OutcomeUnknown(format!("Failed to read: {}", e)))?;

    serde_json::from_str(&response_line)
        .map_err(|e| SendError::OutcomeUnknown(format!("Invalid response: {}", e)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::EnvGuard;

    #[cfg(unix)]
    #[test]
    fn unrelated_process_is_not_agent_browser() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let unrelated = is_agent_browser_process(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert!(!unrelated);
        assert!(!is_agent_browser_process(0));
        assert!(!is_agent_browser_process(u32::MAX));
    }

    /// Repro for #2032: a daemon that reads the request and closes without
    /// replying must see the request once.
    #[test]
    #[cfg(unix)]
    fn send_command_does_not_resend_when_response_is_lost() {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!("ab-lost-resp-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let session = "lost-resp";
        let socket_path = get_socket_path(session);
        let _ = fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let daemon = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(2500);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut line = String::new();
                        BufReader::new(&stream).read_line(&mut line).unwrap();
                        seen.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(_) => thread::sleep(Duration::from_millis(10)),
                }
            }
        });

        let resp = send_command(json!({"id": "1", "action": "click"}), session)
            .expect("outcome_unknown is a failed response, not a send error");
        daemon.join().unwrap();
        let _ = fs::remove_file(&socket_path);
        let _ = fs::remove_dir(&dir);

        assert_eq!(requests.load(Ordering::SeqCst), 1, "request was re-sent");
        assert!(!resp.success);
        assert_eq!(resp.code.as_deref(), Some("outcome_unknown"));
    }

    /// In-memory stream: accepts at most `accept` bytes, then fails writes
    /// with `write_err`; reads return `response`.
    struct MockStream {
        accept: usize,
        write_err: std::io::ErrorKind,
        written: usize,
        response: std::io::Cursor<Vec<u8>>,
    }

    impl MockStream {
        fn new(response: &str) -> Self {
            Self {
                accept: usize::MAX,
                write_err: std::io::ErrorKind::BrokenPipe,
                written: 0,
                response: std::io::Cursor::new(response.as_bytes().to_vec()),
            }
        }
    }

    impl Read for MockStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.response.read(buf)
        }
    }

    impl Write for MockStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let room = self.accept - self.written;
            if room == 0 {
                return Err(self.write_err.into());
            }
            let n = buf.len().min(room);
            self.written += n;
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn exchange_classifies_failures_by_whether_bytes_were_written() {
        let eof = exchange(MockStream::new(""), b"{}\n");
        assert!(matches!(eof, Err(SendError::OutcomeUnknown(_))));

        let garbage = exchange(MockStream::new("garbage\n"), b"{}\n");
        assert!(matches!(garbage, Err(SendError::OutcomeUnknown(_))));

        let mut partial = MockStream::new("");
        partial.accept = 1;
        let partial = exchange(partial, b"{}\n");
        assert!(matches!(partial, Err(SendError::OutcomeUnknown(_))));

        let mut blocked = MockStream::new("");
        blocked.accept = 0;
        blocked.write_err = std::io::ErrorKind::WouldBlock;
        let blocked = exchange(blocked, b"{}\n");
        assert!(matches!(blocked, Err(SendError::NotSent(_))));

        let ok = exchange(MockStream::new("{\"success\":true}\n"), b"{}\n");
        assert!(ok.unwrap().success);
    }

    fn ok_response() -> Response {
        Response {
            success: true,
            ..Default::default()
        }
    }

    #[test]
    fn mutating_command_is_not_resent_after_write() {
        for err in [
            "Invalid response: EOF while parsing a value at line 1 column 0",
            "Failed to read: Connection reset by peer (os error 104)",
            "Failed to read: Resource temporarily unavailable (os error 11)",
        ] {
            assert!(is_transient_error(err));
            let mut calls = 0;
            let resp = send_with_retry(false, || {
                calls += 1;
                Err(SendError::OutcomeUnknown(err.to_string()))
            })
            .unwrap();
            assert_eq!(calls, 1, "re-sent after: {}", err);
            assert_eq!(resp.code.as_deref(), Some("outcome_unknown"));
            assert!(!daemon_unreachable(resp.error.as_deref().unwrap()));
        }
    }

    #[test]
    fn read_only_command_is_resent_after_lost_response() {
        let mut calls = 0;
        let resp = send_with_retry(true, || {
            calls += 1;
            if calls < 3 {
                Err(SendError::OutcomeUnknown(
                    "Invalid response: EOF while parsing a value at line 1 column 0".to_string(),
                ))
            } else {
                Ok(ok_response())
            }
        });
        assert!(resp.unwrap().success);
        assert_eq!(calls, 3);
    }

    #[test]
    fn unsent_request_is_retried_for_any_command() {
        let mut calls = 0;
        let resp = send_with_retry(false, || {
            calls += 1;
            if calls < 3 {
                Err(SendError::NotSent(
                    "Failed to send: Resource temporarily unavailable (os error 11)".to_string(),
                ))
            } else {
                Ok(ok_response())
            }
        });
        assert!(resp.unwrap().success);
        assert_eq!(calls, 3);

        let mut calls = 0;
        let refused = send_with_retry(false, || {
            calls += 1;
            Err(SendError::NotSent(
                "Failed to connect: Connection refused (os error 111)".to_string(),
            ))
        });
        assert_eq!(calls, 1);
        assert!(daemon_unreachable(&refused.err().unwrap()));
    }

    #[test]
    fn only_listed_actions_count_as_read_only() {
        assert!(is_read_only(&json!({"action": "snapshot"})));
        assert!(is_read_only(&json!({"action": "url"})));
        assert!(!is_read_only(&json!({"action": "click"})));
        assert!(!is_read_only(&json!({"action": "evaluate"})));
        assert!(!is_read_only(&json!({"action": "some_future_action"})));
        assert!(!is_read_only(&json!({})));
    }

    #[test]
    fn long_mouse_movement_gets_its_requested_time_budget() {
        assert_eq!(
            read_timeout_for(&json!({"action":"mousemove", "duration": 35_000})),
            Duration::from_secs(45)
        );
    }

    #[test]
    fn test_get_socket_dir_explicit_override() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.set("AGENT_BROWSER_SOCKET_DIR", "/custom/socket/path");
        _guard.remove("XDG_RUNTIME_DIR");

        assert_eq!(get_socket_dir(), PathBuf::from("/custom/socket/path"));
    }

    #[test]
    fn test_get_socket_dir_ignores_empty_socket_dir() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.set("AGENT_BROWSER_SOCKET_DIR", "");
        _guard.remove("XDG_RUNTIME_DIR");

        assert!(get_socket_dir()
            .to_string_lossy()
            .ends_with(".agent-browser"));
    }

    #[test]
    fn test_get_socket_dir_xdg_runtime() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.remove("AGENT_BROWSER_SOCKET_DIR");
        _guard.set("XDG_RUNTIME_DIR", "/run/user/1000");

        assert_eq!(
            get_socket_dir(),
            PathBuf::from("/run/user/1000/agent-browser")
        );
    }

    #[test]
    fn test_get_socket_dir_ignores_empty_xdg_runtime() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.set("AGENT_BROWSER_SOCKET_DIR", "");
        _guard.set("XDG_RUNTIME_DIR", "");

        assert!(get_socket_dir()
            .to_string_lossy()
            .ends_with(".agent-browser"));
    }

    #[test]
    fn test_get_socket_dir_home_fallback() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.remove("AGENT_BROWSER_SOCKET_DIR");
        _guard.remove("XDG_RUNTIME_DIR");

        let result = get_socket_dir();
        assert!(result.to_string_lossy().ends_with(".agent-browser"));
        assert!(
            result.to_string_lossy().contains("home") || result.to_string_lossy().contains("Users")
        );
    }

    #[test]
    fn test_get_socket_dir_namespace_scopes_base_directory() {
        let _guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_NAMESPACE",
        ]);

        _guard.set(
            "AGENT_BROWSER_SOCKET_DIR",
            "/tmp/agent-browser-test-sockets",
        );
        _guard.remove("XDG_RUNTIME_DIR");
        _guard.set("AGENT_BROWSER_NAMESPACE", "Worktree: One");

        assert_eq!(
            get_socket_dir(),
            PathBuf::from("/tmp/agent-browser-test-sockets")
                .join("namespaces")
                .join("worktree-one")
                .join("run")
        );
    }

    #[test]
    fn test_walk_daemons_only_lists_current_namespace() {
        let _guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_NAMESPACE",
        ]);
        let dir = tempfile::tempdir().unwrap();
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        _guard.remove("XDG_RUNTIME_DIR");

        let ns_one = dir.path().join("namespaces").join("one").join("run");
        let ns_two = dir.path().join("namespaces").join("two").join("run");
        fs::create_dir_all(&ns_one).unwrap();
        fs::create_dir_all(&ns_two).unwrap();
        let pid = std::process::id().to_string();
        fs::write(ns_one.join("current.pid"), &pid).unwrap();
        fs::write(ns_two.join("other.pid"), &pid).unwrap();

        _guard.set("AGENT_BROWSER_NAMESPACE", "one");
        let inventory = walk_daemons();

        assert_eq!(inventory.sessions.len(), 1);
        assert_eq!(inventory.sessions[0].name, "current");
    }

    fn test_daemon_options<'a>(
        idle_timeout: Option<&'a str>,
        no_auto_dialog: bool,
        allowed_domains: Option<&'a [String]>,
    ) -> DaemonOptions<'a> {
        DaemonOptions {
            headed: false,
            debug: false,
            executable_path: None,
            extensions: &[],
            init_scripts: &[],
            enable: &[],
            args: None,
            user_agent: None,
            proxy: None,
            proxy_bypass: None,
            proxy_username: None,
            proxy_password: None,
            ignore_https_errors: false,
            allow_file_access: false,
            hide_scrollbars: true,
            webgpu: false,
            smooth_scrolling: false,
            profile: None,
            state: None,
            provider: None,
            device: None,
            session_name: None,
            restore_save: None,
            restore_check_url: None,
            restore_check_text: None,
            restore_check_fn: None,
            download_path: None,
            allowed_domains,
            action_policy: None,
            confirm_actions: None,
            engine: None,
            auto_connect: false,
            pin_tab: false,
            idle_timeout,
            default_timeout: None,
            cdp: None,
            cdp_headers: None,
            no_auto_dialog,
            plugins: None,
        }
    }

    #[test]
    fn test_daemon_config_fingerprint_tracks_daemon_owned_options() {
        let domains = vec!["example.com".to_string()];
        let base = test_daemon_options(None, false, None);
        let idle_changed = test_daemon_options(Some("1000"), false, None);
        let dialog_changed = test_daemon_options(None, true, None);
        let domains_changed = test_daemon_options(None, false, Some(&domains));

        assert_ne!(
            daemon_config_fingerprint(&base),
            daemon_config_fingerprint(&idle_changed)
        );
        assert_ne!(
            daemon_config_fingerprint(&base),
            daemon_config_fingerprint(&dialog_changed)
        );
        assert_eq!(
            daemon_config_fingerprint(&base),
            daemon_config_fingerprint(&domains_changed),
            "allowed domains are browser launch state, not daemon identity"
        );
    }

    #[test]
    fn daemon_proxy_credentials_are_scoped_to_the_effective_proxy() {
        let mut opts = test_daemon_options(None, false, None);
        opts.proxy = Some("http://new-proxy:8080");
        let mut cmd = Command::new("agent-browser");
        apply_daemon_env(&mut cmd, "session", &opts);
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new("AGENT_BROWSER_PROXY")),
            Some(&Some(std::ffi::OsStr::new("http://new-proxy:8080")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("AGENT_BROWSER_PROXY_USERNAME")),
            Some(&None)
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("AGENT_BROWSER_PROXY_PASSWORD")),
            Some(&None)
        );
    }

    #[test]
    fn daemon_proxy_credentials_forward_the_resolved_pair() {
        let proxy = crate::session_settings::parse_proxy("http://user:secret@proxy.example:8080");
        let mut opts = test_daemon_options(None, false, None);
        opts.proxy = Some(&proxy.server);
        opts.proxy_username = proxy.username.as_deref();
        opts.proxy_password = proxy.password.as_deref();
        let mut cmd = Command::new("agent-browser");
        apply_daemon_env(&mut cmd, "session", &opts);
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        for (key, value) in [
            ("AGENT_BROWSER_PROXY", "http://proxy.example:8080"),
            ("AGENT_BROWSER_PROXY_USERNAME", "user"),
            ("AGENT_BROWSER_PROXY_PASSWORD", "secret"),
        ] {
            assert_eq!(
                envs.get(std::ffi::OsStr::new(key)),
                Some(&Some(std::ffi::OsStr::new(value)))
            );
        }
    }

    #[test]
    fn test_spawn_race_loser_does_not_overwrite_winner_config() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_NAMESPACE"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        guard.remove("AGENT_BROWSER_NAMESPACE");

        let session = "race-config";
        let winner_opts = test_daemon_options(Some("1000"), false, None);
        let mut loser_opts = test_daemon_options(Some("1000"), false, None);
        loser_opts.debug = true;

        fs::create_dir_all(get_socket_dir()).unwrap();
        fs::write(get_pid_path(session), "12345").unwrap();
        write_daemon_config(session, &winner_opts);

        let result = ready_spawned_daemon_result(session, &loser_opts, Some(67890), false);

        assert!(result.is_none());
        assert!(daemon_config_matches(session, &winner_opts));
        assert!(!daemon_config_matches(session, &loser_opts));
    }

    #[test]
    fn test_spawn_race_loser_reuses_matching_winner_config() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_NAMESPACE"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        guard.remove("AGENT_BROWSER_NAMESPACE");

        let session = "race-config-match";
        let opts = test_daemon_options(Some("1000"), false, None);

        fs::create_dir_all(get_socket_dir()).unwrap();
        fs::write(get_pid_path(session), "12345").unwrap();
        write_daemon_config(session, &opts);

        let result = ready_spawned_daemon_result(session, &opts, Some(67890), false)
            .expect("matching winner config should be reused");

        assert!(result.already_running);
        assert!(!result.restarted);
        assert!(daemon_config_matches(session, &opts));
    }

    #[test]
    fn test_ready_existing_daemon_waits_for_startup_config() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_NAMESPACE"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        guard.remove("AGENT_BROWSER_NAMESPACE");

        let session = "startup-config";
        let opts = test_daemon_options(Some("1000"), false, None);
        fs::create_dir_all(get_socket_dir()).unwrap();

        let config_path = get_config_path(session);
        let expected = daemon_config_fingerprint(&opts);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            fs::write(config_path, expected).unwrap();
        });

        let result = ready_existing_daemon_result(session, &opts, Duration::from_secs(1))
            .expect("missing config should get a short startup settle window");
        writer.join().unwrap();

        assert!(result.already_running);
        assert!(!result.restarted);
        assert!(daemon_config_matches(session, &opts));
    }

    #[test]
    fn test_spawn_owner_writes_config() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_NAMESPACE"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        guard.remove("AGENT_BROWSER_NAMESPACE");

        let session = "race-config-owner";
        let opts = test_daemon_options(Some("1000"), false, None);
        let spawned_pid = 67890;

        fs::create_dir_all(get_socket_dir()).unwrap();
        fs::write(get_pid_path(session), spawned_pid.to_string()).unwrap();

        let result = ready_spawned_daemon_result(session, &opts, Some(spawned_pid), true)
            .expect("spawn owner should be accepted");

        assert!(!result.already_running);
        assert!(result.restarted);
        assert!(daemon_config_matches(session, &opts));
    }

    #[test]
    fn test_daemon_config_session_settings_never_require_restart() {
        let mut started = test_daemon_options(Some("0"), false, None);
        started.default_timeout = Some(90_000);
        started.action_policy = Some("/tmp/policy.json");
        let stored = daemon_config_json(&started);

        let mut changed = test_daemon_options(Some("60000"), true, None);
        changed.default_timeout = Some(5_000);
        changed.action_policy = Some("/tmp/other.json");
        changed.confirm_actions = Some("click");
        assert!(daemon_config_compatible(&stored, &changed));
        assert!(daemon_config_compatible(
            &stored,
            &test_daemon_options(None, false, None)
        ));

        let bare_daemon = daemon_config_json(&test_daemon_options(None, false, None));
        assert!(daemon_config_compatible(&bare_daemon, &changed));
    }

    #[test]
    fn test_daemon_config_debug_change_requires_restart() {
        let base = test_daemon_options(None, false, None);
        let mut debug = test_daemon_options(None, false, None);
        debug.debug = true;
        let stored = daemon_config_json(&base);

        assert!(daemon_config_compatible(&stored, &base));
        assert!(!daemon_config_compatible(&stored, &debug));
    }

    #[test]
    fn test_running_daemon_default_timeout_reads_stored_config() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_NAMESPACE"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        guard.remove("AGENT_BROWSER_NAMESPACE");
        fs::create_dir_all(get_socket_dir()).unwrap();

        let mut started = test_daemon_options(None, false, None);
        started.default_timeout = Some(90_000);
        write_daemon_config("timeout-set", &started);
        write_daemon_config("timeout-unset", &test_daemon_options(None, false, None));

        assert_eq!(running_daemon_default_timeout("timeout-set"), Some(90_000));
        assert_eq!(running_daemon_default_timeout("timeout-unset"), None);
        assert_eq!(running_daemon_default_timeout("missing"), None);
    }

    #[test]
    fn test_daemon_config_legacy_hash_compares_exactly() {
        let opts = test_daemon_options(Some("1000"), false, None);
        let stored = daemon_config_fingerprint(&opts);

        assert!(daemon_config_compatible(&stored, &opts));
        assert!(!daemon_config_compatible(
            &stored,
            &test_daemon_options(Some("2000"), false, None)
        ));
    }

    // === Transient Error Detection Tests ===

    #[test]
    fn test_is_transient_error_eagain_macos() {
        assert!(is_transient_error(
            "Failed to read: Resource temporarily unavailable (os error 35)"
        ));
    }

    #[test]
    fn test_is_transient_error_eagain_linux() {
        assert!(is_transient_error(
            "Failed to read: Resource temporarily unavailable (os error 11)"
        ));
    }

    #[test]
    fn test_is_transient_error_would_block() {
        assert!(is_transient_error("operation WouldBlock"));
    }

    #[test]
    fn test_is_transient_error_resource_unavailable() {
        assert!(is_transient_error("Resource temporarily unavailable"));
    }

    #[test]
    fn test_is_transient_error_eof() {
        assert!(is_transient_error(
            "Invalid response: EOF while parsing a value at line 1 column 0"
        ));
    }

    #[test]
    fn test_is_transient_error_empty_json() {
        assert!(is_transient_error(
            "Invalid response: expected value at line 1 column 0"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_reset() {
        assert!(is_transient_error("Connection reset by peer"));
    }

    #[test]
    fn test_is_transient_error_broken_pipe() {
        assert!(is_transient_error("Broken pipe"));
    }

    #[test]
    fn test_is_transient_error_connection_reset_macos() {
        assert!(is_transient_error(
            "Failed to send: Connection reset by peer (os error 54)"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_reset_linux() {
        assert!(is_transient_error(
            "Failed to send: Connection reset by peer (os error 104)"
        ));
    }

    // Connection refused / missing socket mean no daemon is listening:
    // not transient (retry can't help), handled by respawn via
    // daemon_unreachable instead.
    #[test]
    fn test_socket_not_found_is_unreachable_not_transient() {
        let error = "Failed to connect: No such file or directory (os error 2)";
        assert!(!is_transient_error(error));
        assert!(daemon_unreachable(error));
    }

    #[test]
    fn test_connection_refused_macos_is_unreachable_not_transient() {
        let error = "Failed to connect: Connection refused (os error 61)";
        assert!(!is_transient_error(error));
        assert!(daemon_unreachable(error));
    }

    #[test]
    fn test_connection_refused_linux_is_unreachable_not_transient() {
        let error = "Failed to connect: Connection refused (os error 111)";
        assert!(!is_transient_error(error));
        assert!(daemon_unreachable(error));
    }

    #[test]
    fn test_connection_refused_windows_is_unreachable_not_transient() {
        let error = "Failed to connect: No connection could be made because the target machine actively refused it. (os error 10061)";
        assert!(!is_transient_error(error));
        assert!(daemon_unreachable(error));
    }

    #[test]
    fn test_is_transient_error_connection_reset_windows() {
        assert!(is_transient_error(
            "Failed to send: An existing connection was forcibly closed by the remote host. (os error 10054)"
        ));
    }

    #[test]
    fn test_is_transient_error_non_transient() {
        // These should NOT be considered transient
        assert!(!is_transient_error("Unknown command: foo"));
        assert!(!is_transient_error("Invalid JSON syntax"));
        assert!(!is_transient_error("Permission denied"));
        assert!(!is_transient_error("Daemon not found"));
    }

    #[test]
    #[cfg(windows)]
    fn test_get_port_for_session() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_NAMESPACE"]);
        guard.remove("AGENT_BROWSER_NAMESPACE");

        assert_eq!(get_port_for_session("default"), 50838);
        assert_eq!(get_port_for_session("my-session"), 63105);
        assert_eq!(get_port_for_session("work"), 51184);
        assert_eq!(get_port_for_session(""), 49152);
    }

    #[test]
    #[cfg(windows)]
    fn test_get_port_for_session_includes_namespace() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_NAMESPACE"]);
        guard.remove("AGENT_BROWSER_NAMESPACE");
        let unnamespaced = get_port_for_session("work");

        guard.set("AGENT_BROWSER_NAMESPACE", "Worktree: One");
        let namespaced_one = get_port_for_session("work");

        guard.set("AGENT_BROWSER_NAMESPACE", "Worktree: Two");
        let namespaced_two = get_port_for_session("work");

        assert_ne!(namespaced_one, unnamespaced);
        assert_ne!(namespaced_two, unnamespaced);
        assert_ne!(namespaced_one, namespaced_two);
    }

    // === Daemon Version Mismatch Detection Tests ===

    #[test]
    fn test_daemon_version_matches_same_version() {
        let dir = std::env::temp_dir().join("ab-test-version-match");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let version_path = dir.join("test-session.version");
        let _ = fs::write(&version_path, env!("CARGO_PKG_VERSION"));

        assert!(daemon_version_matches("test-session"));

        let _ = fs::remove_file(&version_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_daemon_version_matches_different_version() {
        let dir = std::env::temp_dir().join("ab-test-version-mismatch");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let version_path = dir.join("test-session.version");
        let _ = fs::write(&version_path, "0.0.0-old");

        assert!(!daemon_version_matches("test-session"));

        let _ = fs::remove_file(&version_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_daemon_version_matches_no_file() {
        let dir = std::env::temp_dir().join("ab-test-version-nofile");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        // No version file: treated as mismatch so stale pre-version-tracking
        // daemons (including Node.js era) are always restarted.
        assert!(!daemon_version_matches("test-session"));

        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_cleanup_stale_files_removes_version() {
        let dir = std::env::temp_dir().join("ab-test-cleanup-version");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let version_path = dir.join("test-session.version");
        let _ = fs::write(&version_path, "0.1.0");
        assert!(version_path.exists());

        cleanup_stale_files("test-session");
        assert!(!version_path.exists());

        let _ = fs::remove_dir(&dir);
    }
    #[test]
    fn test_recorded_default_timeout_is_what_later_commands_inherit() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "AGENT_BROWSER_NAMESPACE"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        guard.remove("AGENT_BROWSER_NAMESPACE");
        fs::create_dir_all(get_socket_dir()).unwrap();

        let mut started = test_daemon_options(None, false, None);
        started.default_timeout = Some(90_000);
        started.action_policy = Some("/tmp/policy.json");
        write_daemon_config("timeout-live", &started);

        record_daemon_default_timeout("timeout-live", Some(5_000));
        assert_eq!(running_daemon_default_timeout("timeout-live"), Some(5_000));
        let stored = fs::read_to_string(get_config_path("timeout-live")).unwrap();
        assert!(
            stored.contains("policy.json"),
            "other options are kept: {stored}"
        );

        record_daemon_default_timeout("timeout-live", None);
        assert_eq!(running_daemon_default_timeout("timeout-live"), None);

        // No config, no file created.
        record_daemon_default_timeout("never-started", Some(1));
        assert!(!get_config_path("never-started").exists());
    }

    #[test]
    fn test_spawn_lock_waits_for_the_holder() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        _guard.remove("XDG_RUNTIME_DIR");

        let first = SpawnLock::acquire("lock-test").unwrap();
        let acquired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = acquired.clone();
        let waiter = thread::spawn(move || {
            let _second = SpawnLock::acquire("lock-test").unwrap();
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        // The waiter is blocked for as long as the first lock is held.
        thread::sleep(Duration::from_millis(300));
        assert!(!acquired.load(std::sync::atomic::Ordering::SeqCst));

        drop(first);
        waiter.join().unwrap();
        assert!(acquired.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn test_spawn_lock_is_per_session() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        _guard.remove("XDG_RUNTIME_DIR");

        let _a = SpawnLock::acquire("lock-a").unwrap();
        let _b = SpawnLock::acquire("lock-b").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn test_spawn_lock_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        _guard.remove("XDG_RUNTIME_DIR");

        let _lock = SpawnLock::acquire("lock-mode").unwrap();
        let mode = fs::metadata(SessionFile::Lock.path("lock-mode"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "mode is {:o}", mode & 0o777);
    }

    #[test]
    #[cfg(unix)]
    fn test_spawn_lock_narrows_an_existing_lock_file() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        _guard.remove("XDG_RUNTIME_DIR");

        let path = SessionFile::Lock.path("lock-old");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let _lock = SpawnLock::acquire("lock-old").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    #[cfg(unix)]
    fn test_spawn_lock_refuses_a_symlink_and_leaves_the_target_alone() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        _guard.remove("XDG_RUNTIME_DIR");

        let target = dir.path().join("unrelated");
        fs::write(&target, "x").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let link = SessionFile::Lock.path("lock-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = SpawnLock::acquire("lock-link").err().expect("must refuse");
        assert!(err.contains("symbolic link"), "{}", err);
        let mode = fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    #[test]
    #[cfg(unix)]
    fn test_spawn_lock_refuses_a_dangling_symlink_without_creating_the_target() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        _guard.remove("XDG_RUNTIME_DIR");

        let target = dir.path().join("not-yet");
        let link = SessionFile::Lock.path("lock-dangling");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(SpawnLock::acquire("lock-dangling").is_err());
        assert!(!target.exists());
    }

    /// `close` on an inactive session answers without starting a daemon, and
    /// the cleanup that ends it happens under the same spawn lock. A session
    /// that keeps stored settings still starts one, because only a daemon can
    /// enforce them (#2709).
    #[test]
    fn test_close_without_a_daemon_skips_only_an_idle_session() {
        let _guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_NAMESPACE",
        ]);
        let dir = tempfile::tempdir().unwrap();
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        _guard.remove("XDG_RUNTIME_DIR");
        _guard.remove("AGENT_BROWSER_NAMESPACE");

        let cleaned = std::cell::Cell::new(0);
        let cleanup = || cleaned.set(cleaned.get() + 1);

        assert_eq!(close_without_daemon("idle", cleanup), Ok(true));
        assert_eq!(cleaned.get(), 1, "an idle close cleans up");

        fs::write(SessionFile::Settings.path("idle"), "{}").unwrap();
        assert_eq!(close_without_daemon("idle", cleanup), Ok(false));
        fs::remove_file(SessionFile::Settings.path("idle")).unwrap();

        // A live daemon answers the close itself.
        #[cfg(unix)]
        {
            let _listener =
                std::os::unix::net::UnixListener::bind(get_socket_path("idle")).unwrap();
            assert_eq!(close_without_daemon("idle", cleanup), Ok(false));
        }
        assert_eq!(
            cleaned.get(),
            1,
            "a session that is not idle keeps its binding and attach record"
        );
    }
}
