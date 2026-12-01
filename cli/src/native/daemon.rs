use futures_util::FutureExt;
use serde_json::Value;
use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::signal;
use tokio::sync::{Mutex, Notify, RwLock};
use tokio::time::Instant;

use super::actions::{
    auto_save_restore_state, close_all_browser_backends, close_current_browser, execute_command,
    maybe_autosave_restore_state, next_autosave_deadline, DaemonState,
};
use super::cdp::client::CdpClient;
use super::state;
use super::stream::{IdleActivity, StreamServer};
use crate::connection::INTERNAL_DAEMON_SHUTDOWN_ACTION;
use crate::session_files::{owns_session, remove_daemon_files, SessionFile};
use crate::session_settings::{FsStore, Running, SecurityView, Store, DEFAULT_IDLE_TIMEOUT_MS};
use crate::validation::{is_valid_session_name, session_name_error};

/// What the daemon starts a session with: its settings and where the security
/// part of them is kept.
pub(super) struct Startup {
    pub settings: Running,
    pub store: Arc<dyn Store>,
}

pub async fn run_daemon(session: &str) {
    if !is_valid_session_name(session) {
        eprintln!("{}", session_name_error(session));
        process::exit(1);
    }

    let socket_dir = get_daemon_socket_dir();
    if !socket_dir.exists() {
        let _ = fs::create_dir_all(&socket_dir);
    }

    // Settings are read before stderr goes away and before any file marks this
    // daemon as running: a stored security setting that cannot be used must
    // stop the start with a message the parent can show.
    if let Err(e) = super::network::check_allowed_domains_env() {
        eprintln!("{}", e);
        process::exit(1);
    }
    let store: Arc<dyn Store> = Arc::new(FsStore::new(&socket_dir, session));
    let settings = match Running::boot(store.as_ref(), session) {
        Ok(settings) => settings,
        Err(e) => {
            eprintln!("{}", e);
            process::exit(1);
        }
    };

    // When debug mode is on, redirect stderr to a log file so daemon
    // output can be inspected (the daemon normally has stderr piped to its
    // parent which drops the read end after startup).
    #[cfg(unix)]
    if env::var("AGENT_BROWSER_DEBUG").is_ok() {
        let log_path = SessionFile::Log.path_in(&socket_dir, session);
        if let Ok(file) = fs::File::create(&log_path) {
            use std::os::unix::io::IntoRawFd;
            let fd = file.into_raw_fd();
            unsafe {
                libc::dup2(fd, 2);
                libc::close(fd);
            }
            let _ = writeln!(
                std::io::stderr(),
                "[daemon] Debug logging started for session: {}",
                session
            );
        }
    } else {
        // Redirect stderr to /dev/null to prevent daemon crash when the
        // parent CLI drops the piped stderr handle after startup.  Cloud
        // providers (AgentCore, Browserbase, etc.) may write to stderr
        // during connection setup; a broken pipe would kill the daemon.
        #[cfg(unix)]
        {
            use std::os::unix::io::IntoRawFd;
            if let Ok(devnull) = fs::File::create("/dev/null") {
                let fd = devnull.into_raw_fd();
                unsafe {
                    libc::dup2(fd, 2);
                    libc::close(fd);
                }
            }
        }
    }

    // On Unix the daemon listens on a Unix domain socket; on Windows it uses
    // TCP, so there is no .sock file, only a .port file written by the server.
    let socket_path = SessionFile::Socket.path_in(&socket_dir, session);

    // Bind before any session file is written or removed: a daemon that loses
    // the bind to a live one must leave that one's files alone. On Unix the
    // socket stays unreachable until publish_listener, after the pid and
    // version are written; on Windows the port file, written by the server,
    // makes the daemon reachable.
    let listener = match bind_listener(&socket_dir, &socket_path, session).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("{}", e);
            process::exit(1);
        }
    };

    let pid_path = SessionFile::Pid.path_in(&socket_dir, session);
    let _ = fs::write(&pid_path, process::id().to_string());

    let version_path = SessionFile::Version.path_in(&socket_dir, session);
    let _ = fs::write(&version_path, env!("CARGO_PKG_VERSION"));

    let stream_path = SessionFile::Stream.path_in(&socket_dir, session);
    let _ = fs::remove_file(&stream_path);
    let _ = fs::remove_file(SessionFile::Engine.path_in(&socket_dir, session));
    let _ = fs::remove_file(SessionFile::Provider.path_in(&socket_dir, session));
    let _ = fs::remove_file(SessionFile::Extensions.path_in(&socket_dir, session));

    // The pid and version exist now, so the socket may become reachable.
    #[cfg(unix)]
    if let Err(e) = publish_listener(&socket_path) {
        eprintln!("{}", e);
        process::exit(1);
    }

    #[cfg(windows)]
    {
        let _ = fs::remove_file(SessionFile::Port.path_in(&socket_dir, session));
    }

    if let Ok(days_str) = env::var("AGENT_BROWSER_STATE_EXPIRE_DAYS") {
        if let Ok(days) = days_str.parse::<u64>() {
            if days > 0 {
                let _ = state::state_clean(days);
            }
        }
    }

    let mut stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>> = None;
    let mut stream_server_instance: Option<Arc<StreamServer>> = None;
    let idle_activity = Arc::new(IdleActivity::new());
    let preferred_port = env::var("AGENT_BROWSER_STREAM_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    match StreamServer::start_without_client(
        preferred_port,
        session.to_string(),
        true,
        idle_activity.clone(),
    )
    .await
    {
        Ok((stream_server, client_slot)) => {
            stream_client = Some(client_slot.clone());
            if let Err(e) = fs::write(&stream_path, stream_server.port().to_string()) {
                let _ = writeln!(std::io::stderr(), "Failed to write .stream file: {}", e);
            }
            stream_server_instance = Some(Arc::new(stream_server));
        }
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "Stream server failed to start: {}", e);
        }
    }

    let autosave_interval_ms = autosave_interval_ms_from_env();

    let result = run_socket_server(
        listener,
        session,
        stream_client,
        stream_server_instance,
        idle_activity,
        autosave_interval_ms,
        Startup { settings, store },
    )
    .await;

    // Leave the files alone if a replacement daemon for this session has
    // already taken over.
    if owns_session(&socket_dir, session, process::id()) {
        remove_daemon_files(&socket_dir, session);
    }

    if let Err(e) = result {
        let _ = writeln!(std::io::stderr(), "Daemon error: {}", e);
        process::exit(1);
    }
}

