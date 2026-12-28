//! Spawning a browser process the daemon owns: its port, its output, and
//! stopping its whole process tree.

use std::io::Read;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::native::error_code;

pub(crate) const MAX_ATTEMPTS: usize = 3;

const OUTPUT_BYTES: usize = 8 * 1024;
const READ_CHUNK: usize = 4 * 1024;
const EOF_TIMEOUT: Duration = Duration::from_millis(500);
const EOF_POLL: Duration = Duration::from_millis(5);

/// Why an owned browser process did not become ready. Only a port another
/// process claimed first is worth another attempt.
#[derive(Debug)]
pub(crate) enum LaunchFailure {
    BindConflict(String),
    Fatal(String),
}

impl LaunchFailure {
    pub(crate) fn conflict(message: String) -> Self {
        Self::BindConflict(message)
    }

    pub(crate) fn fatal(message: String) -> Self {
        Self::Fatal(message)
    }

    pub(crate) fn is_bind_conflict(&self) -> bool {
        matches!(self, Self::BindConflict(_))
    }

    pub(crate) fn into_message(self) -> String {
        match self {
            Self::BindConflict(message) | Self::Fatal(message) => message,
        }
    }
}

/// Asks the OS for a free loopback port. The port is unreserved as soon as this
/// returns, so a launch retries instead of trusting the answer.
pub(crate) fn allocate_port() -> Result<u16, String> {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .map_err(|error| format!("Failed to find a free local port: {error}"))
}

