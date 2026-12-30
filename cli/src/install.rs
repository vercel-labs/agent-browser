use crate::color;
use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{exit, Command, ExitStatus, Stdio};
use std::sync::OnceLock;

const LAST_KNOWN_GOOD_URL: &str =
    "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";

/// Grant read/execute for ALL RESTRICTED APPLICATION PACKAGES (S-1-15-2-2) on
/// the given directory tree. Chrome's LPAC network service reads the
/// executable through that group; without the right the network service
/// crashes at every launch on Windows (#3126). icacls is idempotent for
/// identical grants.
fn grant_folder_lpac_read_execute(dir: &Path) {
    if !cfg!(windows) {
        return;
    }
    let status = Command::new("icacls")
        .arg(dir)
        .args(["/grant", "*S-1-15-2-2:(OI)(CI)(RX)", "/T", "/C", "/Q"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status {
        Ok(status) if status.success() => {}
        Ok(status) => eprintln!(
            "{} Could not grant LPAC filesystem rights on {}: exit code {}",
            color::warning_indicator(),
            dir.display(),
            status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        ),
        Err(e) => eprintln!(
            "{} Could not run icacls to grant LPAC filesystem rights on {}: {}",
            color::warning_indicator(),
            dir.display(),
            e
        ),
    }
}

/// Ensure the browsers directory grants the LPAC group read/execute, at most
/// once per process.
pub fn grant_lpac_folder_access(dir: &Path) {
    static GRANTED: OnceLock<()> = OnceLock::new();
    if GRANTED.set(()).is_ok() {
        grant_folder_lpac_read_execute(dir);
    }
}

pub fn get_browsers_dir() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".agent-browser")
        .join("browsers")
}

pub fn find_installed_chrome() -> Option<PathBuf> {
    let browsers_dir = get_browsers_dir();
    // Existing installs predate the LPAC fix; make sure the folder grants the
    // rights Chrome's network service needs before it is launched.
    grant_lpac_folder_access(&browsers_dir);
    let debug = std::env::var("AGENT_BROWSER_DEBUG").is_ok();

    if debug {
        let _ = writeln!(
            io::stderr(),
            "[chrome-search] home_dir={:?} browsers_dir={}",
            std::env::home_dir(),
            browsers_dir.display()
        );
    }

    if !browsers_dir.exists() {
        if debug {
            let _ = writeln!(io::stderr(), "[chrome-search] browsers_dir does not exist");
        }
        return None;
    }

    let entries = match fs::read_dir(&browsers_dir) {
        Ok(entries) => entries,
        Err(e) => {
            let _ = writeln!(
                io::stderr(),
                "Warning: cannot read Chrome cache directory {}: {}",
                browsers_dir.display(),
                e
            );
            return None;
        }
    };

    let mut versions: Vec<_> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let matches = e
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("chrome-"));
            if debug {
                let _ = writeln!(
                    io::stderr(),
                    "[chrome-search] entry {:?} matches={}",
                    e.file_name(),
                    matches
                );
            }
            matches
        })
        .collect();

    versions.sort_by(|a, b| compare_chrome_dir_names(&a.file_name(), &b.file_name()));

    for entry in versions {
        let dir = entry.path();
        if let Some(bin) = chrome_binary_in_dir(&dir) {
            let exists = bin.exists();
            if debug {
                let _ = writeln!(
                    io::stderr(),
                    "[chrome-search] candidate {} exists={}",
                    bin.display(),
                    exists
                );
            }
            if exists {
                return Some(bin);
            }
        } else if debug {
            let _ = writeln!(
                io::stderr(),
                "[chrome-search] no binary found in {}",
                dir.display()
            );
        }
    }

    if debug {
        let _ = writeln!(io::stderr(), "[chrome-search] no installed Chrome found");
    }
    None
}

/// Splits a `chrome-<version>` cache directory name into its numeric version
/// segments, or `None` when the name is not a dotted Chrome version.
fn chrome_version_segments(name: &OsStr) -> Option<Vec<u64>> {
    name.to_str()?
        .strip_prefix("chrome-")?
        .split('.')
        .map(|segment| segment.parse::<u64>().ok())
        .collect()
}

