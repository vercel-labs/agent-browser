use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::native::cdp::chrome::LaunchOptions;
#[cfg(windows)]
pub(crate) use crate::native::cdp::windows_process::Child;
use crate::session_settings::Connection;
#[cfg(not(windows))]
pub(crate) use std::process::Child;

const DOWNLOAD_LINK: &str = "https://www.mozilla.org/firefox/new/";
const MIN_MAJOR: u32 = 150;
pub const NONCE_PREF: &str = "agent-browser.devtools-nonce";
const STDERR_TAIL_LINES: usize = 40;
const BIDI_PREFIX: &str = "WebDriver BiDi listening on ";
const FIXED_PATHS: &[&str] = &[
    "/Applications/Firefox.app/Contents/MacOS/firefox",
    r"C:\Program Files\Mozilla Firefox\firefox.exe",
    "/usr/lib/firefox/firefox",
    "/opt/firefox/firefox",
];

/// Where Firefox's DevTools (RDP) server listens.
#[derive(Debug, Clone, PartialEq)]
pub enum DevtoolsEndpoint {
    Unix(PathBuf),
    Tcp { host: String, port: u16 },
}

/// An owned Firefox child, its temp profile and its stderr tail. Dropping it
/// kills the process tree and deletes the profile.
pub struct FirefoxProcess {
    child: Child,
    pub bidi_url: String,
    pub devtools: DevtoolsEndpoint,
    pub profile_dir: PathBuf,
    pub nonce: String,
    socket_dir: Option<PathBuf>,
    tail: Arc<Mutex<VecDeque<String>>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

/// Rejects options a Firefox session cannot honour, for the connection it would use.
pub fn validate_firefox_options(
    options: &LaunchOptions,
    connection: &Connection,
) -> Result<(), String> {
    let attached = matches!(connection, Connection::Cdp(_));
    let unsupported = |flag: &str| {
        Err(if attached {
            format!("{flag} is not supported when attaching to Firefox")
        } else {
            format!("{flag} is not supported with --engine firefox")
        })
    };
    if matches!(connection, Connection::AutoConnect) {
        return unsupported("--auto-connect");
    }
    if matches!(connection, Connection::Provider(_)) {
        return unsupported("--provider");
    }
    if options.extensions.as_ref().is_some_and(|e| !e.is_empty()) {
        return unsupported("--extension");
    }
    if options.profile.is_some() {
        return unsupported("--profile");
    }
    if !options.args.is_empty() {
        return unsupported("--args");
    }
    if options.allow_file_access {
        return unsupported("--allow-file-access");
    }
    if options.webgpu {
        return unsupported("--webgpu");
    }
    if options.ca_cert.is_some() {
        return unsupported("--ca-cert");
    }
    if let Some(proxy) = options.proxy.as_deref() {
        super::session::proxy_capability(proxy, None)?;
    }
    Ok(())
}

/// Rejects launch features, init scripts and launch-mutator plugins, which Firefox does not apply.
pub fn validate_firefox_settings(
    enable_features: &[String],
    init_scripts: &[String],
    plugins: &[crate::plugins::PluginConfig],
) -> Result<(), String> {
    let unsupported = |flag: &str| Err(format!("{flag} is not supported with --engine firefox"));
    if !enable_features.is_empty() {
        return unsupported("--enable");
    }
    if !init_scripts.is_empty() {
        return unsupported("--init-script");
    }
    if !crate::plugins::resolved_plugins_with_capability(
        plugins,
        crate::plugins::CAPABILITY_LAUNCH_MUTATE,
    )
    .is_empty()
    {
        return unsupported("launch-mutator plugins");
    }
    Ok(())
}

/// Locates Firefox: `explicit`, then `AGENT_BROWSER_EXECUTABLE_PATH`, `PATH`, then standard install paths.
/// Zen Browser, a Gecko fork, is only a fallback: an installed Firefox still
/// wins, and an explicit executable is never treated as a fallback.
pub fn find_firefox(explicit: Option<&str>) -> Result<PathBuf, String> {
    let env = std::env::var("AGENT_BROWSER_EXECUTABLE_PATH").ok();
    let explicit = explicit.or(env.as_deref()).filter(|p| !p.is_empty());
    find_firefox_with(
        explicit,
        std::env::var_os("PATH"),
        FIXED_PATHS,
        &zen_fixed_paths(),
    )
}

fn find_firefox_with(
    explicit: Option<&str>,
    path: Option<OsString>,
    fixed: &[&str],
    zen_fixed: &[PathBuf],
) -> Result<PathBuf, String> {
    let exe = if cfg!(windows) {
        "firefox.exe"
    } else {
        "firefox"
    };
    let found = match explicit {
        Some(p) if Path::new(p).is_file() || is_snap(Path::new(p)) => PathBuf::from(p),
        Some(p) => return Err(format!("Firefox executable not found at {p}")),
        None => path
            .iter()
            .flat_map(std::env::split_paths)
            .map(|d| d.join(exe))
            .chain(fixed.iter().map(PathBuf::from))
            .find(|p| p.is_file())
            .or_else(|| zen_executable(path, zen_fixed))
            .ok_or_else(|| {
                format!("Firefox not found. Install Firefox {MIN_MAJOR}+ from {DOWNLOAD_LINK} or pass --executable-path")
            })?,
    };
    if is_snap(&found) {
        return Err(format!(
            "Snap-packaged Firefox cannot use temporary profiles. Install the Mozilla tarball from {DOWNLOAD_LINK} and pass --executable-path"
        ));
    }
    Ok(found)
}

/// A Zen Browser install: PATH first, then its standard GUI locations.
fn zen_executable(path: Option<OsString>, fixed: &[PathBuf]) -> Option<PathBuf> {
    path.iter()
        .flat_map(std::env::split_paths)
        .find_map(|dir| zen_on_path(&dir))
        .or_else(|| fixed.iter().find(|p| p.is_file()).cloned())
}

/// Where GUI installers put Zen Browser on each platform.
fn zen_fixed_paths() -> Vec<PathBuf> {
    #[allow(unused_mut)]
    let mut paths: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        let mut apps = vec![PathBuf::from("/Applications")];
        if let Some(home) = std::env::var_os("HOME") {
            apps.push(PathBuf::from(home).join("Applications"));
        }
        for app in apps {
            paths.push(app.join("Zen Browser.app/Contents/MacOS/zen"));
            paths.push(app.join("Zen.app/Contents/MacOS/zen"));
        }
    }
    #[cfg(target_os = "linux")]
    {
        paths.extend(
            [
                "/usr/bin/zen-browser",
                "/usr/bin/zen",
                "/opt/zen/zen",
                "/var/lib/flatpak/exports/bin/app.zen_browser.zen",
            ]
            .map(PathBuf::from),
        );
    }
    #[cfg(windows)]
    {
        paths.push(PathBuf::from(r"C:\Program Files\Zen Browser\zen.exe"));
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            paths.push(PathBuf::from(local).join(r"Zen Browser\zen.exe"));
        }
    }
    paths
}