/// Where the socket is bound until the daemon's files are written.
#[cfg(unix)]
fn pending_socket_path(socket_path: &std::path::Path) -> PathBuf {
    socket_path.with_extension("tmp")
}

/// Binds the listening endpoint without touching a live daemon's files. A
/// socket nobody accepts on is stale and replaced; one that accepts means
/// another daemon owns the session, and the bind fails. The socket is bound
/// at a pending path, so nothing can connect before `publish_listener`.
#[cfg(unix)]
async fn bind_listener(
    _socket_dir: &std::path::Path,
    socket_path: &std::path::Path,
    _session: &str,
) -> Result<tokio::net::UnixListener, String> {
    if socket_path.exists() {
        if std::os::unix::net::UnixStream::connect(socket_path).is_ok() {
            return Err("Failed to bind socket: Address already in use".to_string());
        }
        let _ = fs::remove_file(socket_path);
    }
    let pending = pending_socket_path(socket_path);
    let _ = fs::remove_file(&pending);
    tokio::net::UnixListener::bind(&pending).map_err(|e| format!("Failed to bind socket: {}", e))
}

/// Makes the bound socket reachable at its session path. The rename is atomic
/// and the listener keeps accepting on the renamed socket.
#[cfg(unix)]
fn publish_listener(socket_path: &std::path::Path) -> Result<(), String> {
    fs::rename(pending_socket_path(socket_path), socket_path)
        .map_err(|e| format!("Failed to publish socket: {}", e))
}

/// Binds the listening endpoint without touching a live daemon's files. A port
/// file that still accepts means another daemon owns the session.
#[cfg(windows)]
async fn bind_listener(
    socket_dir: &std::path::Path,
    _socket_path: &std::path::Path,
    session: &str,
) -> Result<tokio::net::TcpListener, String> {
    use tokio::net::TcpListener;

    let live_port = fs::read_to_string(SessionFile::Port.path_in(socket_dir, session))
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok());
    if let Some(port) = live_port {
        if let Ok(addr) = format!("127.0.0.1:{}", port).parse() {
            if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(50)).is_ok() {
                return Err("Failed to bind TCP: Address already in use".to_string());
            }
        }
    }

    // Try the hash-derived port first; if it is blocked (e.g. Windows Hyper-V
    // excluded port range), fall back to an OS-assigned ephemeral port.
    let preferred_port = get_port_for_session(session);
    match TcpListener::bind(format!("127.0.0.1:{}", preferred_port)).await {
        Ok(l) => Ok(l),
        Err(_) => TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("Failed to bind TCP: {}", e)),
    }
}

/// Stores the security settings again once the daemon is reachable. A
/// `close --all` that swept the file between this daemon reading it and
/// becoming visible (pid and socket) would otherwise leave a contained
/// session with nothing stored.
fn repair_stored_security(store: &dyn Store, security: &SecurityView) {
    if *security != SecurityView::default() {
        let _ = store.save(security);
    }
}

fn remaining_idle_timeout(activity: &IdleActivity, timeout_ms: u64) -> Option<Duration> {
    Duration::from_millis(timeout_ms).checked_sub(activity.elapsed())
}

/// Arms the idle timer from the timeout in effect now and the last activity.
/// A session setting can change the timeout while the daemon runs, so the
/// timer is never re-armed from a value read earlier.
fn arm_idle_sleep(activity: &IdleActivity) -> Option<std::pin::Pin<Box<tokio::time::Sleep>>> {
    let timeout = activity.timeout()?;
    let remaining = remaining_idle_timeout(activity, timeout.ms).unwrap_or_default();
    Some(Box::pin(tokio::time::sleep(remaining)))
}

