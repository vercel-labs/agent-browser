//! Exclusive ownership of a persistent `--profile` directory.

use std::fs::{DirBuilder, File, TryLockError};
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::connection::{is_pid_alive, open_lock_file};

const LOCK_FILE: &str = ".agent-browser.lock";
const POLL: Duration = Duration::from_millis(5);

/// How long a refused session waits for the winner to write its record.
const RECORD_GRACE: Duration = Duration::from_millis(50);

/// How long the Chrome of a killed daemon has to flush the profile and exit.
const ORPHAN_EXIT_TIMEOUT: Duration = Duration::from_secs(5);

/// The session that owns the lock, as written into the lock file.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Holder {
    session: String,
    daemon_pid: u32,
    chrome_pid: Option<u32>,
}

/// Who controls a profile when a session asks for it.
#[derive(Debug)]
enum ProfileState {
    /// Nobody does. The lock is now held by this process.
    Free(ProfileLock),
    /// A live daemon holds the lock.
    HeldBySession(Option<Holder>),
    /// The daemon that held the lock died and its Chrome is still exiting.
    Orphaned(u32),
    /// A Chrome that agent-browser did not launch is running on it.
    HeldByChrome(u32),
}

/// The lock on one profile. The operating system releases it when this value is
/// dropped or the process dies, so it can never be left stale.
#[derive(Debug)]
pub struct ProfileLock {
    file: File,
    holder: Holder,
}

impl ProfileLock {
    /// Takes the profile for `session`, or fails with `profile_busy` once
    /// `wait_until` has passed.
    pub(crate) async fn acquire(
        profile: &Path,
        session: &str,
        wait_until: Option<Instant>,
    ) -> Result<Self, String> {
        let dir = prepare_dir(profile)?;
        let orphan_deadline = Instant::now() + ORPHAN_EXIT_TIMEOUT;
        loop {
            match inspect(&dir, session).await? {
                ProfileState::Free(mut lock) => {
                    lock.write_record()?;
                    return Ok(lock);
                }
                ProfileState::Orphaned(_) if Instant::now() < orphan_deadline => {
                    tokio::time::sleep(POLL).await;
                }
                _ if may_wait(wait_until) => tokio::time::sleep(POLL).await,
                state => return Err(busy_error(&dir, &state)),
            }
        }
    }

    /// Fails with `profile_busy` when someone other than this daemon still
    /// controls the profile at `wait_until`, so a relaunch is refused before it
    /// closes its browser.
    pub(crate) async fn ensure_available(
        profile: &Path,
        session: &str,
        wait_until: Option<Instant>,
    ) -> Result<(), String> {
        let dir = prepare_dir(profile)?;
        loop {
            match inspect(&dir, session).await? {
                ProfileState::Free(_) | ProfileState::Orphaned(_) => return Ok(()),
                ProfileState::HeldBySession(Some(holder))
                    if holder.session == session && holder.daemon_pid == std::process::id() =>
                {
                    return Ok(())
                }
                _ if may_wait(wait_until) => tokio::time::sleep(POLL).await,
                state => return Err(busy_error(&dir, &state)),
            }
        }
    }

    /// Records the launched Chrome, so a later session can tell it from one
    /// agent-browser did not launch if this daemon is killed.
    pub(crate) fn record_chrome(&mut self, pid: u32) -> Result<(), String> {
        self.holder.chrome_pid = Some(pid);
        self.write_record()
    }

    fn write_record(&mut self) -> Result<(), String> {
        let record = serde_json::to_vec(&self.holder).map_err(|e| e.to_string())?;
        self.file
            .set_len(0)
            .and_then(|()| self.file.rewind())
            .and_then(|()| self.file.write_all(&record))
            .map_err(|e| format!("Failed to write the profile lock: {e}"))
    }
}

fn may_wait(until: Option<Instant>) -> bool {
    until.is_some_and(|until| Instant::now() < until)
}

/// Creates the profile directory the way Chrome does (owner-only) and resolves
/// it, so every path to one profile reaches the same lock file.
fn prepare_dir(profile: &Path) -> Result<PathBuf, String> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(profile)
        .and_then(|()| profile.canonicalize())
        .map_err(|e| format!("Failed to open profile {}: {e}", profile.display()))
}

/// Decides who controls the profile. This is the only place that does.
async fn inspect(dir: &Path, session: &str) -> Result<ProfileState, String> {
    let path = dir.join(LOCK_FILE);
    let file = open_lock_file(&path)?;
    match try_lock(&file) {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Ok(ProfileState::HeldBySession(live_holder(&path).await))
        }
        Err(TryLockError::Error(e)) => {
            return Err(format!("Failed to lock profile {}: {e}", dir.display()))
        }
    }
    Ok(match running_chrome(dir) {
        None => ProfileState::Free(ProfileLock {
            file,
            holder: Holder {
                session: session.to_string(),
                daemon_pid: std::process::id(),
                chrome_pid: None,
            },
        }),
        Some(pid) if read_holder(&path).is_some_and(|h| h.chrome_pid == Some(pid)) => {
            ProfileState::Orphaned(pid)
        }
        Some(pid) => ProfileState::HeldByChrome(pid),
    })
}

