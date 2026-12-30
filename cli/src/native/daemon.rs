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
use tokio::sync::{Notify, RwLock};

use super::actions::{
    auto_save_restore_state, close_all_browser_backends, close_browser_left_by_cut_launch,
    execute_command, maybe_autosave_restore_state, DaemonState,
};
use super::cdp::client::CdpClient;
use super::state;
use super::stream::{IdleActivity, StreamServer};
use crate::admission;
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

    // A stored security setting that cannot be used must stop the start with a
    // message the parent can show, so this runs before stderr goes away.
    if let Err(e) = super::network::check_allowed_domains_env() {
        eprintln!("{}", e);
        process::exit(1);
    }
    let store: Arc<dyn Store> = Arc::new(FsStore::new(&socket_dir, session));

    // On Unix the daemon listens on a Unix domain socket; on Windows it uses
    // TCP, so there is no .sock file, only a .port file written by the server.
    let socket_path = SessionFile::Socket.path_in(&socket_dir, session);

    // Bind before any session file is written or removed: a daemon that loses
    // the bind to a live one must leave that one's files alone, and it exits
    // here without taking the admission lock. On Unix the socket stays
    // unreachable until publish_listener, after the pid and version are
    // written; on Windows the port file, written by the server, makes the
    // daemon reachable.
    let listener = match bind_listener(&socket_dir, &socket_path, session).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("{}", e);
            process::exit(1);
        }
    };

    // The ceiling is the value the CLI resolved and passed down. It is checked
    // before any pid, version, or settings write, so a refused start leaves
    // nothing of this session behind; the guard holds the directory-wide
    // reservation until the daemon is visible.
    let admission_guard = match admission::limit_from_env() {
        Some(limit) => match admission::admit(&socket_dir, session, limit) {
            Ok(guard) => Some(guard),
            Err(message) => {
                #[cfg(unix)]
                let _ = fs::remove_file(pending_socket_path(&socket_path));
                eprintln!("{}", message);
                process::exit(1);
            }
        },
        None => None,
    };

    // Settings are read only after admission, so a refused start stores
    // nothing, and before stderr goes away, so a stored setting that cannot be
    // used still reaches the parent.
    let settings = match Running::boot(store.as_ref(), session) {
        Ok(settings) => settings,
        Err(e) => {
            // Nothing can reach this daemon, so its pending socket must not
            // outlive it either.
            #[cfg(unix)]
            let _ = fs::remove_file(pending_socket_path(&socket_path));
            eprintln!("{}", e);
            process::exit(1);
        }
    };

    // When debug mode is on, redirect stderr to a log file so daemon
    // output can be inspected (the daemon normally has stderr piped to its
    // parent which drops the read end after startup). This happens after
    // admission so a refusal reaches the parent, and before anything is
    // published so nothing is written to a pipe the parent may have dropped.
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

    let pid_path = SessionFile::Pid.path_in(&socket_dir, session);
    let _ = fs::write(&pid_path, process::id().to_string());

    let version_path = SessionFile::Version.path_in(&socket_dir, session);
    let _ = fs::write(&version_path, env!("CARGO_PKG_VERSION"));

    // A daemon that a `close` started runs without the ceiling. The marker
    // says so while it runs, so a later command for the session applies the
    // ceiling again instead of keeping an uncapped daemon for good.
    if env::var(admission::CLOSE_EXEMPT_ENV).is_ok() {
        let _ = fs::write(
            SessionFile::Exempt.path_in(&socket_dir, session),
            process::id().to_string(),
        );
    }

    let stream_path = SessionFile::Stream.path_in(&socket_dir, session);
    let _ = fs::remove_file(&stream_path);
    let _ = fs::remove_file(SessionFile::Engine.path_in(&socket_dir, session));
    let _ = fs::remove_file(SessionFile::Provider.path_in(&socket_dir, session));
    let _ = fs::remove_file(SessionFile::Extensions.path_in(&socket_dir, session));

    // The pid and version exist now, so the socket may become reachable.
    #[cfg(unix)]
    if let Err(e) = publish_listener(&socket_path) {
        // Nothing can reach this daemon, so it must not leave files that look
        // like a running session or keep its slot.
        if owns_session(&socket_dir, session, process::id()) {
            let _ = fs::remove_file(&pid_path);
            let _ = fs::remove_file(&version_path);
            let _ = fs::remove_file(SessionFile::Exempt.path_in(&socket_dir, session));
        }
        let _ = fs::remove_file(pending_socket_path(&socket_path));
        eprintln!("{}", e);
        process::exit(1);
    }

    #[cfg(windows)]
    {
        let _ = fs::remove_file(SessionFile::Port.path_in(&socket_dir, session));
    }

    // The reservation is visible now (a pid record, and on Unix a socket that
    // accepts), so the next starter may count this session.
    drop(admission_guard);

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

    repair_stored_security(store.as_ref(), &security);

    let state: std::sync::Arc<tokio::sync::Mutex<DaemonState>> =
        std::sync::Arc::new(tokio::sync::Mutex::new(DaemonState::new_with_stream(
            startup.settings,
            startup.store,
            stream_client,
            stream_server,
            idle_activity.clone(),
        )));

    // Lets handle_connection end the daemon loop after a "close" command,
    // instead of calling process::exit() which skips destructors and can
    // leave Chrome processes orphaned (issue #1113).
    let close = Arc::new(CloseHandshake::default());
    let cut_recoveries = Arc::new(CutRecoveries::default());
    let mut closed_by_command = false;

    let mut drain_interval = tokio::time::interval(Duration::from_millis(100));
    drain_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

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
                        let cut_recoveries = cut_recoveries.clone();
                        let session = session.to_string();
                        tokio::spawn(async move {
                            handle_connection(
                                stream,
                                &session,
                                state,
                                idle_activity,
                                close,
                                cut_recoveries,
                            )
                            .await;
                        });
                    }
                    Err(e) => {
                        let _ = writeln!(std::io::stderr(), "Accept error: {}", e);
                    }
                }
            }
            _ = drain_interval.tick() => {
                spawn_background_tick_if_idle(state.clone(), autosave_interval_ms);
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

    if closed_by_command {
        close.finish(listener, session).await;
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

    let state: std::sync::Arc<tokio::sync::Mutex<DaemonState>> =
        std::sync::Arc::new(tokio::sync::Mutex::new(DaemonState::new_with_stream(
            startup.settings,
            startup.store,
            stream_client,
            stream_server,
            idle_activity.clone(),
        )));

    let close = Arc::new(CloseHandshake::default());
    let cut_recoveries = Arc::new(CutRecoveries::default());
    let mut closed_by_command = false;

    let idle_sleep = idle_timeout_ms.map(|ms| tokio::time::sleep(Duration::from_millis(ms)));
    let mut idle_sleep_pin = idle_sleep.map(Box::pin);
    let mut idle_lock: Option<IdleLock> = None;

    // Mirror the unix loop's background tick: reap a browser the user closed
    // by hand, and drain CDP events (dialog state in particular) before
    // autosave so a save never runs against a dialog-blocked renderer.
    let mut drain_interval = tokio::time::interval(Duration::from_millis(100));
    drain_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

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
                        let cut_recoveries = cut_recoveries.clone();
                        let session = session.to_string();
                        tokio::spawn(async move {
                            handle_connection(
                                stream,
                                &session,
                                state,
                                idle_activity,
                                close,
                                cut_recoveries,
                            )
                            .await;
                        });
                    }
                    Err(e) => {
                        let _ = writeln!(std::io::stderr(), "Accept error: {}", e);
                    }
                }
            }
            _ = drain_interval.tick() => {
                spawn_background_tick_if_idle(state.clone(), autosave_interval_ms);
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

    if closed_by_command {
        close.finish(listener, session).await;
    }

    Ok(())
}