/// Minimum ms between periodic session autosaves while the browser is open.
/// Defaults to 30s; 0 disables periodic autosave (save-on-close still runs).
fn autosave_interval_ms_from_env() -> u64 {
    env::var("AGENT_BROWSER_AUTOSAVE_INTERVAL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(30_000)
}

#[cfg(unix)]
async fn run_socket_server(
    listener: tokio::net::UnixListener,
    _session: &str,
    stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
    stream_server: Option<Arc<StreamServer>>,
    idle_activity: Arc<IdleActivity>,
    autosave_interval_ms: u64,
    startup: Startup,
) -> Result<(), String> {
    // Auto-shutdown the daemon after this many ms of inactivity (no commands
    // or dashboard input received). Applies a default when
    // AGENT_BROWSER_IDLE_TIMEOUT_MS is unset; an explicit 0 disables idle
    // shutdown entirely.
    let idle_timeout = startup.settings.idle_timeout();
    let security = startup.settings.security();
    let store = startup.store.clone();
    idle_activity.set_timeout(idle_timeout);
    let idle_timeout_ms = idle_timeout.map(|t| t.ms);

    repair_stored_security(store.as_ref(), &security);

    // Listen before accepting any command that might launch a browser.
    let mut child_exit = signal::unix::signal(signal::unix::SignalKind::child())
        .map_err(|e| format!("Failed to listen for browser exits: {e}"))?;

    let state = DaemonState::new_with_stream(
        startup.settings,
        startup.store,
        stream_client,
        stream_server,
        idle_activity.clone(),
    );
    let maintenance_wake = state.maintenance_wake.clone();
    let state = Arc::new(Mutex::new(state));
    let maintenance = tokio::spawn(browser_maintenance(
        state.clone(),
        maintenance_wake.clone(),
        autosave_interval_ms,
    ));

    // Lets handle_connection end the daemon loop after a "close" command,
    // instead of calling process::exit() which skips destructors and can
    // leave Chrome processes orphaned (issue #1113).
    let close = Arc::new(CloseHandshake::default());
    let mut closed_by_command = false;

    let idle_sleep = idle_timeout_ms.map(|ms| tokio::time::sleep(Duration::from_millis(ms)));
    let mut idle_sleep_pin = idle_sleep.map(Box::pin);
    let mut idle_lock: Option<IdleLock> = None;

    loop {
        let idle_timeout = idle_activity.timeout();
        let idle_timeout_ms = idle_timeout.map(|t| t.ms);
        tokio::select! {
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, _)) => {
                        let state = state.clone();
                        let idle_activity = idle_activity.clone();
                        let close = close.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, state, idle_activity, close).await;
                        });
                    }
                    Err(e) => {
                        let _ = writeln!(std::io::stderr(), "Accept error: {}", e);
                    }
                }
            }
            Some(()) = child_exit.recv() => {
                maintenance_wake.notify_one();
            }
            _ = async {
                match idle_sleep_pin {
                    Some(ref mut s) => s.as_mut().await,
                    None => std::future::pending::<()>().await,
                }
            }, if idle_timeout_ms.is_some() && idle_lock.is_none() => {
                // Wait for the state lock in its own branch so a command
                // holding it does not stop the loop accepting connections.
                idle_lock = Some(Box::pin(state.clone().lock_owned()));
            }
            s = async { idle_lock.as_mut().expect("idle lock armed").await }, if idle_lock.is_some() => {
                idle_lock = None;
                let mut s = s;
                let idle_timeout = idle_activity.timeout();
                let Some(timeout_ms) = idle_timeout.map(|t| t.ms) else {
                    idle_sleep_pin = None;
                    continue;
                };
                // The timer may have expired while a command held the state
                // lock. Command completion refreshes the shared activity
                // clock before releasing that lock, so re-check it here.
                if let Some(remaining) =
                    remaining_idle_timeout(&idle_activity, timeout_ms)
                {
                    idle_sleep_pin = Some(Box::pin(tokio::time::sleep(remaining)));
                    continue;
                }
                // The default timeout is a leak backstop, not a lifecycle
                // policy: never pull a headed, WebDriver, or attached browser
                // out from under a human. Re-arm and keep waiting instead.
                if idle_timeout.is_some_and(|t| t.is_default)
                    && s.blocks_default_idle_shutdown()
                {
                    idle_sleep_pin =
                        Some(Box::pin(tokio::time::sleep(Duration::from_millis(timeout_ms))));
                    continue;
                }
                if idle_timeout.is_some_and(|t| t.is_default) {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Idle for {}m with no commands or dashboard input; saving configured restore state and shutting down (AGENT_BROWSER_IDLE_TIMEOUT_MS=0 disables)",
                        DEFAULT_IDLE_TIMEOUT_MS / 60_000
                    );
                }
                let _ = auto_save_restore_state(&mut s).await;
                let _ = close_all_browser_backends(&mut s).await;
                break;
            }
            _ = idle_activity.notified() => {
                idle_sleep_pin = arm_idle_sleep(&idle_activity);
                continue;
            }
            _ = close.requested.notified() => {
                // "close" command was handled; browser already closed by
                // handle_close(). Break to run cleanup and exit gracefully
                // so destructors fire.
                closed_by_command = true;
                break;
            }
            _ = shutdown_signal() => {
                // An armed idle lock already holds a place in the lock queue;
                // await it rather than queueing behind it.
                let mut s = match idle_lock.take() {
                    Some(idle_lock) => idle_lock.await,
                    None => state.clone().lock_owned().await,
                };
                let _ = auto_save_restore_state(&mut s).await;
                let _ = close_all_browser_backends(&mut s).await;
                break;
            }
        }
    }

    maintenance.abort();
    if closed_by_command {
        close.finish(listener).await;
    }

    Ok(())
}