/// Orders installed Chrome cache directories newest build first, so the first
/// entry that holds a Chrome binary is the build to launch.
///
/// The version segments compare as numbers, one segment at a time, so
/// `chrome-158.0.8127.107` ranks above `chrome-158.0.8127.91` and
/// `chrome-100.0.4896.60` above `chrome-99.0.4844.51`. Comparing the directory
/// names as text gets both backwards, because `9` sorts above `1`. A name that
/// is not a dotted version sorts after every version, in reverse text order as
/// before.
fn compare_chrome_dir_names(a: &OsStr, b: &OsStr) -> Ordering {
    match (chrome_version_segments(a), chrome_version_segments(b)) {
        (Some(a_segments), Some(b_segments)) => b_segments.cmp(&a_segments).then_with(|| b.cmp(a)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => b.cmp(a),
    }
}

fn chrome_binary_in_dir(dir: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let app =
            dir.join("Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing");
        if app.exists() {
            return Some(app);
        }
        let inner = dir.join("chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing");
        if inner.exists() {
            return Some(inner);
        }
        let inner_x64 = dir.join(
            "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        );
        if inner_x64.exists() {
            return Some(inner_x64);
        }
        None
    }

    #[cfg(target_os = "linux")]
    {
        linux_chrome_binary_in_dir(dir)
    }

    #[cfg(target_os = "windows")]
    {
        let bin = dir.join("chrome.exe");
        if bin.exists() {
            return Some(bin);
        }
        let inner = dir.join("chrome-win64/chrome.exe");
        if inner.exists() {
            return Some(inner);
        }
        None
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn linux_chrome_binary_in_dir(dir: &Path) -> Option<PathBuf> {
    for rel in [
        "chrome",
        "chrome-linux64/chrome",
        "chrome-linux-arm64/chrome",
    ] {
        let candidate = dir.join(rel);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

fn platform_key_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("mac-arm64"),
        ("macos", "x86_64") => Some("mac-x64"),
        ("linux", "x86_64") => Some("linux64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("windows", "x86_64") => Some("win64"),
        _ => None,
    }
}

fn check_install_platform(os: &str, arch: &str) -> Result<&'static str, String> {
    platform_key_for(os, arch).ok_or_else(|| {
        format!(
            "Chrome for Testing does not provide builds for {}/{}.",
            os, arch
        )
    })
}

fn platform_key() -> &'static str {
    platform_key_for(std::env::consts::OS, std::env::consts::ARCH)
        .expect("Unsupported platform for Chrome for Testing download")
}

#[cfg(any(target_os = "macos", test))]
fn validate_macos_version(version: &str) -> Result<(), String> {
    let parts = version.split('.').collect::<Vec<_>>();
    let parts = parts
        .iter()
        .map(|part| {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(());
            }
            part.parse::<u32>().map_err(|_| ())
        })
        .collect::<Result<Vec<_>, _>>()
        .ok()
        .filter(|parts| matches!(parts.len(), 2 | 3))
        .ok_or_else(|| {
            format!(
                "Could not parse macOS version `{}`. Expected a numeric version such as 13.0.0.",
                version
            )
        })?;

    if parts[0] < 13 {
        return Err(format!(
            "Chrome installation requires macOS 13 or newer; detected macOS {}. Update macOS or install Chrome manually from https://www.google.com/chrome/.",
            version
        ));
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn check_macos_version() -> Result<(), String> {
    let output = Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .map_err(|e| {
            format!(
                "Could not run `sw_vers -productVersion`: {}. Ensure macOS system utilities are available.",
                e
            )
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = if stderr.trim().is_empty() {
            String::new()
        } else {
            format!(": {}", stderr.trim())
        };
        return Err(format!(
            "`sw_vers -productVersion` failed with {}{}. Ensure it succeeds to detect the macOS version.",
            output.status, detail
        ));
    }

    let version = String::from_utf8_lossy(&output.stdout);
    let version = version.trim();
    if version.is_empty() {
        return Err(
            "`sw_vers -productVersion` returned no version. Ensure it prints a version such as 13.0.0."
                .to_string(),
        );
    }

    validate_macos_version(version)
}

async fn fetch_download_url() -> Result<(String, String), String> {
    #[cfg(target_os = "macos")]
    check_macos_version()?;

    let client = http_client()?;
    let resp = client
        .get(LAST_KNOWN_GOOD_URL)
        .send()
        .await
        .map_err(|e| format!("Failed to fetch version info: {}", format_reqwest_error(&e)))?;

    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse version info: {}", e))?;

    let channel = body
        .get("channels")
        .and_then(|c| c.get("Stable"))
        .ok_or("No Stable channel found in version info")?;

    let version = channel
        .get("version")
        .and_then(|v| v.as_str())
        .ok_or("No version string found")?
        .to_string();

    let platform = platform_key();

    let url = channel
        .get("downloads")
        .and_then(|d| d.get("chrome"))
        .and_then(|c| c.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|entry| {
                if entry.get("platform")?.as_str()? == platform {
                    Some(entry.get("url")?.as_str()?.to_string())
                } else {
                    None
                }
            })
        })
        .ok_or_else(|| format!("No download URL found for platform: {}", platform))?;

    Ok((version, url))
}

fn format_reqwest_error(e: &reqwest::Error) -> String {
    let mut msg = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        msg.push_str(&format!(": {}", cause));
        source = std::error::Error::source(cause);
    }
    msg
}

fn http_client() -> Result<reqwest::Client, String> {
    crate::tls::apply_to_reqwest(reqwest::Client::builder(), &crate::tls::process_options())?
        .user_agent(format!("agent-browser/{}", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(120))
        .connect_timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", format_reqwest_error(&e)))
}

async fn download_bytes(url: &str) -> Result<Vec<u8>, String> {
    let client = http_client()?;
    let max_retries = 3;
    let mut last_err = String::new();

    for attempt in 0..max_retries {
        if attempt > 0 {
            eprintln!(
                "  Retrying download (attempt {}/{})",
                attempt + 1,
                max_retries
            );
            tokio::time::sleep(std::time::Duration::from_secs(1 << attempt)).await;
        }

        let resp = match client.get(url).send().await {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("Download failed: {}", format_reqwest_error(&e));
                if e.is_connect() || e.is_timeout() {
                    continue;
                }
                return Err(last_err);
            }
        };

        let status = resp.status();
        if !status.is_success() {
            last_err = format!(
                "Download failed: server returned HTTP {} for {}",
                status, url
            );
            if status.is_server_error() {
                continue;
            }
            return Err(last_err);
        }

        let total = resp.content_length();
        let mut bytes = Vec::new();
        let mut stream = resp;
        let mut downloaded: u64 = 0;
        let mut last_pct: u64 = 0;

        let mut chunk_err = None;
        loop {
            let chunk = stream
                .chunk()
                .await
                .map_err(|e| format!("Download error: {}", format_reqwest_error(&e)));
            match chunk {
                Ok(Some(data)) => {
                    downloaded += data.len() as u64;
                    bytes.extend_from_slice(&data);

                    if let Some(total) = total {
                        let pct = (downloaded * 100) / total;
                        if pct >= last_pct + 5 {
                            last_pct = pct;
                            let mb = downloaded as f64 / 1_048_576.0;
                            let total_mb = total as f64 / 1_048_576.0;
                            eprint!("\r  {:.0}/{:.0} MB ({pct}%)", mb, total_mb);
                            let _ = io::stderr().flush();
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    chunk_err = Some(e);
                    break;
                }
            }
        }

        eprintln!();

        if let Some(e) = chunk_err {
            last_err = e;
            continue;
        }

        return Ok(bytes);
    }

    Err(last_err)
}

fn extract_zip(bytes: Vec<u8>, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| format!("Failed to create directory: {}", e))?;

    let cursor = io::Cursor::new(bytes);
    let mut archive =
        zip::ZipArchive::new(cursor).map_err(|e| format!("Failed to read zip archive: {}", e))?;

    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| format!("Failed to read zip entry: {}", e))?;

        let enclosed = match file.enclosed_name() {
            Some(name) => name.to_owned(),
            None => continue,
        };
        let raw_name = enclosed.to_string_lossy().to_string();
        // Strip the top-level "chrome-<platform>/" directory from zip entries.
        // On Windows, enclosed_name() normalizes paths to backslashes, so we
        // must split on either separator.
        let rel_path = raw_name
            .strip_prefix("chrome-")
            .and_then(|s| s.find(['/', '\\']).map(|i| &s[i + 1..]))
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or(raw_name.clone());

        if rel_path.is_empty() {
            continue;
        }

        let out_path = dest.join(&rel_path);

        // Defense-in-depth: ensure the resolved path is inside dest
        if !out_path.starts_with(dest) {
            continue;
        }

        if file.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| format!("Failed to create dir {}: {}", out_path.display(), e))?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!("Failed to create parent dir {}: {}", parent.display(), e)
                })?;
            }
            let mut out_file = fs::File::create(&out_path)
                .map_err(|e| format!("Failed to create file {}: {}", out_path.display(), e))?;
            io::copy(&mut file, &mut out_file)
                .map_err(|e| format!("Failed to write {}: {}", out_path.display(), e))?;

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Some(mode) = file.unix_mode() {
                    let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode));
                }
            }
        }
    }

    Ok(())
}