type IdleLock = std::pin::Pin<
    Box<dyn std::future::Future<Output = tokio::sync::OwnedMutexGuard<DaemonState>> + Send>,
>;

/// Run the periodic browser maintenance tick in the background, skipping it
/// when a command holds the state lock. A skipped tick loses nothing: CDP
/// events stay buffered and autosave is rechecked on the next tick.
fn spawn_background_tick_if_idle(
    state: Arc<tokio::sync::Mutex<DaemonState>>,
    autosave_interval_ms: u64,
) -> bool {
    let Ok(mut state) = state.try_lock_owned() else {
        return false;
    };
    tokio::spawn(async move {
        // A browser left by a launch cut at its deadline is closed here rather
        // than kept running, and drained, until the next command arrives.
        if close_cut_launch_browser(&mut state, CUT_LAUNCH_CLOSE_BUDGET).await {
            return;
        }
        let process_exited = state
            .browser
            .as_mut()
            .map(|mgr| mgr.has_process_exited())
            .or_else(|| state.bidi.as_mut().map(|ff| ff.has_exited()))
            .or_else(|| state.webdriver.as_mut().map(|wb| wb.has_exited()))
            .unwrap_or(false);
        if process_exited {
            let _ = close_all_browser_backends(&mut state).await;
        } else if state.browser.is_some() || state.bidi.is_some() {
            if let Err(error) = state.drain_cdp_events_background().await {
                let _ = writeln!(
                    std::io::stderr(),
                    "Failed to apply browser network controls: {}",
                    error
                );
            } else {
                maybe_autosave_restore_state(&mut state, autosave_interval_ms).await;
                state.sync_firefox_live().await;
            }
        }
    });
    true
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
    /// Removes the session's files before the reply is sent, so a `close` that
    /// returns leaves nothing of the session behind: no record a later command
    /// could take for a live daemon, and no slot held against the next start.
    async fn finish<L>(&self, listener: L, session: &str) {
        drop(listener);
        let socket_dir = get_daemon_socket_dir();
        if owns_session(&socket_dir, session, process::id()) {
            remove_daemon_files(&socket_dir, session);
        }
        self.listener_closed.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(1), self.replied.notified()).await;
    }
}

/// The margin between a command's deadline and the client's socket read
/// timeout. The daemon answers first, so the client receives that answer instead
/// of an EAGAIN that leaves the session held by a command nobody is waiting for
/// any more (#1713).
const COMMAND_DEADLINE_MARGIN: Duration = Duration::from_secs(1);

/// How long a renderer-bound CDP command must have waited for its reply when a
/// command is cut for the cut to count as a renderer that stopped answering.
/// A reply that is merely in flight is younger than this.
const RENDERER_WAIT_EVIDENCE: Duration = Duration::from_secs(1);

/// Time the recovery a cut command never reached may take afterwards: the
/// renderer probe and, for a browser the daemon launched, the tab replacement.
const CUT_RECOVERY_BUDGET: Duration = Duration::from_secs(15);

/// How long the background tick may spend closing the browser a cut launch left
/// behind. The tick holds the session while it closes, and a command that
/// arrives meanwhile waits that long before it starts, so this stays well under
/// the shortest command deadline: a close that has not finished by then is
/// dropped instead of making the next command run out of its own budget.
const CUT_LAUNCH_CLOSE_BUDGET: Duration = Duration::from_secs(5);

/// The end of that budget kept for the close to finish after the tree this
/// daemon launched has been killed.
const CUT_LAUNCH_KILL_RESERVE: Duration = Duration::from_secs(1);

/// Closes the browser a launch cut at its deadline left behind, for the
/// background tick, and returns whether there was one.
///
/// The close can be waiting on a browser that stopped answering, so it is
/// bounded rather than allowed to hold the session for as long as that takes:
/// the tree this daemon launched is killed once the graceful share of `budget`
/// runs out, which closes the CDP socket and fails every call still waiting on
/// the browser, and the close is dropped at the end of the budget. A dropped
/// close has already taken the backends out of the session, and it leaves the
/// mark set, so the next tick or command tries again. A browser the session
/// only attached to is never killed.
async fn close_cut_launch_browser(state: &mut DaemonState, budget: Duration) -> bool {
    let tree_killer = state
        .browser
        .as_ref()
        .and_then(|mgr| mgr.owned_tree_killer());
    let graceful = graceful_share(budget, CUT_LAUNCH_KILL_RESERVE);
    let closed = tokio::time::timeout(graceful, close_browser_left_by_cut_launch(state)).await;
    if let Ok(closed) = closed {
        return closed;
    }
    // The graceful close is still waiting on the browser: kill what this daemon
    // launched so every call still pending on it fails, then let the close
    // finish with what is left of the budget.
    let _ = tree_killer.as_ref().is_some_and(|tree| tree.kill());
    tokio::time::timeout(
        budget.saturating_sub(graceful),
        close_browser_left_by_cut_launch(state),
    )
    .await
    .unwrap_or(true)
}