/// A Zen Browser install next to the PATH entries Firefox was looked up in.
fn zen_on_path(dir: &Path) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["zen.exe", "zen-beta.exe"]
    } else {
        &["zen", "zen-beta"]
    };
    names
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
}

fn is_snap(p: &Path) -> bool {
    let snap = |p: &Path| p.starts_with("/snap") || p.file_name().is_some_and(|n| n == "snap");
    snap(p) || std::fs::canonicalize(p).is_ok_and(|c| snap(&c))
}

/// Extracts the URL from a `WebDriver BiDi listening on ws://...` stderr line.
pub fn parse_bidi_url(line: &str) -> Option<String> {
    let url = line.trim().strip_prefix(BIDI_PREFIX)?.trim();
    url.starts_with("ws://").then(|| url.to_string())
}

/// Fails unless `version` (the BiDi `browserVersion`) is Firefox 150 or newer.
pub fn check_firefox_version(version: &str) -> Result<(), String> {
    match version
        .split('.')
        .next()
        .and_then(|m| m.parse::<u32>().ok())
    {
        Some(m) if m >= MIN_MAJOR => Ok(()),
        _ => Err(firefox_version_error(version)),
    }
}

fn firefox_version_error(version: &str) -> String {
    format!(
        "Firefox {version} is not supported, need {MIN_MAJOR} or newer. Download it from {DOWNLOAD_LINK}"
    )
}

fn gecko_version_error(reported: u32) -> String {
    format!(
        "Zen Browser (Gecko {reported}) is not supported, need Gecko {MIN_MAJOR} or newer. Download Firefox from {DOWNLOAD_LINK}"
    )
}

fn gecko_version_missing_error() -> String {
    format!(
        "Zen Browser did not report a Gecko version, need Gecko {MIN_MAJOR} or newer. Download Firefox from {DOWNLOAD_LINK}"
    )
}

fn gecko_version_malformed_error() -> String {
    format!(
        "Zen Browser reported a malformed Gecko version, need Gecko {MIN_MAJOR} or newer. Download Firefox from {DOWNLOAD_LINK}"
    )
}