pub fn run_install(with_deps: bool) {
    if let Err(msg) = check_install_platform(std::env::consts::OS, std::env::consts::ARCH) {
        eprintln!("{} {}", color::error_indicator(), msg);
        exit(1);
    }

    // The extracted tree inherits this grant, covering Chrome's LPAC network
    // service (#3126); also repairs installs created before this fix.
    grant_lpac_folder_access(&get_browsers_dir());

    let is_linux = cfg!(target_os = "linux");

    if is_linux {
        if with_deps {
            install_linux_deps();
        } else {
            println!(
                "{} Linux detected. If browser fails to launch, run:",
                color::warning_indicator()
            );
            println!("  agent-browser install --with-deps");
            println!();
        }
    }

    println!("{}", color::cyan("Installing Chrome..."));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| {
            eprintln!(
                "{} Failed to create runtime: {}",
                color::error_indicator(),
                e
            );
            exit(1);
        });

    let (version, url) = match rt.block_on(fetch_download_url()) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{} {}", color::error_indicator(), e);
            exit(1);
        }
    };

    let dest = get_browsers_dir().join(format!("chrome-{}", version));

    if let Some(bin) = chrome_binary_in_dir(&dest) {
        if bin.exists() {
            println!(
                "{} Chrome {} is already installed",
                color::success_indicator(),
                version
            );
            return;
        }
    }

    println!("  Downloading Chrome {} for {}", version, platform_key());
    println!("  {}", url);

    let bytes = match rt.block_on(download_bytes(&url)) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{} {}", color::error_indicator(), e);
            exit(1);
        }
    };

    match extract_zip(bytes, &dest) {
        Ok(()) => {
            println!(
                "{} Chrome {} installed successfully",
                color::success_indicator(),
                version
            );
            println!("  Location: {}", dest.display());

            if is_linux && !with_deps {
                println!();
                println!(
                    "{} If you see \"shared library\" errors when running, use:",
                    color::yellow("Note:")
                );
                println!("  agent-browser install --with-deps");
            }
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&dest);
            eprintln!("{} {}", color::error_indicator(), e);
            exit(1);
        }
    }
}