/// Part of the teardown budget kept for the teardown to finish after the
/// daemon has killed a browser tree whose graceful close ran long. Killing it
/// closes the CDP socket, which fails every call still waiting on it, so the
/// rest of the teardown runs without waiting on the browser.
const TEARDOWN_KILL_RESERVE: Duration = Duration::from_secs(5);

/// Whether `action` ends the session (`close`, or the internal shutdown).
fn ends_the_session(action: &str) -> bool {
    crate::connection::ends_the_session(action)
}

/// How long the session gives one command: one second under the client's socket
/// read timeout.
///
/// The client's timeout grows with the command (an operation `timeout`, a cold
/// start, an observation) and this reads that same budget, so a command that is
/// legitimately slow keeps its whole budget and only a command that runs past it
/// is cut short. It covers the wait for the state lock too, because that wait
/// comes out of the client's budget as well. For a command that ends the
/// session the client waits `TEARDOWN_BUDGET` longer, and the daemon splits the
/// deadline the same way (see `run_teardown`).
fn command_deadline(cmd: &Value, session: &str) -> Duration {
    crate::connection::read_timeout_for(cmd, session).saturating_sub(COMMAND_DEADLINE_MARGIN)
}

/// The bounds one command runs under. Production reads them from the client's
/// budget (`Deadlines::for_command`); tests shrink them.
#[derive(Clone, Copy, Debug)]
struct Deadlines {
    /// The whole command, from its arrival: `command_deadline`.
    command: Duration,
    /// What a teardown may take once admitted. The client waits this much on
    /// top of the ordinary budget.
    teardown: Duration,
    /// The end of the teardown budget kept for after a forced kill.
    kill_reserve: Duration,
}

impl Deadlines {
    fn for_command(cmd: &Value, session: &str) -> Self {
        Self {
            command: command_deadline(cmd, session),
            teardown: crate::connection::TEARDOWN_BUDGET,
            kill_reserve: TEARDOWN_KILL_RESERVE,
        }
    }
}

fn action_of(cmd: &Value) -> &str {
    cmd.get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// The reply for a command that used up its deadline and was dropped.
fn command_timeout_response(cmd: &Value, deadline: Duration) -> Value {
    let action = action_of(cmd);
    deadline_response(
        cmd,
        deadline,
        format!(
            "command_timeout: '{}' did not finish within {} ms and was dropped, so the session is free for the next command; the page may be wedged",
            action,
            deadline.as_millis()
        ),
    )
}

/// The reply for a `close` or shutdown that could not start within its
/// deadline because another command still held the session. Nothing was torn
/// down, so the caller can retry.
fn teardown_not_admitted_response(cmd: &Value, deadline: Duration) -> Value {
    let action = action_of(cmd);
    deadline_response(
        cmd,
        deadline,
        format!(
            "command_timeout: '{}' could not start within {} ms because another command still held the session; nothing was closed, retry it",
            action,
            deadline.as_millis()
        ),
    )
}

/// The reply for an admitted teardown that did not finish within its budget.
/// The browser tree this daemon launched was killed at the budget, so nothing
/// it started outlives the reply; the rest of the teardown keeps running and
/// releases the session when it ends.
fn teardown_overran_response(cmd: &Value, budget: Duration, killed: bool) -> Value {
    let action = action_of(cmd);
    let browser = if killed {
        "the browser this session launched was killed"
    } else {
        "no browser this session launched was left to kill"
    };
    deadline_response(
        cmd,
        budget,
        format!(
            "command_timeout: '{}' did not finish its teardown within {} ms; {}, and the rest of the teardown continues in the background",
            action,
            budget.as_millis(),
            browser
        ),
    )
}

fn deadline_response(cmd: &Value, deadline: Duration, error: String) -> Value {
    let id = cmd.get("id").and_then(Value::as_str).unwrap_or("1");
    serde_json::json!({
        "id": id,
        "success": false,
        "error": error,
        "code": "command_timeout",
        "data": { "action": action_of(cmd), "deadlineMs": deadline.as_millis() as u64 },
    })
}

/// The tabs that have a cut recovery scheduled or running, keyed by page
/// session. Several commands cut while one tab is stuck would otherwise each
/// queue a probe, and on a launched browser each strike counts toward replacing
/// the tab: one recovery per tab at a time is enough.
#[derive(Default)]
struct CutRecoveries {
    sessions: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl CutRecoveries {
    /// Claims the recovery for `session`; false when one is already scheduled.
    fn claim(&self, session: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.to_string())
    }

    fn release(&self, session: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session);
    }
}

/// The evidence a cut command leaves that it was waiting on a renderer: it held
/// the session (`client` is the browser connection it acted through, `None`
/// when it never got the lock or had no browser) and that connection still has
/// a renderer-bound command on a page session that has waited at least
/// `RENDERER_WAIT_EVIDENCE`. Must be read before the command is dropped, since
/// dropping it removes its pending CDP commands.
async fn cut_evidence(client: Option<Arc<CdpClient>>) -> Option<super::actions::CutEvidence> {
    let client = client?;
    let session_id = client
        .sessions_awaiting_renderer(RENDERER_WAIT_EVIDENCE)
        .await
        .into_iter()
        .next()?;
    Some(super::actions::CutEvidence { client, session_id })
}

/// The session lock, held for one top-level command. However the command ends,
/// returning or being dropped at its deadline, dropping this undoes what the
/// command lent itself for its own duration (`settle_interrupted_command`)
/// before the lock is released, so the next command never inherits it.
struct CommandSession(tokio::sync::OwnedMutexGuard<DaemonState>);

impl std::ops::Deref for CommandSession {
    type Target = DaemonState;
    fn deref(&self) -> &DaemonState {
        &self.0
    }
}

