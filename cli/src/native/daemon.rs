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
    auto_save_restore_state, close_all_browser_backends, execute_command,
    maybe_autosave_restore_state, DaemonState,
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

    // Windows reaches the same place without `dup2`, by moving the standard
    // error handle the daemon inherits from the launching CLI. It belongs
    // here rather than in the socket server for the reason above: every
    // warning printed after this point must outlive the CLI instead of
    // panicking on the closed pipe it left behind (#1993).
    #[cfg(windows)]
    redirect_windows_daemon_stderr(&socket_dir, session);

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

/// Gives the daemon its own stderr on Windows, the way the Unix branch in
/// `run_daemon` moves file descriptor 2: the session log when
/// `AGENT_BROWSER_DEBUG` is set, `NUL` otherwise. Without it the daemon keeps
/// the pipe of the CLI that started it, and a warning printed after that CLI
/// exits writes to a closed pipe and panics the daemon mid-session (#1993).
///
/// Windows has no `dup2`, and Rust asks the process for its standard error
/// handle on every write, so replacing that handle moves all later writes with
/// it. `SetStdHandle` lives in `Win32_System_Console`, a `windows-sys` feature
/// this crate does not enable, so the one function is bound here instead. A
/// failure leaves stderr as it was: the daemon runs, and only the panic this
/// avoids stays possible.
#[cfg(windows)]
fn redirect_windows_daemon_stderr(socket_dir: &std::path::Path, session: &str) {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetStdHandle(std_handle: u32, handle: *mut c_void) -> i32;
    }
    // STD_ERROR_HANDLE is (DWORD)-12, as processthreadsapi.h defines it.
    const STD_ERROR_HANDLE: u32 = -12_i32 as u32;

    let debug = env::var("AGENT_BROWSER_DEBUG").is_ok();
    // A debug session whose log cannot be created still needs a stderr that
    // outlives the launching CLI, so it falls back to NUL rather than keeping
    // the pipe.
    let log_path = debug.then(|| SessionFile::Log.path_in(socket_dir, session));
    let opened = log_path
        .as_deref()
        .and_then(|path| fs::File::create(path).ok())
        .or_else(|| fs::OpenOptions::new().write(true).open("NUL").ok());
    let Some(file) = opened else {
        return;
    };

    let handle: *mut c_void = file.as_raw_handle();
    // SAFETY: `handle` belongs to the file opened above and the call only
    // records it in the process table.
    if unsafe { SetStdHandle(STD_ERROR_HANDLE, handle) } == 0 {
        return;
    }
    // SetStdHandle neither duplicates the handle nor takes ownership of it, so
    // the file must not close it when it leaves this scope. The handle stays
    // open until the process exits, which is what the Unix `dup2` leaves
    // behind too.
    std::mem::forget(file);
    if debug {
        let _ = writeln!(
            std::io::stderr(),
            "[daemon] Debug logging started for session: {}",
            session
        );
    }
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
                        tokio::spawn(async move {
                            handle_connection(stream, state, idle_activity, close).await;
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
                        tokio::spawn(async move {
                            handle_connection(stream, state, idle_activity, close).await;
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

    /// The daemon side of the tests below, run as its own process: a standard
    /// handle belongs to the whole process, so replacing it here cannot reach
    /// the stderr of the test that started it.
    #[test]
    #[ignore = "internal subprocess helper"]
    #[cfg(windows)]
    fn windows_stderr_redirect_helper() {
        let dir = env::var("AGENT_BROWSER_STDERR_TEST_DIR").expect("the parent sets the dir");
        redirect_windows_daemon_stderr(std::path::Path::new(&dir), "probe");
        println!("stderr-probe-redirected");
        // The parent drops the read end of this stderr pipe while the helper
        // waits here, which is what the launching CLI does when it exits.
        let mut released = String::new();
        std::io::stdin().read_line(&mut released).unwrap();
        eprintln!("stderr-probe-warning-after-parent-exit");
        println!("stderr-probe-survived");
    }

    /// Starts the helper with a piped stderr, closes that pipe, and checks that
    /// its next warning does not kill it. With `debug`, the warning has to land
    /// in the session log, or in NUL when `log_dir_exists` is false.
    #[cfg(windows)]
    fn assert_stderr_survives_closed_startup_pipe(debug: bool, log_dir_exists: bool) {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Child, Command, Stdio};
        use std::sync::mpsc;

        struct Probe(Child);
        impl Drop for Probe {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let dir = if log_dir_exists {
            tmp.path().to_path_buf()
        } else {
            tmp.path().join("missing")
        };
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "native::daemon::tests::windows_stderr_redirect_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("AGENT_BROWSER_STDERR_TEST_DIR", &dir)
            .env_remove("AGENT_BROWSER_DEBUG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if debug {
            command.env("AGENT_BROWSER_DEBUG", "1");
        }
        let mut probe = Probe(command.spawn().unwrap());

        let stdout = probe.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        loop {
            let line = rx
                .recv_timeout(Duration::from_secs(20))
                .expect("the helper must redirect stderr before it waits for the parent");
            // The harness prints its own progress without a line break, so the
            // marker can share a line with it.
            if line.contains("stderr-probe-redirected") {
                break;
            }
        }

        drop(probe.0.stderr.take());
        writeln!(probe.0.stdin.take().unwrap(), "released").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = probe.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the helper did not exit after its stderr pipe closed"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            status.success(),
            "a warning after the stderr pipe closed killed the daemon: {status}"
        );
        assert!(
            rx.iter().any(|line| line.contains("stderr-probe-survived")),
            "the helper did not report that it survived the closed pipe"
        );

        let log_path = dir.join("probe.log");
        if debug && log_dir_exists {
            let log = fs::read_to_string(&log_path).unwrap();
            assert!(log.contains("[daemon] Debug logging started for session: probe"));
            assert!(log.contains("stderr-probe-warning-after-parent-exit"));
        } else {
            assert!(
                !log_path.exists(),
                "a session without a debug log must not write one"
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn windows_daemon_stderr_survives_closed_startup_pipe() {
        assert_stderr_survives_closed_startup_pipe(false, true);
    }

    #[test]
    #[cfg(windows)]
    fn windows_daemon_stderr_debug_log_survives_closed_startup_pipe() {
        assert_stderr_survives_closed_startup_pipe(true, true);
    }

    #[test]
    #[cfg(windows)]
    fn windows_daemon_stderr_falls_back_to_nul_without_a_log() {
        assert_stderr_survives_closed_startup_pipe(true, false);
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