fn install_status_result(status: io::Result<ExitStatus>) -> Result<(), String> {
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!(
            "dependency install command failed with exit code {}",
            s.code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        )),
        Err(e) => Err(format!("could not run install command: {}", e)),
    }
}

fn report_install_status(status: io::Result<ExitStatus>) {
    match install_status_result(status) {
        Ok(()) => {
            println!(
                "{} System dependencies installed",
                color::success_indicator()
            )
        }
        Err(e) => {
            eprintln!(
                "{} Failed to install system dependencies: {}",
                color::error_indicator(),
                e
            );
            eprintln!("  Install the missing packages manually or retry with a supported package manager.");
            exit(1);
        }
    }
}

fn apt_dependency_specs() -> Vec<(&'static str, Option<&'static str>)> {
    vec![
        ("libxcb-shm0", None),
        ("libx11-xcb1", None),
        ("libx11-6", None),
        ("libxcb1", None),
        ("libxext6", None),
        ("libxrandr2", None),
        ("libxcomposite1", None),
        ("libxcursor1", None),
        ("libxdamage1", None),
        ("libxfixes3", None),
        ("libxi6", None),
        ("libgtk-3-0", Some("libgtk-3-0t64")),
        ("libpangocairo-1.0-0", Some("libpangocairo-1.0-0t64")),
        ("libpango-1.0-0", Some("libpango-1.0-0t64")),
        ("libatk1.0-0", Some("libatk1.0-0t64")),
        ("libcairo-gobject2", Some("libcairo-gobject2t64")),
        ("libcairo2", Some("libcairo2t64")),
        ("libgdk-pixbuf-2.0-0", Some("libgdk-pixbuf-2.0-0t64")),
        ("libxrender1", None),
        ("libasound2", Some("libasound2t64")),
        ("libfreetype6", None),
        ("libfontconfig1", None),
        ("libdbus-1-3", Some("libdbus-1-3t64")),
        ("libnss3", None),
        ("libnss3-tools", None),
        ("libnspr4", None),
        ("libatk-bridge2.0-0", Some("libatk-bridge2.0-0t64")),
        ("libdrm2", None),
        ("libxkbcommon0", None),
        ("libatspi2.0-0", Some("libatspi2.0-0t64")),
        ("libcups2", Some("libcups2t64")),
        ("libxshmfence1", None),
        ("libgbm1", None),
        // Fonts: without actual font files, pages render with missing glyphs
        // (tofu). This is especially visible for CJK and emoji characters.
        ("fonts-noto-color-emoji", None),
        ("fonts-noto-cjk", None),
        ("fonts-freefont-ttf", None),
    ]
}

fn resolve_apt_deps_with<F>(mut package_exists: F) -> Vec<&'static str>
where
    F: FnMut(&str) -> bool,
{
    apt_dependency_specs()
        .into_iter()
        .map(|(base, t64_variant)| {
            if let Some(t64) = t64_variant {
                if package_exists(t64) {
                    return t64;
                }
            }
            base
        })
        .collect()
}

fn resolve_apt_deps() -> Vec<&'static str> {
    resolve_apt_deps_with(package_exists_apt)
}

fn dnf_dependencies() -> Vec<&'static str> {
    vec![
        "nss",
        "nss-tools",
        "nspr",
        "atk",
        "at-spi2-atk",
        "cups-libs",
        "libdrm",
        "libXcomposite",
        "libXdamage",
        "libXrandr",
        "mesa-libgbm",
        "pango",
        "alsa-lib",
        "libxkbcommon",
        "libxcb",
        "libX11-xcb",
        "libX11",
        "libXext",
        "libXcursor",
        "libXfixes",
        "libXi",
        "gtk3",
        "cairo-gobject",
        "google-noto-cjk-fonts",
        "google-noto-emoji-color-fonts",
        "liberation-fonts",
    ]
}

fn yum_dependencies() -> Vec<&'static str> {
    vec![
        "nss",
        "nss-tools",
        "nspr",
        "atk",
        "at-spi2-atk",
        "cups-libs",
        "libdrm",
        "libXcomposite",
        "libXdamage",
        "libXrandr",
        "mesa-libgbm",
        "pango",
        "alsa-lib",
        "libxkbcommon",
        "google-noto-cjk-fonts",
        "liberation-fonts",
    ]
}