impl std::ops::DerefMut for CommandSession {
    fn deref_mut(&mut self) -> &mut DaemonState {
        &mut self.0
    }
}

impl Drop for CommandSession {
    fn drop(&mut self) {
        super::actions::settle_interrupted_command(&mut self.0);
    }
}

/// Whether the command about to run tears the session down: `close`, the
/// internal shutdown, or a `confirm` whose parked command is one of them.
fn tears_down(cmd: &Value, state: &DaemonState) -> bool {
    let action = action_of(cmd);
    ends_the_session(action)
        || (action == "confirm"
            && state
                .pending_confirmation
                .as_ref()
                .is_some_and(|pending| ends_the_session(&pending.action)))
}

/// Runs one command under the session's lock and returns its reply, dropping the
/// command at `deadline`.
///
/// The command first waits for the lock. A command that ends the session waits
/// at most `deadline` less `TEARDOWN_BUDGET`, any other at most `deadline`; one
/// that cannot get the lock in time never ran, and answers `command_timeout`.
///
/// Cancellation safety: dropping the command's future is what frees the session,
/// and it leaves behind only work that was already sent. The state lock is
/// released with its guard, after `CommandSession` has undone the command's
/// own grants (a `confirm` replay's approvals, a flow run's suspended
/// recording, the popup-following a `click` turned on) and marked a cut launch
/// transition so the next command closes the browser it left behind; a flow
/// replay's HAR changes are undone when its wiring drops; a CDP command whose
/// answer never came removes its pending entry (the guard #1528 added); and the
/// fields a command sets before the cut are either recomputed by the next
/// command (`error_data`) or are the true record of what reached
/// the browser (a click that landed, a navigation that started, a settled tab
/// binding). Two things outlive the command: the browser keeps executing what
/// it was told, and a `recording_stop` cut while the encoder drains keeps its
/// capture task joinable for the next stop. Work that blocks inside the
/// command cannot be preempted, so a synchronous parse loop keeps its worker
/// busy until it returns: this bounds waits on other processes, not CPU.
///
/// A teardown is never dropped once it holds the lock (see `run_teardown`).
///
/// A cut while waiting on a renderer also costs the command the recovery it was
/// about to run, the renderer probe and tab replacement that follow a CDP
/// timeout. That recovery runs afterwards on its own, bounded and once per tab,
/// so the session still heals for the next command. A command cut while it
/// waited for the lock, or on anything but a renderer, gets no recovery: there
/// is no evidence the tab is stuck, and a probe would strike whichever tab is
/// active by then.
async fn run_command(
    cmd: &Value,
    state: &std::sync::Arc<tokio::sync::Mutex<DaemonState>>,
    idle_activity: &IdleActivity,
    cut_recoveries: &Arc<CutRecoveries>,
    close: &Arc<CloseHandshake>,
    deadlines: Deadlines,
) -> Value {
    let started = tokio::time::Instant::now();
    let deadline = deadlines.command;
    let ends_session = ends_the_session(action_of(cmd));
    let admission = deadline.saturating_sub(deadlines.teardown);
    let lock_wait = if ends_session { admission } else { deadline };
    let Ok(guard) = tokio::time::timeout(lock_wait, state.clone().lock_owned()).await else {
        idle_activity.mark();
        return if ends_session {
            teardown_not_admitted_response(cmd, admission)
        } else {
            command_timeout_response(cmd, deadline)
        };
    };
    let session = CommandSession(guard);
    let remaining = deadline.saturating_sub(started.elapsed());
    if tears_down(cmd, &session) {
        // A `confirm` only shows it replays a teardown once it holds the
        // session, so it waited for the lock like any command. Admit it on the
        // same terms as `close`: with the whole teardown budget left, or not
        // at all, leaving the parked command for a retry.
        if !ends_session && remaining < deadlines.teardown {
            drop(session);
            idle_activity.mark();
            return teardown_not_admitted_response(cmd, admission);
        }
        let budget = remaining.min(deadlines.teardown);
        let response = run_teardown(cmd, session, budget, deadlines.kill_reserve, close).await;
        idle_activity.mark();
        return response;
    }

    // The browser connection the command acts through, to read what it was
    // waiting on if it is cut.
    let client = session.browser.as_ref().map(|mgr| mgr.client.clone());
    let mut command = Box::pin(async move {
        let mut session = session;
        let response = execute_command(cmd, &mut session).await;
        // Refresh while the state lock is still held. An idle timer waiting on
        // this command will observe the updated clock as soon as it acquires
        // the lock.
        idle_activity.mark();
        response
    });
    if let Ok(response) = tokio::time::timeout(remaining, &mut command).await {
        return response;
    }
    // Read what the command was waiting on before dropping it: the drop
    // removes its pending CDP commands.
    let evidence = cut_evidence(client).await;
    // Dropping the command settles and releases the session; mark it active so
    // the idle timer does not treat the dropped command as silence.
    drop(command);
    idle_activity.mark();
    if let Some(evidence) = evidence {
        schedule_cut_recovery(state, cut_recoveries, evidence);
    }
    command_timeout_response(cmd, deadline)
}

/// Spawns the bounded recovery for a cut that was waiting on a renderer, unless
/// one for the same tab is already scheduled.
fn schedule_cut_recovery(
    state: &std::sync::Arc<tokio::sync::Mutex<DaemonState>>,
    cut_recoveries: &Arc<CutRecoveries>,
    evidence: super::actions::CutEvidence,
) -> bool {
    if !cut_recoveries.claim(&evidence.session_id) {
        return false;
    }
    let state = state.clone();
    let cut_recoveries = cut_recoveries.clone();
    tokio::spawn(async move {
        let recovery = async {
            let mut s = state.lock().await;
            super::actions::recover_after_a_cut(&mut s, &evidence).await;
        };
        let _ = tokio::time::timeout(CUT_RECOVERY_BUDGET, recovery).await;
        cut_recoveries.release(&evidence.session_id);
    });
    true
}

