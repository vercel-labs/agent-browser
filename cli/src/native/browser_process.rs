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
        if pid == child_pid
            || linux_process_stat(pid)
                .is_ok_and(|stat| stat.ppid == child_pid || stat.pgrp == child_pid)
        {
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
struct LinuxProcessStat {
    ppid: u32,
    pgrp: u32,
    zombie: bool,
}

#[cfg(target_os = "linux")]
fn linux_process_stat(pid: u32) -> std::io::Result<LinuxProcessStat> {
    use std::io::ErrorKind::InvalidData;

    // The command may contain ')' and non-UTF-8 bytes. Only its suffix is ASCII.
    let stat = std::fs::read(format!("/proc/{pid}/stat"))?;
    let end = stat.iter().rposition(|&b| b == b')').ok_or(InvalidData)?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .map_err(|_| InvalidData)?
        .split_ascii_whitespace();
    let state = fields.next().ok_or(InvalidData)?;
    let mut next_pid = || fields.next()?.parse().ok();
    let ppid = next_pid().ok_or(InvalidData)?;
    let pgrp = next_pid().ok_or(InvalidData)?;
    // A zombie thread-group leader can still have live threads (field 20).
    let zombie = state == "Z" && fields.nth(14) == Some("1");
    Ok(LinuxProcessStat { ppid, pgrp, zombie })
}

/// Signal zero still finds dead helpers a container's PID 1 hasn't reaped.
/// Require a positive match and account for every member before confirming exit.
#[cfg(target_os = "linux")]
pub(crate) fn linux_group_has_only_zombies(pgid: i32) -> std::io::Result<bool> {
    let mut found = false;
    for entry in std::fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        // SAFETY: getpgid only queries membership. Read status only for our group.
        let group = unsafe { libc::getpgid(pid) };
        if group == -1 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                return Err(err);
            }
        }
        if group != pgid {
            continue;
        }
        let stat = linux_process_stat(pid as u32)?;
        if stat.pgrp != pgid as u32 || !stat.zombie {
            return Ok(false);
        }
        found = true;
    }
    Ok(found)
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