fn install_linux_deps() {
    println!("{}", color::cyan("Installing system dependencies..."));

    let (pkg_mgr, deps) = if which_exists("apt-get") {
        // Run apt-get update before resolving t64 package variants. Fresh
        // sandbox images may have no local package index yet, which would
        // make apt-cache miss packages that are actually available.
        println!("Running: {}apt-get update", privilege_prefix());
        let update_status =
            privileged_command("apt-get").and_then(|mut command| command.arg("update").status());

        match update_status {
            Ok(s) if !s.success() => {
                eprintln!(
                    "{} apt-get update failed. Continuing with existing package lists.",
                    color::warning_indicator()
                );
            }
            Err(e) => {
                eprintln!(
                    "{} Could not run apt-get update: {}",
                    color::warning_indicator(),
                    e
                );
            }
            _ => {}
        }

        // On Ubuntu 24.04+, many libraries were renamed with a t64 suffix as
        // part of the 64-bit time_t transition. Using the old names can cause
        // apt to propose removing packages or fail on images where only the
        // t64 package exists.
        ("apt-get", resolve_apt_deps())
    } else if which_exists("dnf") {
        ("dnf", dnf_dependencies())
    } else if which_exists("yum") {
        ("yum", yum_dependencies())
    } else {
        eprintln!(
            "{} No supported package manager found (apt-get, dnf, or yum)",
            color::error_indicator()
        );
        exit(1);
    };

    if pkg_mgr == "apt-get" {
        // Simulate the install first to detect if apt would remove any
        // packages. This prevents the catastrophic scenario where installing
        // these libraries triggers removal of hundreds of system packages
        // due to dependency conflicts (e.g. on Ubuntu 24.04 with the
        // t64 transition).
        println!("Checking for conflicts...");
        let sim_output = privileged_command("apt-get")
            .and_then(|mut command| command.args(["install", "--simulate"]).args(&deps).output());

        match sim_output {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let combined = format!("{}\n{}", stdout, stderr);

                if !output.status.success() {
                    eprintln!(
                        "{} Aborting: apt could not install the required browser dependencies.",
                        color::error_indicator()
                    );
                    if !stdout.trim().is_empty() {
                        eprintln!("{}", stdout.trim());
                    }
                    if !stderr.trim().is_empty() {
                        eprintln!("{}", stderr.trim());
                    }
                    eprintln!();
                    eprintln!("  To install dependencies manually, run:");
                    eprintln!(
                        "    {}apt-get install {}",
                        privilege_prefix(),
                        deps.join(" ")
                    );
                    exit(1);
                }

                // Count packages that would be removed
                let removals: Vec<&str> = combined
                    .lines()
                    .filter(|line| line.starts_with("Remv "))
                    .collect();

                if !removals.is_empty() {
                    eprintln!(
                        "{} Aborting: apt would remove {} package(s) to install these dependencies.",
                        color::error_indicator(),
                        removals.len()
                    );
                    eprintln!(
                        "  This usually means some package names have changed on your system"
                    );
                    eprintln!("  (e.g. Ubuntu 24.04 renamed libraries with a t64 suffix).");
                    eprintln!();
                    eprintln!("  Packages that would be removed:");
                    for line in removals.iter().take(20) {
                        eprintln!("    {}", line);
                    }
                    if removals.len() > 20 {
                        eprintln!("    ... and {} more", removals.len() - 20);
                    }
                    eprintln!();
                    eprintln!("  To install dependencies manually, run:");
                    eprintln!(
                        "    {}apt-get install {}",
                        privilege_prefix(),
                        deps.join(" ")
                    );
                    eprintln!();
                    eprintln!("  Review the apt output carefully before confirming.");
                    exit(1);
                }
            }
            Err(e) => {
                eprintln!(
                    "{} Could not simulate install ({}). Proceeding with caution.",
                    color::warning_indicator(),
                    e
                );
            }
        }

        // Safe to proceed: no removals detected
        let install_cmd = format!(
            "{}apt-get install -y {}",
            privilege_prefix(),
            deps.join(" ")
        );
        println!("Running: {}", install_cmd);
        let status = privileged_command("apt-get")
            .and_then(|mut command| command.args(["install", "-y"]).args(&deps).status());

        report_install_status(status);
    } else {
        // dnf / yum path — these package managers do not remove packages
        // during install, so the simulate-first guard is not needed.
        let install_cmd = format!(
            "{}{} install -y {}",
            privilege_prefix(),
            pkg_mgr,
            deps.join(" ")
        );
        println!("Running: {}", install_cmd);
        let status = privileged_command(pkg_mgr)
            .and_then(|mut command| command.args(["install", "-y"]).args(&deps).status());

        report_install_status(status);
    }
}

fn privilege_prefix() -> &'static str {
    if is_root() {
        ""
    } else {
        "sudo "
    }
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn privileged_command(pkg_mgr: &str) -> io::Result<Command> {
    let running_as_root = is_root();
    privileged_command_with(
        running_as_root,
        running_as_root || which_exists("sudo"),
        pkg_mgr,
    )
}

fn privileged_command_with(is_root: bool, has_sudo: bool, pkg_mgr: &str) -> io::Result<Command> {
    if is_root {
        return Ok(Command::new(pkg_mgr));
    }
    if has_sudo {
        let mut command = Command::new("sudo");
        command.arg(pkg_mgr);
        return Ok(command);
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "installing system dependencies requires root privileges or sudo",
    ))
}