/// Runs an admitted teardown (`close`, the internal shutdown, or a `confirm`
/// replaying one) within `budget`, which the client waits out as well
/// (`connection::TEARDOWN_BUDGET`).
///
/// The teardown is never dropped: dropping it halfway would lose a browser it
/// had already taken out of the session. It runs as its own task holding the
/// session, and the daemon waits for its reply. A graceful close that is still
/// running when the kill reserve begins, such as one waiting on a browser that
/// stopped answering, gets the browser tree this daemon launched killed from
/// here (its process group on Unix, its job on Windows); that closes the CDP
/// socket and fails the calls still waiting on it, so the teardown can finish
/// within the reserve. Either way the browser is gone before the client's read
/// timeout, so a restart never falls back to killing only the daemon while the
/// browser lives on. A browser the session only attached to is never killed.
///
/// The reserve is `kill_reserve`, but never more than half of `budget`, so a
/// teardown admitted with little budget left still gets a graceful close before
/// anything is killed.
///
/// When the reply is not ready in time, the teardown task finishes on its own.
/// If it then closes the session, it completes the close handshake itself, so
/// the daemon still exits and removes its socket, pid, and session files even
/// though the client already got `command_timeout`.
async fn run_teardown(
    cmd: &Value,
    session: CommandSession,
    budget: Duration,
    kill_reserve: Duration,
    close: &Arc<CloseHandshake>,
) -> Value {
    let tree_killer = session
        .browser
        .as_ref()
        .and_then(|mgr| mgr.owned_tree_killer());
    let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel();
    let teardown_cmd = cmd.clone();
    let close = close.clone();
    tokio::spawn(async move {
        let mut session = session;
        let response = execute_command(&teardown_cmd, &mut session).await;
        drop(session);
        if let Err(unanswered) = reply_tx.send(response) {
            // Nobody waits for this reply any more: the client was told the
            // teardown overran. Finish what its connection would have done.
            if close_completed_response(action_of(&teardown_cmd), &unanswered) {
                close.requested.notify_one();
            }
        }
    });
    let graceful = graceful_share(budget, kill_reserve);
    match tokio::time::timeout(graceful, &mut reply_rx).await {
        Ok(Ok(response)) => return response,
        Ok(Err(_)) => return teardown_overran_response(cmd, budget, false),
        Err(_) => {}
    }
    let killed = tree_killer.as_ref().is_some_and(|tree| tree.kill());
    match tokio::time::timeout(budget.saturating_sub(graceful), &mut reply_rx).await {
        Ok(Ok(response)) => response,
        Ok(Err(_)) => teardown_overran_response(cmd, budget, killed),
        Err(_) => {
            // Refuse any later reply, so the teardown task knows to finish the
            // close handshake itself, and keep one that arrived just now.
            reply_rx.close();
            reply_rx
                .try_recv()
                .unwrap_or_else(|_| teardown_overran_response(cmd, budget, killed))
        }
    }
}

/// The part of a teardown `budget` left for the graceful close: everything but
/// the kill reserve, and never less than half the budget.
fn graceful_share(budget: Duration, kill_reserve: Duration) -> Duration {
    budget.saturating_sub(kill_reserve.min(budget / 2))
}