#[cfg(windows)]
async fn run_socket_server(
    listener: tokio::net::TcpListener,
    session: &str,
    stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
    stream_server: Option<Arc<StreamServer>>,
    idle_activity: Arc<IdleActivity>,
    autosave_interval_ms: u64,
    startup: Startup,
) -> Result<(), String> {
    // Auto-shutdown the daemon after this many ms of inactivity (no commands
    // or dashboard input received). Applies a default when
    // AGENT_BROWSER_IDLE_TIMEOUT_MS is unset; an explicit 0 disables idle
    // shutdown entirely.
    let idle_timeout = startup.settings.idle_timeout();
    let security = startup.settings.security();
    let store = startup.store.clone();
    idle_activity.set_timeout(idle_timeout);
    let idle_timeout_ms = idle_timeout.map(|t| t.ms);

    let actual_port = listener
        .local_addr()
        .map_err(|e| format!("Failed to get local address: {}", e))?
        .port();

    let port_path = SessionFile::Port.path_in(&get_daemon_socket_dir(), session);
    let _ = fs::write(&port_path, actual_port.to_string());
    repair_stored_security(store.as_ref(), &security);

    let state = DaemonState::new_with_stream(
        startup.settings,
        startup.store,
        stream_client,
        stream_server,
        idle_activity.clone(),
    );
    let maintenance_wake = state.maintenance_wake.clone();
    let state = Arc::new(Mutex::new(state));
    let maintenance = tokio::spawn(browser_maintenance(
        state.clone(),
        maintenance_wake,
        autosave_interval_ms,
    ));

    let close = Arc::new(CloseHandshake::default());
    let mut closed_by_command = false;

    let idle_sleep = idle_timeout_ms.map(|ms| tokio::time::sleep(Duration::from_millis(ms)));
    let mut idle_sleep_pin = idle_sleep.map(Box::pin);
    let mut idle_lock: Option<IdleLock> = None;

    loop {
        let idle_timeout = idle_activity.timeout();
        let idle_timeout_ms = idle_timeout.map(|t| t.ms);
        tokio::select! {
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, _)) => {
                        let state = state.clone();
                        let idle_activity = idle_activity.clone();
                        let close = close.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, state, idle_activity, close).await;
                        });
                    }
                    Err(e) => {
                        let _ = writeln!(std::io::stderr(), "Accept error: {}", e);
                    }
                }
            }
            _ = async {
                match idle_sleep_pin {
                    Some(ref mut s) => s.as_mut().await,
                    None => std::future::pending::<()>().await,
                }
            }, if idle_timeout_ms.is_some() && idle_lock.is_none() => {
                // Wait for the state lock in its own branch so a command
                // holding it does not stop the loop accepting connections.
                idle_lock = Some(Box::pin(state.clone().lock_owned()));
            }
            s = async { idle_lock.as_mut().expect("idle lock armed").await }, if idle_lock.is_some() => {
                idle_lock = None;
                let mut s = s;
                let idle_timeout = idle_activity.timeout();
                let Some(timeout_ms) = idle_timeout.map(|t| t.ms) else {
                    idle_sleep_pin = None;
                    continue;
                };
                if let Some(remaining) =
                    remaining_idle_timeout(&idle_activity, timeout_ms)
                {
                    idle_sleep_pin = Some(Box::pin(tokio::time::sleep(remaining)));
                    continue;
                }
                // The default timeout is a leak backstop, not a lifecycle
                // policy: never pull a headed, WebDriver, or attached browser
                // out from under a human. Re-arm and keep waiting instead.
                if idle_timeout.is_some_and(|t| t.is_default)
                    && s.blocks_default_idle_shutdown()
                {
                    idle_sleep_pin =
                        Some(Box::pin(tokio::time::sleep(Duration::from_millis(timeout_ms))));
                    continue;
                }
                if idle_timeout.is_some_and(|t| t.is_default) {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Idle for {}m with no commands or dashboard input; saving configured restore state and shutting down (AGENT_BROWSER_IDLE_TIMEOUT_MS=0 disables)",
                        DEFAULT_IDLE_TIMEOUT_MS / 60_000
                    );
                }
                let _ = auto_save_restore_state(&mut s).await;
                let _ = close_all_browser_backends(&mut s).await;
                break;
            }
            _ = idle_activity.notified() => {
                idle_sleep_pin = arm_idle_sleep(&idle_activity);
                continue;
            }
            _ = close.requested.notified() => {
                closed_by_command = true;
                break;
            }
            _ = shutdown_signal() => {
                // An armed idle lock already holds a place in the lock queue;
                // await it rather than queueing behind it.
                let mut s = match idle_lock.take() {
                    Some(idle_lock) => idle_lock.await,
                    None => state.clone().lock_owned().await,
                };
                let _ = auto_save_restore_state(&mut s).await;
                let _ = close_all_browser_backends(&mut s).await;
                break;
            }
        }
    }

    maintenance.abort();
    if closed_by_command {
        close.finish(listener).await;
    }

    Ok(())
}

type IdleLock = std::pin::Pin<
    Box<dyn std::future::Future<Output = tokio::sync::OwnedMutexGuard<DaemonState>> + Send>,
>;

/// Wait for work without polling or blocking the accept loop. While a command
/// holds the lock, one pending pass absorbs all reader and command wakeups.
async fn browser_maintenance(
    state: Arc<Mutex<DaemonState>>,
    wake: Arc<Notify>,
    autosave_interval_ms: u64,
) {
    let mut deadline = None;
    loop {
        tokio::select! {
            _ = wake.notified() => {}
            _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {}
        }
        let mut state = state.lock().await;
        // Fold in wakeups that arrived while waiting for the lock. The channels
        // still hold their events; wakeups during the drain queue another pass.
        let _ = wake.notified().now_or_never();

        deadline = maintain_browser(&mut state, autosave_interval_ms).await;
    }
}