/// Fails unless the `session.new` capabilities describe a supported Gecko
/// browser.
///
/// Firefox is gated on `browserVersion`. Zen Browser reports its own release
/// version there, so a recognized Zen build is gated on the Gecko version in
/// its user agent instead (#2793). Zen is recognized only through
/// `browserName`: a user agent is page data and never relabels Firefox as Zen.
/// Missing, malformed or conflicting Gecko evidence fails closed.
pub fn check_firefox_capabilities(capabilities: &Value) -> Result<(), String> {
    if !is_zen_browser(capabilities) {
        return check_firefox_version(
            capabilities
                .get("browserVersion")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
    }
    let user_agent = capabilities
        .get("userAgent")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match gecko_version_from_ua(user_agent) {
        Ok(major) if major >= MIN_MAJOR => Ok(()),
        Ok(major) => Err(gecko_version_error(major)),
        Err(GeckoEvidence::Missing) => Err(gecko_version_missing_error()),
        Err(GeckoEvidence::Malformed) => Err(gecko_version_malformed_error()),
    }
}

/// Zen Browser identifies itself through `browserName`. The user agent never
/// decides this: a spoofed UA must not turn Firefox into Zen.
fn is_zen_browser(capabilities: &Value) -> bool {
    capabilities
        .get("browserName")
        .and_then(Value::as_str)
        .is_some_and(|name| {
            let name = name.trim();
            name.eq_ignore_ascii_case("zen") || name.eq_ignore_ascii_case("zen browser")
        })
}

/// Why a user agent did not yield a Gecko version.
enum GeckoEvidence {
    Missing,
    Malformed,
}

/// The Gecko major version from a user agent.
///
/// `rv:` names the Gecko version and `Firefox/` its Firefox build. Every marker
/// present must carry a full `major.minor` of ASCII digits, and all of them must
/// match exactly: a malformed `rv:` is evidence of tampering, not a reason to
/// trust `Firefox/`.
fn gecko_version_from_ua(user_agent: &str) -> Result<u32, GeckoEvidence> {
    let rv = ua_version(user_agent, "rv:")?;
    let firefox = ua_version(user_agent, "Firefox/")?;
    match (rv, firefox) {
        (Some(rv), Some(firefox)) if rv != firefox => Err(GeckoEvidence::Malformed),
        (Some((major, _)), _) => Ok(major),
        (None, Some((major, _))) => Ok(major),
        (None, None) => Err(GeckoEvidence::Missing),
    }
}

/// The `(major, minor)` of a `marker<major>.<minor>` token: `Ok(None)` when the
/// marker is absent, `Err` when it appears without a full numeric version.
fn ua_version(user_agent: &str, marker: &str) -> Result<Option<(u32, u32)>, GeckoEvidence> {
    fn digits(part: &str) -> bool {
        !part.is_empty() && part.chars().all(|c| c.is_ascii_digit())
    }

    let mut seen: Option<(u32, u32)> = None;
    for rest in user_agent.split(marker).skip(1) {
        let token = rest
            .split(|c: char| c.is_ascii_whitespace() || c == ';' || c == ')')
            .next()
            .unwrap_or_default();
        let Some((major, minor)) = token.split_once('.') else {
            return Err(GeckoEvidence::Malformed);
        };
        if !digits(major) || !digits(minor) {
            return Err(GeckoEvidence::Malformed);
        }
        let parsed = (
            major.parse::<u32>().map_err(|_| GeckoEvidence::Malformed)?,
            minor.parse::<u32>().map_err(|_| GeckoEvidence::Malformed)?,
        );
        if seen.is_some_and(|previous| previous != parsed) {
            return Err(GeckoEvidence::Malformed);
        }
        seen = Some(parsed);
    }
    Ok(seen)
}

/// The prefs of an owned profile. `dom.confirm_repost` lets `reload` resend a POST the way Chrome
/// does; without it Firefox asks to resend through a prompt WebDriver BiDi does not report.
fn user_js(nonce: &str, options: &LaunchOptions) -> String {
    let nonce = serde_json::to_string(nonce).unwrap_or_default();
    let mut js = format!(
        "user_pref(\"{NONCE_PREF}\", {nonce});\n\
         user_pref(\"dom.confirm_repost.testing.always_accept\", true);\n\
         user_pref(\"devtools.debugger.remote-enabled\", true);\n\
         user_pref(\"devtools.chrome.enabled\", true);\n\
         user_pref(\"devtools.debugger.prompt-connection\", false);\n\
         user_pref(\"dom.w3c_touch_events.enabled\", 1);\n\
         user_pref(\"browser.download.useDownloadDir\", true);\n\
         user_pref(\"browser.download.always_ask_before_handling_new_types\", false);\n\
         user_pref(\"browser.download.manager.showWhenStarting\", false);\n\
         user_pref(\"permissions.default.geo\", 2);\n\
         user_pref(\"permissions.default.desktop-notification\", 2);\n\
         user_pref(\"permissions.default.camera\", 2);\n\
         user_pref(\"permissions.default.microphone\", 2);\n",
    );
    if !options.smooth_scrolling {
        js.push_str("user_pref(\"general.smoothScroll\", false);\n");
    }
    if options.restrict_webrtc {
        js.push_str("user_pref(\"media.peerconnection.enabled\", false);\n");
    }
    if let Some(dir) = options.download_path.as_deref() {
        let dir = serde_json::to_string(dir).unwrap_or_default();
        js.push_str(&format!(
            "user_pref(\"browser.download.folderList\", 2);\nuser_pref(\"browser.download.dir\", {dir});\n"
        ));
    }
    js
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

/// Windows loopback TCP does not isolate DevTools from other local accounts. Refuse owned
/// launches until an account-isolated transport is available; post-connect lockdown is too late.
#[cfg(windows)]
fn devtools_endpoint(
    _profile_dir: &Path,
) -> Result<(DevtoolsEndpoint, String, Option<PathBuf>), String> {
    Err("Launching Firefox on Windows is not supported: its DevTools server cannot be isolated from other local accounts. Use Chrome or run Firefox on macOS or Linux.".into())
}

#[cfg(not(windows))]
fn devtools_endpoint(
    profile_dir: &Path,
) -> Result<(DevtoolsEndpoint, String, Option<PathBuf>), String> {
    let id = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let dir = Path::new("/tmp").join(format!("abff-{id}"));
    if create_private_dir(&dir).is_ok() {
        let sock = dir.join("s");
        let arg = sock.to_string_lossy().into_owned();
        return Ok((DevtoolsEndpoint::Unix(sock), arg, Some(dir)));
    }
    let sock = profile_dir.join("rdp.sock");
    let arg = sock.to_string_lossy().into_owned();
    Ok((DevtoolsEndpoint::Unix(sock), arg, None))
}

/// The headless choice and platform flags that keep the process tied to its child handle.
pub(crate) fn base_args(headless: bool) -> Vec<String> {
    let mut args = Vec::new();
    if headless {
        args.push("--headless".into());
    }
    if cfg!(target_os = "macos") {
        args.push("--foreground".into());
    }
    if cfg!(windows) {
        args.push("--wait-for-browser".into());
    }
    args
}

fn prepare(
    path: &Path,
    profile_dir: &Path,
    options: &LaunchOptions,
    nonce: &str,
) -> Result<(DevtoolsEndpoint, Option<PathBuf>, Child), String> {
    std::fs::write(profile_dir.join("user.js"), user_js(nonce, options))
        .map_err(|e| format!("Failed to write Firefox profile: {e}"))?;
    let (devtools, rdp, socket_dir) = devtools_endpoint(profile_dir)?;
    let mut args = base_args(options.headless);
    args.extend(["--remote-debugging-port", "0", "--start-debugger-server"].map(String::from));
    args.push(rdp);
    args.extend([
        "-profile".into(),
        profile_dir.to_string_lossy().into_owned(),
    ]);
    args.extend(["-no-remote".into(), "about:blank".into()]);
    let child = spawn(path, &args, options.headless).inspect_err(|_| {
        if let Some(dir) = &socket_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    })?;
    Ok((devtools, socket_dir, child))
}

impl FirefoxProcess {
    /// Spawns Firefox with a fresh temp profile and waits for the BiDi URL until `timeout`.
    /// Windows launches fail before spawning because DevTools has no account-isolated transport.
    pub fn launch(path: &Path, options: &LaunchOptions, timeout: Duration) -> Result<Self, String> {
        let id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let profile_dir = std::env::temp_dir().join(format!("agent-browser-firefox-{id}"));
        create_private_dir(&profile_dir)
            .map_err(|e| format!("Failed to create Firefox profile dir: {e}"))?;
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let (devtools, socket_dir, mut child) = prepare(path, &profile_dir, options, &nonce)
            .inspect_err(|_| {
                let _ = std::fs::remove_dir_all(&profile_dir);
            })?;
        let stderr: Option<Box<dyn Read + Send>> = child.stderr.take().map(|s| Box::new(s) as _);
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let (tx, rx) = mpsc::channel();
        let reader = stderr.map(|s| {
            let tail = tail.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(s).split(b'\n').map_while(Result::ok) {
                    let line = String::from_utf8_lossy(&line);
                    if let Some(url) = parse_bidi_url(&line) {
                        let _ = tx.send(url);
                    }
                    let mut t = tail.lock().unwrap();
                    if t.len() == STDERR_TAIL_LINES {
                        t.pop_front();
                    }
                    t.push_back(line.trim_end_matches('\r').to_string());
                }
            })
        });
        let mut p = FirefoxProcess {
            child,
            bidi_url: String::new(),
            devtools,
            profile_dir,
            nonce,
            socket_dir,
            tail,
            reader,
        };
        let deadline = Instant::now() + timeout;
        let failure = loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(url) => {
                    p.bidi_url = url;
                    return Ok(p);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break "Firefox exited before it was ready"
                }
                Err(mpsc::RecvTimeoutError::Timeout) if p.has_exited() => {
                    break "Firefox exited before it was ready"
                }
                Err(_) if Instant::now() >= deadline => {
                    break "Timed out waiting for Firefox to start"
                }
                Err(_) => {}
            }
        };
        p.kill();
        if let Some(r) = p.reader.take() {
            let _ = r.join();
        }
        Err(format!("{failure}\nstderr:\n{}", p.stderr_tail()))
    }

    /// Returns true if the process has exited.
    pub fn has_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)) | Err(_))
    }

    /// Kills the process tree.
    pub fn kill(&mut self) {
        kill_tree(&mut self.child);
    }

    /// Last lines Firefox wrote to stderr.
    pub fn stderr_tail(&self) -> String {
        let t = self.tail.lock().unwrap();
        t.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

impl Drop for FirefoxProcess {
    fn drop(&mut self) {
        self.kill();
        remove_private_dir(&self.profile_dir);
        if let Some(dir) = &self.socket_dir {
            remove_private_dir(dir);
        }
    }
}

pub(crate) fn remove_private_dir(dir: &Path) {
    for _ in 0..3 {
        if std::fs::remove_dir_all(dir).is_ok() || !dir.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Kills a Firefox process tree and reaps it.
pub(crate) fn kill_tree(child: &mut Child) {
    let _ = child.kill();
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
}

#[cfg(windows)]
pub(crate) fn spawn(path: &Path, args: &[String], headless: bool) -> Result<Child, String> {
    Child::spawn(path, args, headless)
        .map_err(|e| format!("Failed to launch Firefox at {path:?}: {e}"))
}

#[cfg(not(windows))]
pub(crate) fn spawn(path: &Path, args: &[String], _headless: bool) -> Result<Child, String> {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(path);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    cmd.spawn()
        .map_err(|e| format!("Failed to launch Firefox at {path:?}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok() -> LaunchOptions {
        LaunchOptions::default()
    }

    fn err_of(o: &LaunchOptions) -> String {
        validate_firefox_options(o, &Connection::Local).unwrap_err()
    }

    #[test]
    fn validate_accepts_plain_options() {
        assert!(validate_firefox_options(&ok(), &Connection::Local).is_ok());
    }

    #[test]
    fn validate_rejects_each_option_naming_it() {
        let mut o = ok();
        o.extensions = Some(vec!["x".into()]);
        assert!(err_of(&o).contains("--extension"));
        let mut o = ok();
        o.profile = Some("p".into());
        assert!(err_of(&o).contains("--profile"));
        let mut o = ok();
        o.args = vec!["--a".into()];
        assert!(err_of(&o).contains("--args"));
        let mut o = ok();
        o.allow_file_access = true;
        assert!(err_of(&o).contains("--allow-file-access"));
        let mut o = ok();
        o.webgpu = true;
        assert!(err_of(&o).contains("--webgpu"));
        let mut o = ok();
        o.ca_cert = Some("c".into());
        assert!(err_of(&o).contains("--ca-cert"));
        let e = validate_firefox_options(&ok(), &Connection::AutoConnect).unwrap_err();
        assert!(e.contains("--auto-connect"), "{e}");
        assert!(e.contains("--engine firefox"), "{e}");
        let e = validate_firefox_options(&ok(), &Connection::Provider("browserbase".into()))
            .unwrap_err();
        assert!(e.contains("--provider"), "{e}");
        let mut o = ok();
        o.proxy = Some("https://proxy:443".into());
        let e = validate_firefox_options(&o, &Connection::Local).unwrap_err();
        assert!(e.contains("https:// proxy is not supported"), "{e}");
    }

    #[test]
    fn validate_blames_attach_for_options_only_an_attach_refuses() {
        let mut o = ok();
        o.profile = Some("p".into());
        assert_eq!(
            validate_firefox_options(&o, &Connection::Cdp("9333".into())).unwrap_err(),
            "--profile is not supported when attaching to Firefox"
        );
        assert_eq!(
            validate_firefox_options(&o, &Connection::Local).unwrap_err(),
            "--profile is not supported with --engine firefox"
        );
    }

    #[test]
    fn validate_rejects_launch_extras() {
        assert!(validate_firefox_settings(&["foo".into()], &[], &[])
            .unwrap_err()
            .contains("--enable"));
        assert!(validate_firefox_settings(&[], &["x.js".into()], &[])
            .unwrap_err()
            .contains("--init-script"));
        assert!(validate_firefox_settings(&[], &[], &[]).is_ok());
    }

    #[test]
    fn validate_accepts_the_options_emulation_replays() {
        let mut o = ok();
        o.user_agent = Some("custom".into());
        o.color_scheme = Some("dark".into());
        assert!(validate_firefox_options(&o, &Connection::Local).is_ok());
    }

    #[test]
    fn parses_bidi_url_and_ignores_noise() {
        assert_eq!(
            parse_bidi_url("WebDriver BiDi listening on ws://127.0.0.1:53123").as_deref(),
            Some("ws://127.0.0.1:53123")
        );
        assert_eq!(parse_bidi_url("console.warn: something ws://x"), None);
        assert_eq!(
            parse_bidi_url("WebDriver BiDi listening on ws://[::1]:9\r").as_deref(),
            Some("ws://[::1]:9")
        );
    }

    #[test]
    fn webrtc_is_disabled_only_when_domains_are_restricted() {
        let restricted = LaunchOptions {
            restrict_webrtc: true,
            ..LaunchOptions::default()
        };
        assert!(user_js("", &restricted).contains("media.peerconnection.enabled\", false"));
        assert!(!user_js("", &LaunchOptions::default()).contains("peerconnection"));
    }

    #[test]
    fn smooth_scrolling_is_disabled_by_default() {
        assert!(user_js("", &LaunchOptions::default()).contains("general.smoothScroll\", false"));
    }

    #[test]
    fn smooth_scrolling_opt_in_leaves_the_pref_out() {
        let smooth = LaunchOptions {
            smooth_scrolling: true,
            ..LaunchOptions::default()
        };
        assert!(!user_js("", &smooth).contains("general.smoothScroll"));
    }

    #[test]
    fn version_gate() {
        let e = check_firefox_version("149.0").unwrap_err();
        assert!(e.contains("149.0") && e.contains(DOWNLOAD_LINK), "{e}");
        assert!(check_firefox_version("150.0").is_ok());
        assert!(check_firefox_version("158.0.1").is_ok());
        assert!(check_firefox_version("garbage").is_err());
    }

    #[test]
    fn firefox_version_gate_accepts_zen_gecko_160() {
        // Zen reports its own release version, so its Gecko build decides.
        let zen = serde_json::json!({
            "browserName": "zen",
            "browserVersion": "1.15.9b",
            "userAgent": "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:160.0) Gecko/20100101 Firefox/160.0",
        });
        assert!(check_firefox_capabilities(&zen).is_ok());

        let long_name = serde_json::json!({
            "browserName": "Zen Browser",
            "browserVersion": "1.15.9b",
            "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:160.0) Gecko/20100101 Firefox/160.0 Zen/1.15.9b",
        });
        assert!(check_firefox_capabilities(&long_name).is_ok());

        let firefox = serde_json::json!({ "browserName": "firefox", "browserVersion": "160.0" });
        assert!(check_firefox_capabilities(&firefox).is_ok());
    }

    #[test]
    fn firefox_version_gate_rejects_old_or_missing_gecko_and_spoofed_firefox_ua() {
        let old_zen = serde_json::json!({
            "browserName": "zen",
            "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:149.0) Gecko/20100101 Firefox/149.0 Zen/1.0",
        });
        let error = check_firefox_capabilities(&old_zen).unwrap_err();
        assert!(
            error.contains("Gecko 149") && error.contains(DOWNLOAD_LINK),
            "{error}"
        );

        // No Gecko evidence at all fails closed.
        let bare_zen = serde_json::json!({ "browserName": "zen", "userAgent": "Zen/1.15.9b" });
        let error = check_firefox_capabilities(&bare_zen).unwrap_err();
        assert!(error.contains("did not report a Gecko version"), "{error}");

        // A malformed rv: is tampering, even next to a valid Firefox/ token.
        let malformed = serde_json::json!({
            "browserName": "zen",
            "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:16x.0) Gecko/20100101 Firefox/160.0",
        });
        let error = check_firefox_capabilities(&malformed).unwrap_err();
        assert!(error.contains("malformed Gecko version"), "{error}");

        // Disagreeing markers prove nothing.
        let conflicting = serde_json::json!({
            "browserName": "zen",
            "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:160.0) Gecko/20100101 Firefox/120.0",
        });
        assert!(check_firefox_capabilities(&conflicting).is_err());

        // A junk suffix is not a minor version.
        let junk = serde_json::json!({
            "browserName": "zen",
            "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:160.0junk) Gecko/20100101 Firefox/160.0junk",
        });
        let error = check_firefox_capabilities(&junk).unwrap_err();
        assert!(error.contains("malformed Gecko version"), "{error}");

        // Matching majors are not enough: the whole version must agree.
        let minor_mismatch = serde_json::json!({
            "browserName": "zen",
            "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:160.0) Gecko/20100101 Firefox/160.9",
        });
        assert!(check_firefox_capabilities(&minor_mismatch).is_err());

        // An old Firefox with a Zen UA marker is still an old Firefox.
        let spoofed = serde_json::json!({
            "browserName": "firefox",
            "browserVersion": "149.0",
            "userAgent": "Mozilla/5.0 (X11; Linux x86_64; rv:160.0) Gecko/20100101 Firefox/160.0 Zen/1.15.9b",
        });
        let error = check_firefox_capabilities(&spoofed).unwrap_err();
        assert!(error.contains("Firefox 149.0"), "{error}");
    }

    #[test]
    fn find_prefers_explicit_and_rejects_snap() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir
            .path()
            .join(format!("firefox{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&bin, "").unwrap();
        let on_path = find_firefox_with(None, Some(dir.path().into()), &[], &[]).unwrap();
        assert_eq!(on_path, bin);
        let other = dir.path().join("other");
        std::fs::write(&other, "").unwrap();
        let got = find_firefox_with(other.to_str(), Some(dir.path().into()), &[], &[]).unwrap();
        assert_eq!(got, other);
        let e = find_firefox_with(Some("/snap/bin/firefox"), None, &[], &[]).unwrap_err();
        assert!(e.contains("Snap") && e.contains(DOWNLOAD_LINK), "{e}");
        assert!(find_firefox_with(None, None, &[], &[])
            .unwrap_err()
            .contains(DOWNLOAD_LINK));
    }

    #[test]
    fn zen_on_path_is_only_a_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let exe = |name: &str| {
            let path = dir
                .path()
                .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
            std::fs::write(&path, "").unwrap();
            path
        };

        let zen = exe("zen");
        assert_eq!(
            find_firefox_with(None, Some(dir.path().into()), &[], &[]).unwrap(),
            zen,
            "Zen is used when no Firefox is installed"
        );

        let firefox = exe("firefox");
        assert_eq!(
            find_firefox_with(None, Some(dir.path().into()), &[], &[]).unwrap(),
            firefox,
            "an installed Firefox still wins over Zen"
        );

        let beta = {
            std::fs::remove_file(&zen).unwrap();
            exe("zen-beta")
        };
        assert_eq!(
            find_firefox_with(None, Some(dir.path().into()), &[], &[]).unwrap(),
            firefox
        );
        std::fs::remove_file(&firefox).unwrap();
        assert_eq!(
            find_firefox_with(None, Some(dir.path().into()), &[], &[]).unwrap(),
            beta,
            "zen-beta is the last PATH fallback"
        );
        assert!(
            find_firefox_with(Some("/nonexistent/zen"), Some(dir.path().into()), &[], &[]).is_err(),
            "an explicit executable never falls back to Zen"
        );
    }

    #[test]
    fn zen_gui_install_paths_only_fall_back_behind_firefox() {
        let dir = tempfile::tempdir().unwrap();
        let firefox_fixed = dir.path().join("fixed/firefox");
        let zen_path_dir = dir.path().join("path");
        let zen_fixed_dir = dir.path().join("zen-fixed");
        std::fs::create_dir_all(firefox_fixed.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&zen_path_dir).unwrap();
        std::fs::create_dir_all(&zen_fixed_dir).unwrap();
        std::fs::write(&firefox_fixed, "").unwrap();
        let zen_fixed = zen_fixed_dir.join(if cfg!(windows) { "zen.exe" } else { "zen" });
        std::fs::write(&zen_fixed, "").unwrap();
        let zen_on_path = zen_path_dir.join(if cfg!(windows) { "zen.exe" } else { "zen" });
        std::fs::write(&zen_on_path, "").unwrap();

        let fixed = [firefox_fixed.to_str().unwrap()];
        assert_eq!(
            find_firefox_with(None, None, &fixed, &[zen_fixed.clone()]).unwrap(),
            firefox_fixed,
            "a standard Firefox install still wins over a Zen GUI install"
        );

        std::fs::remove_file(&firefox_fixed).unwrap();
        assert_eq!(
            find_firefox_with(None, None, &fixed, &[zen_fixed.clone()]).unwrap(),
            zen_fixed,
            "Zen's GUI install location is found without --executable-path"
        );
        assert_eq!(
            find_firefox_with(None, Some(zen_path_dir.into()), &fixed, &[zen_fixed]).unwrap(),
            zen_on_path,
            "PATH order still comes before the fixed Zen locations"
        );
    }

    #[cfg(unix)]
    fn fake(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("fake-firefox");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[cfg(windows)]
    #[test]
    fn windows_refuses_devtools_tcp_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let error = devtools_endpoint(dir.path()).unwrap_err();
        assert!(
            error.contains("cannot be isolated from other local accounts"),
            "{error}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_launch_fails_before_spawning_in_headless_and_headed_modes() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("missing-firefox.exe");
        for headless in [true, false] {
            let options = LaunchOptions {
                headless,
                ..LaunchOptions::default()
            };
            let error = FirefoxProcess::launch(&bin, &options, Duration::from_secs(1))
                .err()
                .unwrap();
            assert!(
                error.contains("Launching Firefox on Windows is not supported"),
                "{error}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn launch_parses_url_and_drop_removes_profile() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake(
            dir.path(),
            "echo noise >&2\necho 'WebDriver BiDi listening on ws://127.0.0.1:4242' >&2\nexec sleep 30",
        );
        let p = FirefoxProcess::launch(&bin, &LaunchOptions::default(), Duration::from_secs(10))
            .unwrap();
        assert_eq!(p.bidi_url, "ws://127.0.0.1:4242");
        let profile = p.profile_dir.clone();
        assert!(profile.join("user.js").exists());
        assert!(profile
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("agent-browser-firefox-"));
        drop(p);
        assert!(!profile.exists());
    }

    #[cfg(unix)]
    #[test]
    fn long_tmpdir_profile_yields_short_socket_path() {
        let dir = tempfile::tempdir().unwrap();
        let long_profile = dir.path().join("t".repeat(150)).join("profile");
        std::fs::create_dir_all(&long_profile).unwrap();
        let (endpoint, _arg, socket_dir) = devtools_endpoint(&long_profile).unwrap();
        let DevtoolsEndpoint::Unix(sock) = endpoint else {
            panic!("expected a unix socket endpoint");
        };
        assert!(
            sock.as_os_str().len() < 100,
            "socket path too long: {}",
            sock.display()
        );
        let socket_dir = socket_dir.unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&socket_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(socket_dir.starts_with("/tmp"));
        assert!(socket_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("abff-"));
        std::fs::remove_dir_all(socket_dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn deadline_kills_child_removes_profile_and_reports_tail() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("profile-path");
        let body = format!(
            "echo 'boom on stderr' >&2\nprev=\nfor a in \"$@\"; do [ \"$prev\" = -profile ] && echo \"$a\" > {}; prev=\"$a\"; done\nexec sleep 30",
            log.display()
        );
        let bin = fake(dir.path(), &body);
        let e = FirefoxProcess::launch(&bin, &LaunchOptions::default(), Duration::from_millis(800))
            .err()
            .unwrap();
        assert!(e.contains("boom on stderr"), "{e}");
        let profile = std::fs::read_to_string(&log).unwrap();
        assert!(!Path::new(profile.trim()).exists());
    }

    #[cfg(unix)]
    #[test]
    fn early_exit_fails_fast_with_tail() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake(dir.path(), "echo 'bad profile' >&2\nexit 3");
        let start = Instant::now();
        let e = FirefoxProcess::launch(&bin, &LaunchOptions::default(), Duration::from_secs(20))
            .err()
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(e.contains("bad profile"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires FIREFOX_BIN"]
    fn real_firefox_smoke() {
        let bin = std::env::var("FIREFOX_BIN").expect("FIREFOX_BIN");
        let p = FirefoxProcess::launch(
            Path::new(&bin),
            &LaunchOptions::default(),
            Duration::from_secs(30),
        )
        .unwrap();
        assert!(p.bidi_url.starts_with("ws://127.0.0.1:"), "{}", p.bidi_url);
        let profile = p.profile_dir.clone();
        drop(p);
        assert!(!profile.exists());
    }
}