/// Whether a child reported that its port is already taken, on Unix or Windows.
pub(crate) fn is_bind_conflict(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "address already in use",
        "eaddrinuse",
        "only one usage of each socket address",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// Launches on the requested port, or on a fresh port per attempt, until one
/// attempt succeeds. Losing the port is the only failure worth retrying.
pub(crate) async fn launch_with_fresh_port<T, F, Fut>(
    requested: Option<u16>,
    mut launch: F,
) -> Result<(T, u16), String>
where
    F: FnMut(u16) -> Fut,
    Fut: std::future::Future<Output = Result<T, LaunchFailure>>,
{
    let requested = requested.filter(|port| *port > 0);
    let attempts = if requested.is_some() { 1 } else { MAX_ATTEMPTS };
    let mut last_error = String::new();
    for _ in 0..attempts {
        let port = match requested {
            Some(port) => port,
            None => allocate_port()?,
        };
        match launch(port).await {
            Ok(value) => return Ok((value, port)),
            Err(failure) => {
                let retry = requested.is_none() && failure.is_bind_conflict();
                last_error = failure.into_message();
                if !retry {
                    return Err(last_error);
                }
            }
        }
    }
    Err(last_error)
}

/// The failure for a child that could not be started at all.
pub(crate) fn spawn_failure(label: &str, path: &Path, error: std::io::Error) -> LaunchFailure {
    match error.kind() {
        std::io::ErrorKind::NotFound => {
            LaunchFailure::Fatal(error_code::engine_not_installed(label, path))
        }
        _ => LaunchFailure::Fatal(format!(
            "driver_failed_to_start: Failed to launch {label} at {}: {error}",
            path.display()
        )),
    }
}

/// The failure for a child that exited before it was ready, classified from the
/// output it wrote.
pub(crate) async fn exited(
    message: String,
    child: &mut Child,
    output: &ChildOutput,
) -> LaunchFailure {
    kill_process_tree(child);
    output.wait_for_eof().await;
    let message = format!("{message}{}", output.detail());
    if output.is_bind_conflict() {
        LaunchFailure::BindConflict(message)
    } else {
        LaunchFailure::Fatal(message)
    }
}

/// Puts the child in its own process group so its whole tree can be stopped.
#[cfg(unix)]
pub(crate) fn own_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
pub(crate) fn own_process_group(_command: &mut Command) {}

/// Stops the child and every process it started, so nothing keeps its pipes
/// open, then reaps it.
#[cfg(unix)]
pub(crate) fn kill_process_tree(child: &mut Child) {
    let _ = child.kill();
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
}

#[cfg(not(unix))]
pub(crate) fn kill_process_tree(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The shell program a [`GroupWatchdog`] runs. `read` returns at end of file,
/// which only happens once no process holds the write end of its stdin: the
/// daemon has exited, however it exited. It then kills its own process group,
/// which is the browser's, itself included.
#[cfg(unix)]
const WATCHDOG_SCRIPT: &str = "while read -r _; do :; done; kill -s KILL 0";

/// Stops a browser's process tree when the daemon that owns it dies without
/// stopping it, for example from SIGKILL, a crash, or the OOM killer. A clean
/// exit, `close`, or the idle timeout already kill the tree themselves; nothing
/// runs in the daemon after SIGKILL, so the guarantee has to live in another
/// process.
///
/// The watchdog is a `/bin/sh` that joins the browser's process group and
/// blocks reading a pipe only the daemon holds. The write end is close-on-exec,
/// so no other child inherits it, and the kernel closes it when the daemon
/// dies. Being a member keeps the group, and so its id, alive for as long as
/// the watchdog waits, so its kill can never reach a reused group id.
///
/// Windows needs none: Chrome runs in a job object that is killed when its last
/// handle, held by the daemon, closes.
#[cfg(unix)]
pub(crate) struct GroupWatchdog {
    child: Child,
}

#[cfg(unix)]
impl GroupWatchdog {
    /// Watches the process group `pgid`. Returns `None`, after a warning, when
    /// the watchdog cannot start: the browser still runs, with only the
    /// daemon's own shutdown paths to stop it.
    pub(crate) fn spawn(pgid: i32) -> Option<Self> {
        match Self::spawn_with(Path::new("/bin/sh"), pgid) {
            Ok(watchdog) => Some(watchdog),
            Err(error) => {
                use std::io::Write;
                // Not eprintln!: the daemon's stderr pipe may already be closed.
                let _ = writeln!(
                    std::io::stderr(),
                    "Warning: could not start the browser watchdog; the browser may outlive a daemon that is killed: {error}"
                );
                None
            }
        }
    }

    fn spawn_with(shell: &Path, pgid: i32) -> std::io::Result<Self> {
        use std::os::unix::process::CommandExt;
        let child = Command::new(shell)
            .args(["-c", WATCHDOG_SCRIPT])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(pgid)
            .spawn()?;
        Ok(Self { child })
    }

    /// Stops the watchdog without letting it kill the group, then reaps it.
    /// Callers that kill the group first reap a watchdog that is already dead:
    /// until it is reaped it stays a zombie member of the group, and the group
    /// never looks empty.
    pub(crate) fn reap(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    #[cfg(test)]
    pub(crate) fn id(&self) -> u32 {
        self.child.id()
    }
}

#[cfg(unix)]
impl Drop for GroupWatchdog {
    fn drop(&mut self) {
        self.reap();
    }
}

/// Stops an owned child's whole process tree when the daemon dies without
/// stopping it, on every platform. Chrome and Firefox have their own: on
/// Windows they are created inside a job object.
///
/// On Unix this is a [`GroupWatchdog`], so the child must lead its own process
/// group (see [`own_process_group`]). On Windows the child is assigned to a job
/// object that kills every process in it when its only handle, held by the
/// daemon, closes. Assignment follows the spawn, so a process the child starts
/// in the moment before it would escape the job; the servers guarded here do
/// not start any that early.
pub(crate) struct OrphanGuard {
    #[cfg(unix)]
    watchdog: GroupWatchdog,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

impl OrphanGuard {
    /// Guards `child`. Returns `None`, after a warning, when the guard cannot
    /// be set up: the child still runs, with only the daemon's own shutdown
    /// paths to stop it.
    pub(crate) fn attach(child: &Child) -> Option<Self> {
        #[cfg(unix)]
        {
            GroupWatchdog::spawn(child.id() as i32).map(|watchdog| Self { watchdog })
        }
        #[cfg(windows)]
        {
            match kill_on_close_job(child) {
                Ok(job) => Some(Self { job: Some(job) }),
                Err(error) => {
                    use std::io::Write;
                    let _ = writeln!(
                        std::io::stderr(),
                        "Warning: could not put the browser process in a job object; it may outlive a daemon that is killed: {error}"
                    );
                    None
                }
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = child;
            None
        }
    }

    /// Ends the guard once the daemon has stopped the tree itself, or has to
    /// leave it alone.
    ///
    /// On Unix the watchdog is stopped and reaped without signalling the group:
    /// until it is reaped it stays a zombie member, and the group never looks
    /// empty. On Windows the job handle closes, which also stops anything still
    /// in the job; that is always safe because job membership, unlike a
    /// process group id, is never handed to unrelated processes.
    pub(crate) fn release(&mut self) {
        #[cfg(unix)]
        self.watchdog.reap();
        #[cfg(windows)]
        drop(self.job.take());
    }
}

/// A job object that kills its processes when its last handle closes, with
/// `child` assigned to it. The handle is not inheritable, so only the daemon
/// holds it.
#[cfg(windows)]
fn kill_on_close_job(child: &Child) -> std::io::Result<std::os::windows::io::OwnedHandle> {
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    let check = |result: i32| {
        if result == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    };

    // SAFETY: null security attributes create an unnamed, non-inheritable job.
    let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` is a new, valid handle that nothing else owns.
    let job = unsafe { OwnedHandle::from_raw_handle(raw as *mut c_void) };

    // SAFETY: an all-zero JOBOBJECT_EXTENDED_LIMIT_INFORMATION is valid.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `limits` has the layout and size this information class needs.
    check(unsafe {
        SetInformationJobObject(
            job.as_raw_handle() as HANDLE,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const c_void,
            std::mem::size_of_val(&limits) as u32,
        )
    })?;
    // SAFETY: both handles are valid for the duration of the call.
    check(unsafe {
        AssignProcessToJobObject(
            job.as_raw_handle() as HANDLE,
            child.as_raw_handle() as HANDLE,
        )
    })?;
    Ok(job)
}

/// The last bytes a child wrote to each pipe, bounded so a chatty browser cannot
/// grow the daemon's memory.
pub(crate) struct ChildOutput {
    stdout: Bytes,
    stderr: Bytes,
    readers: Arc<AtomicUsize>,
    expected_readers: usize,
}

impl ChildOutput {
    /// Starts reading both pipes of `child`, so a full pipe cannot block it.
    pub(crate) fn capture(child: &mut Child) -> Self {
        let stdout = Bytes::default();
        let stderr = Bytes::default();
        let readers = Arc::new(AtomicUsize::new(0));
        let mut expected_readers = 0;
        if let Some(pipe) = child.stdout.take() {
            spawn_reader(pipe, stdout.clone(), readers.clone());
            expected_readers += 1;
        }
        if let Some(pipe) = child.stderr.take() {
            spawn_reader(pipe, stderr.clone(), readers.clone());
            expected_readers += 1;
        }
        Self {
            stdout,
            stderr,
            readers,
            expected_readers,
        }
    }

    /// Whether the child itself reported a port it could not bind.
    pub(crate) fn is_bind_conflict(&self) -> bool {
        is_bind_conflict(&self.text())
    }

    /// Everything the child wrote, decoded lossily so invalid bytes still show.
    pub(crate) fn text(&self) -> String {
        format!("{}\n{}", self.stdout.text(), self.stderr.text())
    }

    /// The child's output for a failure message, when it wrote anything.
    pub(crate) fn detail(&self) -> String {
        let text = self.text();
        let text = text.trim();
        if text.is_empty() {
            String::new()
        } else {
            format!("\n{text}")
        }
    }

    /// Waits for both pipes to reach end of file, so the output is complete.
    pub(crate) async fn wait_for_eof(&self) {
        let deadline = Instant::now() + EOF_TIMEOUT;
        while self.readers.load(Ordering::SeqCst) < self.expected_readers
            && Instant::now() < deadline
        {
            tokio::time::sleep(EOF_POLL).await;
        }
    }
}

#[derive(Clone, Default)]
struct Bytes(Arc<Mutex<Vec<u8>>>);

impl Bytes {
    fn push(&self, chunk: &[u8]) {
        let mut guard = self.0.lock().expect("output buffer poisoned");
        guard.extend_from_slice(chunk);
        let excess = guard.len().saturating_sub(OUTPUT_BYTES);
        if excess > 0 {
            guard.drain(..excess);
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("output buffer poisoned")).into_owned()
    }
}

fn spawn_reader(pipe: impl Read + Send + 'static, tail: Bytes, done: Arc<AtomicUsize>) {
    std::thread::spawn(move || {
        read_bounded(pipe, &tail);
        done.fetch_add(1, Ordering::SeqCst);
    });
}

fn read_bounded(mut pipe: impl Read, tail: &Bytes) {
    let mut chunk = [0u8; READ_CHUNK];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => tail.push(&chunk[..read]),
        }
    }
}

/// Whether a listening TCP port belongs to the spawned child process tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PortOwnership {
    Owned,
    OtherProcess,
    Unknown,
}

/// Checks whether `child_pid` (or its process group) owns the listening TCP
/// socket on `port`, so a competing server cannot be mistaken for our child.
pub(crate) async fn listening_port_ownership(child_pid: u32, port: u16) -> PortOwnership {
    #[cfg(target_os = "linux")]
    {
        tokio::task::spawn_blocking(move || linux_port_ownership(child_pid, port))
            .await
            .unwrap_or(PortOwnership::Unknown)
    }
    #[cfg(target_os = "macos")]
    {
        macos_port_ownership(child_pid, port).await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (child_pid, port);
        PortOwnership::Unknown
    }
}

#[cfg(target_os = "linux")]
fn linux_port_ownership(child_pid: u32, port: u16) -> PortOwnership {
    let mut inodes = std::collections::HashSet::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(content) = std::fs::read_to_string(table) else {
            continue;
        };
        for line in content.lines().skip(1) {
            let mut cols = line.split_whitespace();
            let Some(local) = cols.nth(1) else {
                continue;
            };
            let Some(state) = cols.nth(1) else {
                continue;
            };
            if state != "0A" {
                continue;
            }
            let Some((_, port_hex)) = local.rsplit_once(':') else {
                continue;
            };
            if u16::from_str_radix(port_hex, 16).ok() != Some(port) {
                continue;
            }
            if let Some(inode) = cols.nth(5).filter(|inode| *inode != "0") {
                inodes.insert(format!("socket:[{inode}]"));
            }
        }
    }
    if inodes.is_empty() {
        return PortOwnership::Unknown;
    }

    let Ok(entries) = std::fs::read_dir("/proc") else {
        return PortOwnership::Unknown;
    };
    let mut saw_other = false;
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        let owns_inode = fds.flatten().any(|fd| {
            std::fs::read_link(fd.path())
                .ok()
                .and_then(|target| target.into_os_string().into_string().ok())
                .is_some_and(|target| inodes.contains(&target))
        });
        if !owns_inode {
            continue;
        }
        if pid == child_pid || linux_pid_in_tree(pid, child_pid) {
            return PortOwnership::Owned;
        }
        saw_other = true;
    }
    if saw_other {
        PortOwnership::OtherProcess
    } else {
        PortOwnership::Unknown
    }
}

#[cfg(target_os = "linux")]
fn linux_pid_in_tree(pid: u32, root_pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    let mut fields = rest.split_whitespace();
    let ppid = fields.nth(1).and_then(|v| v.parse::<u32>().ok());
    let pgrp = fields.next().and_then(|v| v.parse::<u32>().ok());
    ppid == Some(root_pid) || pgrp == Some(root_pid)
}

#[cfg(target_os = "macos")]
async fn macos_port_ownership(child_pid: u32, port: u16) -> PortOwnership {
    let Ok(output) = tokio::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-F", "pg"])
        .stdin(std::process::Stdio::null())
        .output()
        .await
    else {
        return PortOwnership::Unknown;
    };
    if !output.status.success() {
        return PortOwnership::Unknown;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut saw_any = false;
    for line in text.lines() {
        if let Some(pid) = line.strip_prefix('p').and_then(|v| v.parse::<u32>().ok()) {
            saw_any = true;
            if pid == child_pid {
                return PortOwnership::Owned;
            }
        } else if let Some(pgid) = line.strip_prefix('g').and_then(|v| v.parse::<u32>().ok()) {
            if pgid == child_pid {
                return PortOwnership::Owned;
            }
        }
    }
    if saw_any {
        PortOwnership::OtherProcess
    } else {
        PortOwnership::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[cfg(unix)]
    async fn wait_for_exit(child: &mut Child) {
        while child.try_wait().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[test]
    fn allocate_port_returns_an_unprivileged_port() {
        for _ in 0..8 {
            assert!(allocate_port().unwrap() >= 1024);
        }
    }

    #[test]
    fn address_in_use_messages_are_conflicts() {
        for text in [
            "Unable to start the server: Address already in use",
            "listen tcp 127.0.0.1:9222: bind: address already in use",
            "EADDRINUSE",
            "Only one usage of each socket address (protocol/network address/port) is normally permitted",
        ] {
            assert!(is_bind_conflict(text), "{text}");
        }
    }

    #[test]
    fn other_failures_are_not_conflicts() {
        for text in [
            "",
            "No such file or directory",
            "failed to bind",
            "cannot bind to 0.0.0.0",
            "Permission denied",
        ] {
            assert!(!is_bind_conflict(text), "{text}");
        }
    }

    #[tokio::test]
    async fn a_second_attempt_uses_a_port_the_first_one_released() {
        let mut held = None;
        let mut ports = Vec::new();
        let (value, port) = launch_with_fresh_port(None, |port| {
            ports.push(port);
            if ports.len() == 1 {
                held = TcpListener::bind(("127.0.0.1", port)).ok();
                return std::future::ready(Err(LaunchFailure::BindConflict(
                    "address already in use".to_string(),
                )));
            }
            std::future::ready(Ok(port))
        })
        .await
        .unwrap();

        assert_eq!(ports.len(), 2);
        assert_eq!(port, ports[1]);
        assert_ne!(ports[0], ports[1]);
        assert_eq!(value, ports[1]);
        drop(held);
    }

    #[tokio::test]
    async fn a_requested_port_is_never_replaced() {
        let mut ports = Vec::new();
        let error = launch_with_fresh_port::<(), _, _>(Some(9222), |port| {
            ports.push(port);
            std::future::ready(Err(LaunchFailure::BindConflict(
                "address already in use".to_string(),
            )))
        })
        .await
        .unwrap_err();

        assert_eq!(ports, vec![9222]);
        assert_eq!(error, "address already in use");
    }

    #[tokio::test]
    async fn a_fatal_failure_stops_at_the_first_attempt() {
        let mut attempts = 0;
        let error = launch_with_fresh_port::<(), _, _>(None, |_port| {
            attempts += 1;
            std::future::ready(Err(LaunchFailure::Fatal("no display".to_string())))
        })
        .await
        .unwrap_err();

        assert_eq!(attempts, 1);
        assert_eq!(error, "no display");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_with_no_output_is_a_fatal_exit() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = ChildOutput::capture(&mut child);

        let failure = exited(
            "Lightpanda exited before it was ready".to_string(),
            &mut child,
            &output,
        )
        .await;

        assert!(!failure.is_bind_conflict());
        assert_eq!(
            failure.into_message(),
            "Lightpanda exited before it was ready"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_that_lost_its_port_is_a_conflict() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "echo 'Address already in use' >&2; exit 1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = ChildOutput::capture(&mut child);
        wait_for_exit(&mut child).await;

        let failure = exited("Safari exited".to_string(), &mut child, &output).await;

        assert!(failure.is_bind_conflict());
        assert!(failure.into_message().contains("Address already in use"));
    }

    /// A stand-in browser: a long sleep that leads its own process group, with a
    /// second member so the test sees the whole tree die, not only the leader.
    #[cfg(unix)]
    fn spawn_group_leader() -> Child {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "sleep 60 & sleep 60; wait"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        own_process_group(&mut command);
        command.spawn().unwrap()
    }

    #[cfg(unix)]
    fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    #[cfg(unix)]
    fn group_is_gone(pgid: i32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            // SAFETY: signal 0 only checks for the group.
            if unsafe { libc::kill(-pgid, 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[cfg(unix)]
    #[test]
    fn a_watchdog_joins_the_browser_process_group() {
        let mut browser = spawn_group_leader();
        let pgid = browser.id() as i32;
        let mut watchdog = GroupWatchdog::spawn(pgid).expect("watchdog starts");

        // SAFETY: getpgid only reads the group of a process we own.
        assert_eq!(unsafe { libc::getpgid(watchdog.id() as i32) }, pgid);

        watchdog.reap();
        kill_process_tree(&mut browser);
    }

    /// The kernel closes the daemon's write end when the daemon dies, however
    /// it dies. Closing it here is the same event the watchdog sees.
    #[cfg(unix)]
    #[test]
    fn a_closed_pipe_kills_the_whole_browser_group() {
        let mut browser = spawn_group_leader();
        let pgid = browser.id() as i32;
        let mut watchdog = GroupWatchdog::spawn(pgid).expect("watchdog starts");
        // A child started after the watchdog must not inherit the write end,
        // or the pipe would stay open after the daemon died.
        let mut later_child = Command::new("/bin/sh")
            .args(["-c", "sleep 60"])
            .stdin(Stdio::null())
            .spawn()
            .unwrap();

        drop(watchdog.child.stdin.take());

        let status = wait_with_timeout(&mut browser, Duration::from_secs(5))
            .expect("the browser is killed once the pipe closes");
        assert!(!status.success());
        assert!(wait_with_timeout(&mut watchdog.child, Duration::from_secs(5)).is_some());
        assert!(
            group_is_gone(pgid, Duration::from_secs(5)),
            "every member of the browser group is killed"
        );
        assert!(
            later_child.try_wait().unwrap().is_none(),
            "only the browser group is killed"
        );
        let _ = later_child.kill();
        let _ = later_child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn reaping_a_watchdog_leaves_the_browser_running() {
        let mut browser = spawn_group_leader();
        let pgid = browser.id() as i32;
        let mut watchdog = GroupWatchdog::spawn(pgid).expect("watchdog starts");

        watchdog.reap();
        drop(watchdog);

        assert!(wait_with_timeout(&mut browser, Duration::from_millis(300)).is_none());
        kill_process_tree(&mut browser);
    }

    #[cfg(unix)]
    #[test]
    fn a_reaped_watchdog_does_not_keep_a_killed_group_alive() {
        let mut browser = spawn_group_leader();
        let pgid = browser.id() as i32;
        let mut watchdog = GroupWatchdog::spawn(pgid).expect("watchdog starts");

        kill_process_tree(&mut browser);
        watchdog.reap();

        assert!(group_is_gone(pgid, Duration::from_secs(5)));
    }

    #[cfg(unix)]
    const OWNER_DIR: &str = "AGENT_BROWSER_TEST_ORPHAN_GUARD_DIR";

    /// Stands in for the daemon: starts a guarded browser tree, records its
    /// group, and waits to be killed.
    #[cfg(unix)]
    #[test]
    #[ignore = "internal subprocess helper"]
    // The helper is killed before it could wait: the tree it leaves is the
    // point, and the guard and init reap it.
    #[allow(clippy::zombie_processes)]
    fn orphan_guard_owner_helper() {
        let dir = std::path::PathBuf::from(std::env::var_os(OWNER_DIR).expect("helper env"));
        let browser = spawn_group_leader();
        let _guard = OrphanGuard::attach(&browser).expect("guard starts");
        std::fs::write(dir.join("pgid"), browser.id().to_string()).unwrap();
        // Bounded, so a broken parent test cannot leave this behind for long.
        std::thread::sleep(Duration::from_secs(30));
    }

    /// The case the guard exists for: the owner gets SIGKILL, so none of its
    /// own cleanup runs, and the browser tree must still die.
    #[cfg(unix)]
    #[test]
    fn a_guarded_tree_dies_when_its_owner_is_killed_with_sigkill() {
        let dir = tempfile::tempdir().unwrap();
        let mut owner = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "native::browser_process::tests::orphan_guard_owner_helper",
                "--ignored",
                "--nocapture",
            ])
            .env(OWNER_DIR, dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pgid_file = dir.path().join("pgid");
        let deadline = Instant::now() + Duration::from_secs(15);
        let pgid: i32 = loop {
            if let Some(pgid) = std::fs::read_to_string(&pgid_file)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                break pgid;
            }
            assert!(
                Instant::now() < deadline,
                "the owner never started its tree"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        // SAFETY: signal 0 only checks for the group.
        assert_eq!(unsafe { libc::kill(-pgid, 0) }, 0, "the tree is running");

        owner.kill().unwrap();
        owner.wait().unwrap();

        let gone = group_is_gone(pgid, Duration::from_secs(5));
        if !gone {
            // SAFETY: the group belongs to this test's helper tree.
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
        assert!(
            gone,
            "the browser tree outlived an owner killed with SIGKILL"
        );
    }

    #[cfg(unix)]
    #[test]
    fn releasing_a_guard_after_the_tree_is_killed_leaves_nothing_behind() {
        let mut browser = spawn_group_leader();
        let pgid = browser.id() as i32;
        let mut guard = OrphanGuard::attach(&browser).expect("guard starts");

        kill_process_tree(&mut browser);
        guard.release();

        assert!(group_is_gone(pgid, Duration::from_secs(5)));
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_shell_is_an_error_not_a_panic() {
        let mut browser = spawn_group_leader();
        let pgid = browser.id() as i32;

        assert!(
            GroupWatchdog::spawn_with(Path::new("/nonexistent/agent-browser-sh"), pgid).is_err()
        );
        kill_process_tree(&mut browser);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn captured_output_keeps_only_the_last_bytes() {
        let oversized = "x".repeat(OUTPUT_BYTES * 2);
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                &format!("printf '{}'; printf 'tail-marker'", oversized),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = ChildOutput::capture(&mut child);
        let _ = child.wait();
        output.wait_for_eof().await;

        let text = output.text();

        assert!(text.len() <= OUTPUT_BYTES + 1, "{}", text.len());
        assert!(text.contains("tail-marker"));
    }
}