async fn maintain_browser(state: &mut DaemonState, autosave_interval_ms: u64) -> Option<Instant> {
    // Only reap children this daemon owns. A closed CDP transport alone says
    // nothing about whether its process exited.
    let process_exited = state
        .browser
        .as_mut()
        .map(|mgr| mgr.has_process_exited())
        .or_else(|| state.firefox.as_mut().map(|ff| ff.has_exited()))
        .unwrap_or(false);
    if process_exited {
        let _ = close_current_browser(state).await;
        return None;
    }
    if state.browser.is_none() && state.firefox.is_none() {
        return None;
    }

    // Drain dialogs before checking the deadline, so a save never runs
    // against a renderer blocked on a newly opened dialog.
    let drain_failed = if let Err(error) = state.drain_cdp_events_background().await {
        let _ = writeln!(
            std::io::stderr(),
            "Failed to apply browser network controls: {}",
            error
        );
        true
    } else {
        maybe_autosave_restore_state(state, autosave_interval_ms).await;
        state.sync_firefox_live().await;
        false
    };

    let autosave = next_autosave_deadline(state, autosave_interval_ms);
    // Keep the old retry cadence only while work that can be retried remains.
    let retry = Instant::now() + Duration::from_millis(100);
    let autosave = if drain_failed {
        autosave.map(|due| due.max(retry))
    } else {
        autosave
    };
    if state.firefox_maintenance_pending() {
        Some(autosave.map_or(retry, |due| due.min(retry)))
    } else {
        autosave
    }
}

/// Orders a `close` between the connection that handled it and the accept
/// loop: the loop stops listening first and only then is the reply sent, so a
/// command issued right after `close` returns is refused and starts a fresh
/// daemon instead of reaching this exiting one (issue #2134).
#[derive(Default)]
struct CloseHandshake {
    requested: Notify,
    listener_closed: Notify,
    replied: Notify,
}

impl CloseHandshake {
    async fn finish<L>(&self, listener: L) {
        drop(listener);
        self.listener_closed.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(1), self.replied.notified()).await;
    }
}

async fn handle_connection<S>(
    stream: S,
    state: std::sync::Arc<tokio::sync::Mutex<DaemonState>>,
    idle_activity: Arc<IdleActivity>,
    close: Arc<CloseHandshake>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();

    loop {
        line.clear();
        match buf_reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                if looks_like_http(trimmed) {
                    break;
                }

                let cmd: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        let err = serde_json::json!({
                            "success": false,
                            "error": format!("Invalid JSON: {}", e),
                        });
                        let mut resp = serde_json::to_string(&err).unwrap_or_default();
                        resp.push('\n');
                        let _ = writer.write_all(resp.as_bytes()).await;
                        continue;
                    }
                };

                idle_activity.mark();

                let action = cmd
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();

                let response = {
                    let mut s = state.lock().await;
                    let response = execute_command(&cmd, &mut s).await;
                    // Refresh while the state lock is still held. An idle
                    // timer waiting on this command will observe the updated
                    // clock as soon as it acquires the lock.
                    idle_activity.mark();
                    response
                };

                let closing = close_completed_response(&action, &response);
                if closing {
                    close.requested.notify_one();
                    close.listener_closed.notified().await;
                }
                if response.get("code").and_then(Value::as_str) == Some("page_wedged") {
                    if let Some(id) = response.get("id").and_then(Value::as_str) {
                        state.lock().await.wedge_report_delivered(id);
                    }
                }

                let mut resp = serde_json::to_string(&response).unwrap_or_default();
                resp.push('\n');
                let written = writer.write_all(resp.as_bytes()).await.is_ok();
                if closing {
                    let _ = writer.flush().await;
                    close.replied.notify_one();
                    return;
                }
                if !written {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn looks_like_http(line: &str) -> bool {
    let prefixes = [
        "GET ", "POST ", "PUT ", "DELETE ", "PATCH ", "HEAD ", "OPTIONS ", "CONNECT ", "TRACE ",
    ];
    prefixes.iter().any(|p| line.starts_with(p))
}

fn close_completed_response(action: &str, response: &Value) -> bool {
    if !matches!(
        action,
        "close" | "confirm" | INTERNAL_DAEMON_SHUTDOWN_ACTION
    ) {
        return false;
    }

    fn data_closed(data: &Value) -> bool {
        data.get("closed").and_then(|v| v.as_bool()) == Some(true)
    }

    if response.get("success").and_then(|v| v.as_bool()) != Some(true) {
        return false;
    }

    let Some(data) = response.get("data") else {
        return false;
    };
    if data_closed(data) {
        return true;
    }

    data.get("result").is_some_and(|result| {
        result.get("success").and_then(|v| v.as_bool()) == Some(true)
            && result.get("data").is_some_and(data_closed)
    })
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigint = match signal::unix::signal(signal::unix::SignalKind::interrupt()) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "Failed to install SIGINT handler: {}", e);
                process::exit(1);
            }
        };
        let mut sigterm = match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "Failed to install SIGTERM handler: {}",
                    e
                );
                process::exit(1);
            }
        };
        let mut sighup = match signal::unix::signal(signal::unix::SignalKind::hangup()) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "Failed to install SIGHUP handler: {}", e);
                process::exit(1);
            }
        };

        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
            _ = sighup.recv() => {}
        }
    }

    #[cfg(windows)]
    {
        if let Err(e) = signal::ctrl_c().await {
            let _ = writeln!(std::io::stderr(), "Failed to install Ctrl+C handler: {}", e);
            process::exit(1);
        }
    }
}

