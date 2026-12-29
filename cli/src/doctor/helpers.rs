//! Stateless helpers shared across doctor submodules.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use serde_json::Value;

/// An env var only counts as set when it holds a non-blank value, so an
/// exported but empty variable is not treated as configuration. Shared by the
/// provider report and the network probe so both agree on what is configured.
pub(super) fn env_var_present(key: &str) -> bool {
    std::env::var(key)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

pub(super) fn is_writable_dir(path: &Path) -> bool {
    // `readonly()` only reports whether any write bit is set, so it accepts a
    // regular file and a directory this process cannot write to. The daemon
    // needs to create entries here, so anything that is not a directory
    // fails, and the remaining answer must describe the current process.
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_dir() {
        return false;
    }

    #[cfg(unix)]
    {
        dir_access(path)
    }

    #[cfg(windows)]
    {
        dir_allows_add_file(path)
    }

    #[cfg(not(any(unix, windows)))]
    {
        !metadata.permissions().readonly()
    }
}

/// Ask the kernel whether this process may write and search `path`.
#[cfg(unix)]
fn dir_access(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };

    // `access(2)` answers for the real UID and GID, but creating a file uses
    // the effective IDs, so a set-uid or set-gid process would get the wrong
    // answer. `faccessat` with `AT_EACCESS` answers for the effective IDs.
    // The newlib targets in libc expose neither `faccessat` nor `AT_EACCESS`,
    // and they cannot run multi-user credentials anyway, so they keep the
    // real-ID call.
    #[cfg(any(
        target_os = "none",
        target_os = "horizon",
        target_os = "espidf",
        target_os = "rtems",
        target_os = "vita"
    ))]
    return unsafe { libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) == 0 };

    #[cfg(not(any(
        target_os = "none",
        target_os = "horizon",
        target_os = "espidf",
        target_os = "rtems",
        target_os = "vita"
    )))]
    unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        ) == 0
    }
}

/// Ask Windows whether this process may create files in the directory `path`.
///
/// Opening the existing directory with only `FILE_ADD_FILE` runs the same
/// access check that creating a file in it does, without creating, changing,
/// or deleting anything. Delete rights are not requested because the daemon
/// writes its files with plain creates that do not need them.
#[cfg(windows)]
fn dir_allows_add_file(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ADD_FILE, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };

    // FILE_FLAG_BACKUP_SEMANTICS is required to open a directory handle.
    fs::OpenOptions::new()
        .access_mode(FILE_ADD_FILE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .is_ok()
}

pub(super) fn human_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[0])
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

#[cfg(unix)]
pub(super) fn disk_free_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    // Walk up to the first existing ancestor (for fresh installs where the
    // state dir hasn't been created yet).
    let mut probe: PathBuf = path.to_path_buf();
    while !probe.exists() {
        probe = probe.parent()?.to_path_buf();
    }
    let c_path = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    Some(stat.f_bavail as u64 * stat.f_frsize)
}

#[cfg(windows)]
pub(super) fn disk_free_bytes(_path: &Path) -> Option<u64> {
    None
}

#[cfg(not(any(unix, windows)))]
pub(super) fn disk_free_bytes(_path: &Path) -> Option<u64> {
    None
}

pub(super) fn which_exists(name: &str) -> bool {
    which_path(name).is_some()
}

/// Resolve `name` on PATH via `which` / `where`, returning the first match.
pub(super) fn which_path(name: &str) -> Option<std::path::PathBuf> {
    let probe = if cfg!(target_os = "windows") {
        "where"
    } else {
        "which"
    };
    let output = std::process::Command::new(probe)
        .arg(name)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(std::path::PathBuf::from)
}

pub(super) fn parse_json_file(path: &Path) -> Result<(), String> {
    let content = fs::read_to_string(path).map_err(|e| format!("read failed: {}", e))?;
    serde_json::from_str::<Value>(&content).map_err(|e| format!("invalid JSON: {}", e))?;
    Ok(())
}