async fn handle_connection<S>(
    stream: S,
    session: &str,
    state: std::sync::Arc<tokio::sync::Mutex<DaemonState>>,
    idle_activity: Arc<IdleActivity>,
    close: Arc<CloseHandshake>,
    cut_recoveries: Arc<CutRecoveries>,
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

                let deadlines = Deadlines::for_command(&cmd, session);
                let response = run_command(
                    &cmd,
                    &state,
                    &idle_activity,
                    &cut_recoveries,
                    &close,
                    deadlines,
                )
                .await;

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
    use serde_json::json;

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

        state.webdriver = Some(crate::native::webdriver::backend::WebDriverSession::stub());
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

    #[tokio::test]
    async fn test_background_tick_skips_busy_state() {
        let state = Arc::new(tokio::sync::Mutex::new(DaemonState::new()));
        let held = state.lock().await;

        for _ in 0..100 {
            assert!(!spawn_background_tick_if_idle(state.clone(), 30_000));
        }
        // Skipped ticks must not leave tasks queued on the lock.
        assert_eq!(Arc::strong_count(&state), 1);

        drop(held);
        assert!(spawn_background_tick_if_idle(state.clone(), 30_000));
        let _ = tokio::time::timeout(Duration::from_secs(1), state.lock())
            .await
            .expect("background tick should release the state lock");
    }

    /// The browser a cut launch left behind is closed by the next background
    /// tick, without waiting for another command.
    #[tokio::test]
    async fn test_background_tick_closes_the_browser_a_cut_launch_left() {
        let state = super::super::actions::tests::state_left_by_cut_launch().await;
        let state = Arc::new(tokio::sync::Mutex::new(state));
        assert!(spawn_background_tick_if_idle(state.clone(), 30_000));
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if state.lock().await.browser.is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(closed.is_ok(), "the tick closes the browser");
    }

    /// The browser a cut launch left behind can be one that stopped answering,
    /// and the tick holds the session while it closes it. The close is bounded,
    /// so the session is free again within the budget instead of the next
    /// command exhausting its deadline on the lock: the tree this daemon
    /// launched is killed at the graceful share of the budget, which fails the
    /// calls still waiting on the browser so the close can finish.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_a_silent_browser_does_not_hold_the_session_past_the_close_budget() {
        let (process, pgid) = owned_browser_process();
        let mut daemon = super::super::actions::tests::state_left_by_cut_launch_holding(
            super::super::browser::BrowserManager::for_test_with_process(
                silent_cdp().await,
                "ws://silent".to_string(),
                process,
            ),
        );

        let budget = Duration::from_millis(600);
        let started = std::time::Instant::now();
        let closed = close_cut_launch_browser(&mut daemon, budget).await;

        assert!(closed, "there was a browser to close");
        assert!(
            started.elapsed() < budget * 2,
            "the close gives up on a browser that stopped answering"
        );
        assert!(daemon.browser.is_none());
        assert!(process_is_dead(pgid), "the tree it launched was killed");
        assert!(
            !close_browser_left_by_cut_launch(&mut daemon).await,
            "the close finished, so nothing is left marked for the next command"
        );
    }

    /// The deadline is the client's own budget less one second, so the reply
    /// reaches a client that is still waiting.
    #[test]
    fn test_an_ordinary_command_answers_one_second_under_the_client_timeout() {
        let read = json!({ "id": "1", "action": "read" });
        assert_eq!(
            command_deadline(&read, "command-deadline-unit"),
            Duration::from_secs(29)
        );
    }

    /// A command that can cold-start a browser keeps the longer budget the
    /// client waits out, so a slow launch is not cut short.
    #[test]
    fn test_a_cold_start_keeps_the_client_cold_start_budget() {
        let snapshot = json!({ "id": "1", "action": "snapshot" });
        assert_eq!(
            command_deadline(&snapshot, "command-deadline-unit"),
            crate::native::cdp::chrome::CHROME_STARTUP_BUDGET
                + Duration::from_millis(crate::session_settings::DEFAULT_TIMEOUT_MS)
                + crate::connection::COLD_START_MARGIN
                - COMMAND_DEADLINE_MARGIN
        );
    }

    /// A command that carries its own operation timeout is cut one second under
    /// that timeout plus the client's margin, not at the ordinary floor.
    #[test]
    fn test_an_operation_timeout_moves_the_deadline() {
        let wait = json!({ "id": "1", "action": "wait", "selector": "#x", "timeout": 60_000 });
        let deadline = command_deadline(&wait, "command-deadline-unit");
        assert!(
            deadline > Duration::from_secs(60),
            "60s of waiting plus the margin: {deadline:?}"
        );
    }

    /// Close and the internal shutdown share one budget with the client: the
    /// client waits the ordinary budget plus `TEARDOWN_BUDGET`, the daemon
    /// admits them within the ordinary budget less its margin and then keeps
    /// `TEARDOWN_BUDGET` for the teardown, so its reply arrives first.
    #[test]
    fn test_the_commands_that_end_the_session_split_the_client_budget() {
        for action in ["close", INTERNAL_DAEMON_SHUTDOWN_ACTION] {
            let cmd = json!({ "id": "1", "action": action });
            let client = crate::connection::read_timeout_for(&cmd, "command-deadline-unit");
            let deadline = command_deadline(&cmd, "command-deadline-unit");
            assert_eq!(deadline, client - COMMAND_DEADLINE_MARGIN, "{action}");
            assert_eq!(
                deadline - crate::connection::TEARDOWN_BUDGET,
                Duration::from_secs(29),
                "{action} is admitted within the ordinary budget"
            );
        }
    }

    /// A close handshake no accept loop listens to.
    fn no_close() -> Arc<CloseHandshake> {
        Arc::new(CloseHandshake::default())
    }

    /// The production teardown split around a test-sized command deadline.
    fn ordinary(command: Duration) -> Deadlines {
        Deadlines {
            command,
            teardown: crate::connection::TEARDOWN_BUDGET,
            kill_reserve: TEARDOWN_KILL_RESERVE,
        }
    }

    /// A `confirm` cut at its deadline while its replay waits on the browser
    /// must not leave the approvals it lent the replay in the session: the
    /// next, unrelated command would otherwise run as already approved.
    #[tokio::test]
    async fn test_a_confirm_cut_at_its_deadline_leaves_no_approvals_behind() {
        let (_isolated, mut daemon) = super::super::actions::tests::isolated_state();
        daemon.policy = None;
        daemon.confirm_actions = None;
        daemon.browser = Some(super::super::browser::BrowserManager::for_test(
            silent_cdp().await,
            "ws://silent".to_string(),
        ));
        daemon.browser.as_mut().unwrap().seed_page("S-CONFIRM");
        daemon.pending_confirmation = Some(super::super::actions::PendingConfirmation::for_test(
            "evaluate",
            json!({ "id": "parked", "action": "evaluate", "script": "1" }),
            vec!["navigate".to_string()],
        ));
        let state = Arc::new(tokio::sync::Mutex::new(daemon));
        let activity = IdleActivity::new();
        let recoveries = Arc::new(CutRecoveries::default());

        let response = run_command(
            &json!({ "id": "confirm", "action": "confirm" }),
            &state,
            &activity,
            &recoveries,
            &no_close(),
            ordinary(Duration::from_millis(300)),
        )
        .await;
        assert_eq!(response["code"], "command_timeout", "{response}");

        let after = state.lock().await;
        assert!(
            after.pending_confirmation.is_none(),
            "the confirm took the parked command before it was cut"
        );
        assert!(
            after.confirmed_policy_actions().is_empty(),
            "a cut replay left its approvals for the next command: {:?}",
            after.confirmed_policy_actions()
        );
    }

    /// A browser tree in its own process group, standing in for a launched
    /// Chrome, plus the group id.
    #[cfg(unix)]
    fn owned_browser_process() -> (super::super::browser::BrowserProcess, i32) {
        use std::os::unix::process::CommandExt;
        let child = std::process::Command::new("sleep")
            .arg("300")
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = child.id() as i32;
        (
            super::super::browser::BrowserProcess::Chrome(
                super::super::cdp::chrome::ChromeProcess::for_test_in_group(child, Some(pgid)),
            ),
            pgid,
        )
    }

    /// Whether the process is gone or only a zombie waiting to be reaped.
    #[cfg(unix)]
    fn process_is_dead(pid: i32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        }
    }

    /// A teardown admitted late, whose graceful close then waits on a browser
    /// that never answers, still kills the browser tree it launched and answers
    /// within the budget the client waits, for `close` and the internal
    /// shutdown alike. Before, the client gave up at 30s first and a restart
    /// killed only the daemon, leaving the browser running.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_a_slow_teardown_admitted_late_kills_the_browser_within_the_client_budget() {
        for action in ["close", INTERNAL_DAEMON_SHUTDOWN_ACTION] {
            let (_isolated, mut daemon) = super::super::actions::tests::isolated_state();
            let (process, pgid) = owned_browser_process();
            daemon.browser = Some(
                super::super::browser::BrowserManager::for_test_with_process(
                    silent_cdp().await,
                    "ws://silent".to_string(),
                    process,
                ),
            );
            let state = Arc::new(tokio::sync::Mutex::new(daemon));
            let activity = IdleActivity::new();
            let recoveries = Arc::new(CutRecoveries::default());
            let deadlines = Deadlines {
                command: Duration::from_millis(2_500),
                teardown: Duration::from_millis(1_500),
                kill_reserve: Duration::from_millis(700),
            };

            // Another command holds the session for most of the admission window.
            let holder = state.clone().lock_owned().await;
            let release = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(600)).await;
                drop(holder);
            });
            let started = std::time::Instant::now();
            let response = run_command(
                &json!({ "id": "c", "action": action }),
                &state,
                &activity,
                &recoveries,
                &no_close(),
                deadlines,
            )
            .await;
            let waited = started.elapsed();
            release.await.unwrap();

            assert!(
                waited < deadlines.command + Duration::from_millis(300),
                "{action} answered after {waited:?}, past the budget the client waits"
            );
            assert!(
                process_is_dead(pgid),
                "{action} left the launched browser running: {response}"
            );
            assert_eq!(response["code"], "command_timeout", "{action}: {response}");
            assert!(
                response["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("was killed")),
                "{action}: {response}"
            );
            // Clean up whatever the background teardown has not reaped yet.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }

    /// A teardown that finishes in time is answered with its own reply and
    /// kills nothing from outside.
    #[tokio::test]
    async fn test_a_teardown_that_finishes_in_time_answers_with_its_own_reply() {
        let (_isolated, daemon) = super::super::actions::tests::isolated_state();
        let state = Arc::new(tokio::sync::Mutex::new(daemon));
        let response = run_command(
            &json!({ "id": "c", "action": "close" }),
            &state,
            &IdleActivity::new(),
            &Arc::new(CutRecoveries::default()),
            &no_close(),
            Deadlines {
                command: Duration::from_secs(10),
                teardown: Duration::from_secs(5),
                kill_reserve: Duration::from_secs(1),
            },
        )
        .await;
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["data"]["closed"], true, "{response}");
    }

    /// A close that cannot get the session before its deadline answers
    /// `command_timeout` and tears nothing down, instead of a reply that never
    /// reaches the client because it waited past the client's own budget.
    #[tokio::test]
    async fn test_a_close_that_cannot_start_in_time_tears_nothing_down() {
        let state = Arc::new(tokio::sync::Mutex::new(DaemonState::new()));
        let activity = IdleActivity::new();
        let recoveries = Arc::new(CutRecoveries::default());
        let held = state.lock().await;
        let response = run_command(
            &json!({ "id": "c", "action": "close" }),
            &state,
            &activity,
            &recoveries,
            &no_close(),
            ordinary(Duration::from_millis(50)),
        )
        .await;
        drop(held);
        assert_eq!(response["code"], "command_timeout", "{response}");
        assert!(
            response["error"]
                .as_str()
                .is_some_and(|error| error.contains("nothing was closed")),
            "{response}"
        );
    }

    /// A teardown admitted with less budget than the kill reserve still gets a
    /// graceful close first, instead of having its browser killed at once.
    #[test]
    fn test_the_kill_reserve_never_takes_the_whole_teardown_budget() {
        assert_eq!(
            graceful_share(crate::connection::TEARDOWN_BUDGET, TEARDOWN_KILL_RESERVE),
            crate::connection::TEARDOWN_BUDGET - TEARDOWN_KILL_RESERVE
        );
        assert_eq!(
            graceful_share(Duration::from_secs(2), TEARDOWN_KILL_RESERVE),
            Duration::from_secs(1)
        );
        assert_eq!(
            graceful_share(Duration::ZERO, TEARDOWN_KILL_RESERVE),
            Duration::ZERO
        );
    }

    /// A `confirm` that replays `close` is admitted on the same terms as
    /// `close`: when it gets the session with less than the teardown budget
    /// left, it tears nothing down and keeps the parked command for a retry.
    #[tokio::test]
    async fn test_a_confirm_replaying_close_needs_the_whole_teardown_budget() {
        let (_isolated, mut daemon) = super::super::actions::tests::isolated_state();
        daemon.pending_confirmation = Some(super::super::actions::PendingConfirmation::for_test(
            "close",
            json!({ "id": "parked", "action": "close" }),
            Vec::new(),
        ));
        let state = Arc::new(tokio::sync::Mutex::new(daemon));
        let holder = state.clone().lock_owned().await;
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(holder);
        });
        let response = run_command(
            &json!({ "id": "confirm", "action": "confirm" }),
            &state,
            &IdleActivity::new(),
            &Arc::new(CutRecoveries::default()),
            &no_close(),
            Deadlines {
                command: Duration::from_millis(1_000),
                teardown: Duration::from_millis(800),
                kill_reserve: Duration::from_millis(200),
            },
        )
        .await;
        release.await.unwrap();
        assert_eq!(response["code"], "command_timeout", "{response}");
        assert!(
            response["error"]
                .as_str()
                .is_some_and(|error| error.contains("nothing was closed")),
            "{response}"
        );
        assert!(
            state.lock().await.pending_confirmation.is_some(),
            "the parked close stays for a retry"
        );
    }

    /// A close that overruns its budget answers `command_timeout`, and when the
    /// teardown then finishes in the background it completes the close
    /// handshake, so the daemon still exits and removes its files.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_an_overrun_close_still_completes_the_close_handshake() {
        let (_isolated, mut daemon) = super::super::actions::tests::isolated_state();
        let (process, pgid) = owned_browser_process();
        daemon.browser = Some(
            super::super::browser::BrowserManager::for_test_with_process(
                slow_cdp(Duration::from_millis(600)).await,
                "ws://slow".to_string(),
                process,
            ),
        );
        let state = Arc::new(tokio::sync::Mutex::new(daemon));
        let close = no_close();
        let response = run_command(
            &json!({ "id": "c", "action": "close" }),
            &state,
            &IdleActivity::new(),
            &Arc::new(CutRecoveries::default()),
            &close,
            Deadlines {
                command: Duration::from_millis(1_000),
                teardown: Duration::from_millis(400),
                kill_reserve: Duration::from_millis(100),
            },
        )
        .await;
        assert_eq!(response["code"], "command_timeout", "{response}");
        tokio::time::timeout(Duration::from_secs(20), close.requested.notified())
            .await
            .expect("the background teardown completes the close handshake");
        assert!(
            state.lock().await.browser.is_none(),
            "the browser was closed"
        );
        // Clean up whatever the teardown has not reaped yet.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }

    /// Answers every request after `delay`, like a browser that is slow to
    /// shut down.
    async fn slow_cdp(delay: Duration) -> CdpClient {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let (mut tx, mut rx) = ws.split();
            while let Some(Ok(message)) = rx.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let Some(id) = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|cmd| cmd["id"].as_u64())
                else {
                    continue;
                };
                tokio::time::sleep(delay).await;
                let reply = json!({ "id": id, "result": {} }).to_string();
                if tx.send(Message::Text(reply)).await.is_err() {
                    return;
                }
            }
        });
        CdpClient::connect(&url).await.unwrap()
    }

    /// Records every request and never answers, like a renderer that stopped.
    async fn silent_cdp() -> CdpClient {
        use futures_util::StreamExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            while let Some(Ok(_)) = ws.next().await {}
        });
        CdpClient::connect(&url).await.unwrap()
    }

    /// A renderer-bound command that waited past the evidence threshold is
    /// evidence for its session; a young one, or a browser-level command, is
    /// not, and a command that never held the lock has no evidence at all.
    #[tokio::test]
    async fn test_only_a_waited_renderer_command_is_evidence_for_a_recovery() {
        assert!(cut_evidence(None).await.is_none(), "queued only");

        let client = Arc::new(silent_cdp().await);
        let browser_level = client.clone();
        tokio::spawn(async move {
            let _ = browser_level
                .send_command("Target.getTargets", None, None)
                .await;
        });
        let renderer = client.clone();
        tokio::spawn(async move {
            let _ = renderer
                .send_command(
                    "Runtime.evaluate",
                    Some(json!({ "expression": "1" })),
                    Some("S-STUCK"),
                )
                .await;
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            cut_evidence(Some(client.clone())).await.is_none(),
            "a reply in flight is not a stuck renderer"
        );
        tokio::time::sleep(RENDERER_WAIT_EVIDENCE).await;
        let evidence = cut_evidence(Some(client))
            .await
            .expect("the renderer has not answered");
        assert_eq!(evidence.session_id, "S-STUCK");
    }

    /// A command that times out while another holds the session never ran, so
    /// it gets no recovery, even when the browser has a renderer that has not
    /// answered: a probe then would strike whichever tab is active by the time
    /// the lock frees, which is how a queued `session_info` used to earn a
    /// false `page_wedged`.
    #[tokio::test]
    async fn test_a_command_cut_while_queued_schedules_no_recovery() {
        let client = silent_cdp().await;
        let mut daemon = DaemonState::new();
        daemon.browser = Some(super::super::browser::BrowserManager::for_test(
            client,
            "ws://silent".to_string(),
        ));
        let waiting = daemon.browser.as_ref().unwrap().client.clone();
        tokio::spawn(async move {
            let _ = waiting
                .send_command(
                    "Runtime.evaluate",
                    Some(json!({ "expression": "1" })),
                    Some("S-BUSY"),
                )
                .await;
        });
        tokio::time::sleep(RENDERER_WAIT_EVIDENCE + Duration::from_millis(100)).await;

        let state = Arc::new(tokio::sync::Mutex::new(daemon));
        let activity = IdleActivity::new();
        let recoveries = Arc::new(CutRecoveries::default());
        let held = state.lock().await;
        let response = run_command(
            &json!({ "id": "q", "action": "session_info" }),
            &state,
            &activity,
            &recoveries,
            &no_close(),
            ordinary(Duration::from_millis(50)),
        )
        .await;
        assert_eq!(response["code"], "command_timeout", "{response}");
        assert!(
            recoveries.sessions.lock().unwrap().is_empty(),
            "a command that never held the session schedules no recovery"
        );
        drop(held);
        assert!(state.lock().await.wedge_after_cut.is_none());
    }

    /// Commands cut while the same tab is stuck share one recovery, so they do
    /// not stack strikes toward replacing it; once it finishes, a later cut
    /// can schedule another.
    #[tokio::test]
    async fn test_cut_recoveries_are_coalesced_per_tab() {
        let state = Arc::new(tokio::sync::Mutex::new(DaemonState::new()));
        let recoveries = Arc::new(CutRecoveries::default());
        let client = Arc::new(silent_cdp().await);
        let evidence = |session: &str| super::super::actions::CutEvidence {
            client: client.clone(),
            session_id: session.to_string(),
        };
        let held = state.lock().await;
        assert!(schedule_cut_recovery(&state, &recoveries, evidence("S-A")));
        assert!(
            !schedule_cut_recovery(&state, &recoveries, evidence("S-A")),
            "the same tab already has a recovery scheduled"
        );
        assert!(
            schedule_cut_recovery(&state, &recoveries, evidence("S-B")),
            "another tab gets its own"
        );
        drop(held);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !recoveries.sessions.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the recoveries finish and release their tabs");
        assert!(schedule_cut_recovery(&state, &recoveries, evidence("S-A")));
    }

    #[test]
    fn test_the_deadline_reply_carries_the_code_and_the_command() {
        let response = command_timeout_response(
            &json!({ "id": "7", "action": "snapshot" }),
            Duration::from_secs(29),
        );
        assert_eq!(response["id"], "7");
        assert_eq!(response["success"], false);
        assert_eq!(response["code"], "command_timeout");
        assert_eq!(response["data"]["action"], "snapshot");
        assert_eq!(response["data"]["deadlineMs"], 29_000);
        assert!(response["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("command_timeout: ")));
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
    /// The fix uses the existing 500ms drain interval to call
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
    /// correctly detects a killed child, the same way the drain interval does
    /// in the fixed daemon code. This ensures crash detection works without
    /// a SIGCHLD handler.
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
            other => panic!(
                "expected Ok(Some(_)) after kill, got {:?}. \
                 Crash detection via try_wait() must work for the drain \
                 interval fix (issue #1035) to function correctly.",
                other
            ),
        }
    }
}