fn get_daemon_socket_dir() -> PathBuf {
    crate::connection::get_socket_dir()
}

#[cfg(windows)]
fn get_port_for_session(session: &str) -> u16 {
    crate::connection::get_port_for_session(session)
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)]
    use super::*;
    use crate::session_settings::{resolve_idle_timeout, IdleTimeout, MemStore};

    #[cfg(unix)]
    #[tokio::test]
    async fn test_socket_is_unreachable_until_published() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("pub.sock");

        let listener = bind_listener(dir.path(), &socket_path, "pub")
            .await
            .unwrap();
        assert!(
            std::os::unix::net::UnixStream::connect(&socket_path).is_err(),
            "a bound socket must not accept before the pid and version are written"
        );

        publish_listener(&socket_path).unwrap();
        let client = std::thread::spawn({
            let socket_path = socket_path.clone();
            move || std::os::unix::net::UnixStream::connect(socket_path).is_ok()
        });
        let (_stream, _) = listener.accept().await.unwrap();
        assert!(client.join().unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_losing_bind_leaves_live_socket_alone() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("live.sock");

        let _live = bind_listener(dir.path(), &socket_path, "live")
            .await
            .unwrap();
        publish_listener(&socket_path).unwrap();

        let err = bind_listener(dir.path(), &socket_path, "live")
            .await
            .err()
            .expect("second bind must lose to the live daemon");
        assert!(err.contains("Address already in use"));
        assert!(std::os::unix::net::UnixStream::connect(&socket_path).is_ok());
    }

    #[test]
    fn test_a_ready_daemon_restores_settings_a_sweep_removed() {
        let store = MemStore::default();
        let security = SecurityView {
            allowed_domains: Some(vec!["example.com".into()]),
            ..SecurityView::default()
        };
        assert_eq!(store.stored(), None);

        repair_stored_security(&store, &security);

        assert_eq!(store.stored(), Some(security));
    }

    #[test]
    fn test_a_ready_daemon_without_security_settings_stores_nothing() {
        let store = MemStore::default();
        repair_stored_security(&store, &SecurityView::default());
        assert_eq!(store.stored(), None);
    }

    #[test]
    fn test_resolve_idle_timeout_unset_applies_default() {
        let t = resolve_idle_timeout(None).expect("default should apply when unset");
        assert_eq!(t.ms, DEFAULT_IDLE_TIMEOUT_MS);
        assert!(t.is_default);
    }

    #[test]
    fn test_resolve_idle_timeout_explicit_zero_disables() {
        assert!(resolve_idle_timeout(Some("0".to_string())).is_none());
        assert!(resolve_idle_timeout(Some(" 0 ".to_string())).is_none());
    }

    #[test]
    fn test_resolve_idle_timeout_explicit_value_is_not_default() {
        let t = resolve_idle_timeout(Some("5000".to_string())).expect("explicit value");
        assert_eq!(t.ms, 5000);
        assert!(!t.is_default);
    }

    #[test]
    fn test_resolve_idle_timeout_unparseable_falls_back_to_default() {
        for raw in ["banana", "", "-1", "30s"] {
            let t = resolve_idle_timeout(Some(raw.to_string()))
                .unwrap_or_else(|| panic!("{:?} should fall back to default", raw));
            assert_eq!(t.ms, DEFAULT_IDLE_TIMEOUT_MS);
            assert!(t.is_default);
        }
    }

    #[test]
    fn test_default_idle_timeout_does_not_close_webdriver_sessions() {
        let mut state = DaemonState::new();
        assert!(!state.blocks_default_idle_shutdown());

        state.backend_type = crate::native::actions::BackendType::WebDriver;
        assert!(state.blocks_default_idle_shutdown());
    }

    #[tokio::test]
    async fn test_idle_activity_receives_dashboard_activity() {
        let activity = Arc::new(IdleActivity::new());
        activity.mark();

        tokio::time::timeout(Duration::from_millis(100), activity.notified())
            .await
            .expect("dashboard input notification should wake the idle loop");
    }

    #[tokio::test]
    async fn test_idle_timer_rearms_from_the_timeout_in_effect_now() {
        let activity = IdleActivity::new();
        assert!(arm_idle_sleep(&activity).is_none(), "no timeout, no timer");

        activity.set_timeout(Some(IdleTimeout {
            ms: 3_600_000,
            is_default: false,
        }));
        activity.mark();
        // A command lowers the timeout live; the re-armed timer must use it.
        activity.set_timeout(Some(IdleTimeout {
            ms: 50,
            is_default: false,
        }));
        let sleep = arm_idle_sleep(&activity).expect("timer armed");
        let left = sleep.deadline() - tokio::time::Instant::now();
        assert!(left <= Duration::from_millis(50), "re-armed for {left:?}");

        activity.set_timeout(None);
        assert!(arm_idle_sleep(&activity).is_none(), "disabled live");
    }

    #[tokio::test]
    async fn test_command_completion_rearms_expired_idle_timeout() {
        let activity = IdleActivity::new();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            remaining_idle_timeout(&activity, 1).is_none(),
            "the original idle deadline should have expired"
        );

        // A command that held the daemon state lock past the deadline marks
        // completion before releasing the lock. The timeout path must then
        // wait for a new full idle period instead of closing immediately.
        activity.mark();
        assert!(remaining_idle_timeout(&activity, 100).is_some());
    }

    #[test]
    fn test_daemon_socket_dir_matches_client_namespace() {
        let guard = crate::test_utils::EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_NAMESPACE",
        ]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.path().to_str().unwrap());
        guard.remove("XDG_RUNTIME_DIR");
        guard.set("AGENT_BROWSER_NAMESPACE", "Worktree: One");

        let socket_dir = get_daemon_socket_dir();

        assert_eq!(socket_dir, crate::connection::get_socket_dir());
        assert!(socket_dir.ends_with(
            std::path::PathBuf::from("namespaces")
                .join("worktree-one")
                .join("run")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn test_port_matches_client_algorithm() {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_NAMESPACE"]);
        guard.remove("AGENT_BROWSER_NAMESPACE");

        assert_eq!(get_port_for_session("default"), 50838);
        assert_eq!(get_port_for_session("my-session"), 63105);
        assert_eq!(get_port_for_session("work"), 51184);
        assert_eq!(get_port_for_session(""), 49152);
    }

    #[test]
    fn test_close_completed_response_requires_actual_close_result() {
        let confirmation_response = serde_json::json!({
            "success": true,
            "data": {
                "confirmation_required": true,
                "confirmation_id": "close-1",
                "action": "close"
            }
        });

        assert!(!close_completed_response("close", &confirmation_response));
    }

    #[test]
    fn test_close_completed_response_accepts_direct_and_confirmed_close() {
        let direct = serde_json::json!({
            "success": true,
            "data": { "closed": true }
        });
        let confirmed = serde_json::json!({
            "success": true,
            "data": {
                "confirmed": true,
                "action": "close",
                "result": {
                    "success": true,
                    "data": { "closed": true }
                }
            }
        });

        assert!(close_completed_response("close", &direct));
        assert!(close_completed_response(
            crate::connection::INTERNAL_DAEMON_SHUTDOWN_ACTION,
            &direct
        ));
        assert!(close_completed_response("confirm", &confirmed));
    }

    fn maintenance_state() -> DaemonState {
        DaemonState::with_store(Running::defaults(), Arc::new(MemStore::default()))
    }

    #[tokio::test(start_paused = true)]
    async fn test_browser_maintenance_does_not_wake_when_idle() {
        let (firefox, _events, _) = crate::native::bidi::session::tests::fake_session().await;
        let mut state = maintenance_state();
        state.firefox = Some(firefox);
        let wake = state.maintenance_wake.clone();
        let state = Arc::new(Mutex::new(state));
        let mut worker = std::pin::pin!(browser_maintenance(state.clone(), wake.clone(), 30_000));

        // Finish the installation pass before checking that no timer is armed.
        wake.notify_one();
        assert!(futures_util::poll!(&mut worker).is_pending());
        let held = state.try_lock().unwrap();
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(futures_util::poll!(&mut worker).is_pending());
        drop(held);
        assert!(state.try_lock().is_ok(), "idle maintenance queued a pass");
    }

    #[tokio::test(start_paused = true)]
    async fn test_browser_maintenance_coalesces_events_while_busy() {
        let (firefox, events, _) = crate::native::bidi::session::tests::fake_session().await;
        let mut received = firefox.bidi.subscribe_matching(|_| true);
        let mut state = maintenance_state();
        let wake = state.maintenance_wake.clone();
        firefox.bidi.wake_maintenance_on_events(wake.clone());
        state.firefox = Some(firefox);
        let state = Arc::new(Mutex::new(state));
        let mut worker = std::pin::pin!(browser_maintenance(state.clone(), wake, 0));

        let held = state.lock().await;
        for i in 0..3 {
            let event = serde_json::json!({
                "type": "event",
                "method": "browsingContext.userPromptOpened",
                "params": {"context": "ctx-active", "type": "confirm", "message": format!("prompt {i}")}
            });
            events.send(event.clone()).unwrap();
            assert_eq!(received.recv().await, Some(event));
            assert!(futures_util::poll!(&mut worker).is_pending());
        }
        assert!(held.pending_dialog.is_none());
        drop(held);
        assert!(
            state.try_lock().is_err(),
            "the worker should be waiting for the lock"
        );
        assert!(futures_util::poll!(&mut worker).is_pending());
        let held = state.try_lock().unwrap();
        assert_eq!(held.pending_dialog.as_ref().unwrap().message, "prompt 2");

        // There should be no extra pass queued from the other reader wakeups.
        assert!(futures_util::poll!(&mut worker).is_pending());
        drop(held);
        assert!(state.try_lock().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn test_browser_maintenance_autosaves_on_one_shot_deadlines() {
        use crate::native::bidi::session::tests::{fake_session_with_replies, FakeReply};

        let home = tempfile::tempdir().unwrap();
        let env = crate::test_utils::EnvGuard::new(&["HOME", "USERPROFILE"]);
        env.set("HOME", home.path().to_str().unwrap());
        env.set("USERPROFILE", home.path().to_str().unwrap());
        let (firefox, _events, calls) = fake_session_with_replies(|request| {
            assert_eq!(request["method"], "storage.getCookies");
            FakeReply::Error {
                error: "unknown error",
                message: "cannot read cookies",
            }
        })
        .await;
        let mut state = maintenance_state();
        state.firefox = Some(firefox);
        state.session_name = Some("autosave-deadline".into());
        state.restore_save = "always".into();
        let now = Instant::now();
        state.last_command_finished = Some(now);
        let wake = state.maintenance_wake.clone();
        wake.notify_one();
        let state = Arc::new(Mutex::new(state));
        let mut worker = std::pin::pin!(browser_maintenance(state.clone(), wake, 1_000));
        assert!(futures_util::poll!(&mut worker).is_pending());

        let mut last_attempt = None;
        // First wait for command quiet, then save again after the interval without a command.
        for due in [now + Duration::from_secs(2), now + Duration::from_secs(3)] {
            tokio::time::advance(due - Instant::now() - Duration::from_millis(1)).await;
            assert!(futures_util::poll!(&mut worker).is_pending());
            assert_eq!(
                state.try_lock().unwrap().last_autosave_attempt,
                last_attempt
            );
            tokio::time::advance(Duration::from_millis(1)).await;
            assert!(futures_util::poll!(&mut worker).is_pending());
            assert!(
                state.try_lock().is_err(),
                "autosave should have started at {due:?}"
            );
            let guard = tokio::select! {
                _ = &mut worker => panic!("maintenance worker stopped"),
                guard = state.lock() => guard,
            };
            last_attempt = Some(due);
            assert_eq!(guard.last_autosave_attempt, last_attempt);
            assert_eq!(guard.restore_save_status, "error");
        }
        assert_eq!(calls.lock().unwrap().as_slice(), ["storage.getCookies"; 2]);
    }

    /// Guard against re-introducing `waitpid(-1)` in daemon code.
    ///
    /// Issue #1035: a SIGCHLD handler that called `waitpid(-1, WNOHANG)` was
    /// added in v0.22.3 to reap zombie Chrome processes. This races with
    /// Rust's `Child::try_wait()` / `Child::wait()` because `waitpid(-1)`
    /// reaps *any* child, stealing the exit status before Rust can collect
    /// it. The result is ECHILD errors in `BrowserManager::has_process_exited()`
    /// and `ChromeProcess::kill()`, which can leave the daemon in a broken
    /// state or cause hangs on certain Linux configurations.
    ///
    /// The daemon uses SIGCHLD to wake maintenance, which calls
    /// `has_process_exited()` (which delegates to `Child::try_wait()`)
    /// for targeted, race-free zombie detection.
    #[test]
    fn test_no_waitpid_minus_one_in_daemon() {
        let source = include_str!("daemon.rs");
        // Only check production code (everything before `#[cfg(test)]`)
        let production_code = source.split("#[cfg(test)]").next().unwrap_or(source);
        assert!(
            !production_code.contains("waitpid(-1"),
            "daemon.rs production code must not call waitpid(-1, ...). \
             Use Child::try_wait() via has_process_exited() instead. \
             See issue #1035."
        );
    }

    /// Verify that `Child::try_wait()` correctly detects a crashed child
    /// without needing a global SIGCHLD handler or `waitpid(-1)`.
    /// This is what `has_process_exited()` uses in the fixed code.
    #[cfg(unix)]
    #[test]
    fn test_child_try_wait_detects_exit_without_sigchld_handler() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 42"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn child");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("child did not exit before the deadline");
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
                Err(e) => panic!("try_wait() should succeed without waitpid(-1): {}", e),
            }
        };

        assert_eq!(status.code(), Some(42));
    }

    /// Regression test for #1101: idle timeout must fire even while the
    /// drain interval ticks every 500 ms.  The bug was that `sleep_future`
    /// was created **inside** the loop, so each drain tick dropped the
    /// in-progress sleep and replaced it with a fresh one – the timer
    /// could never reach its deadline.
    #[tokio::test]
    async fn test_idle_timeout_fires_despite_drain_interval() {
        let idle_timeout_ms: u64 = 1000;
        let mut drain_interval = tokio::time::interval(Duration::from_millis(500));
        drain_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let activity = IdleActivity::new();

        let start = tokio::time::Instant::now();

        let exited = tokio::time::timeout(Duration::from_secs(5), async {
            let mut idle_sleep_pin = Some(Box::pin(tokio::time::sleep(Duration::from_millis(
                idle_timeout_ms,
            ))));

            loop {
                tokio::select! {
                    _ = drain_interval.tick() => {}
                    _ = async {
                        match idle_sleep_pin {
                            Some(ref mut s) => s.as_mut().await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        break;
                    }
                    _ = activity.notified() => {
                        idle_sleep_pin = Some(Box::pin(
                            tokio::time::sleep(Duration::from_millis(idle_timeout_ms)),
                        ));
                        continue;
                    }
                }
            }
        })
        .await;

        let elapsed = start.elapsed();

        assert!(
            exited.is_ok(),
            "idle timeout never fired – loop ran for >5 s (bug #1101)"
        );
        assert!(
            elapsed < Duration::from_millis(idle_timeout_ms + 500),
            "idle timeout took too long: {:?} (expected ~{} ms)",
            elapsed,
            idle_timeout_ms,
        );
    }

    /// Verify that `ChromeProcess::has_exited()` (which uses `Child::try_wait()`)
    /// correctly detects a killed child, as browser maintenance does after
    /// a child-exit notification.
    #[cfg(unix)]
    #[test]
    fn test_has_exited_detects_killed_process() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn child");

        // Process should be running
        match child.try_wait() {
            Ok(None) => {} // expected
            other => panic!("expected Ok(None) for running process, got {:?}", other),
        }

        // Kill it (simulates Chrome crash)
        child.kill().expect("failed to kill child");
        std::thread::sleep(std::time::Duration::from_millis(100));

        // try_wait should detect the exit
        match child.try_wait() {
            Ok(Some(_)) => {} // expected: detected the crash
            other => panic!("expected Ok(Some(_)) after kill, got {:?}.", other),
        }
    }
}