/// Generate a unique `doctor-<pid>-<micros>-<sequence>` id for JSON command envelopes.
pub(super) fn new_id() -> String {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);

    format!(
        "doctor-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_micros())
            .unwrap_or(0),
        sequence
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_human_size_units() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1024 * 1024), "1.0 MB");
        assert_eq!(human_size(1024 * 1024 * 1024), "1.0 GB");
        assert_eq!(human_size(1_500_000), "1.4 MB");
    }

    #[test]
    fn test_disk_free_walks_up_to_existing_ancestor() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("a/b/c/d");
        let bytes = disk_free_bytes(&nested);
        if cfg!(unix) {
            assert!(bytes.is_some());
            assert!(bytes.unwrap() > 0);
        }
    }

    #[test]
    fn test_is_writable_dir_matches_metadata() {
        let dir = TempDir::new().unwrap();
        assert!(is_writable_dir(dir.path()));

        let missing = dir.path().join("does-not-exist");
        assert!(!is_writable_dir(&missing));
    }

    #[test]
    fn test_is_writable_dir_rejects_regular_file() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("not-a-dir");
        fs::write(&file, b"").unwrap();
        assert!(!is_writable_dir(&file));
    }

    #[cfg(unix)]
    #[test]
    fn test_is_writable_dir_matches_creating_an_entry() {
        use std::os::unix::fs::PermissionsExt;

        // The answer must be true exactly when this process can create an entry
        // in the directory, so compare against the attempt itself. A process
        // with CAP_DAC_OVERRIDE can create entries in a directory whose mode
        // denies it, which is why the mode alone is not the expected value.
        let check = |label: &str, mode: u32| {
            let dir = TempDir::new().unwrap();
            let target = dir.path().join(label);
            fs::create_dir(&target).unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();

            let probe = target.join("create-probe");
            let created = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe)
                .is_ok();
            if created {
                let _ = fs::remove_file(&probe);
            }

            assert_eq!(
                is_writable_dir(&target),
                created,
                "mode {mode:o} (create succeeded: {created})"
            );
            fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        };

        check("no-write-bit", 0o555);
        check("write-for-other-classes-only", 0o577);
    }

    /// Effective UID the split-credential child switches to. It owns nothing
    /// in the fixture, so only the real UID 0 could make the directory
    /// writable.
    #[cfg(target_os = "linux")]
    const SPLIT_CREDENTIAL_EUID: libc::uid_t = 65534;

    #[cfg(target_os = "linux")]
    const SPLIT_CREDENTIAL_DIR_ENV: &str = "AGENT_BROWSER_TEST_SPLIT_CREDENTIAL_DIR";

    #[cfg(target_os = "linux")]
    #[test]
    fn test_is_writable_dir_uses_effective_ids() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        // Real UID 0 with a non-root effective UID can only be set up by root.
        // The test process keeps its credentials; a child process switches.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipping: setting up split credentials requires root");
            return;
        }

        let dir = TempDir::new().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let target = dir.path().join("root-owned");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();

        let module = module_path!();
        let module = module.split_once("::").map_or(module, |(_, rest)| rest);
        let child_test = format!("{module}::split_credential_child");
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                child_test.as_str(),
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(SPLIT_CREDENTIAL_DIR_ENV, &target)
            .output()
            .unwrap();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "split-credential child failed ({}):\n{stdout}\n{stderr}",
            output.status
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run in a child process by test_is_writable_dir_uses_effective_ids"]
    fn split_credential_child() {
        let Some(target) = std::env::var_os(SPLIT_CREDENTIAL_DIR_ENV) else {
            return;
        };
        let target = std::path::PathBuf::from(target);

        // Keep real UID 0 and switch only the effective UID, as a set-uid
        // binary started by root runs. Leaving UID 0 as the effective UID also
        // clears the effective capabilities, so file creation is judged by
        // the effective UID alone, while a real-ID check still sees root.
        let keep = libc::uid_t::MAX;
        assert_eq!(
            unsafe { libc::setresuid(keep, SPLIT_CREDENTIAL_EUID, keep) },
            0,
            "setresuid: {}",
            std::io::Error::last_os_error()
        );
        assert_eq!(unsafe { libc::getuid() }, 0);
        assert_eq!(unsafe { libc::geteuid() }, SPLIT_CREDENTIAL_EUID);

        let created = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target.join("create-probe"))
            .is_ok();
        assert!(!created, "fixture must deny creation to the effective UID");
        assert!(!is_writable_dir(&target));
    }

    #[cfg(windows)]
    fn current_user_sid() -> String {
        let output = std::process::Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        assert!(output.status.success(), "whoami failed");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let sid = stdout.trim().rsplit(',').next().unwrap().trim_matches('"');
        assert!(
            sid.starts_with("S-1-"),
            "unexpected whoami output: {stdout}"
        );
        sid.to_string()
    }

    #[cfg(windows)]
    fn icacls(path: &Path, args: &[String]) {
        let status = std::process::Command::new("icacls")
            .arg(path)
            .args(args)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "icacls {args:?} failed: {status}");
    }

    #[cfg(windows)]
    #[test]
    fn test_is_writable_dir_follows_directory_acl() {
        let sid = current_user_sid();

        // Compare against the daemon's own write pattern, a plain `fs::write`
        // of a new file, under each ACL.
        let check = |label: &str, deny: &[&str], expected: bool| {
            let dir = TempDir::new().unwrap();
            let target = dir.path().join(label);
            fs::create_dir(&target).unwrap();

            let mut args = vec!["/deny".to_string()];
            args.extend(deny.iter().map(|rights| format!("*{sid}:{rights}")));
            icacls(&target, &args);

            let wrote = fs::write(target.join("daemon.port"), b"1").is_ok();
            let answer = is_writable_dir(&target);

            let reset = ["/reset", "/T", "/C", "/Q"].map(String::from);
            icacls(&target, &reset);

            assert_eq!(wrote, expected, "{label}: fs::write result");
            assert_eq!(answer, expected, "{label}: is_writable_dir result");
        };

        // Creating files is allowed, deleting anything in the directory is not.
        check("create-without-delete", &["(DC)", "(OI)(IO)(DE)"], true);
        // Creating files is denied.
        check("no-create", &["(WD)"], false);
    }

    #[test]
    fn test_which_exists_matches_common_binaries() {
        // `sh` exists on every unix; `cmd` exists on windows.
        let probe = if cfg!(target_os = "windows") {
            "cmd"
        } else {
            "sh"
        };
        assert!(which_exists(probe));
        assert!(!which_exists(
            "agent-browser-this-does-not-exist-please-dont-install-it"
        ));
    }

    #[test]
    fn test_which_path_returns_an_existing_binary() {
        let probe = if cfg!(target_os = "windows") {
            "cmd"
        } else {
            "sh"
        };
        let path = which_path(probe).expect("probe binary should resolve");
        assert!(path.is_absolute(), "got {}", path.display());
        assert!(path.exists(), "got {}", path.display());
        assert!(which_path("agent-browser-this-does-not-exist-please-dont-install-it").is_none());
    }

    #[test]
    fn test_parse_json_file_valid_and_invalid() {
        let dir = TempDir::new().unwrap();
        let valid = dir.path().join("ok.json");
        fs::write(&valid, r#"{"k": 1}"#).unwrap();
        assert!(parse_json_file(&valid).is_ok());

        let invalid = dir.path().join("bad.json");
        fs::write(&invalid, "{not json}").unwrap();
        let err = parse_json_file(&invalid).unwrap_err();
        assert!(err.contains("invalid JSON"));

        let missing = dir.path().join("nope.json");
        let err = parse_json_file(&missing).unwrap_err();
        assert!(err.contains("read failed"));
    }

    #[test]
    fn test_parse_json_file_accepts_arrays() {
        // The config parser rejects arrays at the Config type level, but
        // doctor only checks syntactic JSON validity so it should accept
        // both arrays and objects.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("arr.json");
        fs::write(&path, r#"[1, 2, 3]"#).unwrap();
        assert!(parse_json_file(&path).is_ok());
    }

    #[test]
    fn test_new_id_is_unique_per_call() {
        let a = new_id();
        let b = new_id();
        assert_ne!(a, b);
        assert!(a.starts_with("doctor-"));
    }
}