fn read_holder(path: &Path) -> Option<Holder> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Reads the record of the daemon that holds the lock. The winner of a race
/// writes it just after locking, so a missing or dead one is read again.
async fn live_holder(path: &Path) -> Option<Holder> {
    let deadline = Instant::now() + RECORD_GRACE;
    loop {
        let holder = read_holder(path);
        if holder.as_ref().is_some_and(|h| is_pid_alive(h.daemon_pid)) || Instant::now() >= deadline
        {
            return holder;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// The pid of a Chrome running on the profile. Chrome leaves `SingletonLock`
/// behind when it is killed and pids are reused, so its socket must be live too.
/// A datagram connect to that stream socket fails with `EPROTOTYPE` only while a
/// process has it open, and never waits for or fills the queue Chrome accepts from.
#[cfg(unix)]
fn running_chrome(dir: &Path) -> Option<u32> {
    let owner = std::fs::read_link(dir.join("SingletonLock")).ok()?;
    let socket = std::fs::read_link(dir.join("SingletonSocket")).ok()?;
    let probe = std::os::unix::net::UnixDatagram::unbound().ok()?;
    let error = probe.connect(dir.join(socket)).err()?;
    if error.raw_os_error() != Some(libc::EPROTOTYPE) {
        return None;
    }
    owner.to_str()?.rsplit_once('-')?.1.parse().ok()
}

/// Chrome has no `SingletonLock` on Windows.
#[cfg(windows)]
fn running_chrome(_dir: &Path) -> Option<u32> {
    None
}

#[cfg(unix)]
fn try_lock(file: &File) -> Result<(), TryLockError> {
    file.try_lock()
}

/// Locks one byte far past the record. Windows locks are mandatory, so locking
/// the whole file would stop a refused session from reading who holds it.
#[cfg(windows)]
fn try_lock(file: &File) -> Result<(), TryLockError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // SAFETY: the handle and the zeroed OVERLAPPED outlive the synchronous call.
    let locked = unsafe {
        let mut range: OVERLAPPED = std::mem::zeroed();
        range.Anonymous.Anonymous.OffsetHigh = i32::MAX as u32;
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut range,
        )
    };
    if locked != 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        Err(TryLockError::WouldBlock)
    } else {
        Err(TryLockError::Error(error))
    }
}

fn busy_error(dir: &Path, state: &ProfileState) -> String {
    let (owner, release) = match state {
        ProfileState::HeldBySession(Some(holder)) => (
            format!(
                "session '{}' (daemon pid {})",
                holder.session, holder.daemon_pid
            ),
            format!("Run `agent-browser --session {} close`", holder.session),
        ),
        ProfileState::Free(_) | ProfileState::HeldBySession(None) => (
            "another agent-browser session".to_string(),
            "Close that session".to_string(),
        ),
        ProfileState::Orphaned(pid) | ProfileState::HeldByChrome(pid) => (
            format!("a running Chrome (pid {pid})"),
            "Quit that Chrome".to_string(),
        ),
    };
    format!(
        "profile_busy: Profile {} is in use by {owner}. {release}, wait for it with --profile-wait <ms>, or use a different --profile.",
        dir.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_session_owns_a_profile_until_it_lets_go() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("profile");
        let owner = ProfileLock::acquire(&profile, "owner", None).await.unwrap();

        let error = ProfileLock::acquire(&profile, "other", None)
            .await
            .unwrap_err();
        assert!(error.starts_with("profile_busy: "), "{error}");
        assert!(error.contains("session 'owner'"), "{error}");
        #[cfg(unix)]
        {
            let link = root.path().join("link");
            std::os::unix::fs::symlink(&profile, &link).unwrap();
            assert!(ProfileLock::acquire(&link, "other", None).await.is_err());
        }
        assert!(ProfileLock::ensure_available(&profile, "other", None)
            .await
            .is_err());
        ProfileLock::ensure_available(&profile, "owner", None)
            .await
            .unwrap();

        let until = Instant::now() + Duration::from_secs(10);
        let (waited, ()) = tokio::join!(
            ProfileLock::acquire(&profile, "other", Some(until)),
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                drop(owner);
            }
        );
        waited.unwrap();
        assert!(Instant::now() < until);
    }

    /// Only the Chrome a dead daemon recorded is waited for. One agent-browser
    /// did not launch is refused, and a leftover `SingletonLock` is ignored.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_running_chrome_is_told_apart_from_a_killed_daemons() {
        use std::os::unix::{fs::symlink, net::UnixListener};

        let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let profile = root.path();
        let socket = profile.join("socket");
        let chrome = UnixListener::bind(&socket).unwrap();
        symlink("host-77", profile.join("SingletonLock")).unwrap();
        symlink(&socket, profile.join("SingletonSocket")).unwrap();

        let error = ProfileLock::acquire(profile, "a", None).await.unwrap_err();
        assert!(error.starts_with("profile_busy: "), "{error}");
        assert!(error.contains("Chrome (pid 77)"), "{error}");
        chrome.set_nonblocking(true).unwrap();
        assert!(chrome.accept().is_err(), "the check queued a connection");

        std::fs::write(
            profile.join(LOCK_FILE),
            r#"{"session":"dead","daemon_pid":1,"chrome_pid":77}"#,
        )
        .unwrap();
        let exit = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(chrome);
        });
        ProfileLock::acquire(profile, "a", None).await.unwrap();
        exit.await.unwrap();
    }
}