fn which_exists(cmd: &str) -> bool {
    #[cfg(unix)]
    {
        Command::new("which")
            .arg(cmd)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        Command::new("where")
            .arg(cmd)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

fn package_exists_apt(pkg: &str) -> bool {
    Command::new("apt-cache")
        .arg("show")
        .arg(pkg)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// The browsers directory must grant read/execute for ALL RESTRICTED
    /// APPLICATION PACKAGES (S-1-15-2-2), which Chrome's LPAC network service
    /// uses to read the executable (#3126).
    #[test]
    #[cfg(windows)]
    fn grant_folder_lpac_read_execute_adds_restricted_package_ace() {
        use std::ffi::c_void;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr::null_mut;
        use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
        use windows_sys::Win32::Security::{
            AclSizeInformation, GetAclInformation, GetSecurityDescriptorDacl, ACL,
            ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, SECURITY_DESCRIPTOR, SID,
        };
        use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;

        let dir = tempfile::tempdir().unwrap();
        grant_folder_lpac_read_execute(dir.path());

        let mut wide: Vec<u16> = dir.path().as_os_str().encode_wide().collect();
        wide.push(0);
        let mut descriptor: *mut c_void = null_mut();
        // SAFETY: wide is a terminated path; the descriptor must be freed.
        assert_eq!(
            unsafe {
                GetNamedSecurityInfoW(
                    wide.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    &mut descriptor,
                )
            },
            0
        );

        let mut dacl_present = 0;
        let mut dacl: *mut ACL = null_mut();
        let mut defaulted = 0;
        // SAFETY: descriptor is the valid security descriptor returned above.
        assert_ne!(
            unsafe {
                GetSecurityDescriptorDacl(
                    descriptor.cast(),
                    &mut dacl_present,
                    &mut dacl,
                    &mut defaulted,
                )
            },
            0
        );
        assert_eq!(dacl_present, 1);
        assert!(!dacl.is_null());

        let mut size: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: dacl is a valid ACL from the descriptor.
        assert_ne!(
            unsafe {
                GetAclInformation(
                    dacl.cast(),
                    &mut size as *mut ACL_SIZE_INFORMATION as *mut c_void,
                    size_of_val(&size) as u32,
                    AclSizeInformation,
                )
            },
            0
        );
        let mut ace = unsafe { (dacl as *const u8).add(size_of::<ACL>()) };
        let mut found = false;
        for _ in 0..size.AceCount {
            // SAFETY: ACE headers are contiguous within the ACL buffer.
            let ace_type = unsafe { *ace };
            let ace_size = unsafe { *(ace.add(2) as *const u16) } as usize;
            if ace_type as u32 == ACCESS_ALLOWED_ACE_TYPE {
                let sid = unsafe { ace.add(8) as *const SID };
                // SAFETY: SID lives inside the ACE buffer of this size.
                let (revision, count) = unsafe { ((*sid).Revision, (*sid).SubAuthorityCount) };
                if revision == 1 && count == 2 {
                    // SubAuthority is declared [u32; 1]; read the tail inline.
                    let subs = unsafe {
                        std::slice::from_raw_parts((*sid).SubAuthority.as_ptr(), count as usize)
                    };
                    if subs[0] == 2 && subs[1] == 2 {
                        found = true;
                    }
                }
            }
            ace = unsafe { ace.add(ace_size) };
        }
        // The descriptor is intentionally not freed; the test process exits.
        assert!(
            found,
            "the folder DACL must contain an ACE for ALL RESTRICTED APPLICATION PACKAGES"
        );
    }

    /// Sorts `chrome-<version>` directory names the way `find_installed_chrome`
    /// does, newest build first.
    fn sorted_chrome_dirs(names: &[&str]) -> Vec<String> {
        let mut dirs: Vec<std::ffi::OsString> =
            names.iter().map(std::ffi::OsString::from).collect();
        dirs.sort_by(|a, b| compare_chrome_dir_names(a, b));
        dirs.iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn chrome_version_segments_read_each_part_as_a_number() {
        assert_eq!(
            chrome_version_segments(OsStr::new("chrome-158.0.8127.107")),
            Some(vec![158, 0, 8127, 107])
        );
        assert_eq!(chrome_version_segments(OsStr::new("chrome-unknown")), None);
        assert_eq!(chrome_version_segments(OsStr::new("firefox-1.2.3")), None);
    }

    #[test]
    fn chrome_dir_names_sort_by_numeric_segments_not_text() {
        // Text order ranks both pairs backwards.
        assert_eq!(
            sorted_chrome_dirs(&["chrome-99.0.4844.51", "chrome-100.0.4896.60"]),
            ["chrome-100.0.4896.60", "chrome-99.0.4844.51"]
        );
        assert_eq!(
            sorted_chrome_dirs(&["chrome-158.0.8127.91", "chrome-158.0.8127.107"]),
            ["chrome-158.0.8127.107", "chrome-158.0.8127.91"]
        );
    }

    #[test]
    fn chrome_dir_names_sort_newest_build_first() {
        assert_eq!(
            sorted_chrome_dirs(&[
                "chrome-158.0.8127.91",
                "chrome-157.0.8132.40",
                "chrome-159.0.8000.2",
                "chrome-158.0.8127.107",
            ]),
            [
                "chrome-159.0.8000.2",
                "chrome-158.0.8127.107",
                "chrome-158.0.8127.91",
                "chrome-157.0.8132.40",
            ]
        );
    }

    #[test]
    fn chrome_dir_names_compare_extra_segments_as_numbers() {
        assert_eq!(
            sorted_chrome_dirs(&[
                "chrome-158.0.8127",
                "chrome-158.0.8127.9",
                "chrome-158.0.8127.10",
            ]),
            [
                "chrome-158.0.8127.10",
                "chrome-158.0.8127.9",
                "chrome-158.0.8127",
            ]
        );
    }

    #[test]
    fn chrome_dir_names_sort_non_versions_after_versions() {
        assert_eq!(
            sorted_chrome_dirs(&["chrome-unknown", "chrome-158.0.8127.91", "chrome-"]),
            ["chrome-158.0.8127.91", "chrome-unknown", "chrome-"]
        );
    }

    fn failed_exit_status() -> ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            ExitStatus::from_raw(1 << 8)
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            ExitStatus::from_raw(1)
        }
    }

    fn http_response(status: u16, reason: &str, body: &[u8]) -> Vec<u8> {
        let header = format!(
            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            status,
            reason,
            body.len()
        );
        let mut resp = header.into_bytes();
        resp.extend_from_slice(body);
        resp
    }

    async fn accept_once(listener: &TcpListener, response: &[u8]) {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = s.read(&mut buf).await;
        s.write_all(response).await.unwrap();
    }

    async fn accept_with_ua_check(listener: &TcpListener, response: &[u8]) -> String {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = s.read(&mut buf).await.unwrap();
        let request = String::from_utf8_lossy(&buf[..n]).to_string();
        s.write_all(response).await.unwrap();
        request
    }

    #[test]
    fn validate_macos_version_checks_minimum_and_rejects_malformed_versions() {
        assert!(validate_macos_version("12.7.6")
            .unwrap_err()
            .contains("13 or newer"));
        assert!(validate_macos_version("13.0.0").is_ok());
        assert!(validate_macos_version("15.4").is_ok());
        assert!(validate_macos_version("26.1").is_ok());
        for malformed in ["", "15.", ".4", "15.4.1.2", "not.a.version"] {
            assert!(validate_macos_version(malformed)
                .unwrap_err()
                .contains("Could not parse macOS version"));
        }
    }

    #[test]
    fn resolve_apt_deps_prefers_available_t64_variants() {
        let deps = resolve_apt_deps_with(|pkg| matches!(pkg, "libasound2t64" | "libgtk-3-0t64"));

        assert!(deps.contains(&"libasound2t64"));
        assert!(!deps.contains(&"libasound2"));
        assert!(deps.contains(&"libgtk-3-0t64"));
        assert!(!deps.contains(&"libgtk-3-0"));
        assert!(deps.contains(&"libnss3"));
        assert!(deps.contains(&"libnss3-tools"));
    }

    #[test]
    fn resolve_apt_deps_falls_back_to_base_names_when_t64_missing() {
        let deps = resolve_apt_deps_with(|_| false);

        assert!(deps.contains(&"libasound2"));
        assert!(!deps.contains(&"libasound2t64"));
        assert!(deps.contains(&"libgtk-3-0"));
        assert!(!deps.contains(&"libgtk-3-0t64"));
        assert!(deps.contains(&"libnss3-tools"));
    }

    #[test]
    fn rpm_dependencies_include_certutil() {
        assert!(dnf_dependencies().contains(&"nss-tools"));
        assert!(yum_dependencies().contains(&"nss-tools"));
    }

    #[test]
    fn privileged_command_runs_package_manager_directly_as_root() {
        let command = privileged_command_with(true, false, "apt-get").unwrap();
        assert_eq!(command.get_program(), "apt-get");
        assert_eq!(command.get_args().count(), 0);
    }

    #[test]
    fn privileged_command_uses_sudo_for_non_root() {
        let command = privileged_command_with(false, true, "dnf").unwrap();
        assert_eq!(command.get_program(), "sudo");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["dnf"]);
    }

    #[test]
    fn privileged_command_errors_when_sudo_is_unavailable() {
        let error = privileged_command_with(false, false, "apt-get").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("root privileges or sudo"));
    }

    #[cfg(unix)]
    #[test]
    fn privileged_command_uses_current_process_privileges() {
        match privileged_command("apt-get") {
            Ok(command) if is_root() => assert_eq!(command.get_program(), "apt-get"),
            Ok(command) => {
                assert_eq!(command.get_program(), "sudo");
                assert_eq!(
                    command.get_args().next(),
                    Some(std::ffi::OsStr::new("apt-get"))
                );
            }
            Err(error) => {
                assert!(!is_root());
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            }
        }
    }

    #[test]
    fn install_status_result_rejects_failed_dependency_command() {
        let err = install_status_result(Ok(failed_exit_status())).unwrap_err();
        assert!(err.contains("dependency install command failed"));
    }

    #[test]
    fn install_status_result_rejects_command_spawn_failure() {
        let err =
            install_status_result(Err(io::Error::new(io::ErrorKind::NotFound, "missing sudo")))
                .unwrap_err();
        assert!(err.contains("could not run install command"));
    }

    #[tokio::test]
    async fn download_bytes_returns_body_on_200() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = b"fake-zip-content";
        let resp = http_response(200, "OK", body);

        let server = tokio::spawn(async move {
            accept_once(&listener, &resp).await;
        });

        let url = format!("http://127.0.0.1:{}/test.zip", port);
        let result = download_bytes(&url).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), body);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn download_bytes_returns_error_on_404() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let resp = http_response(404, "Not Found", b"not found");

        let server = tokio::spawn(async move {
            accept_once(&listener, &resp).await;
        });

        let url = format!("http://127.0.0.1:{}/test.zip", port);
        let result = download_bytes(&url).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("HTTP 404"),
            "expected HTTP 404 in error, got: {}",
            err
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn download_bytes_retries_on_500() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            // First two attempts: 500
            let r500 = http_response(500, "Internal Server Error", b"error");
            accept_once(&listener, &r500).await;
            accept_once(&listener, &r500).await;
            // Third attempt: 200
            let r200 = http_response(200, "OK", b"ok-data");
            accept_once(&listener, &r200).await;
        });

        let url = format!("http://127.0.0.1:{}/test.zip", port);
        let result = download_bytes(&url).await;
        assert!(
            result.is_ok(),
            "expected success after retries: {:?}",
            result
        );
        assert_eq!(result.unwrap(), b"ok-data");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn download_bytes_gives_up_after_max_retries() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let r500 = http_response(500, "Internal Server Error", b"error");
            // All 3 attempts get 500
            accept_once(&listener, &r500).await;
            accept_once(&listener, &r500).await;
            accept_once(&listener, &r500).await;
        });

        let url = format!("http://127.0.0.1:{}/test.zip", port);
        let result = download_bytes(&url).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("HTTP 500"),
            "expected HTTP 500 in error, got: {}",
            err
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn download_bytes_does_not_retry_on_403() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let resp = http_response(403, "Forbidden", b"forbidden");

        let server = tokio::spawn(async move {
            // Only one request should arrive (no retries for 4xx)
            accept_once(&listener, &resp).await;
        });

        let url = format!("http://127.0.0.1:{}/test.zip", port);
        let result = download_bytes(&url).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("HTTP 403"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn http_client_sends_user_agent() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let resp = http_response(200, "OK", b"ok");

        let server = tokio::spawn(async move {
            let req = accept_with_ua_check(&listener, &resp).await;
            req
        });

        let client = http_client().unwrap();
        let url = format!("http://127.0.0.1:{}/test", port);
        let _ = client.get(&url).send().await;
        let request_text = server.await.unwrap();
        let expected_ua = format!("agent-browser/{}", env!("CARGO_PKG_VERSION"));
        assert!(
            request_text.contains(&expected_ua),
            "expected User-Agent '{}' in request:\n{}",
            expected_ua,
            request_text
        );
    }

    #[test]
    fn download_bytes_connection_refused_includes_details() {
        // Bind and release an ephemeral loopback port so nothing listens on it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let probe = std::net::TcpStream::connect(addr).unwrap_err();
        assert_eq!(probe.kind(), std::io::ErrorKind::ConnectionRefused);
        let os_code = probe
            .raw_os_error()
            .expect("connection refused should carry an OS error code");
        let os_marker = format!("(os error {os_code})");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(download_bytes(&format!("http://{}/test.zip", addr)));
        assert!(result.is_err());
        let err = result.unwrap_err();
        // The new code should include the root cause (connection refused)
        // not just the vague "error sending request for url"
        assert!(
            err.contains(&os_marker),
            "expected '{}' in error, got: {}",
            os_marker,
            err
        );
    }

    #[test]
    fn platform_key_for_maps_supported_platforms() {
        assert_eq!(platform_key_for("macos", "aarch64"), Some("mac-arm64"));
        assert_eq!(platform_key_for("macos", "x86_64"), Some("mac-x64"));
        assert_eq!(platform_key_for("linux", "x86_64"), Some("linux64"));
        assert_eq!(platform_key_for("linux", "aarch64"), Some("linux-arm64"));
        assert_eq!(platform_key_for("windows", "x86_64"), Some("win64"));
        assert_eq!(platform_key_for("linux", "riscv64"), None);
    }

    #[test]
    fn check_install_platform_allows_linux_arm64_and_rejects_unsupported() {
        assert_eq!(
            check_install_platform("linux", "aarch64"),
            Ok("linux-arm64")
        );
        assert!(check_install_platform("linux", "riscv64").is_err());
    }

    #[test]
    fn linux_chrome_binary_in_dir_finds_arm64_and_x64_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        let empty = base.join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(linux_chrome_binary_in_dir(&empty), None);

        let arm64 = base.join("arm64");
        let arm64_bin = arm64.join("chrome-linux-arm64/chrome");
        fs::create_dir_all(arm64_bin.parent().unwrap()).unwrap();
        fs::write(&arm64_bin, b"").unwrap();
        assert_eq!(linux_chrome_binary_in_dir(&arm64), Some(arm64_bin));

        let x64 = base.join("x64");
        let x64_bin = x64.join("chrome-linux64/chrome");
        fs::create_dir_all(x64_bin.parent().unwrap()).unwrap();
        fs::write(&x64_bin, b"").unwrap();
        assert_eq!(linux_chrome_binary_in_dir(&x64), Some(x64_bin));

        let flat = base.join("flat");
        let flat_bin = flat.join("chrome");
        fs::create_dir_all(&flat).unwrap();
        fs::write(&flat_bin, b"").unwrap();
        assert_eq!(linux_chrome_binary_in_dir(&flat), Some(flat_bin));
    }
}
