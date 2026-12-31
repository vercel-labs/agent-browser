#[cfg(windows)]
use super::windows_process::Child;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use super::discovery::discover_cdp_url;
use crate::ca_bundle::CaBundle;
use crate::native::error_code;

pub struct ChromeProcess {
    child: Child,
    pub ws_url: String,
    temp_user_data_dir: Option<PathBuf>,
    temp_nss_home: Option<PreparedNssHome>,
    /// On Unix, the process group ID used to kill the entire Chrome process tree.
    #[cfg(unix)]
    pgid: Option<i32>,
    /// Final argv passed to Chrome (including launch mutators), checked by
    /// `poppy join` so raw TLS/proxy switches cannot bypass its refusals.
    launch_args: Vec<String>,
    /// Private Xvfb server auto-started for headed mode on displayless Linux
    /// hosts. Dropped (and killed) after the Chrome tree is torn down.
    #[cfg(target_os = "linux")]
    xvfb: Option<XvfbServer>,
}

const TEMP_DIR_REMOVE_ATTEMPTS: usize = 3;
const TEMP_DIR_REMOVE_RETRY_DELAY: Duration = Duration::from_millis(100);

fn remove_dir_all_with_retries(
    dir: &Path,
    attempts: usize,
    retry_delay: Duration,
    mut remove_dir_all: impl FnMut(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let attempts = attempts.max(1);
    for attempt in 0..attempts {
        match remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) if attempt + 1 < attempts => std::thread::sleep(retry_delay),
            Err(e) => return Err(e),
        }
    }
    unreachable!("attempts >= 1 always returns in loop")
}

fn remove_temp_dir_with_retries(dir: &Path, label: &str) {
    if let Err(e) = remove_dir_all_with_retries(
        dir,
        TEMP_DIR_REMOVE_ATTEMPTS,
        TEMP_DIR_REMOVE_RETRY_DELAY,
        |p| std::fs::remove_dir_all(p),
    ) {
        // Use write! instead of eprintln! to avoid panicking
        // if the daemon's stderr pipe is broken (parent dropped it).
        let _ = writeln!(
            std::io::stderr(),
            "Warning: failed to clean up {} {}: {}",
            label,
            dir.display(),
            e
        );
    }
}

struct PreparedNssHomeInner {
    path: PathBuf,
}

impl Drop for PreparedNssHomeInner {
    fn drop(&mut self) {
        remove_temp_dir_with_retries(&self.path, "temporary CA trust store");
    }
}

#[derive(Clone)]
pub(crate) struct PreparedNssHome {
    inner: Arc<PreparedNssHomeInner>,
}

impl PreparedNssHome {
    fn path(&self) -> &Path {
        &self.inner.path
    }
}

/// How long the browser's process group has to empty after SIGKILL, and how
/// often it is checked while it does.
#[cfg(unix)]
const GROUP_EXIT_TIMEOUT: Duration = Duration::from_millis(1500);
#[cfg(unix)]
const GROUP_EXIT_POLL: Duration = Duration::from_millis(25);

/// Turns a signal result for the browser's process group into an error, ignoring
/// only a group that is already gone.
#[cfg(unix)]
fn group_signal_error(rc: i32) -> Option<String> {
    if rc == 0 {
        return None;
    }
    let error = std::io::Error::last_os_error();
    (error.raw_os_error() != Some(libc::ESRCH))
        .then(|| format!("could not signal the browser process group: {error}"))
}

/// Waits for every member of the browser's process group to disappear. Only
/// `ESRCH` confirms the group is empty; any other result, including the `EPERM`
/// macOS reports while it reaps the killed members, is retried until the bound.
/// A group that never empties is a kill that cannot be confirmed.
#[cfg(unix)]
fn wait_for_process_group_exit(pgid: i32) -> Result<(), String> {
    let deadline = std::time::Instant::now() + GROUP_EXIT_TIMEOUT;
    loop {
        // SAFETY: signal 0 only checks for the group.
        let rc = unsafe { libc::kill(-pgid, 0) };
        let last_error = (rc != 0).then(std::io::Error::last_os_error);
        match last_error {
            None => {
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "the browser process group {pgid} still has live members after {GROUP_EXIT_TIMEOUT:?}"
                    ));
                }
            }
            Some(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(()),
            Some(error) => {
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "could not confirm the browser process group {pgid} exited: {error}"
                    ));
                }
            }
        }
        std::thread::sleep(GROUP_EXIT_POLL);
    }
}

impl ChromeProcess {
    /// Builds a handle around a child the test started itself, so tests can check
    /// that a failed join kills and reaps a real process.
    #[cfg(all(test, unix))]
    pub fn for_test(child: Child) -> Self {
        Self::for_test_in_group(child, None)
    }

    pub fn launch_args(&self) -> &[String] {
        &self.launch_args
    }

    /// The child's PID, so a test can assert a command kept the same browser.
    #[cfg(test)]
    pub fn process_id(&self) -> u32 {
        self.child.id()
    }

    #[cfg(all(test, not(unix)))]
    pub fn for_test(child: Child) -> Self {
        Self {
            child,
            ws_url: String::new(),
            temp_user_data_dir: None,
            temp_nss_home: None,
            launch_args: Vec::new(),
            #[cfg(target_os = "linux")]
            xvfb: None,
        }
    }

    /// Test handle that also owns a process group, so a test can check the whole
    /// tree dies.
    #[cfg(all(test, unix))]
    pub fn for_test_in_group(child: Child, pgid: Option<i32>) -> Self {
        Self {
            child,
            ws_url: String::new(),
            temp_user_data_dir: None,
            temp_nss_home: None,
            pgid,
            launch_args: Vec::new(),
            #[cfg(target_os = "linux")]
            xvfb: None,
        }
    }

    /// Kills the Chrome process tree and waits for it to exit, so it is reaped
    /// before this returns. Returns an error when any part of the tree cannot be
    /// confirmed gone, and leaves `self` usable so the caller can keep the handle
    /// and try again.
    pub fn kill_and_wait(&mut self) -> Result<(), String> {
        let mut errors: Vec<String> = Vec::new();

        // A child that already exited is reaped below. Its process group can
        // still hold helper processes, so the group checks run either way.
        // `try_wait` errors are not read as "exited".
        match self.child.try_wait() {
            Ok(Some(_)) | Ok(None) => {}
            Err(error) => errors.push(format!("could not check the browser process: {error}")),
        }

        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            // SAFETY: the group id comes from our own spawned child.
            let rc = unsafe { libc::kill(-pgid, libc::SIGKILL) };
            errors.extend(group_signal_error(rc));
        }

        // Killing an already-exited child reports InvalidInput; that is not a
        // failure to terminate the tree.
        if let Err(error) = self.child.kill() {
            if error.kind() != std::io::ErrorKind::InvalidInput {
                errors.push(format!("could not kill the browser process: {error}"));
            }
        }

        if let Err(error) = self.child.wait() {
            errors.push(format!("could not reap the browser process: {error}"));
        }

        #[cfg(windows)]
        if let Err(error) = self.child.wait_for_job_empty(Duration::from_secs(5)) {
            errors.push(format!("could not confirm the browser job exited: {error}"));
        }

        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            errors.extend(wait_for_process_group_exit(pgid).err());
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    pub fn kill(&mut self) {
        let _ = self.child.kill();
        // On Unix, kill the entire process group to ensure Chrome helper
        // processes (GPU, renderer, utility, crashpad) are also terminated.
        // This prevents orphaned Chrome processes from blocking the user's
        // normal Chrome (issue #1113).
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        let _ = self.child.wait();
        #[cfg(windows)]
        let _ = self.child.wait_for_job_empty(Duration::from_secs(5));
    }

    /// Returns the OS process ID of the Chrome child process.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Non-blocking check whether Chrome has exited.
    /// Returns `true` if the process has exited (and reaps it), `false` if still running.
    /// On Windows an exit code of 0 can be a launcher handoff, so the process is
    /// only reported as exited when the job object confirms no active processes.
    pub fn has_exited(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => false,
            #[cfg(windows)]
            Ok(Some(status)) if status.success() => {
                // Check the job object unconditionally after exit 0 so a relaunched
                // browser stays tracked even if the endpoint appeared before try_wait.
                // A query failure is treated as unknown (still running) so a transient
                // error never tears down a live browser.
                matches!(self.child.active_job_processes(), Ok(0))
            }
            Ok(Some(_)) | Err(_) => true,
        }
    }

    /// Wait for Chrome to exit on its own (after Browser.close CDP command),
    /// falling back to kill() if it doesn't exit within the timeout.
    /// This allows Chrome to flush cookies and other state to the user-data-dir.
    pub fn wait_or_kill(&mut self, timeout: Duration) {
        let start = std::time::Instant::now();
        let poll_interval = Duration::from_millis(50);

        while start.elapsed() < timeout {
            match self.child.try_wait() {
                #[cfg(windows)]
                Ok(Some(status)) if status.success() => match self.child.active_job_processes() {
                    Ok(0) => return,
                    Ok(_) => std::thread::sleep(poll_interval),
                    // On query failure, break to kill() instead of assuming the job drained.
                    Err(_) => break,
                },
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(poll_interval),
                Err(_) => break,
            }
        }

        self.kill();
    }
}

impl Drop for ChromeProcess {
    fn drop(&mut self) {
        self.kill();
        if let Some(ref dir) = self.temp_user_data_dir {
            remove_temp_dir_with_retries(dir, "temp profile");
        }
    }
}

/// A private Xvfb virtual display owned by one Chrome process.
///
/// Headed Chrome on Linux needs an X display, and some workloads need headed
/// mode on hosts that have none: headless Chrome cannot composite WebGPU
/// canvas presentation into screenshots (upstream limitation), so WebGPU
/// capture requires a real or virtual display. When headed mode is requested,
/// no DISPLAY is set, and Xvfb is installed, launch spawns a private server
/// instead of failing. Opt out with AGENT_BROWSER_NO_XVFB=1.
///
/// The server requires MIT-MAGIC-COOKIE-1 authentication (`-auth`): without
/// authorization records an X server allows any local user to connect, which
/// on a shared host would let other accounts observe the browser and inject
/// input. Only the paired Chrome process receives the cookie via XAUTHORITY.
#[cfg(target_os = "linux")]
struct XvfbServer {
    child: Child,
    display: String,
    auth_file: PathBuf,
}

#[cfg(target_os = "linux")]
impl Drop for XvfbServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.auth_file);
    }
}

/// Write an .Xauthority file containing one FamilyWild MIT-MAGIC-COOKIE-1
/// record with a random cookie, created 0600.
///
/// FamilyWild (0xffff, empty address and display number) matches any display,
/// which sidesteps a chicken-and-egg with `-displayfd`: the display number is
/// only known after the server starts, but the auth file must exist before.
/// The server side is unaffected -- X servers compare only the cookie bytes
/// for MIT-MAGIC-COOKIE-1 -- and client libraries (libXau/libxcb) accept
/// FamilyWild entries for any display.
#[cfg(target_os = "linux")]
fn write_xauth_file(path: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;

    // Uuid v4 carries 122 random bits in 16 bytes.
    let cookie = uuid::Uuid::new_v4();
    let name = b"MIT-MAGIC-COOKIE-1";

    // .Xauthority records are sequences of big-endian u16-length-prefixed
    // fields: family, address, display number, auth name, auth data.
    let mut buf: Vec<u8> = Vec::with_capacity(10 + name.len() + 16);
    buf.extend_from_slice(&0xffffu16.to_be_bytes()); // FamilyWild
    buf.extend_from_slice(&0u16.to_be_bytes()); // address: empty
    buf.extend_from_slice(&0u16.to_be_bytes()); // display number: empty
    buf.extend_from_slice(&(name.len() as u16).to_be_bytes());
    buf.extend_from_slice(name);
    buf.extend_from_slice(&16u16.to_be_bytes());
    buf.extend_from_slice(cookie.as_bytes());

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&buf)
}

#[cfg(target_os = "linux")]
/// True when the launch will effectively run headed and therefore needs a
/// display. This must track `build_chrome_args`: extensions suppress
/// `--headless=new` (content scripts are not injected headless), so a
/// nominally headless launch with extensions is headed in practice.
fn xvfb_applicable(options: &LaunchOptions) -> bool {
    !options.effectively_headless()
}

#[cfg(target_os = "linux")]
fn maybe_start_xvfb(options: &LaunchOptions) -> Option<XvfbServer> {
    if !xvfb_applicable(options) {
        return None;
    }
    if std::env::var("DISPLAY")
        .map(|d| !d.is_empty())
        .unwrap_or(false)
    {
        return None;
    }
    if options.no_xvfb {
        return None;
    }

    let (w, h) = options.viewport_size.unwrap_or((1280, 720));

    // Private MIT-MAGIC-COOKIE-1 authority file; passed to the server via
    // -auth and to the paired Chrome via XAUTHORITY. Removed on Drop.
    let auth_file =
        std::env::temp_dir().join(format!("agent-browser-xauth-{}", uuid::Uuid::new_v4()));
    if write_xauth_file(&auth_file).is_err() {
        return None;
    }
    let cleanup_auth = |path: &Path| {
        let _ = std::fs::remove_file(path);
    };

    // Let Xvfb allocate the display itself with -displayfd: the server binds
    // the first free display atomically and writes its number to the given
    // fd. Probing /tmp/.X11-unix for free numbers is racy -- two concurrent
    // sessions could adopt the same display, and closing one would kill the
    // display under the other session's Chrome.
    use std::io::Read;
    use std::os::unix::io::FromRawFd;

    let mut fds = [0i32; 2];
    // SAFETY: plain pipe(2); both ends are wrapped in File below so they are
    // closed on every path out of this function.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        cleanup_auth(&auth_file);
        return None;
    }
    // SAFETY: fds are fresh from pipe(2) and owned exclusively here.
    let mut read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };

    let mut child = match Command::new("Xvfb")
        .args([
            "-displayfd",
            &fds[1].to_string(),
            "-screen",
            "0",
            &format!("{}x{}x24", w, h),
            "-nolisten",
            "tcp",
            "-auth",
            &auth_file.display().to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        // Xvfb not installed (or not executable): headed launch proceeds
        // without a display and surfaces Chrome's own error.
        Err(_) => {
            cleanup_auth(&auth_file);
            return None;
        }
    };
    // Drop the parent's copy of the write end so the read below sees EOF as
    // soon as Xvfb exits without reporting a display.
    drop(write_end);

    // SAFETY: read_end owns fds[0]; make it non-blocking so a wedged Xvfb
    // cannot stall the launch past the deadline.
    unsafe {
        let flags = libc::fcntl(fds[0], libc::F_GETFL);
        libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK);
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let mut chunk = [0u8; 16];
        match read_end.read(&mut chunk) {
            // EOF: Xvfb exited without binding a display.
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    match String::from_utf8_lossy(&buf[..pos]).trim().parse::<u32>() {
                        Ok(num) => {
                            return Some(XvfbServer {
                                child,
                                display: format!(":{}", num),
                                auth_file,
                            });
                        }
                        Err(_) => break,
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    cleanup_auth(&auth_file);
    None
}

#[derive(Clone)]
pub struct LaunchOptions {
    pub headless: bool,
    pub executable_path: Option<String>,
    /// Chrome proxy address; trailing slashes are removed except for scheme delimiters.
    pub proxy: Option<String>,
    pub proxy_bypass: Option<String>,
    pub proxy_username: Option<String>,
    pub proxy_password: Option<String>,
    pub profile: Option<String>,
    pub args: Vec<String>,
    pub allow_file_access: bool,
    pub extensions: Option<Vec<String>>,
    pub storage_state: Option<String>,
    pub user_agent: Option<String>,
    pub ignore_https_errors: bool,
    pub ca_cert: Option<String>,
    pub(crate) ca_bundle: Option<CaBundle>,
    pub(crate) ca_cert_digest: Option<[u8; 32]>,
    pub(crate) prepared_nss_home: Option<PreparedNssHome>,
    pub color_scheme: Option<String>,
    pub download_path: Option<String>,
    /// Hide native scrollbars in headless Chromium screenshots by launching
    /// Chrome with `--hide-scrollbars`.
    pub hide_scrollbars: bool,
    /// Keep native smooth scrolling enabled instead of launching with
    /// `--disable-smooth-scrolling` (or `general.smoothScroll = false` on Firefox).
    pub smooth_scrolling: bool,
    /// Initial viewport dimensions used for `--window-size` so the content
    /// area matches the desired viewport from the start.
    pub viewport_size: Option<(u32, u32)>,
    /// When true, omit `--password-store=basic` and `--use-mock-keychain` so
    /// Chrome uses the real system keychain. Set automatically when launching
    /// with a copied Chrome profile.
    pub use_real_keychain: bool,
    /// Enable WebGPU in environments where Chrome does not expose it by
    /// default (headless, GPU-less containers, blocklisted GPUs). On Linux
    /// this routes WebGPU through SwiftShader's software Vulkan with software
    /// compositing so it works without a GPU or display.
    pub webgpu: bool,
    /// Enable Chrome's experimental WebMCP implementation for agent-browser
    /// managed sessions. Enabled by default and disabled with `--no-webmcp`.
    pub webmcp: bool,
    /// Disable automatic Xvfb for headed launches on displayless Linux
    /// hosts (AGENT_BROWSER_NO_XVFB). Carried as a launch option so the
    /// CLI's current environment wins over the env a long-lived daemon was
    /// spawned with.
    pub no_xvfb: bool,
    /// Restrict WebRTC to proxied transports so direct UDP cannot bypass the
    /// HTTP domain filter. Enabled automatically with `--allowed-domains`.
    pub restrict_webrtc: bool,
}

impl LaunchOptions {
    /// Whether Chrome will actually run headless after applying launch rules.
    ///
    /// Extensions force headed mode because Chrome does not inject their
    /// content scripts under `--headless=new`.
    pub(crate) fn effectively_headless(&self) -> bool {
        self.headless
            && !self
                .extensions
                .as_ref()
                .is_some_and(|exts| !exts.is_empty())
    }
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            headless: true,
            executable_path: None,
            proxy: None,
            proxy_bypass: None,
            proxy_username: None,
            proxy_password: None,
            profile: None,
            args: Vec::new(),
            allow_file_access: false,
            extensions: None,
            storage_state: None,
            user_agent: None,
            ignore_https_errors: false,
            ca_cert: None,
            ca_bundle: None,
            ca_cert_digest: None,
            prepared_nss_home: None,
            color_scheme: None,
            download_path: None,
            hide_scrollbars: true,
            smooth_scrolling: false,
            viewport_size: None,
            use_real_keychain: false,
            webgpu: false,
            webmcp: true,
            no_xvfb: false,
            restrict_webrtc: false,
        }
    }
}

struct ChromeArgs {
    args: Vec<String>,
    user_data_dir: PathBuf,
    temp_user_data_dir: Option<PathBuf>,
}

fn build_chrome_args(options: &LaunchOptions) -> Result<ChromeArgs, String> {
    build_chrome_args_in(options, is_inside_macos_sandbox())
}

/// Builds the launch argv with the macOS sandbox state passed in, so the
/// sandbox switch can be asserted on every platform.
fn build_chrome_args_in(
    options: &LaunchOptions,
    inside_macos_sandbox: bool,
) -> Result<ChromeArgs, String> {
    // Chrome only honors the last --enable-features switch on the command
    // line, so every feature must be collected into a single flag.
    let mut enable_features: Vec<String> = vec![
        "NetworkService".to_string(),
        "NetworkServiceInProcess".to_string(),
    ];
    if options.webmcp {
        enable_features.push("WebMCP".to_string());
        enable_features.push("WebMCPTesting".to_string());
        enable_features.push("DevToolsWebMCPSupport".to_string());
    }
    if options.webgpu && cfg!(target_os = "linux") {
        enable_features.push("Vulkan".to_string());
    }

    // User-supplied --enable-features values are merged into that single
    // flag too: appending them as a second switch would silently clobber
    // the preset's features (e.g. drop the WebGPU preset's Vulkan). To turn
    // a preset feature off, pass --disable-features=<name>, which Chrome
    // resolves as disabled.
    let mut user_args: Vec<String> = Vec::new();
    for arg in &options.args {
        if let Some(values) = arg.strip_prefix("--enable-features=") {
            for feature in values.split(',').map(str::trim).filter(|f| !f.is_empty()) {
                if !enable_features.iter().any(|f| f == feature) {
                    enable_features.push(feature.to_string());
                }
            }
        } else {
            user_args.push(arg.clone());
        }
    }

    let mut args = vec![
        "--remote-debugging-port=0".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-backgrounding-occluded-windows".to_string(),
        "--disable-renderer-backgrounding".to_string(),
        "--disable-component-update".to_string(),
        "--disable-default-apps".to_string(),
        "--disable-hang-monitor".to_string(),
        "--disable-popup-blocking".to_string(),
        "--disable-prompt-on-repost".to_string(),
        "--disable-sync".to_string(),
        "--disable-features=Translate".to_string(),
        format!("--enable-features={}", enable_features.join(",")),
        "--metrics-recording-only".to_string(),
    ];

    if !options.smooth_scrolling {
        args.push("--disable-smooth-scrolling".to_string());
    }

    if options.webgpu {
        // WebGPU is not exposed in headless or GPU-blocklisted environments
        // unless explicitly enabled.
        args.push("--enable-unsafe-webgpu".to_string());
        if cfg!(target_os = "linux") {
            // Route WebGPU through SwiftShader's software Vulkan and disable
            // Vulkan surface presentation (software compositing). This
            // combination produces real pixels in GPU-less containers and CI;
            // hardware-Vulkan users can override via --args (later switches
            // win). macOS and Windows use the hardware Metal/D3D backends.
            args.push("--use-angle=vulkan".to_string());
            args.push("--use-vulkan=swiftshader".to_string());
            args.push("--use-webgpu-adapter=swiftshader".to_string());
            args.push("--disable-vulkan-surface".to_string());
        }
    }

    if !options.use_real_keychain {
        args.push("--password-store=basic".to_string());
        args.push("--use-mock-keychain".to_string());
    }

    let effectively_headless = options.effectively_headless();

    // Extensions require headed mode in native Chrome (content scripts are not
    // injected in headless mode).  Skip --headless when extensions are loaded.
    if effectively_headless {
        args.push("--headless=new".to_string());
        // Linux paints native scrollbars into viewport screenshots unless
        // Chrome is launched with this flag. `--hide-scrollbars` is
        // presence-based, so agent-browser exposes --hide-scrollbars false
        // as the public opt-out instead of forwarding a fake inverse switch.
        if options.hide_scrollbars {
            args.push("--hide-scrollbars".to_string());
        }
        // Enable SwiftShader software rendering in headless mode.  This
        // prevents silent crashes in environments where GPU drivers are
        // missing or restricted (VMs, containers, some cloud machines)
        // while preserving WebGL support.  Playwright uses the same flag.
        args.push("--enable-unsafe-swiftshader".to_string());
    }

    if let Some(ref proxy) = options.proxy {
        let trimmed = proxy.trim_end_matches('/');
        let server = if trimmed.is_empty() || proxy.ends_with("://") {
            proxy.as_str()
        } else {
            trimmed
        };
        args.push(format!("--proxy-server={}", server));
    }

    if let Some(ref bypass) = options.proxy_bypass {
        args.push(format!("--proxy-bypass-list={}", bypass));
    }

    let (user_data_dir, temp_user_data_dir) = if let Some(ref profile) = options.profile {
        let expanded = expand_tilde(profile);
        let dir = PathBuf::from(&expanded);
        args.push(format!("--user-data-dir={}", expanded));
        (dir, None)
    } else {
        let dir =
            std::env::temp_dir().join(format!("agent-browser-chrome-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to create temp profile dir: {}", e))?;
        args.push(format!("--user-data-dir={}", dir.display()));
        (dir.clone(), Some(dir))
    };

    if options.ignore_https_errors {
        args.push("--ignore-certificate-errors".to_string());
    }

    if options.allow_file_access {
        args.push("--allow-file-access-from-files".to_string());
        args.push("--allow-file-access".to_string());
    }

    if let Some(ref exts) = options.extensions {
        if !exts.is_empty() {
            let ext_list = exts.join(",");
            args.push(format!("--load-extension={}", ext_list));
            args.push(format!("--disable-extensions-except={}", ext_list));
        }
    }

    let has_window_size = options
        .args
        .iter()
        .any(|a| a.starts_with("--start-maximized") || a.starts_with("--window-size="));

    if !has_window_size && effectively_headless {
        let (w, h) = options.viewport_size.unwrap_or((1280, 720));
        args.push(format!("--window-size={},{}", w, h));
    }

    args.extend(user_args);

    if options.restrict_webrtc {
        // Domain-restricted sessions must not leak through native WebRTC.
        // Ordinary sessions retain their policy choice; Poppy admission checks
        // for an explicit safe launch policy before allowing a join.
        args.retain(|arg| webrtc_policy_value(arg).is_none());
        let policy_index = args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(args.len());
        args.insert(
            policy_index,
            "--webrtc-ip-handling-policy=disable_non_proxied_udp".to_string(),
        );
    }

    if should_disable_sandbox_in(&args, inside_macos_sandbox) {
        // A bare `--` ends the switches Chrome parses, so the flag has to land
        // before it to take effect.
        let index = args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(args.len());
        args.insert(index, "--no-sandbox".to_string());
        log_no_sandbox_added(inside_macos_sandbox);
    }

    if should_disable_dev_shm(&args) {
        args.push("--disable-dev-shm-usage".to_string());
    }

    Ok(ChromeArgs {
        args,
        user_data_dir,
        temp_user_data_dir,
    })
}

/// Chromium accepts both single- and double-dash switches. A bare policy
/// switch has an empty value and must not count as confinement.
fn webrtc_policy_value(arg: &str) -> Option<&str> {
    let switch = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
    #[cfg(windows)]
    let switch = switch.or_else(|| arg.strip_prefix('/'));
    let switch = switch?;
    let (name, value) = switch.split_once('=').unwrap_or((switch, ""));
    (name == "webrtc-ip-handling-policy").then_some(value)
}

/// Confirms confinement from the final argv of an owned Chrome, not from
/// mutable session settings or profile preferences. Conflicting policies fail
/// closed. Switches after the end-of-options marker cannot establish safety.
pub(crate) fn has_confined_webrtc(args: &[String]) -> bool {
    let mut policies = args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .filter_map(|arg| webrtc_policy_value(arg));
    policies.next() == Some("disable_non_proxied_udp")
        && policies.all(|value| value == "disable_non_proxied_udp")
}

#[cfg(target_os = "linux")]
pub(crate) fn prepare_nss_home(ca_cert: &CaBundle) -> Result<PreparedNssHome, String> {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let home = std::env::temp_dir().join(format!("agent-browser-nss-{}", uuid::Uuid::new_v4()));
    let pki_dir = home.join(".local/share/pki");
    let db_dir = pki_dir.join("nssdb");

    let result = (|| {
        std::fs::create_dir_all(&db_dir)
            .map_err(|e| format!("Failed to create temporary CA trust store: {e}"))?;
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Failed to secure temporary CA trust store: {e}"))?;
        symlink(".local/share/pki", home.join(".pki"))
            .map_err(|e| format!("Failed to configure temporary CA trust store: {e}"))?;

        let db = format!("sql:{}", db_dir.display());
        run_certutil(
            &["-N", "--empty-password", "-d", &db],
            "initialize the NSS database",
        )?;

        for (index, cert) in ca_cert.certificates().iter().enumerate() {
            let cert_path = home.join(format!("ca-{index}.der"));
            std::fs::write(&cert_path, cert.as_ref())
                .map_err(|e| format!("Failed to stage CA certificate for import: {e}"))?;
            std::fs::set_permissions(&cert_path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("Failed to secure staged CA certificate: {e}"))?;
            let nickname = format!("agent-browser-ca-{index}");
            let cert_path_arg = cert_path.display().to_string();
            let import_result = run_certutil(
                &[
                    "-A",
                    "-d",
                    &db,
                    "-t",
                    "C,,",
                    "-n",
                    &nickname,
                    "-i",
                    &cert_path_arg,
                ],
                "import the CA certificate",
            );
            let _ = std::fs::remove_file(&cert_path);
            import_result?;
        }

        Ok(())
    })();

    if let Err(error) = result {
        let _ = std::fs::remove_dir_all(&home);
        return Err(error);
    }

    Ok(PreparedNssHome {
        inner: Arc::new(PreparedNssHomeInner { path: home }),
    })
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn prepare_nss_home(_ca_cert: &CaBundle) -> Result<PreparedNssHome, String> {
    Err("--ca-cert is currently supported only on Linux".to_string())
}

fn resolve_prepared_nss_home(options: &LaunchOptions) -> Result<Option<PreparedNssHome>, String> {
    if let Some(home) = options.prepared_nss_home.clone() {
        return Ok(Some(home));
    }

    let ca_bundle = match options.ca_bundle.clone() {
        Some(bundle) => Some(bundle),
        None => options
            .ca_cert
            .as_deref()
            .map(crate::ca_bundle::load)
            .transpose()?,
    };

    ca_bundle.as_ref().map(prepare_nss_home).transpose()
}

#[cfg(target_os = "linux")]
fn run_certutil(args: &[&str], action: &str) -> Result<(), String> {
    let output = Command::new("certutil").args(args).output().map_err(|e| {
        format!(
            "Failed to {action}: could not run certutil ({e}). Run agent-browser install --with-deps, or install libnss3-tools on Debian/Ubuntu or nss-tools on RPM Linux."
        )
    })?;
    if output.status.success() {
        return Ok(());
    }

    let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if detail.is_empty() {
        Err(format!(
            "Failed to {action}: certutil exited with {}. Run agent-browser install --with-deps, or repair libnss3-tools on Debian/Ubuntu or nss-tools on RPM Linux.",
            output.status
        ))
    } else {
        Err(format!("Failed to {action}: {detail}"))
    }
}

fn terminate_launched_chrome(child: &mut Child) {
    let _ = child.kill();
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
    #[cfg(windows)]
    let _ = child.wait_for_job_empty(Duration::from_secs(5));
}

#[cfg(unix)]
const TEMP_PROFILE_PREFIXES: [&str; 2] = ["agent-browser-chrome-", "agent-browser-profile-"];
#[cfg(unix)]
const STALE_PROFILE_MIN_AGE: Duration = Duration::from_secs(2 * 60 * 60);
#[cfg(unix)]
const STALE_PROFILE_MAX_PER_SWEEP: usize = 50;

/// What the sweep makes of a temp directory entry. Only `Stale` is removed:
/// `Active` has a live Chrome on its `SingletonLock`, `Recent` may belong to a
/// launch still starting, and `Skip` is not a temp profile or cannot be judged.
#[cfg(unix)]
#[derive(Debug, PartialEq)]
enum TempProfileState {
    Stale,
    Active,
    Recent,
    Skip,
}

/// Starts removing temp profiles in `root` left by daemons that died before
/// `ChromeProcess::drop` ran. Runs on a detached thread so no launch waits on
/// recursive deletes, and returns `None` when that thread cannot start.
#[cfg(unix)]
fn spawn_stale_temp_profile_sweep(
    root: PathBuf,
    min_age: Duration,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("temp-profile-sweep".into())
        .spawn(move || sweep_stale_temp_profiles(&root, min_age))
        .ok()
}

/// Removes temp profiles in `root` left by daemons that died before
/// `ChromeProcess::drop` ran, at most `STALE_PROFILE_MAX_PER_SWEEP` per call.
#[cfg(unix)]
fn sweep_stale_temp_profiles(root: &Path, min_age: Duration) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let _ = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| classify_temp_profile(path, min_age) == TempProfileState::Stale)
        .filter(|path| std::fs::remove_dir_all(path).is_ok())
        .take(STALE_PROFILE_MAX_PER_SWEEP)
        .count();
}

/// Decides the state of one temp directory entry. Only `<prefix><uuid>` names
/// are ours; the `SingletonLock` symlink (`<hostname>-<pid>`) shows a running Chrome.
#[cfg(unix)]
fn classify_temp_profile(path: &Path, min_age: Duration) -> TempProfileState {
    let is_temp_profile = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| {
            TEMP_PROFILE_PREFIXES
                .iter()
                .find_map(|p| name.strip_prefix(p))
        })
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
    let age = std::fs::symlink_metadata(path)
        .ok()
        .filter(|meta| is_temp_profile && meta.is_dir())
        .and_then(|meta| meta.modified().ok()?.elapsed().ok());
    let Some(age) = age else {
        return TempProfileState::Skip;
    };
    if age < min_age {
        return TempProfileState::Recent;
    }
    match std::fs::read_link(path.join("SingletonLock")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => TempProfileState::Stale,
        Err(_) => TempProfileState::Skip,
        Ok(target) => match local_lock_pid(&target.to_string_lossy()) {
            Some(pid) if crate::connection::is_pid_alive(pid) => TempProfileState::Active,
            Some(_) => TempProfileState::Stale,
            None => TempProfileState::Skip,
        },
    }
}

/// Returns the pid in a `SingletonLock` target when this host wrote it.
#[cfg(unix)]
fn local_lock_pid(target: &str) -> Option<u32> {
    let (host, pid) = target.rsplit_once('-')?;
    let pid = pid.parse::<i32>().ok().filter(|pid| *pid > 0)?;
    (host == local_hostname()?).then_some(pid as u32)
}

#[cfg(unix)]
fn local_hostname() -> Option<String> {
    let mut buf = [0 as libc::c_char; 257];
    if unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len() - 1) } != 0 {
        return None;
    }
    let name = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    Some(name.to_string_lossy().into_owned())
}

/// Time each launch attempt may wait for Chrome to publish a DevTools endpoint,
/// in order: a slow cold start still succeeds, and a start that never answers is
/// killed and retried with more time.
const CHROME_STARTUP_ATTEMPTS: [Duration; 2] = [Duration::from_secs(12), Duration::from_secs(18)];

/// Total time a cold start may spend: profile preparation, the launch attempts,
/// then the CDP dial and target setup that follow. The client sizes its read
/// timeout from this, so a wedged start still answers in time.
pub(crate) const CHROME_STARTUP_BUDGET: Duration = Duration::from_secs(30);

/// Pause between launch attempts.
const CHROME_STARTUP_RETRY_DELAY: Duration = Duration::from_millis(500);

/// How often the readiness wait checks the endpoint file and the process.
const CHROME_READINESS_POLL: Duration = Duration::from_millis(50);

/// How long to keep polling for a DevTools endpoint after Chrome exits with
/// status 0. On Windows, the launcher process can exit 0 after handing off to
/// a relaunched browser process in the same job object before
/// DevToolsActivePort is written (#1710). Non-Windows platforms do not use a
/// job object to track relaunched descendants, so exit 0 fails fast there.
#[cfg(windows)]
const EXIT_ZERO_ENDPOINT_GRACE: Duration = Duration::from_secs(10);
#[cfg(not(windows))]
const EXIT_ZERO_ENDPOINT_GRACE: Duration = Duration::ZERO;

/// Prefix Chrome writes to stderr once the DevTools endpoint is listening.
const DEVTOOLS_LISTENING_PREFIX: &str = "DevTools listening on ";

/// Chrome stderr lines kept for launch diagnostics.
const STDERR_TAIL_LINES: usize = 64;

/// Time the failure path waits for the stderr reader to flush before reporting.
const STDERR_DRAIN_GRACE: Duration = Duration::from_millis(200);

/// Launches Chrome and waits for its DevTools endpoint until `deadline`, which
/// also covers the profile copy this launch needs first.
pub fn launch_chrome(
    options: &LaunchOptions,
    deadline: std::time::Instant,
) -> Result<ChromeProcess, String> {
    let chrome_path = match &options.executable_path {
        Some(p) => PathBuf::from(p),
        None => find_chrome().ok_or_else(|| {
            let cache_dir = crate::install::get_browsers_dir();
            format!(
                "engine_not_installed: Chrome not found. Checked:\n  \
                 - agent-browser cache: {}\n  \
                 - System Chrome installations\n  \
                 - Puppeteer browser cache\n  \
                 - Playwright browser cache\n\
                 Run `agent-browser install` to download Chrome, or use --executable-path.",
                cache_dir.display()
            )
        })?,
    };

    #[cfg(unix)]
    let _ = spawn_stale_temp_profile_sweep(std::env::temp_dir(), STALE_PROFILE_MIN_AGE);

    // Profile name preprocessing: if --profile is a Chrome profile name (not a
    // path), resolve it to a directory, copy the profile to a temp dir, and
    // rewrite options so the retry loop uses the copied profile.
    let mut resolved_options: Option<LaunchOptions> = None;
    let mut profile_temp_dir: Option<PathBuf> = None;

    if let Some(ref profile) = options.profile {
        if is_chrome_profile_name(profile) {
            let user_data_dir = find_chrome_user_data_dir().ok_or_else(|| {
                "No Chrome user data directory found. Cannot resolve profile name.\n\
                 If you meant a directory path, use a full path (e.g., /path/to/profile)."
                    .to_string()
            })?;
            let resolved = resolve_chrome_profile(&user_data_dir, profile)?;
            let temp_path = copy_chrome_profile(&user_data_dir, &resolved, deadline)?;
            // `temp_path` is a launcher-owned copy, so seeding its copied
            // Preferences never touches the user's real Chrome profile.
            let profile_arg = format!("--profile-directory={}", resolved);
            prepare_profile_preferences(&temp_path, std::slice::from_ref(&profile_arg));

            let mut opts = options.clone();
            opts.profile = Some(temp_path.display().to_string());
            opts.use_real_keychain = true;
            opts.args.push(profile_arg);
            profile_temp_dir = Some(temp_path);
            resolved_options = Some(opts);
        }
    }

    let effective_options = resolved_options.as_ref().unwrap_or(options);

    let max_attempts = CHROME_STARTUP_ATTEMPTS.len();
    let mut last_err = String::new();

    for (attempt, attempt_budget) in CHROME_STARTUP_ATTEMPTS.into_iter().enumerate() {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let budget = attempt_budget.min(remaining);
        if budget.is_zero() {
            break;
        }
        match try_launch_chrome(&chrome_path, effective_options, budget) {
            Ok(mut process) => {
                // Transfer profile temp dir ownership to ChromeProcess for cleanup on Drop.
                // The try_launch_chrome temp_user_data_dir is None here because we set profile
                // to the temp path (treated as a user-supplied path, no second temp dir).
                if let Some(ref dir) = profile_temp_dir {
                    process.temp_user_data_dir = Some(dir.clone());
                }
                return Ok(process);
            }
            Err(e) => {
                let missing = error_code::declared_code(&e) == Some("engine_not_installed");
                last_err = e;
                if missing {
                    break;
                }
                if attempt + 1 < max_attempts {
                    // Use write! instead of eprintln! to avoid panicking
                    // if the daemon's stderr pipe is broken (parent dropped it).
                    let _ = writeln!(
                        std::io::stderr(),
                        "[chrome] Launch attempt {}/{} failed, retrying in {:?}...",
                        attempt + 1,
                        max_attempts,
                        CHROME_STARTUP_RETRY_DELAY
                    );
                    std::thread::sleep(CHROME_STARTUP_RETRY_DELAY);
                }
            }
        }
    }

    // All retries failed: clean up profile temp dir if we created one
    if let Some(ref dir) = profile_temp_dir {
        remove_temp_dir_with_retries(dir, "temp profile");
    }

    if last_err.is_empty() {
        last_err = "Chrome launch timed out before starting".to_string();
    }
    Err(error_code::ensure_code(last_err, "driver_failed_to_start"))
}

fn try_launch_chrome(
    chrome_path: &Path,
    options: &LaunchOptions,
    startup_budget: Duration,
) -> Result<ChromeProcess, String> {
    try_launch_chrome_with_seed(chrome_path, options, cfg!(windows), startup_budget)
}

fn try_launch_chrome_with_seed(
    chrome_path: &Path,
    options: &LaunchOptions,
    seed_local_state: bool,
    startup_budget: Duration,
) -> Result<ChromeProcess, String> {
    let ChromeArgs {
        args,
        user_data_dir,
        temp_user_data_dir,
    } = build_chrome_args(options)?;

    let cleanup_temp_dir = |dir: &Option<PathBuf>| {
        if let Some(ref d) = dir {
            remove_temp_dir_with_retries(d, "temp profile");
        }
    };

    if seed_local_state {
        if let Err(error) = prepare_profile_local_state(&user_data_dir) {
            cleanup_temp_dir(&temp_user_data_dir);
            return Err(error);
        }
    }

    // Disable Chrome's speculative preloading (`NETWORK_PREDICTION_NEVER`) on
    // launcher-owned temporary profiles so speculation-rules prefetch/prerender
    // cannot bypass `Fetch.enable` network guards during Poppy joins. Named
    // Chrome profiles copied to a temp dir are seeded when copied; persistent
    // user `--profile` directories are never mutated.
    if temp_user_data_dir.is_some() && !args_override_user_data_dir(&options.args) {
        prepare_profile_preferences(&user_data_dir, &args);
    }

    // Mitigate stale DevToolsActivePort risk (e.g., previous crash left it behind).
    // Puppeteer does similar cleanup before spawning.
    let _ = std::fs::remove_file(user_data_dir.join("DevToolsActivePort"));

    #[cfg(target_os = "linux")]
    let temp_nss_home = match resolve_prepared_nss_home(options) {
        Ok(home) => home,
        Err(error) => {
            cleanup_temp_dir(&temp_user_data_dir);
            return Err(error);
        }
    };
    #[cfg(not(target_os = "linux"))]
    let temp_nss_home: Option<PreparedNssHome> = None;

    #[cfg(target_os = "linux")]
    let xvfb = maybe_start_xvfb(options);

    #[cfg(not(windows))]
    let mut cmd = Command::new(chrome_path);
    #[cfg(not(windows))]
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    // Scope the virtual display and its auth cookie to the Chrome child;
    // the daemon's own environment is left untouched.
    #[cfg(target_os = "linux")]
    if let Some(ref x) = xvfb {
        cmd.env("DISPLAY", &x.display);
        cmd.env("XAUTHORITY", &x.auth_file);
    }
    #[cfg(target_os = "linux")]
    if let Some(ref home) = temp_nss_home {
        cmd.env("HOME", home.path());
        cmd.env("XDG_DATA_HOME", home.path().join(".local/share"));
    }

    // Place Chrome in its own process group so we can kill the entire tree
    // (main process + GPU/renderer/utility/crashpad helpers) with a single
    // killpg(), preventing orphaned processes (issue #1113).
    //
    // NOTE: Do NOT use PR_SET_PDEATHSIG here. Chrome is spawned via
    // tokio::task::spawn_blocking, and PR_SET_PDEATHSIG fires when the
    // *thread* that forked the child exits, not the process. Tokio reaps
    // idle blocking threads after ~10s, which kills Chrome (issue #1157).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: pre_exec runs between fork() and exec() in the child.
        // setpgid is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    #[cfg(not(windows))]
    let spawned = cmd.spawn();
    #[cfg(windows)]
    let spawned = Child::spawn(chrome_path, &args, options.effectively_headless());
    let mut child = spawned.map_err(|e| {
        cleanup_temp_dir(&temp_user_data_dir);
        if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "engine_not_installed: Chrome not found at {:?}: {}",
                chrome_path, e
            )
        } else {
            format!("Failed to launch Chrome at {:?}: {}", chrome_path, e)
        }
    })?;

    let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
    let (ws_tx, ws_rx) = mpsc::channel();
    let stderr: Option<Box<dyn Read + Send>> = child.stderr.take().map(|s| Box::new(s) as _);
    spawn_chrome_stderr_reader(stderr, ws_tx, stderr_tail.clone());

    let deadline = std::time::Instant::now() + startup_budget;
    let ws_url = match wait_for_devtools_endpoint(&mut child, &user_data_dir, &ws_rx, deadline) {
        Ok(url) => url,
        Err(error) => {
            terminate_launched_chrome(&mut child);
            let tail = collect_stderr_tail(&ws_rx, &stderr_tail, STDERR_DRAIN_GRACE);
            cleanup_temp_dir(&temp_user_data_dir);
            return Err(chrome_launch_error(
                &error,
                &tail,
                sandboxed_chrome(chrome_path, &args),
            ));
        }
    };

    #[cfg(unix)]
    let pgid = {
        let pid = child.id() as i32;
        // The child called setpgid(0,0) via process_group(0), so its PGID
        // equals its own PID.
        Some(pid)
    };

    Ok(ChromeProcess {
        child,
        ws_url,
        temp_user_data_dir,
        temp_nss_home,
        #[cfg(unix)]
        pgid,
        launch_args: args,
        #[cfg(target_os = "linux")]
        xvfb,
    })
}

/// Reads Chrome stderr for the life of the process, so a full pipe can never
/// block Chrome. The DevTools URL goes to `ws_tx` and the last lines stay in
/// `tail` for launch diagnostics.
fn spawn_chrome_stderr_reader(
    stderr: Option<Box<dyn Read + Send>>,
    ws_tx: mpsc::Sender<String>,
    tail: Arc<Mutex<VecDeque<String>>>,
) {
    let Some(stderr) = stderr else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("chrome-stderr-drain".into())
        .spawn(move || {
            for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                let line = String::from_utf8_lossy(&line);
                if let Some(url) = line.strip_prefix(DEVTOOLS_LISTENING_PREFIX) {
                    let _ = ws_tx.send(url.trim().to_string());
                }
                let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
                if tail.len() == STDERR_TAIL_LINES {
                    tail.pop_front();
                }
                tail.push_back(line.trim_end_matches('\r').to_string());
            }
        });
}

/// Waits briefly for the stderr reader to finish, then snapshots its tail.
///
/// The reader is never joined outright: a killed tree can leave a helper
/// holding the pipe, and a diagnostic wait must not become the hang itself.
fn collect_stderr_tail(
    ws_rx: &mpsc::Receiver<String>,
    tail: &Arc<Mutex<VecDeque<String>>>,
    grace: Duration,
) -> Vec<String> {
    let deadline = std::time::Instant::now() + grace;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match ws_rx.recv_timeout(remaining.min(CHROME_READINESS_POLL)) {
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    tail.lock()
        .map(|tail| tail.iter().cloned().collect())
        .unwrap_or_default()
}

/// Waits for Chrome to publish its DevTools endpoint, bounded by `deadline`.
///
/// The endpoint comes from DevToolsActivePort or from the stderr line the
/// reader forwards. A silent launch is reported at the deadline instead of
/// blocking on a pipe, so a wedged Chrome cannot outlast the caller.
fn wait_for_devtools_endpoint(
    child: &mut Child,
    user_data_dir: &Path,
    ws_rx: &mpsc::Receiver<String>,
    deadline: std::time::Instant,
) -> Result<String, String> {
    let mut exit_status: Option<std::process::ExitStatus> = None;
    wait_for_devtools_endpoint_with(
        ws_rx,
        deadline,
        CHROME_READINESS_POLL,
        EXIT_ZERO_ENDPOINT_GRACE,
        || read_devtools_active_port(user_data_dir),
        || {
            let status = match exit_status {
                Some(s) => s,
                None => match child.try_wait()? {
                    Some(s) => {
                        exit_status = Some(s);
                        s
                    }
                    None => return Ok(None),
                },
            };
            #[cfg(windows)]
            let job_empty = status.success() && matches!(child.active_job_processes(), Ok(0));
            #[cfg(not(windows))]
            let job_empty = true;
            Ok(Some((status, job_empty)))
        },
    )
}

fn wait_for_devtools_endpoint_with(
    ws_rx: &mpsc::Receiver<String>,
    deadline: std::time::Instant,
    poll_interval: Duration,
    exit_zero_grace: Duration,
    mut read_port: impl FnMut() -> Option<(u16, String)>,
    mut try_wait: impl FnMut() -> std::io::Result<Option<(std::process::ExitStatus, bool)>>,
) -> Result<String, String> {
    let mut stderr_closed = false;
    let mut exit_zero_deadline: Option<std::time::Instant> = None;
    loop {
        let active_deadline = exit_zero_deadline.map_or(deadline, |grace| deadline.min(grace));
        let remaining = active_deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            if !stderr_closed {
                if let Ok(url) = ws_rx.try_recv() {
                    return Ok(url);
                }
            }
            if let Some((port, ws_path)) = read_port() {
                return Ok(format!("ws://127.0.0.1:{}{}", port, ws_path));
            }
            return if exit_zero_deadline.is_some() {
                Err("Chrome exited early (exit code: 0) without a DevTools endpoint".to_string())
            } else {
                Err("Timeout waiting for the Chrome DevTools endpoint".to_string())
            };
        }

        if stderr_closed {
            std::thread::sleep(remaining.min(poll_interval));
        } else {
            match ws_rx.recv_timeout(remaining.min(poll_interval)) {
                Ok(url) => return Ok(url),
                Err(mpsc::RecvTimeoutError::Disconnected) => stderr_closed = true,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }

        if let Some((port, ws_path)) = read_port() {
            return Ok(format!("ws://127.0.0.1:{}{}", port, ws_path));
        }

        if let Ok(Some((status, job_empty))) = try_wait() {
            let entering_grace = exit_zero_deadline.is_none();
            if status.success() && !exit_zero_grace.is_zero() && !job_empty {
                if entering_grace {
                    // Drain any endpoint published before we observed the exit.
                    if !stderr_closed {
                        match ws_rx.try_recv() {
                            Ok(url) => return Ok(url),
                            Err(mpsc::TryRecvError::Disconnected) => stderr_closed = true,
                            Err(mpsc::TryRecvError::Empty) => {}
                        }
                    }
                    if let Some((port, ws_path)) = read_port() {
                        return Ok(format!("ws://127.0.0.1:{}{}", port, ws_path));
                    }
                    exit_zero_deadline =
                        Some(deadline.min(std::time::Instant::now() + exit_zero_grace));
                }
                continue;
            }
            // Drain any endpoint published before we observed the exit or job emptying.
            if !stderr_closed {
                if let Ok(url) = ws_rx.try_recv() {
                    return Ok(url);
                }
            }
            if let Some((port, ws_path)) = read_port() {
                return Ok(format!("ws://127.0.0.1:{}{}", port, ws_path));
            }
            if status.success() {
                return Err(
                    "Chrome exited early (exit code: 0) without a DevTools endpoint".to_string(),
                );
            }
            let code = status
                .code()
                .map(|c| format!("{}", c))
                .unwrap_or_else(|| "unknown".to_string());
            return Err(format!(
                "Chrome exited early (exit code: {}) without a DevTools endpoint",
                code
            ));
        }
    }
}

/// Whether `arg` asks Chrome to run without its sandbox. Chromium accepts one or
/// two leading dashes and a bare or valued switch, so `-no-sandbox` and
/// `--no-sandbox=1` count as well.
fn is_no_sandbox_switch(arg: &str) -> bool {
    let switch = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
    let Some(switch) = switch else {
        return false;
    };
    let (name, _value) = switch.split_once('=').unwrap_or((switch, ""));
    name == "no-sandbox"
}

/// Whether `args` already ask Chrome to run without its sandbox. Chrome stops
/// parsing switches at a bare `--`, so anything after it is a positional
/// argument and a `--no-sandbox` there leaves the sandbox on.
fn has_no_sandbox_switch(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| is_no_sandbox_switch(arg))
}

/// Returns the Chrome binary when it was launched with its sandbox enabled,
/// so sandbox-specific hints only apply when the sandbox could have failed.
fn sandboxed_chrome<'a>(chrome_path: &'a Path, args: &[String]) -> Option<&'a Path> {
    (!has_no_sandbox_switch(args)).then_some(chrome_path)
}

/// Reports an automatic `--no-sandbox` under AGENT_BROWSER_DEBUG, so a silently
/// disabled browser sandbox can still be traced to its cause.
fn log_no_sandbox_added(inside_macos_sandbox: bool) {
    if std::env::var_os("AGENT_BROWSER_DEBUG").is_none() {
        return;
    }
    let reason = if inside_macos_sandbox {
        "agent-browser runs inside a macOS sandbox, which cannot nest Chrome's own"
    } else {
        "the launch environment does not support Chrome's sandbox"
    };
    let _ = writeln!(
        std::io::stderr(),
        "[chrome] adding --no-sandbox: {}",
        reason
    );
}

fn chrome_launch_error(
    message: &str,
    stderr_lines: &[String],
    sandboxed_chrome: Option<&Path>,
) -> String {
    format_chrome_launch_error(message, stderr_lines, || {
        sandboxed_chrome.and_then(apparmor_sandbox_hint)
    })
}

/// Builds the launch error. `sandbox_hint` is only called when the failure
/// looks sandbox-related (no stderr at all, or stderr mentioning the sandbox
/// or namespaces); its hint is placed before the generic `--no-sandbox` hint.
fn format_chrome_launch_error(
    message: &str,
    stderr_lines: &[String],
    sandbox_hint: impl FnOnce() -> Option<String>,
) -> String {
    let relevant: Vec<&String> = stderr_lines
        .iter()
        .filter(|l| {
            let lower = l.to_lowercase();
            lower.contains("error")
                || lower.contains("fatal")
                || lower.contains("sandbox")
                || lower.contains("namespace")
                || lower.contains("permission")
                || lower.contains("cannot")
                || lower.contains("failed")
                || lower.contains("abort")
        })
        .collect();

    if relevant.is_empty() {
        if stderr_lines.is_empty() {
            return format!(
                "{} (no stderr output from Chrome){}\nHint: try passing --args \"--no-sandbox\" if Chrome crashes silently in your environment",
                message,
                prefixed_hint(sandbox_hint())
            );
        }
        let last_lines: Vec<&String> = stderr_lines.iter().rev().take(5).collect();
        return format!(
            "{}\nChrome stderr (last {} lines):\n  {}",
            message,
            last_lines.len(),
            last_lines
                .into_iter()
                .rev()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("\n  ")
        );
    }

    let hint = if relevant.iter().any(|l| {
        let lower = l.to_lowercase();
        lower.contains("sandbox") || lower.contains("namespace")
    }) {
        format!(
            "{}\nHint: try --args \"--no-sandbox\" (required in containers, VMs, and some Linux setups)",
            prefixed_hint(sandbox_hint())
        )
    } else {
        String::new()
    };

    format!(
        "{}\nChrome stderr:\n  {}{}",
        message,
        relevant
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n  "),
        hint
    )
}

fn prefixed_hint(hint: Option<String>) -> String {
    hint.map(|h| format!("\nHint: {}", h)).unwrap_or_default()
}

/// When this sysctl reads 1, AppArmor only lets binaries covered by an AppArmor
/// profile create unprivileged user namespaces (Ubuntu 23.10+, per Chromium's
/// apparmor-userns-restrictions notes).
#[cfg(target_os = "linux")]
const APPARMOR_USERNS_SYSCTL: &str = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";

/// Returns a hint when the AppArmor user namespace restriction is the likely
/// reason the Chrome sandbox failed to start. Only the Chrome downloaded by
/// `agent-browser install` is flagged: no AppArmor profile covers it, while a
/// system-wide Google Chrome install usually is covered.
#[cfg(target_os = "linux")]
fn apparmor_sandbox_hint(chrome_path: &Path) -> Option<String> {
    let restricted = std::fs::read_to_string(APPARMOR_USERNS_SYSCTL)
        .map(|value| value.trim() == "1")
        .unwrap_or(false);
    let downloaded = chrome_path.starts_with(crate::install::get_browsers_dir());
    apparmor_sandbox_hint_for(restricted, downloaded, || {
        // Snap Chromium is left out on purpose: it has its own launch issues.
        find_linux_browser(
            LINUX_BROWSER_CANDIDATES
                .into_iter()
                .filter(|name| name.starts_with("google-chrome")),
        )
    })
}

#[cfg(not(target_os = "linux"))]
fn apparmor_sandbox_hint(_chrome_path: &Path) -> Option<String> {
    None
}

/// Decides the AppArmor hint from its inputs. `find_system_chrome` is only
/// called when the hint applies.
#[cfg(any(target_os = "linux", test))]
fn apparmor_sandbox_hint_for(
    restricted: bool,
    downloaded: bool,
    find_system_chrome: impl FnOnce() -> Option<PathBuf>,
) -> Option<String> {
    if !restricted || !downloaded {
        return None;
    }
    let cause = "AppArmor restricts unprivileged user namespaces on this system \
         (kernel.apparmor_restrict_unprivileged_userns=1), which likely blocks the sandbox \
         of the Chrome downloaded by `agent-browser install`.";
    Some(match find_system_chrome() {
        Some(path) => format!(
            "{} Use the system Chrome instead: --executable-path {} \
             (or set AGENT_BROWSER_EXECUTABLE_PATH)",
            cause,
            path.display()
        ),
        None => format!(
            "{} Install Google Chrome system-wide and pass it with --executable-path \
             (or set AGENT_BROWSER_EXECUTABLE_PATH)",
            cause
        ),
    })
}

/// Browser binaries looked up on PATH on Linux, in order of preference.
#[cfg(target_os = "linux")]
const LINUX_BROWSER_CANDIDATES: [&str; 6] = [
    "google-chrome",
    "google-chrome-stable",
    "chromium-browser",
    "chromium",
    "brave-browser",
    "brave-browser-stable",
];

/// Returns the first of `names` found on PATH.
#[cfg(target_os = "linux")]
fn find_linux_browser<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<PathBuf> {
    for name in names {
        if let Ok(output) = Command::new("which").arg(name).output() {
            if output.status.success() {
                let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !path.is_empty() {
                    return Some(PathBuf::from(path));
                }
            }
        }
    }
    None
}

/// Finds Chrome from the install cache, macOS Applications directories, or system paths.
pub fn find_chrome() -> Option<PathBuf> {
    // 1. Check Chrome downloaded by `agent-browser install`
    if let Some(p) = crate::install::find_installed_chrome() {
        return Some(p);
    }

    // If the cache directory exists but no Chrome was found, warn -- this
    // likely means the cache is corrupted or the directory layout is unexpected.
    let cache_dir = crate::install::get_browsers_dir();
    if cache_dir.exists() {
        let _ = writeln!(
            std::io::stderr(),
            "Warning: Chrome cache directory exists ({}) but no Chrome binary found inside. \
             Falling back to system Chrome. Run `agent-browser install` to re-download.",
            cache_dir.display()
        );
    }

    // 2. Check system-installed Chrome
    #[cfg(target_os = "macos")]
    {
        let home_applications = std::env::home_dir().map(|home| home.join("Applications"));
        if let Some(path) =
            find_macos_chrome(Path::new("/Applications"), home_applications.as_deref())
        {
            return Some(path);
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(path) = find_linux_browser(LINUX_BROWSER_CANDIDATES) {
            return Some(path);
        }
    }

    #[cfg(target_os = "windows")]
    {
        let candidates = [
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        ];
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let chrome = PathBuf::from(&local).join(r"Google\Chrome\Application\chrome.exe");
            if chrome.exists() {
                return Some(chrome);
            }
            let brave =
                PathBuf::from(&local).join(r"BraveSoftware\Brave-Browser\Application\brave.exe");
            if brave.exists() {
                return Some(brave);
            }
        }
        for c in &candidates {
            let p = PathBuf::from(c);
            if p.exists() {
                return Some(p);
            }
        }
    }

    // 3. Fallback: check Puppeteer / Playwright browser caches
    if let Some(p) = find_puppeteer_chrome() {
        return Some(p);
    }
    if let Some(p) = find_playwright_chromium() {
        return Some(p);
    }

    None
}

#[cfg(any(target_os = "macos", test))]
fn find_macos_chrome(
    system_applications: &Path,
    home_applications: Option<&Path>,
) -> Option<PathBuf> {
    let candidates = [
        "Google Chrome.app/Contents/MacOS/Google Chrome",
        "Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
        "Chromium.app/Contents/MacOS/Chromium",
        "Brave Browser.app/Contents/MacOS/Brave Browser",
    ];
    for applications in std::iter::once(system_applications).chain(home_applications) {
        for candidate in &candidates {
            let path = applications.join(candidate);
            if path.exists() {
                return Some(path);
            }
        }
    }
    None
}

pub fn read_devtools_active_port(user_data_dir: &Path) -> Option<(u16, String)> {
    let path = user_data_dir.join("DevToolsActivePort");
    let content = std::fs::read_to_string(&path).ok()?;
    let mut lines = content.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let ws_path = lines
        .next()
        .unwrap_or("/devtools/browser")
        .trim()
        .to_string();
    Some((port, ws_path))
}

pub async fn auto_connect_cdp() -> Result<String, String> {
    let user_data_dirs = get_chrome_user_data_dirs();

    for dir in &user_data_dirs {
        if let Some((port, ws_path)) = read_devtools_active_port(dir) {
            match resolve_cdp_from_active_port(port, &ws_path).await {
                Ok(ws_url) => return Ok(ws_url),
                // Chrome is alive and still showing the permission prompt.
                // Probing further would open another prompt (#1365).
                Err(ActivePortError::AwaitingApproval) => {
                    return Err(format!(
                        "Chrome is waiting for remote-debugging approval on port {}. Approve the prompt in Chrome and retry.",
                        port
                    ));
                }
                Err(ActivePortError::Unreachable(_)) => {}
            }
            // Port is dead — remove the stale file so future runs skip it.
            let stale = dir.join("DevToolsActivePort");
            let _ = std::fs::remove_file(&stale);
        }
    }

    // Fallback: probe common ports
    for port in [9222u16, 9229] {
        if let Ok(ws_url) = discover_cdp_url("127.0.0.1", port, None).await {
            return Ok(ws_url);
        }
    }

    Err("No running Chrome instance found. Launch Chrome with --remote-debugging-port or use --cdp.".to_string())
}

/// Resolve a CDP WebSocket URL from a DevToolsActivePort entry.
///
/// Tries the exact WebSocket path from DevToolsActivePort first (single
/// prompt on M144+), then falls back to legacy HTTP discovery for older
/// Chrome versions. This order avoids triggering duplicate remote-debugging
/// permission prompts (#1210, #1206).
async fn resolve_cdp_from_active_port(port: u16, ws_path: &str) -> Result<String, ActivePortError> {
    resolve_cdp_from_active_port_within(port, ws_path, AUTO_CONNECT_WS_VERIFY_TIMEOUT).await
}

#[derive(Debug, PartialEq)]
enum ActivePortError {
    /// The handshake stayed open past the timeout: Chrome is holding it for
    /// the remote-debugging permission prompt.
    AwaitingApproval,
    Unreachable(String),
}

async fn resolve_cdp_from_active_port_within(
    port: u16,
    ws_path: &str,
    timeout: Duration,
) -> Result<String, ActivePortError> {
    let ws_url = format!("ws://127.0.0.1:{}{}", port, ws_path);
    match verify_ws_endpoint(&ws_url, timeout).await {
        WsVerify::Live => return Ok(ws_url),
        WsVerify::TimedOut => return Err(ActivePortError::AwaitingApproval),
        WsVerify::Failed => {}
    }

    // Pre-M144 fallback: HTTP endpoints (/json/version, /json/list, etc.)
    if let Ok(ws_url) = discover_cdp_url("127.0.0.1", port, None).await {
        return Ok(ws_url);
    }

    Err(ActivePortError::Unreachable(format!(
        "Cannot connect to Chrome on port {}: both direct WebSocket and HTTP discovery failed",
        port
    )))
}

/// How long `--auto-connect` keeps the direct WebSocket handshake open.
/// Chrome 144+ holds the handshake while it shows the remote-debugging
/// permission prompt, so this must leave time to approve it (#1365). It stays
/// below the client's 30s read timeout (`connection::read_timeout_for`) so the
/// daemon answers before the client gives up and retries.
const AUTO_CONNECT_WS_VERIFY_TIMEOUT: Duration = Duration::from_secs(20);

enum WsVerify {
    Live,
    TimedOut,
    Failed,
}

/// Verify that a WebSocket endpoint is a live CDP server by sending
/// `Browser.getVersion` and checking for a valid response.
async fn verify_ws_endpoint(ws_url: &str, timeout: Duration) -> WsVerify {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let result = tokio::time::timeout(timeout, async {
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_url).await.ok()?;
        let cmd = r#"{"id":1,"method":"Browser.getVersion"}"#;
        ws.send(Message::Text(cmd.into())).await.ok()?;
        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Text(text) = msg {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    if v.get("id").and_then(|id| id.as_u64()) == Some(1) {
                        let _ = ws.close(None).await;
                        return Some(());
                    }
                }
            }
        }
        None
    })
    .await;
    match result {
        Ok(Some(())) => WsVerify::Live,
        Ok(None) => WsVerify::Failed,
        Err(_) => WsVerify::TimedOut,
    }
}

/// Returns the default Chrome user-data directory paths for the current platform.
/// Includes Chrome, Chrome Canary, Chromium, and Brave.
pub fn get_chrome_user_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::home_dir() {
            let base = home.join("Library/Application Support");
            for name in [
                "Google/Chrome",
                "Google/Chrome Canary",
                "Chromium",
                "BraveSoftware/Brave-Browser",
            ] {
                dirs.push(base.join(name));
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::home_dir() {
            let config = home.join(".config");
            for name in [
                "google-chrome",
                "google-chrome-unstable",
                "chromium",
                "BraveSoftware/Brave-Browser",
            ] {
                dirs.push(config.join(name));
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local);
            for name in [
                r"Google\Chrome\User Data",
                r"Google\Chrome SxS\User Data",
                r"Chromium\User Data",
                r"BraveSoftware\Brave-Browser\User Data",
            ] {
                dirs.push(base.join(name));
            }
        }
    }

    dirs
}

/// Returns true if the given string looks like a Chrome profile name rather than
/// a file path. A profile name contains no `/`, `\`, or `~` characters.
pub fn is_chrome_profile_name(s: &str) -> bool {
    !s.contains('/') && !s.contains('\\') && !s.contains('~')
}

/// Returns the first existing Chrome user-data directory that contains a
/// `Local State` file.
pub fn find_chrome_user_data_dir() -> Option<PathBuf> {
    get_chrome_user_data_dirs()
        .into_iter()
        .find(|dir| dir.join("Local State").is_file())
}

/// A Chrome profile entry parsed from `Local State`.
#[derive(Debug, Clone)]
pub struct ChromeProfile {
    /// The directory name (e.g., "Default", "Profile 1").
    pub directory: String,
    /// The user-visible display name (e.g., "Person 1").
    pub name: String,
}

/// Lists all Chrome profiles found in the given user-data directory by reading
/// the `Local State` JSON file. Returns an empty vec if the file is missing,
/// malformed, or lacks the expected `profile.info_cache` key.
pub fn list_chrome_profiles(user_data_dir: &Path) -> Vec<ChromeProfile> {
    let local_state_path = user_data_dir.join("Local State");
    let content = match std::fs::read_to_string(&local_state_path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let json: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let info_cache = match json.get("profile").and_then(|p| p.get("info_cache")) {
        Some(obj) if obj.is_object() => obj.as_object().unwrap(),
        _ => return Vec::new(),
    };

    let mut profiles: Vec<ChromeProfile> = info_cache
        .iter()
        .map(|(dir_name, info)| {
            let display_name = info
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or(dir_name)
                .to_string();
            ChromeProfile {
                directory: dir_name.clone(),
                name: display_name,
            }
        })
        .collect();
    profiles.sort_by(|a, b| a.directory.cmp(&b.directory));
    profiles
}

/// Resolves a profile input string to a Chrome profile directory name using
/// three-tier matching:
/// 1. Exact directory name match
/// 2. Case-insensitive display name match (error if ambiguous)
/// 3. Case-insensitive directory name match
///
/// Returns the resolved directory name, or an error with available profiles.
pub fn resolve_chrome_profile(user_data_dir: &Path, input: &str) -> Result<String, String> {
    let profiles = list_chrome_profiles(user_data_dir);

    if profiles.is_empty() {
        return Err(format!(
            "No Chrome profiles found in {}.\n\
             If you meant a directory path, use a full path (e.g., /path/to/profile).",
            user_data_dir.display()
        ));
    }

    // Tier 1: exact directory name match
    if let Some(p) = profiles.iter().find(|p| p.directory == input) {
        return Ok(p.directory.clone());
    }

    // Tier 2: case-insensitive display name match
    let input_lower = input.to_lowercase();
    let display_matches: Vec<&ChromeProfile> = profiles
        .iter()
        .filter(|p| p.name.to_lowercase() == input_lower)
        .collect();
    match display_matches.len() {
        1 => return Ok(display_matches[0].directory.clone()),
        n if n > 1 => {
            return Err(format!(
                "Ambiguous profile name \"{}\". Multiple profiles match:\n{}\n\
                 Use the directory name instead.",
                input,
                format_profile_list(&display_matches)
            ));
        }
        _ => {}
    }

    // Tier 3: case-insensitive directory name match
    if let Some(p) = profiles
        .iter()
        .find(|p| p.directory.to_lowercase() == input_lower)
    {
        return Ok(p.directory.clone());
    }

    let all_profiles: Vec<&ChromeProfile> = profiles.iter().collect();
    Err(format!(
        "Chrome profile \"{}\" not found. Available profiles:\n{}\n\
         If you meant a directory path, use a full path (e.g., /path/to/profile).",
        input,
        format_profile_list(&all_profiles)
    ))
}

fn format_profile_list(profiles: &[&ChromeProfile]) -> String {
    profiles
        .iter()
        .map(|p| format!("  {} ({})", p.directory, p.name))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Seeds `Local State` so Chrome on Windows skips its blank-password `LogonUser` probe (event 4625 per fresh profile).
/// `os_password_last_changed` is an int64 pref, stored as a JSON string.
fn seed_blank_password_probe_cache(user_data_dir: &Path) -> std::io::Result<()> {
    let local_state = serde_json::json!({
        "password_manager": {
            "os_password_blank": false,
            "os_password_last_changed": i64::MAX.to_string(),
        }
    });
    let path = user_data_dir.join("Local State");
    let mut file = std::fs::File::create_new(&path)?;
    let result = file.write_all(local_state.to_string().as_bytes());
    drop(file);
    if result.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    result
}

/// Ensures `Local State` exists in the profile directory without overwriting an existing file.
fn prepare_profile_local_state(user_data_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(user_data_dir)
        .map_err(|e| format!("Failed to initialize Windows Chrome profile: {e}"))?;
    match seed_blank_password_probe_cache(user_data_dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("Failed to initialize Windows Chrome profile: {e}")),
    }
}

/// Extracts the active profile subdirectory from `--profile-directory=...` as a
/// single normalized path component (no trailing slashes or traversal);
/// defaults to `"Default"`.
fn profile_directory_name(args: &[String]) -> &std::ffi::OsStr {
    let mut selected: Option<&str> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(val) = arg.strip_prefix("--profile-directory=") {
            selected = Some(val);
        } else if arg == "--profile-directory" {
            if let Some(val) = iter.next() {
                selected = Some(val.as_str());
            }
        }
    }
    selected
        .and_then(|name| {
            let mut comps = Path::new(name).components();
            match (comps.next(), comps.next()) {
                (Some(std::path::Component::Normal(segment)), None) => Some(segment),
                _ => None,
            }
        })
        .unwrap_or_else(|| std::ffi::OsStr::new("Default"))
}

fn args_override_user_data_dir(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "--user-data-dir" || arg.starts_with("--user-data-dir="))
}

fn path_is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

/// Seeds `net.network_prediction_options = 2` (`NETWORK_PREDICTION_NEVER`) in
/// a launcher-owned temporary Chrome profile's `Preferences` file while
/// preserving any existing keys. Refuses to follow symlinks on the root,
/// profile directory, or `Preferences` file. Poppy joins independently verify
/// `disabledByPreference: true` via CDP `Preload.enable` before navigating.
fn prepare_profile_preferences(user_data_dir: &Path, args: &[String]) {
    if path_is_symlink(user_data_dir) {
        return;
    }
    let profile_dir = user_data_dir.join(profile_directory_name(args));
    if path_is_symlink(&profile_dir) {
        return;
    }
    if std::fs::create_dir_all(&profile_dir).is_err() {
        return;
    }
    if path_is_symlink(&profile_dir) {
        return;
    }
    let preferences_path = profile_dir.join("Preferences");
    if path_is_symlink(&preferences_path) {
        return;
    }
    let mut preferences = match std::fs::read(&preferences_path) {
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(serde_json::Value::Object(map)) => serde_json::Value::Object(map),
            _ => return,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(_) => return,
    };
    let Some(root) = preferences.as_object_mut() else {
        return;
    };
    let net = root
        .entry("net".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !net.is_object() {
        *net = serde_json::json!({});
    }
    if let Some(net_map) = net.as_object_mut() {
        net_map.insert(
            "network_prediction_options".to_string(),
            serde_json::json!(2),
        );
    }
    // Disable non-proxied WebRTC UDP at the profile level so pages running in a
    // pinned proxy context cannot leak direct UDP traffic even after a join
    // restores `RTCPeerConnection`.
    let webrtc = root
        .entry("webrtc".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !webrtc.is_object() {
        *webrtc = serde_json::json!({});
    }
    if let Some(webrtc_map) = webrtc.as_object_mut() {
        webrtc_map.insert(
            "ip_handling_policy".to_string(),
            serde_json::json!("disable_non_proxied_udp"),
        );
    }
    let Ok(bytes) = serde_json::to_vec(&preferences) else {
        return;
    };
    let candidate = profile_dir.join(format!(".Preferences-{}.tmp", uuid::Uuid::new_v4()));
    if std::fs::write(&candidate, bytes).is_ok() {
        let _ = std::fs::rename(&candidate, &preferences_path);
    }
    let _ = std::fs::remove_file(&candidate);
}

/// Directories to exclude when copying a Chrome profile. These are large
/// non-auth directories that are not needed for reusing login state, plus the
/// extension and session directories that would otherwise restore unrelated
/// tabs and background workers and make the copy exceed the CLI timeout
/// (#2637). Sign-in state lives in files (`Cookies`, `Login Data`, `Web Data`)
/// and in the `Local Storage`, `Session Storage` and `IndexedDB` directories,
/// which stay: sites that keep their session token in IndexedDB (Firebase Auth,
/// several SPAs) drop out of the profile otherwise.
const PROFILE_COPY_EXCLUDE_DIRS: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "Service Worker",
    "blob_storage",
    "File System",
    "GCM Store",
    "optimization_guide",
    "ShaderCache",
    "GrShaderCache",
    "GraphiteDawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "component_crx_cache",
    "Extensions",
    "Extension State",
    "Extension Rules",
    "Extension Scripts",
    "Local Extension Settings",
    "Sync Extension Settings",
    "Managed Extension Settings",
    "Sessions",
    "shared_proto_db",
    "Site Characteristics Database",
    "Segmentation Platform",
    "Sync Data",
    "Media Cache",
    "Application Cache",
    "Platform Notifications",
];

/// Files to exclude when copying a Chrome profile: browsing history and the
/// session files that make Chrome restore every tab the human had open
/// (#2637). Files that hold sign-in state (`Cookies`, `Network/Cookies`,
/// `Login Data`, `Web Data`, `Local State`, `Preferences`) are always copied.
const PROFILE_COPY_EXCLUDE_FILES: &[&str] = &[
    "History",
    "History-journal",
    "History Provider Cache",
    "Favicons",
    "Favicons-journal",
    "Top Sites",
    "Top Sites-journal",
    "Visited Links",
    "Shortcuts",
    "Shortcuts-journal",
    "Media History",
    "Media History-journal",
    "Network Action Predictor",
    "Current Session",
    "Current Tabs",
    "Last Session",
    "Last Tabs",
];

/// Copies a Chrome profile subdirectory and `Local State` to a temp directory
/// with a two-level structure suitable for `--user-data-dir`. Returns the temp
/// directory path on success.
///
/// The copy is best-effort: individual file failures (e.g., `SingletonLock`)
/// are skipped with a warning. If the source profile directory is missing or
/// the temp dir cannot be created, returns an error after cleaning up.
/// A copied `Preferences` with `profile.exit_type` of `Crashed` is set to `Normal`, best effort.
pub fn copy_chrome_profile(
    user_data_dir: &Path,
    profile_directory: &str,
    deadline: std::time::Instant,
) -> Result<PathBuf, String> {
    let temp_dir =
        std::env::temp_dir().join(format!("agent-browser-profile-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| format!("Failed to create temp profile dir: {}", e))?;

    // Copy Local State (non-fatal if missing or unreadable)
    let local_state_src = user_data_dir.join("Local State");
    if let Err(e) = std::fs::copy(&local_state_src, temp_dir.join("Local State")) {
        let _ = writeln!(
            std::io::stderr(),
            "Warning: could not copy Local State from {}: {}",
            local_state_src.display(),
            e
        );
    }

    // Copy profile subdirectory
    let src_profile = user_data_dir.join(profile_directory);
    if !src_profile.is_dir() {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(format!(
            "Profile directory not found: {}",
            src_profile.display()
        ));
    }
    let dst_profile = temp_dir.join(profile_directory);
    if let Err(e) = copy_dir_recursive(&src_profile, &dst_profile, deadline) {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(format!("Failed to copy profile: {}", e));
    }

    let preferences_path = dst_profile.join("Preferences");
    let normalized = (|| {
        let bytes = std::fs::read(&preferences_path).ok()?;
        let mut preferences: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let exit_type = preferences.pointer_mut("/profile/exit_type")?;
        if exit_type.as_str() != Some("Crashed") {
            return None;
        }
        *exit_type = serde_json::Value::String("Normal".to_string());
        serde_json::to_vec(&preferences).ok()
    })();
    if let Some(bytes) = normalized {
        let candidate = dst_profile.join(format!(".Preferences-{}.tmp", uuid::Uuid::new_v4()));
        if std::fs::write(&candidate, bytes).is_ok() {
            let _ = std::fs::rename(&candidate, &preferences_path);
        }
        let _ = std::fs::remove_file(&candidate);
    }

    Ok(temp_dir)
}

/// Recursively copies a directory, skipping entries in
/// [`PROFILE_COPY_EXCLUDE_DIRS`] and [`PROFILE_COPY_EXCLUDE_FILES`] and any
/// symlink. Individual file copy failures are logged to stderr but do not fail
/// the operation.
fn copy_dir_recursive(src: &Path, dst: &Path, deadline: std::time::Instant) -> Result<(), String> {
    std::fs::create_dir_all(dst)
        .map_err(|e| format!("Failed to create directory {}: {}", dst.display(), e))?;

    let entries = std::fs::read_dir(src)
        .map_err(|e| format!("Failed to read directory {}: {}", src.display(), e))?;

    for entry in entries {
        if std::time::Instant::now() >= deadline {
            return Err("Profile copy timed out".to_string());
        }
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "Warning: failed to read entry in {}: {}",
                    src.display(),
                    e
                );
                continue;
            }
        };

        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let src_path = entry.path();
        let dst_path = dst.join(&name);

        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "Warning: failed to get file type for {}: {}",
                    src_path.display(),
                    e
                );
                continue;
            }
        };

        // A profile directory is user-writable, so a link inside it can point
        // anywhere: `fs::copy` would follow it and pull the target's contents
        // into the copy, and a link loop would recurse forever. Skip links.
        if file_type.is_symlink() {
            let _ = writeln!(
                std::io::stderr(),
                "Warning: skipping symlink {} in the profile copy",
                src_path.display()
            );
            continue;
        }

        if file_type.is_dir() {
            if PROFILE_COPY_EXCLUDE_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            copy_dir_recursive(&src_path, &dst_path, deadline)?;
        } else if PROFILE_COPY_EXCLUDE_FILES.contains(&name_str.as_ref()) {
            continue;
        } else if let Err(e) = std::fs::copy(&src_path, &dst_path) {
            let _ = writeln!(
                std::io::stderr(),
                "Warning: failed to copy {}: {}",
                src_path.display(),
                e
            );
        }
    }

    Ok(())
}

/// Returns true if Chrome's sandbox should be disabled because the environment
/// doesn't support it (nested macOS sandboxes, containers, VMs, CI runners,
/// running as root). `inside_macos_sandbox` is passed in so the decision can be
/// tested on every platform.
fn should_disable_sandbox_in(existing_args: &[String], inside_macos_sandbox: bool) -> bool {
    if has_no_sandbox_switch(existing_args) {
        return false; // already set by user
    }

    // macOS refuses to apply a sandbox to a process that already has one, so
    // Chrome's helper processes cannot start while agent-browser itself runs
    // under Seatbelt (sandbox-exec, sandbox_init, App Sandbox). The outer
    // sandbox confines the browser, as a container does in the checks below.
    if inside_macos_sandbox {
        return true;
    }

    // CI environments (GitHub Actions, GitLab CI, etc.) often lack user namespace
    // support due to AppArmor or kernel restrictions.
    if std::env::var("CI").is_ok() {
        return true;
    }

    #[cfg(unix)]
    {
        // Root user -- standard container default, Chrome sandbox requires non-root
        if unsafe { libc::geteuid() } == 0 {
            return true;
        }

        // Docker container
        if Path::new("/.dockerenv").exists() {
            return true;
        }

        // Podman container
        if Path::new("/run/.containerenv").exists() {
            return true;
        }

        // Generic container detection: cgroup contains docker/kubepods/lxc
        if let Ok(cgroup) = std::fs::read_to_string("/proc/1/cgroup") {
            if cgroup.contains("docker") || cgroup.contains("kubepods") || cgroup.contains("lxc") {
                return true;
            }
        }
    }

    false
}

/// Returns true when this process already runs inside a macOS Seatbelt sandbox.
#[cfg(target_os = "macos")]
fn is_inside_macos_sandbox() -> bool {
    // Only the kernel can answer, and only for this process. An inherited
    // APP_SANDBOX_CONTAINER_ID proves nothing about this process (a stale marker
    // would silently disable Chrome's sandbox), and sandbox-exec or sandbox_init
    // profiles export no variable at all. A failed query returns a negative
    // value, which leaves Chrome's own sandbox in place.
    let confined = unsafe { sandbox_check(libc::getpid(), std::ptr::null(), SANDBOX_FILTER_NONE) };
    confined > 0
}

#[cfg(not(target_os = "macos"))]
fn is_inside_macos_sandbox() -> bool {
    false
}

#[cfg(target_os = "macos")]
extern "C" {
    /// From libsystem_sandbox, declared in `<sandbox.h>`. A null operation with
    /// `SANDBOX_FILTER_NONE` answers whether any sandbox applies to the process.
    fn sandbox_check(
        pid: libc::pid_t,
        operation: *const libc::c_char,
        kind: libc::c_int,
        ...
    ) -> libc::c_int;
}

/// From `<sandbox.h>`: ask about the sandbox itself, not a filtered operation.
#[cfg(target_os = "macos")]
const SANDBOX_FILTER_NONE: libc::c_int = 0;

#[cfg(any(target_os = "linux", test))]
const MIN_DEV_SHM_AVAILABLE_BYTES: u64 = 256 * 1024 * 1024;

#[cfg(target_os = "linux")]
fn available_filesystem_bytes(path: &Path) -> Option<u64> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();

    // SAFETY: `path` is a valid, NUL-terminated C string and `stats` points to
    // writable storage for a `statvfs` value. A successful call initializes it.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return None;
    }

    let stats = unsafe { stats.assume_init() };
    let available_bytes = u128::from(stats.f_bavail).saturating_mul(u128::from(stats.f_frsize));
    Some(u64::try_from(available_bytes).unwrap_or(u64::MAX))
}

#[cfg(any(target_os = "linux", test))]
fn dev_shm_is_too_small(available_bytes: u64) -> bool {
    available_bytes < MIN_DEV_SHM_AVAILABLE_BYTES
}

/// Returns true if Chrome should use disk instead of `/dev/shm` for shared memory.
/// Prefer the actual filesystem capacity over environment markers because some
/// container runtimes expose no conventional marker and others provision a large mount.
fn should_disable_dev_shm(existing_args: &[String]) -> bool {
    if existing_args.iter().any(|a| a == "--disable-dev-shm-usage") {
        return false;
    }

    #[cfg(target_os = "linux")]
    if let Some(available_bytes) = available_filesystem_bytes(Path::new("/dev/shm")) {
        return dev_shm_is_too_small(available_bytes);
    }

    // Preserve the existing safe fallback when `/dev/shm` cannot be inspected.
    if std::env::var("CI").is_ok() {
        return true;
    }

    #[cfg(unix)]
    {
        if unsafe { libc::geteuid() } == 0 {
            return true;
        }
        if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
            return true;
        }
        if let Ok(cgroup) = std::fs::read_to_string("/proc/1/cgroup") {
            if cgroup.contains("docker") || cgroup.contains("kubepods") || cgroup.contains("lxc") {
                return true;
            }
        }
    }

    false
}

/// Search Puppeteer's browser cache for a Chrome binary.
/// Puppeteer v19+ stores Chrome in ~/.cache/puppeteer/chrome/<platform>-<version>/
fn find_puppeteer_chrome() -> Option<PathBuf> {
    let mut search_dirs = Vec::new();

    if let Ok(custom) = std::env::var("PUPPETEER_CACHE_DIR") {
        search_dirs.push(PathBuf::from(custom).join("chrome"));
    }

    if let Some(home) = std::env::home_dir() {
        search_dirs.push(home.join(".cache/puppeteer/chrome"));
    }

    for dir in &search_dirs {
        if !dir.is_dir() {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut matches: Vec<PathBuf> = entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .filter_map(|e| {
                    let candidate = build_puppeteer_binary_path(&e.path());
                    if candidate.exists() {
                        Some(candidate)
                    } else {
                        None
                    }
                })
                .collect();
            matches.sort();
            matches.reverse();
            if let Some(p) = matches.into_iter().next() {
                return Some(p);
            }
        }
    }

    None
}

#[cfg(target_os = "linux")]
fn build_puppeteer_binary_path(version_dir: &Path) -> PathBuf {
    version_dir.join("chrome-linux64/chrome")
}

#[cfg(target_os = "macos")]
fn build_puppeteer_binary_path(version_dir: &Path) -> PathBuf {
    // Puppeteer uses chrome-mac-arm64 or chrome-mac-x64 depending on arch
    let arm = version_dir.join(
        "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
    );
    if arm.exists() {
        return arm;
    }
    version_dir.join(
        "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
    )
}

#[cfg(target_os = "windows")]
fn build_puppeteer_binary_path(version_dir: &Path) -> PathBuf {
    version_dir.join(r"chrome-win64\chrome.exe")
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn build_puppeteer_binary_path(version_dir: &Path) -> PathBuf {
    version_dir.join("chrome")
}

/// Search Playwright's browser cache for a Chromium binary.
/// Legacy fallback for users who previously installed Chromium via Playwright.
fn find_playwright_chromium() -> Option<PathBuf> {
    let mut search_dirs = Vec::new();

    if let Ok(custom) = std::env::var("PLAYWRIGHT_BROWSERS_PATH") {
        search_dirs.push(PathBuf::from(custom));
    }

    if let Some(home) = std::env::home_dir() {
        search_dirs.push(home.join(".cache/ms-playwright"));
    }

    for dir in &search_dirs {
        if !dir.is_dir() {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut matches: Vec<PathBuf> = entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .map(|n| n.starts_with("chromium-"))
                        .unwrap_or(false)
                })
                .filter_map(|e| {
                    let candidate = build_playwright_binary_path(&e.path());
                    if candidate.exists() {
                        Some(candidate)
                    } else {
                        None
                    }
                })
                .collect();
            // Sort descending so the newest version wins
            matches.sort();
            matches.reverse();
            if let Some(p) = matches.into_iter().next() {
                return Some(p);
            }
        }
    }

    None
}

#[cfg(any(target_os = "linux", test))]
fn build_linux_playwright_binary_path(chromium_dir: &Path) -> PathBuf {
    // Playwright's Linux layout is chrome-linux/chrome; chrome-linux64 and
    // chrome-linux-arm64 are Chrome-for-Testing layouts kept as fallbacks.
    for rel in ["chrome-linux/chrome", "chrome-linux-arm64/chrome"] {
        let candidate = chromium_dir.join(rel);
        if candidate.exists() {
            return candidate;
        }
    }
    chromium_dir.join("chrome-linux64/chrome")
}

#[cfg(target_os = "linux")]
fn build_playwright_binary_path(chromium_dir: &Path) -> PathBuf {
    build_linux_playwright_binary_path(chromium_dir)
}

#[cfg(target_os = "macos")]
fn build_playwright_binary_path(chromium_dir: &Path) -> PathBuf {
    chromium_dir.join("chrome-mac/Chromium.app/Contents/MacOS/Chromium")
}

#[cfg(target_os = "windows")]
fn build_playwright_binary_path(chromium_dir: &Path) -> PathBuf {
    chromium_dir.join("chrome-win/chrome.exe")
}

fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix('~') {
        if let Some(home) = std::env::home_dir() {
            return home
                .join(rest.strip_prefix('/').unwrap_or(rest))
                .to_string_lossy()
                .to_string();
        }
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::EnvGuard;

    fn test_deadline() -> std::time::Instant {
        std::time::Instant::now() + Duration::from_secs(60)
    }

    #[cfg(unix)]
    #[test]
    fn kill_and_wait_kills_the_whole_process_group() {
        use std::os::unix::process::CommandExt;

        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 60 & sleep 60")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let mut process = ChromeProcess::for_test_in_group(child, Some(pid));

        process.kill_and_wait().expect("the process tree must die");

        // Signal 0 fails with ESRCH once no member of the group is left.
        let rc = unsafe { libc::kill(-pid, 0) };
        assert_eq!(rc, -1, "the process group is still alive");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[cfg(unix)]
    #[test]
    fn kill_and_wait_reports_a_process_group_that_never_empties() {
        use std::os::unix::process::CommandExt;

        // The leader exits but is never reaped, so it stays in the group as a
        // zombie and the group can never be confirmed empty.
        let leader = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .process_group(0)
            .spawn()
            .unwrap();
        let group = leader.id() as i32;
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 60")
            .spawn()
            .unwrap();
        let mut process = ChromeProcess::for_test_in_group(child, Some(group));

        let error = process
            .kill_and_wait()
            .expect_err("a group with a live member is not dead");
        // The message differs by platform: macOS cannot read the zombie group and
        // Linux sees it as still alive. Both are a failed confirmation.
        assert!(error.contains("browser process group"), "{error}");
        process.kill();
        drop(leader);
    }

    #[test]
    fn test_dev_shm_capacity_threshold() {
        assert!(dev_shm_is_too_small(64 * 1024 * 1024));
        assert!(dev_shm_is_too_small(128 * 1024 * 1024));
        assert!(!dev_shm_is_too_small(256 * 1024 * 1024));
        assert!(!dev_shm_is_too_small(1024 * 1024 * 1024));
    }

    #[test]
    fn test_existing_disable_dev_shm_arg_is_not_duplicated() {
        assert!(!should_disable_dev_shm(&[
            "--disable-dev-shm-usage".to_string()
        ]));
    }

    #[cfg(unix)]
    #[test]
    fn test_stderr_drained_after_port_readiness() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let executable = fixture.path().join("chrome");
        std::fs::write(
            &executable,
            r#"#!/bin/sh
set -eu
for arg do
    case "$arg" in --user-data-dir=*) profile="${arg#*=}" ;; esac
done
printf '9222\n/devtools/browser/stderr-test\n' > "$profile/DevToolsActivePort"
for round in 1 2; do
    while [ ! -f "$profile/request-$round" ]; do sleep 0.01; done
    printf '\377' >&2
    head -c 2097152 /dev/zero >&2
    touch "$profile/drained-$round"
done
exec sleep 60
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let options = LaunchOptions {
            headless: true,
            ..Default::default()
        };
        let mut chrome =
            try_launch_chrome(&executable, &options, CHROME_STARTUP_ATTEMPTS[0]).unwrap();
        let profile = chrome.temp_user_data_dir.clone().unwrap();
        assert_eq!(
            chrome.ws_url,
            "ws://127.0.0.1:9222/devtools/browser/stderr-test"
        );
        for round in 1..=2 {
            std::fs::write(profile.join(format!("request-{round}")), b"").unwrap();
            let drained = profile.join(format!("drained-{round}"));
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !drained.exists() && std::time::Instant::now() < deadline {
                assert!(
                    !chrome.has_exited(),
                    "writer exited before completing stderr"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                drained.exists(),
                "stderr burst {round} blocked after readiness"
            );
            assert!(!chrome.has_exited());
        }
        drop(chrome);
        assert!(!profile.exists());
    }

    /// A Chrome that never publishes an endpoint must be reported at the
    /// deadline and killed, instead of blocking forever on a silent pipe.
    #[cfg(unix)]
    #[test]
    fn test_silent_chrome_start_stops_at_the_deadline() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let executable = fixture.path().join("chrome");
        let pid_file = fixture.path().join("pid");
        std::fs::write(
            &executable,
            r#"#!/bin/sh
set -eu
for arg do
    case "$arg" in --test-pid-file=*) pid_file="${arg#*=}" ;; esac
done
echo $$ > "$pid_file"
exec sleep 60
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let options = LaunchOptions {
            headless: true,
            args: vec![format!("--test-pid-file={}", pid_file.display())],
            ..Default::default()
        };

        let start = std::time::Instant::now();
        let error = try_launch_chrome(&executable, &options, Duration::from_millis(600))
            .err()
            .expect("a silent Chrome is not ready");
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(5),
            "launch should stop at its deadline, took {elapsed:?}"
        );
        assert!(
            error.contains("Timeout waiting for the Chrome DevTools endpoint"),
            "unexpected error: {error}"
        );
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("silent Chrome records its pid")
            .trim()
            .parse()
            .unwrap();
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "a launch that timed out left Chrome {pid} running");
    }

    /// Reporting a failed launch must not wait on a reader that never finishes.
    #[test]
    fn stderr_tail_collection_is_bounded_without_a_reader() {
        let tail = Arc::new(Mutex::new(VecDeque::from(["first".to_string()])));
        let (tx, rx) = mpsc::channel::<String>();

        let start = std::time::Instant::now();
        let lines = collect_stderr_tail(&rx, &tail, Duration::from_millis(100));

        assert_eq!(lines, vec!["first".to_string()]);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "the diagnostic wait must not block, took {:?}",
            start.elapsed()
        );
        drop(tx);
    }

    /// Chrome that floods stderr before announcing its endpoint must still be
    /// read: the pipe is drained from the moment the process starts.
    #[cfg(unix)]
    #[test]
    fn test_stderr_flood_before_readiness_does_not_deadlock() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let executable = fixture.path().join("chrome");
        std::fs::write(
            &executable,
            r#"#!/bin/sh
set -eu
round=0
while [ "$round" -lt 4 ]; do
    head -c 32768 /dev/zero | tr '\0' 'x' >&2
    printf '\n' >&2
    round=$((round + 1))
done
printf 'DevTools listening on ws://127.0.0.1:9222/devtools/browser/flood\n' >&2
exec sleep 60
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let options = LaunchOptions {
            headless: true,
            ..Default::default()
        };

        let start = std::time::Instant::now();
        let chrome = try_launch_chrome(&executable, &options, Duration::from_secs(8)).unwrap();
        let elapsed = start.elapsed();

        assert_eq!(chrome.ws_url, "ws://127.0.0.1:9222/devtools/browser/flood");
        assert!(
            elapsed < Duration::from_secs(8),
            "stderr flood blocked the launch, took {elapsed:?}"
        );
        drop(chrome);
    }

    fn prepared_nss_home() -> PreparedNssHome {
        let path = std::env::temp_dir().join(format!(
            "agent-browser-prepared-nss-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).unwrap();
        PreparedNssHome {
            inner: Arc::new(PreparedNssHomeInner { path }),
        }
    }

    #[test]
    fn test_resolve_prepared_nss_home_without_ca_returns_none() {
        assert!(resolve_prepared_nss_home(&LaunchOptions::default())
            .unwrap()
            .is_none());
    }

    #[test]
    fn test_resolve_prepared_nss_home_reuses_prepared_home() {
        let prepared = prepared_nss_home();
        let expected_path = prepared.path().to_path_buf();
        let options = LaunchOptions {
            prepared_nss_home: Some(prepared),
            ca_cert: Some("/path/that/must/not/be/read".to_string()),
            ..Default::default()
        };

        let resolved = resolve_prepared_nss_home(&options).unwrap().unwrap();
        assert_eq!(resolved.path(), expected_path);
    }

    #[test]
    fn test_resolve_prepared_nss_home_surfaces_ca_load_error() {
        let missing = std::env::temp_dir()
            .join(format!("missing-ca-{}", uuid::Uuid::new_v4()))
            .display()
            .to_string();
        let options = LaunchOptions {
            ca_cert: Some(missing),
            ..Default::default()
        };

        let result = resolve_prepared_nss_home(&options);
        assert!(matches!(
            result,
            Err(error) if error.contains("Failed to read CA certificate")
        ));
    }

    #[cfg(unix)]
    fn spawn_noop_child() -> Child {
        Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[cfg(windows)]
    fn spawn_noop_child() -> Child {
        let cmd = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
        Child::spawn(&cmd, &["/C".into(), "exit 0".into()], false).unwrap()
    }

    #[test]
    fn test_find_chrome_returns_some_on_host() {
        // This test only makes sense on systems with Chrome installed
        if cfg!(target_os = "macos") || cfg!(target_os = "linux") {
            let result = find_chrome();
            // Don't assert Some -- CI may not have Chrome
            if let Some(path) = result {
                assert!(path.exists());
            }
        }
    }

    #[test]
    fn test_find_macos_chrome_searches_system_before_home() {
        let dir = TempDir::new("macos-chrome");
        let system = dir.join("system");
        let home_applications = dir.join("home/Applications");
        let user_chrome = home_applications.join("Google Chrome.app/Contents/MacOS/Google Chrome");
        std::fs::create_dir_all(user_chrome.parent().unwrap()).unwrap();
        std::fs::write(&user_chrome, b"").unwrap();

        assert_eq!(
            find_macos_chrome(&system, Some(&home_applications)),
            Some(user_chrome)
        );

        let system_brave = system.join("Brave Browser.app/Contents/MacOS/Brave Browser");
        std::fs::create_dir_all(system_brave.parent().unwrap()).unwrap();
        std::fs::write(&system_brave, b"").unwrap();
        assert_eq!(
            find_macos_chrome(&system, Some(&home_applications)),
            Some(system_brave.clone())
        );
        assert_eq!(find_macos_chrome(&system, None), Some(system_brave));

        let missing = dir.join("missing");
        assert_eq!(find_macos_chrome(&missing, None), None);
    }

    #[test]
    fn test_expand_tilde() {
        let expanded = expand_tilde("~/test/path");
        assert!(!expanded.starts_with('~'));
        assert!(expanded.ends_with("test/path"));
    }

    #[test]
    fn test_expand_tilde_no_tilde() {
        assert_eq!(expand_tilde("/absolute/path"), "/absolute/path");
    }

    #[test]
    fn test_read_devtools_active_port_missing() {
        let result = read_devtools_active_port(Path::new("/nonexistent"));
        assert!(result.is_none());
    }

    fn exit_status_for_test(code: i32) -> std::process::ExitStatus {
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code as u32)
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code << 8)
        }
    }

    #[test]
    fn test_wait_for_devtools_endpoint_live_child_writes_active_port() {
        let (_ws_tx, ws_rx) = mpsc::channel();
        let mut polls = 0usize;
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            std::time::Instant::now() + Duration::from_secs(2),
            Duration::from_millis(10),
            Duration::from_millis(300),
            || {
                polls += 1;
                (polls >= 3).then(|| (9222, "/devtools/browser/live".to_string()))
            },
            || Ok(None),
        );
        assert_eq!(
            result.unwrap(),
            "ws://127.0.0.1:9222/devtools/browser/live".to_string()
        );
    }

    #[test]
    fn test_wait_for_devtools_endpoint_exit_zero_with_existing_active_port() {
        let (_ws_tx, ws_rx) = mpsc::channel();
        let mut try_wait_calls = 0usize;
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            std::time::Instant::now() + Duration::from_secs(2),
            Duration::from_millis(10),
            Duration::from_millis(300),
            || Some((9223, "/devtools/browser/ready".to_string())),
            || {
                try_wait_calls += 1;
                Ok(Some((exit_status_for_test(0), false)))
            },
        );
        assert_eq!(
            result.unwrap(),
            "ws://127.0.0.1:9223/devtools/browser/ready".to_string()
        );
        assert_eq!(try_wait_calls, 0);
    }

    #[test]
    fn test_wait_for_devtools_endpoint_exit_zero_with_port_after_exit() {
        let (_ws_tx, ws_rx) = mpsc::channel();
        let mut read_calls = 0usize;
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            std::time::Instant::now() + Duration::from_secs(2),
            Duration::from_millis(10),
            Duration::from_millis(300),
            || {
                read_calls += 1;
                (read_calls >= 2).then(|| (9223, "/devtools/browser/ready".to_string()))
            },
            || Ok(Some((exit_status_for_test(0), false))),
        );
        assert_eq!(
            result.unwrap(),
            "ws://127.0.0.1:9223/devtools/browser/ready".to_string()
        );
        assert_eq!(read_calls, 2);
    }

    #[test]
    fn test_wait_for_devtools_endpoint_exit_zero_waits_for_delayed_active_port() {
        let (_ws_tx, ws_rx) = mpsc::channel();
        let started = std::time::Instant::now();
        let mut try_wait_calls = 0usize;
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            started + Duration::from_secs(2),
            Duration::from_millis(10),
            Duration::from_millis(500),
            || {
                (started.elapsed() >= Duration::from_millis(80))
                    .then(|| (9224, "/devtools/browser/relaunched".to_string()))
            },
            || {
                try_wait_calls += 1;
                Ok(Some((exit_status_for_test(0), false)))
            },
        );
        assert_eq!(
            result.unwrap(),
            "ws://127.0.0.1:9224/devtools/browser/relaunched".to_string()
        );
        assert!(try_wait_calls >= 1);
    }

    #[test]
    fn test_wait_for_devtools_endpoint_exit_zero_accepts_ws_url_during_grace() {
        let (ws_tx, ws_rx) = mpsc::channel();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let _ = ws_tx.send("ws://127.0.0.1:9225/devtools/browser/stderr".to_string());
        });
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            std::time::Instant::now() + Duration::from_secs(2),
            Duration::from_millis(10),
            Duration::from_millis(500),
            || None,
            || Ok(Some((exit_status_for_test(0), false))),
        );
        sender.join().unwrap();
        assert_eq!(
            result.unwrap(),
            "ws://127.0.0.1:9225/devtools/browser/stderr".to_string()
        );
    }

    #[test]
    fn test_wait_for_devtools_endpoint_exit_zero_times_out_after_grace() {
        let (_ws_tx, ws_rx) = mpsc::channel();
        let started = std::time::Instant::now();
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            started + Duration::from_secs(2),
            Duration::from_millis(10),
            Duration::from_millis(100),
            || None,
            || Ok(Some((exit_status_for_test(0), false))),
        );
        let elapsed = started.elapsed();
        assert_eq!(
            result.unwrap_err(),
            "Chrome exited early (exit code: 0) without a DevTools endpoint"
        );
        assert!(elapsed >= Duration::from_millis(80));
        assert!(elapsed < Duration::from_millis(1000));
    }

    #[test]
    fn test_wait_for_devtools_endpoint_nonzero_exit_fails_fast() {
        let (_ws_tx, ws_rx) = mpsc::channel();
        let started = std::time::Instant::now();
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            started + Duration::from_secs(10),
            Duration::from_millis(10),
            Duration::from_secs(10),
            || None,
            || Ok(Some((exit_status_for_test(21), false))),
        );
        assert_eq!(
            result.unwrap_err(),
            "Chrome exited early (exit code: 21) without a DevTools endpoint"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn test_wait_for_devtools_endpoint_exit_zero_respects_shorter_deadline() {
        let (_ws_tx, ws_rx) = mpsc::channel();
        let started = std::time::Instant::now();
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            started + Duration::from_millis(120),
            Duration::from_millis(10),
            Duration::from_secs(10),
            || None,
            || Ok(Some((exit_status_for_test(0), false))),
        );
        let elapsed = started.elapsed();
        assert_eq!(
            result.unwrap_err(),
            "Chrome exited early (exit code: 0) without a DevTools endpoint"
        );
        assert!(elapsed >= Duration::from_millis(90));
        assert!(elapsed < Duration::from_secs(1));
    }

    #[test]
    fn test_wait_for_devtools_endpoint_exit_zero_does_not_spin_when_stderr_closed() {
        let (ws_tx, ws_rx) = mpsc::channel();
        let mut ws_tx = Some(ws_tx);
        let started = std::time::Instant::now();
        let mut read_calls = 0usize;
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            started + Duration::from_secs(2),
            Duration::from_millis(20),
            Duration::from_millis(100),
            || {
                read_calls += 1;
                None
            },
            || {
                // Drop sender when exit 0 occurs so post-exit try_recv sees Disconnected.
                ws_tx.take();
                Ok(Some((exit_status_for_test(0), false)))
            },
        );
        assert_eq!(
            result.unwrap_err(),
            "Chrome exited early (exit code: 0) without a DevTools endpoint"
        );
        assert!(read_calls < 20, "polled too aggressively: {read_calls}");
    }

    #[test]
    fn test_wait_for_devtools_endpoint_exit_zero_zero_grace_fails_fast() {
        let (_ws_tx, ws_rx) = mpsc::channel();
        let started = std::time::Instant::now();
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            started + Duration::from_secs(10),
            Duration::from_millis(10),
            Duration::ZERO,
            || None,
            || Ok(Some((exit_status_for_test(0), false))),
        );
        assert_eq!(
            result.unwrap_err(),
            "Chrome exited early (exit code: 0) without a DevTools endpoint"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn test_wait_for_devtools_endpoint_exit_zero_stops_early_when_job_empty() {
        let (_ws_tx, ws_rx) = mpsc::channel();
        let started = std::time::Instant::now();
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            started + Duration::from_secs(10),
            Duration::from_millis(10),
            Duration::from_secs(10),
            || None,
            || Ok(Some((exit_status_for_test(0), true))),
        );
        assert_eq!(
            result.unwrap_err(),
            "Chrome exited early (exit code: 0) without a DevTools endpoint"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn test_wait_for_devtools_endpoint_exit_zero_stops_when_job_empties_during_grace() {
        let (_ws_tx, ws_rx) = mpsc::channel();
        let started = std::time::Instant::now();
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            started + Duration::from_secs(10),
            Duration::from_millis(10),
            Duration::from_secs(10),
            || None,
            || {
                let job_empty = started.elapsed() >= Duration::from_millis(60);
                Ok(Some((exit_status_for_test(0), job_empty)))
            },
        );
        let elapsed = started.elapsed();
        assert_eq!(
            result.unwrap_err(),
            "Chrome exited early (exit code: 0) without a DevTools endpoint"
        );
        assert!(elapsed >= Duration::from_millis(50));
        assert!(elapsed < Duration::from_secs(1));
    }

    #[test]
    fn test_wait_for_devtools_endpoint_exit_zero_drains_endpoint_when_job_empty() {
        let (_ws_tx, ws_rx) = mpsc::channel();
        let mut read_calls = 0usize;
        let result = wait_for_devtools_endpoint_with(
            &ws_rx,
            std::time::Instant::now() + Duration::from_secs(2),
            Duration::from_millis(10),
            Duration::from_secs(10),
            || {
                read_calls += 1;
                (read_calls >= 2).then(|| (9226, "/devtools/browser/drained".to_string()))
            },
            || Ok(Some((exit_status_for_test(0), true))),
        );
        assert_eq!(
            result.unwrap(),
            "ws://127.0.0.1:9226/devtools/browser/drained".to_string()
        );
        assert_eq!(read_calls, 2);
    }

    #[cfg(windows)]
    #[test]
    fn test_wait_for_devtools_endpoint_windows_empty_job_fails_fast() {
        let hostname =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/hostname.exe");
        let mut child = Child::spawn(&hostname, &[], false).unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(child.active_job_processes().unwrap(), 0);
        let temp_dir = tempfile::tempdir().unwrap();
        let (_ws_tx, ws_rx) = mpsc::channel();
        let started = std::time::Instant::now();
        let result = wait_for_devtools_endpoint(
            &mut child,
            temp_dir.path(),
            &ws_rx,
            started + Duration::from_secs(10),
        );
        assert_eq!(
            result.unwrap_err(),
            "Chrome exited early (exit code: 0) without a DevTools endpoint"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(windows)]
    #[test]
    fn test_wait_for_devtools_endpoint_windows_job_query_error_uses_grace() {
        let hostname =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/hostname.exe");
        let mut child = Child::spawn(&hostname, &[], false).unwrap();
        assert!(child.wait().unwrap().success());
        child.replace_job_with_non_job_handle_for_test();
        assert!(child.active_job_processes().is_err());
        let temp_dir = tempfile::tempdir().unwrap();
        let (_ws_tx, ws_rx) = mpsc::channel();
        let started = std::time::Instant::now();
        let result = wait_for_devtools_endpoint(
            &mut child,
            temp_dir.path(),
            &ws_rx,
            started + Duration::from_millis(120),
        );
        let elapsed = started.elapsed();
        assert_eq!(
            result.unwrap_err(),
            "Chrome exited early (exit code: 0) without a DevTools endpoint"
        );
        assert!(elapsed >= Duration::from_millis(90));
        assert!(elapsed < Duration::from_secs(1));
    }

    #[test]
    fn test_remove_dir_all_with_retries_succeeds_after_transient_errors() {
        let path = Path::new("transient-temp-profile");
        let mut calls = 0usize;
        let started = std::time::Instant::now();
        let result = remove_dir_all_with_retries(path, 3, Duration::from_millis(20), |_| {
            calls += 1;
            if calls < 3 {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "sharing violation",
                ))
            } else {
                Ok(())
            }
        });
        assert!(result.is_ok());
        assert_eq!(calls, 3);
        assert!(started.elapsed() >= Duration::from_millis(30));
    }

    #[test]
    fn test_remove_dir_all_with_retries_returns_error_after_exhausting_attempts() {
        let path = Path::new("locked-temp-profile");
        let mut calls = 0usize;
        let result = remove_dir_all_with_retries(path, 3, Duration::from_millis(1), |_| {
            calls += 1;
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "still locked",
            ))
        });
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(calls, 3);
    }

    #[test]
    fn test_remove_dir_all_with_retries_treats_not_found_as_success() {
        let path = Path::new("missing-temp-profile");
        let mut calls = 0usize;
        let result = remove_dir_all_with_retries(path, 3, Duration::from_millis(20), |_| {
            calls += 1;
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "already gone",
            ))
        });
        assert!(result.is_ok());
        assert_eq!(calls, 1);
    }

    #[test]
    fn test_should_disable_sandbox_skips_if_already_set() {
        let args = vec!["--headless=new".to_string(), "--no-sandbox".to_string()];
        assert!(!should_disable_sandbox_in(&args, true));
    }

    #[test]
    fn test_should_disable_sandbox_recognizes_every_switch_form() {
        for arg in ["--no-sandbox", "-no-sandbox", "--no-sandbox=1"] {
            let args = vec!["--headless=new".to_string(), arg.to_string()];
            assert!(
                !should_disable_sandbox_in(&args, true),
                "{arg} should count as an existing sandbox switch"
            );
        }
    }

    #[test]
    fn test_should_disable_sandbox_inside_macos_sandbox() {
        let args = vec!["--headless=new".to_string()];
        assert!(should_disable_sandbox_in(&args, true));
    }

    #[test]
    fn test_should_disable_sandbox_inside_macos_sandbox_keeps_explicit_flag() {
        let args = vec!["--headless=new".to_string(), "--no-sandbox".to_string()];
        assert!(!should_disable_sandbox_in(&args, true));
    }

    fn no_sandbox_count(args: &[String]) -> usize {
        args.iter().filter(|arg| is_no_sandbox_switch(arg)).count()
    }

    #[test]
    fn test_sandbox_switch_lands_once_when_sandboxed() {
        let result = build_chrome_args_in(&LaunchOptions::default(), true).unwrap();
        assert_eq!(no_sandbox_count(&result.args), 1);
    }

    #[test]
    fn test_sandbox_switch_lands_before_user_terminator() {
        let options = LaunchOptions {
            args: vec!["--".to_string(), "https://example.com".to_string()],
            ..Default::default()
        };
        let result = build_chrome_args_in(&options, true).unwrap();
        let terminator = result
            .args
            .iter()
            .position(|arg| arg == "--")
            .expect("the user terminator must survive");
        assert_eq!(result.args[terminator - 1], "--no-sandbox");
        assert_eq!(no_sandbox_count(&result.args), 1);
    }

    #[test]
    fn test_sandbox_switch_is_not_duplicated_when_the_user_passes_one() {
        let options = LaunchOptions {
            args: vec!["-no-sandbox".to_string()],
            ..Default::default()
        };
        let result = build_chrome_args_in(&options, true).unwrap();
        assert_eq!(no_sandbox_count(&result.args), 1);
    }

    #[test]
    fn test_sandbox_switch_ignores_a_positional_after_the_terminator() {
        // Chrome reads everything after a bare `--` as a positional argument, so
        // a `--no-sandbox` there must not count as the switch already being set.
        let options = LaunchOptions {
            args: vec!["--".to_string(), "--no-sandbox".to_string()],
            ..Default::default()
        };
        let result = build_chrome_args_in(&options, true).unwrap();
        let terminator = result
            .args
            .iter()
            .position(|arg| arg == "--")
            .expect("the user terminator must survive");
        assert_eq!(result.args[terminator - 1], "--no-sandbox");
        let mut positionals = result.args[terminator + 1..].to_vec();
        // Hosts with a small /dev/shm append their switch after the user's
        // arguments, so drop only that documented trailing flag.
        if positionals.last().map(String::as_str) == Some("--disable-dev-shm-usage") {
            positionals.pop();
        }
        assert_eq!(positionals, ["--no-sandbox"]);
        assert!(sandboxed_chrome(Path::new("/chrome"), &result.args).is_none());
    }

    #[test]
    fn test_sandbox_environment_marker_does_not_disable_the_sandbox() {
        // An inherited APP_SANDBOX_CONTAINER_ID, empty or stale, must not decide
        // anything: only the kernel check counts, and it reported no sandbox here.
        let baseline = build_chrome_args_in(&LaunchOptions::default(), false)
            .unwrap()
            .args;
        let env = EnvGuard::new(&["APP_SANDBOX_CONTAINER_ID"]);
        env.set("APP_SANDBOX_CONTAINER_ID", "");
        let marked = build_chrome_args_in(&LaunchOptions::default(), false)
            .unwrap()
            .args;
        assert_eq!(no_sandbox_count(&marked), no_sandbox_count(&baseline));
        assert_eq!(marked.len(), baseline.len());
    }

    #[test]
    fn test_chrome_launch_error_no_stderr() {
        let msg = chrome_launch_error("Chrome exited", &[], Some(Path::new("/nonexistent/chrome")));
        assert!(msg.contains("no stderr output"));
        assert!(msg.contains("Hint:"));
        assert!(msg.contains("--no-sandbox"));
    }

    #[test]
    fn test_chrome_launch_error_with_sandbox_hint() {
        let lines = vec![
            "some log line".to_string(),
            "Failed to move to new namespace: sandbox error".to_string(),
        ];
        let msg = chrome_launch_error(
            "Chrome exited",
            &lines,
            Some(Path::new("/nonexistent/chrome")),
        );
        assert!(msg.contains("sandbox error"));
        assert!(msg.contains("Hint:"));
        assert!(msg.contains("--no-sandbox"));
    }

    #[test]
    fn test_chrome_launch_error_generic() {
        let lines = vec!["info line".to_string(), "another info line".to_string()];
        let msg = chrome_launch_error(
            "Chrome exited",
            &lines,
            Some(Path::new("/nonexistent/chrome")),
        );
        assert!(msg.contains("last 2 lines"));
    }

    #[test]
    fn test_build_linux_playwright_binary_path_finds_arm64() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();

        let arm64 = base.join("chromium-1234");
        let arm64_bin = arm64.join("chrome-linux-arm64/chrome");
        std::fs::create_dir_all(arm64_bin.parent().unwrap()).unwrap();
        std::fs::write(&arm64_bin, b"").unwrap();
        assert_eq!(build_linux_playwright_binary_path(&arm64), arm64_bin);

        let standard = base.join("chromium-1235");
        let standard_bin = standard.join("chrome-linux/chrome");
        std::fs::create_dir_all(standard_bin.parent().unwrap()).unwrap();
        std::fs::write(&standard_bin, b"").unwrap();
        assert_eq!(build_linux_playwright_binary_path(&standard), standard_bin);

        let fallback = base.join("chromium-1236");
        std::fs::create_dir_all(&fallback).unwrap();
        assert_eq!(
            build_linux_playwright_binary_path(&fallback),
            fallback.join("chrome-linux64/chrome")
        );
    }

    #[test]
    fn test_sandboxed_chrome_skips_no_sandbox_launches() {
        let chrome = Path::new("/opt/chrome/chrome");
        let sandboxed = vec!["--headless=new".to_string()];
        assert_eq!(sandboxed_chrome(chrome, &sandboxed), Some(chrome));
        let unsandboxed = vec!["--headless=new".to_string(), "--no-sandbox".to_string()];
        assert_eq!(sandboxed_chrome(chrome, &unsandboxed), None);
    }

    fn extra_hint() -> Option<String> {
        Some("EXTRA".to_string())
    }

    #[test]
    fn test_launch_error_sandbox_hint_before_no_sandbox_on_sandbox_stderr() {
        let lines = vec!["FATAL: No usable sandbox!".to_string()];
        let msg = format_chrome_launch_error("Chrome exited", &lines, extra_hint);
        let extra = msg.find("Hint: EXTRA").expect("extra hint should be shown");
        let fallback = msg
            .find("--no-sandbox")
            .expect("fallback hint should be shown");
        assert!(extra < fallback);
    }

    #[test]
    fn test_launch_error_sandbox_hint_before_no_sandbox_without_stderr() {
        let msg = format_chrome_launch_error("Chrome exited", &[], extra_hint);
        let extra = msg.find("Hint: EXTRA").expect("extra hint should be shown");
        let fallback = msg
            .find("--no-sandbox")
            .expect("fallback hint should be shown");
        assert!(extra < fallback);
    }

    #[test]
    fn test_launch_error_sandbox_hint_skipped_for_unrelated_errors() {
        let not_called = || -> Option<String> { panic!("hint should not be computed") };
        let generic = vec!["info line".to_string()];
        let msg = format_chrome_launch_error("Chrome exited", &generic, not_called);
        assert!(!msg.contains("Hint:"));

        let other_error = vec!["ERROR: permission denied opening file".to_string()];
        let msg = format_chrome_launch_error("Chrome exited", &other_error, not_called);
        assert!(!msg.contains("Hint:"));
    }

    #[test]
    fn test_launch_error_without_sandbox_hint_keeps_fallback() {
        let lines = vec!["sandbox error".to_string()];
        let msg = format_chrome_launch_error("Chrome exited", &lines, || None);
        assert_eq!(msg.matches("Hint:").count(), 1);
        assert!(msg.contains("--no-sandbox"));
    }

    #[test]
    fn test_apparmor_hint_names_system_chrome() {
        let hint =
            apparmor_sandbox_hint_for(true, true, || Some(PathBuf::from("/usr/bin/google-chrome")))
                .expect("hint should apply");
        assert!(hint.contains("apparmor_restrict_unprivileged_userns"));
        assert!(hint.contains("likely"));
        assert!(hint.contains("--executable-path /usr/bin/google-chrome"));
        assert!(hint.contains("AGENT_BROWSER_EXECUTABLE_PATH"));
    }

    #[test]
    fn test_apparmor_hint_generic_without_system_chrome() {
        let hint = apparmor_sandbox_hint_for(true, true, || None).expect("hint should apply");
        assert!(hint.contains("Install Google Chrome"));
        assert!(hint.contains("--executable-path"));
        assert!(hint.contains("AGENT_BROWSER_EXECUTABLE_PATH"));
    }

    #[test]
    fn test_apparmor_hint_needs_restriction_and_downloaded_chrome() {
        let not_called = || -> Option<PathBuf> { panic!("lookup should not run") };
        assert!(apparmor_sandbox_hint_for(false, true, not_called).is_none());
        assert!(apparmor_sandbox_hint_for(true, false, not_called).is_none());
        assert!(apparmor_sandbox_hint_for(false, false, not_called).is_none());
    }

    #[test]
    fn test_find_playwright_chromium_nonexistent() {
        let guard = EnvGuard::new(&["PLAYWRIGHT_BROWSERS_PATH", "HOME", "USERPROFILE"]);
        guard.set("PLAYWRIGHT_BROWSERS_PATH", "/nonexistent/path");

        let temp_home = std::env::temp_dir().join(format!(
            "agent-browser-test-home-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock should be after unix epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&temp_home).expect("temp home should be created");
        let temp_home = temp_home.to_string_lossy().to_string();
        guard.set("HOME", &temp_home);
        guard.set("USERPROFILE", &temp_home);

        let result = find_playwright_chromium();
        assert!(result.is_none());
    }

    #[test]
    fn test_build_args_proxy_and_bypass() {
        for (proxy, expected) in [
            ("/", "--proxy-server=/"),
            ("///", "--proxy-server=///"),
            ("", "--proxy-server="),
            ("direct://", "--proxy-server=direct://"),
            (
                "http://proxy.example:8080,direct://",
                "--proxy-server=http://proxy.example:8080,direct://",
            ),
            (
                "http://proxy.example:8080",
                "--proxy-server=http://proxy.example:8080",
            ),
            (
                "http://proxy.example:8080/",
                "--proxy-server=http://proxy.example:8080",
            ),
        ] {
            let opts = LaunchOptions {
                proxy: Some(proxy.to_string()),
                proxy_bypass: Some("localhost,*.example.com".to_string()),
                ..Default::default()
            };
            let result = build_chrome_args(&opts).unwrap();
            assert!(result.args.iter().any(|arg| arg == expected));
            assert!(result
                .args
                .iter()
                .any(|arg| arg == "--proxy-bypass-list=localhost,*.example.com"));
            std::fs::remove_dir_all(result.temp_user_data_dir.unwrap()).unwrap();
        }
    }

    #[test]
    fn test_build_args_headless_includes_headless_flag() {
        let opts = LaunchOptions {
            headless: true,
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(result.args.iter().any(|a| a == "--headless=new"));
        assert!(result.args.iter().any(|a| a == "--hide-scrollbars"));
        assert!(result
            .args
            .iter()
            .any(|a| a == "--enable-unsafe-swiftshader"));
        assert!(result.args.iter().any(|a| a == "--window-size=1280,720"));
        // Temp dir created when no profile
        assert!(result.temp_user_data_dir.is_some());
        let dir = result.temp_user_data_dir.unwrap();
        assert!(dir.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_build_args_headed_no_headless_flag() {
        let opts = LaunchOptions {
            headless: false,
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(!result.args.iter().any(|a| a.contains("--headless")));
        assert!(!result.args.iter().any(|a| a == "--hide-scrollbars"));
        assert!(!result
            .args
            .iter()
            .any(|a| a == "--enable-unsafe-swiftshader"));
        assert!(!result.args.iter().any(|a| a.starts_with("--window-size=")));
        // Temp dir created when no profile
        assert!(result.temp_user_data_dir.is_some());
        let dir = result.temp_user_data_dir.unwrap();
        assert!(dir.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_build_args_temp_user_data_dir_created() {
        let opts = LaunchOptions::default();
        let result = build_chrome_args(&opts).unwrap();
        let dir = result.temp_user_data_dir.as_ref().unwrap();
        assert!(dir.exists());
        assert!(result
            .args
            .iter()
            .any(|a| a.starts_with("--user-data-dir=")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_seed_blank_password_probe_cache_writes_string_typed_prefs() {
        let dir = tempfile::tempdir().unwrap();
        seed_blank_password_probe_cache(dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join("Local State")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        let pm = &json["password_manager"];
        assert_eq!(pm["os_password_blank"], serde_json::Value::Bool(false));
        assert_eq!(
            pm["os_password_last_changed"],
            serde_json::Value::String(i64::MAX.to_string())
        );
    }

    #[test]
    fn test_seed_blank_password_probe_cache_preserves_existing_local_state() {
        let dir = tempfile::tempdir().unwrap();
        let local_state = dir.path().join("Local State");
        let original = br#"{"browser":{"existing":true}}"#;
        std::fs::write(&local_state, original).unwrap();

        let error = seed_blank_password_probe_cache(dir.path()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        prepare_profile_local_state(dir.path()).unwrap();
        assert_eq!(std::fs::read(&local_state).unwrap(), original);
    }

    #[test]
    fn test_prepare_profile_local_state_seeds_when_local_state_missing() {
        let dir = tempfile::tempdir().unwrap();

        let new_profile = dir.path().join("new-profile");
        prepare_profile_local_state(&new_profile).unwrap();
        assert!(new_profile.join("Local State").is_file());

        let empty_profile = dir.path().join("empty-profile");
        std::fs::create_dir_all(&empty_profile).unwrap();
        prepare_profile_local_state(&empty_profile).unwrap();
        assert!(empty_profile.join("Local State").is_file());

        let non_empty_profile = dir.path().join("non-empty-profile");
        std::fs::create_dir_all(&non_empty_profile).unwrap();
        std::fs::write(non_empty_profile.join("Preferences"), "{}").unwrap();
        prepare_profile_local_state(&non_empty_profile).unwrap();
        let text = std::fs::read_to_string(non_empty_profile.join("Local State")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["password_manager"]["os_password_blank"], false);
        assert_eq!(
            std::fs::read_to_string(non_empty_profile.join("Preferences")).unwrap(),
            "{}"
        );

        // Calling again hits AlreadyExists from create_new and succeeds without overwriting.
        let original = br#"{"browser":{"existing":true}}"#;
        std::fs::write(non_empty_profile.join("Local State"), original).unwrap();
        prepare_profile_local_state(&non_empty_profile).unwrap();
        assert_eq!(
            std::fs::read(non_empty_profile.join("Local State")).unwrap(),
            original
        );
    }

    #[test]
    fn test_launch_with_seed_prepares_empty_explicit_profile() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("new-profile");
        let options = LaunchOptions {
            profile: Some(profile.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let result = try_launch_chrome_with_seed(
            &dir.path().join("unavailable-browser"),
            &options,
            true,
            CHROME_STARTUP_ATTEMPTS[0],
        );
        assert!(result.is_err());
        let state = std::fs::read_to_string(profile.join("Local State")).unwrap();
        let state: serde_json::Value = serde_json::from_str(&state).unwrap();
        assert_eq!(state["password_manager"]["os_password_blank"], false);
    }

    #[test]
    fn test_launch_with_seed_fails_before_spawn_when_seeding_fails() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, b"file where a directory must be created").unwrap();
        let options = LaunchOptions {
            profile: Some(blocked.join("profile").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let error = try_launch_chrome_with_seed(
            &dir.path().join("unavailable-browser"),
            &options,
            true,
            CHROME_STARTUP_ATTEMPTS[0],
        )
        .err()
        .expect("profile initialization should fail before spawning");
        assert!(
            error.contains("Failed to initialize Windows Chrome profile"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_launch_without_seed_does_not_create_local_state() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("new-profile");
        let options = LaunchOptions {
            profile: Some(profile.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let result = try_launch_chrome_with_seed(
            &dir.path().join("unavailable-browser"),
            &options,
            false,
            CHROME_STARTUP_ATTEMPTS[0],
        );
        assert!(result.is_err());
        assert!(!profile.join("Local State").exists());
    }

    #[test]
    fn test_build_args_profile_no_temp_dir() {
        let opts = LaunchOptions {
            profile: Some("/tmp/my-profile".to_string()),
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(result.temp_user_data_dir.is_none());
        assert!(result
            .args
            .iter()
            .any(|a| a == "--user-data-dir=/tmp/my-profile"));
    }

    #[test]
    fn test_build_args_custom_window_size_not_overridden() {
        let opts = LaunchOptions {
            headless: true,
            args: vec!["--window-size=1920,1080".to_string()],
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(!result.args.iter().any(|a| a == "--window-size=1280,720"));
        assert!(result.args.iter().any(|a| a == "--window-size=1920,1080"));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_hide_scrollbars_false_suppresses_default_hide_scrollbars() {
        let opts = LaunchOptions {
            headless: true,
            hide_scrollbars: false,
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(
            !result.args.iter().any(|a| a == "--hide-scrollbars"),
            "--hide-scrollbars false should suppress agent-browser's default hide switch"
        );
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_start_maximized_suppresses_default_window_size() {
        let opts = LaunchOptions {
            headless: true,
            args: vec!["--start-maximized".to_string()],
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(!result.args.iter().any(|a| a == "--window-size=1280,720"));
        assert!(result.args.iter().any(|a| a == "--start-maximized"));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_disables_translate() {
        let opts = LaunchOptions::default();
        let result = build_chrome_args(&opts).unwrap();
        assert!(result
            .args
            .iter()
            .any(|a| a.contains("--disable-features") && a.contains("Translate")));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_webgpu_default_off() {
        let opts = LaunchOptions::default();
        let result = build_chrome_args(&opts).unwrap();
        assert!(!result.args.iter().any(|a| a == "--enable-unsafe-webgpu"));
        assert!(!result.args.iter().any(|a| a.contains("Vulkan")));
        assert!(!result
            .args
            .iter()
            .any(|a| a.starts_with("--use-webgpu-adapter")));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_confines_only_restricted_sessions_including_persistent_profiles() {
        for persistent in [false, true] {
            for restrict_webrtc in [false, true] {
                let profile = tempfile::tempdir().unwrap();
                let opts = LaunchOptions {
                    restrict_webrtc,
                    profile: persistent.then(|| profile.path().to_string_lossy().into_owned()),
                    args: vec![
                        "--webrtc-ip-handling-policy=default".to_string(),
                        "-webrtc-ip-handling-policy=default".to_string(),
                        "--webrtc-ip-handling-policy".to_string(),
                    ],
                    ..Default::default()
                };
                let result = build_chrome_args(&opts).unwrap();
                let policies: Vec<_> = result
                    .args
                    .iter()
                    .filter_map(|arg| webrtc_policy_value(arg))
                    .collect();
                if restrict_webrtc {
                    assert_eq!(policies, vec!["disable_non_proxied_udp"]);
                    assert!(has_confined_webrtc(&result.args));
                } else {
                    assert_eq!(policies, vec!["default", "default", ""]);
                    assert!(!has_confined_webrtc(&result.args));
                }
                if let Some(ref dir) = result.temp_user_data_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
    }

    #[test]
    fn test_build_args_confines_webrtc_before_end_of_options() {
        let opts = LaunchOptions {
            restrict_webrtc: true,
            args: vec!["--".to_string(), "about:blank".to_string()],
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(has_confined_webrtc(&result.args));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_ordinary_chrome_preserves_explicit_webrtc_opt_in() {
        for args in [
            vec![],
            vec!["--webrtc-ip-handling-policy=default".to_string()],
            vec!["--webrtc-ip-handling-policy=disable_non_proxied_udp".to_string()],
        ] {
            let opts = LaunchOptions {
                args: args.clone(),
                ..Default::default()
            };
            let result = build_chrome_args(&opts).unwrap();
            let policies: Vec<_> = result
                .args
                .iter()
                .filter_map(|arg| webrtc_policy_value(arg))
                .collect();
            let expected: Vec<_> = args
                .iter()
                .filter_map(|arg| webrtc_policy_value(arg))
                .collect();
            assert_eq!(policies, expected);
            assert_eq!(
                has_confined_webrtc(&result.args),
                has_confined_webrtc(&args)
            );
            if let Some(ref dir) = result.temp_user_data_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn test_webrtc_confinement_requires_unambiguous_launch_evidence() {
        let safe = "--webrtc-ip-handling-policy=disable_non_proxied_udp";
        for args in [
            vec![],
            vec!["--disable-background-networking"],
            vec!["--force-webrtc-ip-handling-policy=disable_non_proxied_udp"],
            vec!["--webrtc-ip-handling-policy=default"],
            vec!["-webrtc-ip-handling-policy"],
            vec![safe, "-webrtc-ip-handling-policy=default"],
            vec!["-webrtc-ip-handling-policy=default", safe],
            vec!["--", safe],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_string).collect();
            assert!(!has_confined_webrtc(&args), "{args:?}");
        }
        assert!(has_confined_webrtc(&[safe.to_string()]));
        assert!(has_confined_webrtc(&[
            "-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string()
        ]));
    }

    #[test]
    fn test_build_args_webgpu_includes_webgpu_flags() {
        let opts = LaunchOptions {
            webgpu: true,
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(result.args.iter().any(|a| a == "--enable-unsafe-webgpu"));
        if cfg!(target_os = "linux") {
            let features: Vec<&str> = result
                .args
                .iter()
                .find_map(|arg| arg.strip_prefix("--enable-features="))
                .unwrap()
                .split(',')
                .collect();
            assert!(features.contains(&"NetworkService"));
            assert!(features.contains(&"NetworkServiceInProcess"));
            assert!(features.contains(&"Vulkan"));
            assert!(result.args.iter().any(|a| a == "--use-angle=vulkan"));
            assert!(result.args.iter().any(|a| a == "--use-vulkan=swiftshader"));
            assert!(result
                .args
                .iter()
                .any(|a| a == "--use-webgpu-adapter=swiftshader"));
            assert!(result.args.iter().any(|a| a == "--disable-vulkan-surface"));
        } else {
            assert!(!result
                .args
                .iter()
                .any(|a| a.starts_with("--use-webgpu-adapter")));
        }
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_merges_user_enable_features() {
        let opts = LaunchOptions {
            webgpu: true,
            args: vec![
                "--enable-features=Foo,Bar".to_string(),
                "--some-other-flag".to_string(),
                // Duplicate of a preset feature must not repeat.
                "--enable-features=NetworkService".to_string(),
            ],
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        let flags: Vec<&String> = result
            .args
            .iter()
            .filter(|a| a.starts_with("--enable-features="))
            .collect();
        assert_eq!(flags.len(), 1, "user features must merge, not clobber");
        let features: Vec<&str> = flags[0]
            .strip_prefix("--enable-features=")
            .unwrap()
            .split(',')
            .collect();
        assert!(features.contains(&"NetworkService"));
        assert!(features.contains(&"Foo"));
        assert!(features.contains(&"Bar"));
        if cfg!(target_os = "linux") {
            assert!(
                features.contains(&"Vulkan"),
                "user --enable-features must not drop the WebGPU preset's Vulkan"
            );
        }
        assert_eq!(
            features.iter().filter(|f| **f == "NetworkService").count(),
            1
        );
        assert!(result.args.iter().any(|a| a == "--some-other-flag"));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_xvfb_applicable_tracks_effective_headed_mode() {
        // Plain headless: no display needed.
        assert!(!xvfb_applicable(&LaunchOptions::default()));
        // Headed: needs a display.
        assert!(xvfb_applicable(&LaunchOptions {
            headless: false,
            ..Default::default()
        }));
        // Nominally headless with extensions: build_chrome_args suppresses
        // --headless, so this runs headed and needs a display too.
        assert!(xvfb_applicable(&LaunchOptions {
            headless: true,
            extensions: Some(vec!["/tmp/ext".to_string()]),
            ..Default::default()
        }));
        // An empty extension list does not force headed mode.
        assert!(!xvfb_applicable(&LaunchOptions {
            headless: true,
            extensions: Some(Vec::new()),
            ..Default::default()
        }));
    }

    #[test]
    fn test_effectively_headless_tracks_extension_forced_headed_mode() {
        assert!(LaunchOptions::default().effectively_headless());
        assert!(!LaunchOptions {
            headless: false,
            ..Default::default()
        }
        .effectively_headless());
        assert!(!LaunchOptions {
            headless: true,
            extensions: Some(vec!["/tmp/ext".to_string()]),
            ..Default::default()
        }
        .effectively_headless());
        assert!(LaunchOptions {
            headless: true,
            extensions: Some(Vec::new()),
            ..Default::default()
        }
        .effectively_headless());
    }

    #[test]
    fn test_build_args_single_enable_features_flag() {
        let opts = LaunchOptions {
            webgpu: true,
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        // Chrome only honors the last --enable-features switch, so the preset
        // must never emit more than one.
        let count = result
            .args
            .iter()
            .filter(|a| a.starts_with("--enable-features="))
            .count();
        assert_eq!(count, 1);
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_enables_webmcp_by_default() {
        let result = build_chrome_args(&LaunchOptions::default()).unwrap();
        let features = result
            .args
            .iter()
            .find(|arg| arg.starts_with("--enable-features="))
            .unwrap();
        let features: Vec<&str> = features["--enable-features=".len()..].split(',').collect();
        for feature in ["WebMCP", "WebMCPTesting", "DevToolsWebMCPSupport"] {
            assert!(features.contains(&feature), "{features:?}");
        }
    }

    #[test]
    fn test_build_args_webmcp_opt_out() {
        let result = build_chrome_args(&LaunchOptions {
            webmcp: false,
            ..Default::default()
        })
        .unwrap();
        let features = result
            .args
            .iter()
            .find(|arg| arg.starts_with("--enable-features="))
            .unwrap();
        assert!(!features.contains("WebMCP"), "{features}");
    }

    #[test]
    fn test_build_args_headless_with_extensions_skips_headless_flag() {
        let opts = LaunchOptions {
            headless: true,
            extensions: Some(vec!["/tmp/my-ext".to_string()]),
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(
            !result.args.iter().any(|a| a.contains("--headless")),
            "headless flag should be omitted when extensions are present"
        );
        assert!(
            !result.args.iter().any(|a| a == "--hide-scrollbars"),
            "scrollbars should remain visible when extensions force headed mode"
        );
        assert!(
            !result.args.iter().any(|a| a.contains("--window-size")),
            "window-size should be omitted when extensions force headed mode"
        );
        assert!(result
            .args
            .iter()
            .any(|a| a.starts_with("--load-extension=")));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_headed_with_extensions_no_headless_flag() {
        let opts = LaunchOptions {
            headless: false,
            extensions: Some(vec!["/tmp/my-ext".to_string()]),
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(
            !result.args.iter().any(|a| a.contains("--headless")),
            "headless flag should not be present in headed mode"
        );
        assert!(result
            .args
            .iter()
            .any(|a| a.starts_with("--load-extension=")));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_ignore_https_errors_includes_flag() {
        let opts = LaunchOptions {
            ignore_https_errors: true,
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(result
            .args
            .iter()
            .any(|a| a == "--ignore-certificate-errors"));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_ignore_https_errors_default_no_flag() {
        let opts = LaunchOptions::default();
        let result = build_chrome_args(&opts).unwrap();
        assert!(!result
            .args
            .iter()
            .any(|a| a == "--ignore-certificate-errors"));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_smooth_scrolling_opt_in_omits_flag() {
        let opts = LaunchOptions {
            smooth_scrolling: true,
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(!result
            .args
            .iter()
            .any(|a| a == "--disable-smooth-scrolling"));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_disables_smooth_scrolling_headless_by_default() {
        let opts = LaunchOptions {
            headless: true,
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(result.args.iter().any(|a| a == "--headless=new"));
        assert!(result
            .args
            .iter()
            .any(|a| a == "--disable-smooth-scrolling"));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_disables_smooth_scrolling_headed_by_default() {
        let opts = LaunchOptions {
            headless: false,
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(!result.args.iter().any(|a| a.contains("--headless")));
        assert!(result
            .args
            .iter()
            .any(|a| a == "--disable-smooth-scrolling"));
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[cfg(windows)]
    #[test]
    fn has_exited_treats_job_query_failure_as_still_running() {
        let hostname =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/hostname.exe");
        let mut child = Child::spawn(&hostname, &[], false).unwrap();
        assert!(child.wait().unwrap().success());
        let mut process = ChromeProcess::for_test(child);
        assert!(process.has_exited());
        process.child.replace_job_with_non_job_handle_for_test();
        assert!(process.child.active_job_processes().is_err());
        assert!(!process.has_exited());
    }

    #[test]
    fn test_chrome_process_drop_cleans_temp_dir() {
        let dir = std::env::temp_dir().join(format!(
            "agent-browser-chrome-drop-test-{}",
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::create_dir_all(&dir);
        assert!(dir.exists());

        {
            // Simulate a ChromeProcess with a temp dir but a dummy child.
            // We can't actually spawn Chrome here, but we can verify the Drop
            // logic by creating a small helper process.
            let child = spawn_noop_child();
            let _process = ChromeProcess {
                child,
                ws_url: String::new(),
                temp_user_data_dir: Some(dir.clone()),
                temp_nss_home: None,
                #[cfg(unix)]
                pgid: None,
                launch_args: Vec::new(),
                #[cfg(target_os = "linux")]
                xvfb: None,
            };
            // _process dropped here
        }

        assert!(!dir.exists(), "Temp dir should be cleaned up on drop");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_write_xauth_file_wildcard_cookie_record() {
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!("xauth-test-{}", uuid::Uuid::new_v4()));
        write_xauth_file(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "authority file must be private");

        let bytes = std::fs::read(&path).unwrap();
        // family=FamilyWild, empty address, empty number
        assert_eq!(&bytes[..6], &[0xff, 0xff, 0, 0, 0, 0]);
        // name length + MIT-MAGIC-COOKIE-1
        assert_eq!(&bytes[6..8], &18u16.to_be_bytes());
        assert_eq!(&bytes[8..26], b"MIT-MAGIC-COOKIE-1");
        // 16-byte cookie
        assert_eq!(&bytes[26..28], &16u16.to_be_bytes());
        assert_eq!(bytes.len(), 28 + 16);

        // A second write must produce a different cookie.
        let path2 = std::env::temp_dir().join(format!("xauth-test-{}", uuid::Uuid::new_v4()));
        write_xauth_file(&path2).unwrap();
        assert_ne!(std::fs::read(&path2).unwrap()[28..], bytes[28..]);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&path2);
    }

    #[test]
    fn test_is_chrome_profile_name_simple() {
        assert!(is_chrome_profile_name("Default"));
        assert!(is_chrome_profile_name("Profile 1"));
        assert!(is_chrome_profile_name(""));
    }

    #[test]
    fn test_is_chrome_profile_name_paths() {
        assert!(!is_chrome_profile_name("/tmp/dir"));
        assert!(!is_chrome_profile_name("~/my-profile"));
        assert!(!is_chrome_profile_name("C:\\Users\\foo"));
        assert!(!is_chrome_profile_name("relative/path"));
    }

    /// Helper to create a fake Chrome user-data dir with a `Local State` file.
    fn create_fake_local_state(base: &Path, profiles: &[(&str, &str)]) {
        let mut info_cache = serde_json::Map::new();
        for (dir_name, display_name) in profiles {
            let mut entry = serde_json::Map::new();
            entry.insert(
                "name".to_string(),
                serde_json::Value::String(display_name.to_string()),
            );
            info_cache.insert(dir_name.to_string(), serde_json::Value::Object(entry));
        }

        let local_state = serde_json::json!({
            "profile": {
                "info_cache": info_cache
            }
        });

        std::fs::create_dir_all(base).unwrap();
        std::fs::write(
            base.join("Local State"),
            serde_json::to_string_pretty(&local_state).unwrap(),
        )
        .unwrap();
    }

    /// RAII guard that removes the temp directory on drop (even on panic).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            Self(std::env::temp_dir().join(format!(
                "agent-browser-test-{}-{}-{}",
                name,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl std::ops::Deref for TempDir {
        type Target = PathBuf;
        fn deref(&self) -> &PathBuf {
            &self.0
        }
    }

    #[test]
    fn test_list_chrome_profiles_valid() {
        let dir = TempDir::new("list-profiles");
        create_fake_local_state(&dir, &[("Default", "Person 1"), ("Profile 1", "Work")]);

        let profiles = list_chrome_profiles(&dir);
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[0].directory, "Default");
        assert_eq!(profiles[0].name, "Person 1");
        assert_eq!(profiles[1].directory, "Profile 1");
        assert_eq!(profiles[1].name, "Work");
    }

    #[test]
    fn test_list_chrome_profiles_missing_local_state() {
        let dir = TempDir::new("list-profiles-missing");
        std::fs::create_dir_all(&*dir).unwrap();
        let profiles = list_chrome_profiles(&dir);
        assert!(profiles.is_empty());
    }

    #[test]
    fn test_list_chrome_profiles_malformed_json() {
        let dir = TempDir::new("list-profiles-malformed");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(dir.join("Local State"), "not json").unwrap();
        let profiles = list_chrome_profiles(&dir);
        assert!(profiles.is_empty());
    }

    #[test]
    fn test_list_chrome_profiles_missing_info_cache() {
        let dir = TempDir::new("list-profiles-no-cache");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(dir.join("Local State"), r#"{"profile": {}}"#).unwrap();
        let profiles = list_chrome_profiles(&dir);
        assert!(profiles.is_empty());
    }

    #[test]
    fn test_resolve_chrome_profile_exact_directory() {
        let dir = TempDir::new("resolve-exact");
        create_fake_local_state(&dir, &[("Default", "Person 1"), ("Profile 1", "Work")]);

        let result = resolve_chrome_profile(&dir, "Default");
        assert_eq!(result.unwrap(), "Default");
    }

    #[test]
    fn test_resolve_chrome_profile_display_name_case_insensitive() {
        let dir = TempDir::new("resolve-display");
        create_fake_local_state(&dir, &[("Default", "Person 1"), ("Profile 1", "Work")]);

        let result = resolve_chrome_profile(&dir, "work");
        assert_eq!(result.unwrap(), "Profile 1");
    }

    #[test]
    fn test_resolve_chrome_profile_directory_name_case_insensitive() {
        let dir = TempDir::new("resolve-dir-ci");
        create_fake_local_state(&dir, &[("Default", "Person 1"), ("Profile 1", "Work")]);

        let result = resolve_chrome_profile(&dir, "default");
        assert_eq!(result.unwrap(), "Default");
    }

    #[test]
    fn test_resolve_chrome_profile_not_found() {
        let dir = TempDir::new("resolve-notfound");
        create_fake_local_state(&dir, &[("Default", "Person 1")]);

        let result = resolve_chrome_profile(&dir, "Nonexistent");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("not found"));
        assert!(err.contains("Default"));
        assert!(err.contains("full path"));
    }

    #[test]
    fn test_resolve_chrome_profile_ambiguous_display_name() {
        let dir = TempDir::new("resolve-ambiguous");
        create_fake_local_state(&dir, &[("Default", "Work"), ("Profile 1", "Work")]);

        let result = resolve_chrome_profile(&dir, "Work");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("Ambiguous"));
        assert!(err.contains("Default"));
        assert!(err.contains("Profile 1"));
    }

    /// Helper to create a fake Chrome profile directory with some files.
    fn create_fake_profile(user_data_dir: &Path, profile_dir: &str) {
        let profile_path = user_data_dir.join(profile_dir);
        std::fs::create_dir_all(profile_path.join("Local Storage/leveldb")).unwrap();
        std::fs::write(profile_path.join("Cookies"), "fake-cookies").unwrap();
        std::fs::write(
            profile_path.join("Local Storage/leveldb/CURRENT"),
            "fake-leveldb",
        )
        .unwrap();
        // Create an excluded directory to verify it's skipped
        std::fs::create_dir_all(profile_path.join("Cache")).unwrap();
        std::fs::write(profile_path.join("Cache/data_0"), "cache-data").unwrap();
    }

    #[test]
    fn test_copy_chrome_profile_structure() {
        let src = TempDir::new("copy-src");
        create_fake_local_state(&src, &[("Default", "Person 1")]);
        create_fake_profile(&src, "Default");

        let temp_path = copy_chrome_profile(&src, "Default", test_deadline()).unwrap();
        let temp = TempDir(temp_path);

        assert!(temp.join("Local State").is_file());
        assert!(temp.join("Default/Cookies").is_file());
        assert!(temp.join("Default/Local Storage/leveldb/CURRENT").is_file());
        assert_eq!(
            std::fs::read_to_string(temp.join("Default/Cookies")).unwrap(),
            "fake-cookies"
        );
        assert_eq!(
            std::fs::read_to_string(temp.join("Default/Local Storage/leveldb/CURRENT")).unwrap(),
            "fake-leveldb"
        );
        assert!(!temp.join("Default/Cache").exists());
    }

    #[test]
    fn test_copy_chrome_profile_normalizes_crashed_exit_type() {
        let compact = r#"{"a":1,"profile":{"exit_type":"Crashed","name":"x"}}"#;
        let spaced = "{ \"profile\": { \"exit_type\" : \"Crashed\" } }";
        for (name, prefs, normalized) in [
            ("compact", Some(compact), true),
            ("spaced", Some(spaced), true),
            (
                "normal",
                Some(r#"{"profile":{"exit_type":"Normal"}}"#),
                false,
            ),
            ("missing-field", Some(r#"{"profile":{}}"#), false),
            (
                "malformed",
                Some(r#"{"profile":{"exit_type":"Crashed""#),
                false,
            ),
            ("missing-file", None, false),
        ] {
            let src = TempDir::new(&format!("copy-exit-{name}"));
            create_fake_local_state(&src, &[("Default", "Person 1")]);
            create_fake_profile(&src, "Default");
            if let Some(p) = prefs {
                std::fs::write(src.join("Default/Preferences"), p).unwrap();
            }
            let temp = TempDir(copy_chrome_profile(&src, "Default", test_deadline()).unwrap());
            let copied = std::fs::read(temp.join("Default/Preferences")).ok();
            match prefs {
                None => assert!(copied.is_none(), "{name}"),
                Some(p) if normalized => {
                    let mut want: serde_json::Value = serde_json::from_str(p).unwrap();
                    want["profile"]["exit_type"] = "Normal".into();
                    let got: serde_json::Value = serde_json::from_slice(&copied.unwrap()).unwrap();
                    assert_eq!(got, want, "{name}");
                }
                Some(p) => assert_eq!(copied.unwrap(), p.as_bytes(), "{name}"),
            }
            if let Some(p) = prefs {
                let source = std::fs::read(src.join("Default/Preferences")).unwrap();
                assert_eq!(source, p.as_bytes(), "{name}");
            }
        }
    }

    #[test]
    fn test_copy_chrome_profile_missing_source() {
        let src = TempDir::new("copy-missing-src");
        std::fs::create_dir_all(&*src).unwrap();

        let result = copy_chrome_profile(&src, "Nonexistent", test_deadline());
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Profile directory not found"));
    }

    #[test]
    fn test_copy_chrome_profile_missing_local_state() {
        let src = TempDir::new("copy-no-ls");
        let profile_path = src.join("Default");
        std::fs::create_dir_all(&profile_path).unwrap();
        std::fs::write(profile_path.join("Cookies"), "data").unwrap();

        let temp_path = copy_chrome_profile(&src, "Default", test_deadline()).unwrap();
        let temp = TempDir(temp_path);

        assert!(!temp.join("Local State").exists());
        assert!(temp.join("Default/Cookies").is_file());
    }

    /// A profile copy keeps what reusing a login needs and leaves the heavy,
    /// non-auth directories and the session files behind (#2637).
    ///
    /// Sign-in state is not only in `Cookies`: sites that keep their session in
    /// `Local Storage` or `IndexedDB` (Firebase Auth and several SPAs) stay
    /// signed in only if those directories come along.
    #[test]
    fn test_copy_chrome_profile_keeps_auth_and_skips_heavy_entries() {
        let src = TempDir::new("copy-auth-only");
        create_fake_local_state(&src, &[("Default", "Person 1")]);
        let profile = src.join("Default");
        std::fs::create_dir_all(&profile).unwrap();
        for file in ["Cookies", "Preferences", "Login Data", "Web Data"] {
            std::fs::write(profile.join(file), "auth").unwrap();
        }
        std::fs::create_dir_all(profile.join("Network")).unwrap();
        std::fs::write(profile.join("Network/Cookies"), "auth").unwrap();
        std::fs::create_dir_all(profile.join("Local Storage/leveldb")).unwrap();
        std::fs::write(profile.join("Local Storage/leveldb/000003.log"), "auth").unwrap();
        // IndexedDB holds auth state for some sites, so it must survive.
        std::fs::create_dir_all(profile.join("IndexedDB/https_example.com_0.indexeddb.leveldb"))
            .unwrap();
        std::fs::write(
            profile.join("IndexedDB/https_example.com_0.indexeddb.leveldb/000005.ldb"),
            "auth",
        )
        .unwrap();
        let heavy_dirs = [
            "Extensions",
            "Extension State",
            "Sessions",
            "Cache",
            "Code Cache",
            "Service Worker",
        ];
        for dir in heavy_dirs {
            std::fs::create_dir_all(profile.join(dir)).unwrap();
            std::fs::write(profile.join(dir).join("bulk"), "heavy").unwrap();
        }
        for file in ["History", "Favicons", "Current Session", "Last Tabs"] {
            std::fs::write(profile.join(file), "heavy").unwrap();
        }

        let temp = TempDir(copy_chrome_profile(&src, "Default", test_deadline()).unwrap());
        let copied = temp.join("Default");

        for file in [
            "Cookies",
            "Preferences",
            "Login Data",
            "Web Data",
            "Network/Cookies",
            "Local Storage/leveldb/000003.log",
            "IndexedDB/https_example.com_0.indexeddb.leveldb/000005.ldb",
        ] {
            assert!(copied.join(file).is_file(), "{file} must be copied");
        }
        for dir in heavy_dirs {
            assert!(!copied.join(dir).exists(), "{dir} must not be copied");
        }
        for file in ["History", "Favicons", "Current Session", "Last Tabs"] {
            assert!(!copied.join(file).exists(), "{file} must not be copied");
        }
    }

    /// A symlink inside a profile can point anywhere, so the copy skips it
    /// instead of following it out of the profile or into a loop.
    #[cfg(unix)]
    #[test]
    fn test_copy_dir_recursive_skips_symlinks() {
        let src = TempDir::new("copy-symlink-src");
        let dst = TempDir::new("copy-symlink-dst");
        let outside = TempDir::new("copy-symlink-outside");
        std::fs::create_dir_all(&*outside).unwrap();
        std::fs::write(outside.join("secret"), "secret").unwrap();
        std::fs::create_dir_all(src.join("keep")).unwrap();
        std::fs::write(src.join("keep/data"), "keep-data").unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), src.join("linked-file")).unwrap();
        std::os::unix::fs::symlink(&*outside, src.join("linked-dir")).unwrap();
        std::os::unix::fs::symlink(&*src, src.join("loop")).unwrap();

        copy_dir_recursive(&src, &dst, test_deadline()).unwrap();

        assert!(dst.join("keep/data").is_file());
        for link in ["linked-file", "linked-dir", "loop"] {
            assert!(
                std::fs::symlink_metadata(dst.join(link)).is_err(),
                "{link} must not be copied"
            );
        }
    }

    #[test]
    fn test_copy_dir_recursive_excludes() {
        let src = TempDir::new("copy-excludes-src");
        let dst = TempDir::new("copy-excludes-dst");
        std::fs::create_dir_all(src.join("keep")).unwrap();
        std::fs::write(src.join("keep/data"), "keep-data").unwrap();
        for excluded in PROFILE_COPY_EXCLUDE_DIRS {
            std::fs::create_dir_all(src.join(excluded)).unwrap();
            std::fs::write(src.join(excluded).join("file"), "excluded").unwrap();
        }
        for excluded in PROFILE_COPY_EXCLUDE_FILES {
            std::fs::write(src.join(excluded), "excluded").unwrap();
        }

        copy_dir_recursive(&src, &dst, test_deadline()).unwrap();

        assert!(dst.join("keep/data").is_file());
        for excluded in PROFILE_COPY_EXCLUDE_DIRS {
            assert!(
                !dst.join(excluded).exists(),
                "{} should be excluded",
                excluded
            );
        }
        for excluded in PROFILE_COPY_EXCLUDE_FILES {
            assert!(
                !dst.join(excluded).exists(),
                "{} should be excluded",
                excluded
            );
        }
    }

    #[test]
    fn test_build_args_use_real_keychain_true() {
        let opts = LaunchOptions {
            use_real_keychain: true,
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(
            !result.args.iter().any(|a| a == "--password-store=basic"),
            "should NOT have --password-store=basic when use_real_keychain is true"
        );
        assert!(
            !result.args.iter().any(|a| a == "--use-mock-keychain"),
            "should NOT have --use-mock-keychain when use_real_keychain is true"
        );
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_use_real_keychain_false_default() {
        let opts = LaunchOptions::default();
        let result = build_chrome_args(&opts).unwrap();
        assert!(
            result.args.iter().any(|a| a == "--password-store=basic"),
            "should have --password-store=basic by default"
        );
        assert!(
            result.args.iter().any(|a| a == "--use-mock-keychain"),
            "should have --use-mock-keychain by default"
        );
        if let Some(ref dir) = result.temp_user_data_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn test_build_args_profile_path_preserves_keychain_flags() {
        let opts = LaunchOptions {
            profile: Some("/tmp/my-profile".to_string()),
            ..Default::default()
        };
        let result = build_chrome_args(&opts).unwrap();
        assert!(result
            .args
            .iter()
            .any(|a| a == "--user-data-dir=/tmp/my-profile"));
        assert!(
            result.args.iter().any(|a| a == "--password-store=basic"),
            "profile path should keep keychain flags"
        );
    }

    // -------------------------------------------------------------------
    // auto_connect_cdp discovery-order tests (#1210, #1206)
    // -------------------------------------------------------------------

    /// When DevToolsActivePort provides a ws_path and the port is reachable,
    /// `resolve_cdp_from_active_port` should return the exact ws_path URL
    /// WITHOUT calling HTTP discovery first.
    #[tokio::test]
    async fn test_resolve_cdp_from_active_port_prefers_ws_path() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WsMsg;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ws_path = "/devtools/browser/test-uuid-1234".to_string();

        let server = tokio::spawn(async move {
            // accept: verify_ws_endpoint() WebSocket handshake
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            if let Some(Ok(WsMsg::Text(text))) = ws.next().await {
                let req: serde_json::Value = serde_json::from_str(&text).unwrap();
                let id = req.get("id").unwrap();
                let reply = format!(
                    r#"{{"id":{},"result":{{"protocolVersion":"1.3","product":"Chrome/147"}}}}"#,
                    id
                );
                ws.send(WsMsg::Text(reply)).await.unwrap();
            }
            let _ = ws.close(None).await;
        });

        let result = resolve_cdp_from_active_port(port, &ws_path).await;
        assert!(result.is_ok(), "should succeed: {:?}", result);
        let url = result.unwrap();
        assert!(
            url.contains("test-uuid-1234"),
            "should use exact ws_path from DevToolsActivePort, got: {}",
            url
        );
        assert_eq!(url, format!("ws://127.0.0.1:{}{}", port, ws_path));
        server.await.unwrap();
    }

    /// Chrome 144+ holds the WebSocket handshake while the remote-debugging
    /// permission prompt is open. A handshake that completes after a few
    /// seconds must still resolve through the exact ws_path (#1365).
    #[tokio::test]
    async fn test_resolve_cdp_from_active_port_waits_for_permission_prompt() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as WsMsg;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ws_path = "/devtools/browser/prompt-uuid".to_string();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(3)).await;
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            if let Some(Ok(WsMsg::Text(text))) = ws.next().await {
                let req: serde_json::Value = serde_json::from_str(&text).unwrap();
                let id = req.get("id").unwrap();
                let reply = format!(
                    r#"{{"id":{},"result":{{"protocolVersion":"1.3","product":"Chrome/148"}}}}"#,
                    id
                );
                ws.send(WsMsg::Text(reply)).await.unwrap();
            }
            let _ = ws.close(None).await;
        });

        let result = resolve_cdp_from_active_port(port, &ws_path).await;
        assert_eq!(result, Ok(format!("ws://127.0.0.1:{}{}", port, ws_path)));
        server.await.unwrap();
    }

    /// When the exact ws_path connection fails, `resolve_cdp_from_active_port`
    /// should fall back to HTTP discovery.
    #[tokio::test]
    async fn test_resolve_cdp_from_active_port_falls_back_to_http_discovery() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            // 1st accept: verify_ws_endpoint() ws_path probe — reject (just close)
            let (s1, _) = listener.accept().await.unwrap();
            drop(s1);

            // 2nd accept: HTTP /json/version from discover_cdp_url()
            let (mut s2, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = s2.read(&mut buf).await;
            let body = format!(
                r#"{{"webSocketDebuggerUrl":"ws://127.0.0.1:{}/devtools/browser/fallback-uuid"}}"#,
                port
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{}",
                body.len(),
                body
            );
            s2.write_all(resp.as_bytes()).await.unwrap();
        });

        let result = resolve_cdp_from_active_port(port, "/devtools/browser/nonexistent-uuid").await;
        assert!(result.is_ok(), "should fall back to HTTP: {:?}", result);
        let url = result.unwrap();
        assert!(
            url.contains("fallback-uuid"),
            "should use HTTP discovery fallback, got: {}",
            url
        );
        server.await.unwrap();
    }

    /// When neither ws_path nor HTTP discovery works, return an error.
    #[tokio::test]
    async fn test_resolve_cdp_from_active_port_both_fail() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let result = resolve_cdp_from_active_port(port, "/devtools/browser/dead").await;
        assert!(
            matches!(result, Err(ActivePortError::Unreachable(_))),
            "should fail when nothing is listening: {:?}",
            result
        );
    }

    /// A handshake still held open when the timeout expires means Chrome is
    /// showing the permission prompt. Resolution must stop without HTTP
    /// discovery, which would open a second prompt (#1365).
    #[tokio::test]
    async fn test_resolve_cdp_from_active_port_stops_while_prompt_is_open() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (held, _) = listener.accept().await.unwrap();
            let second = tokio::time::timeout(Duration::from_secs(2), listener.accept()).await;
            drop(held);
            second.is_ok()
        });

        let result = resolve_cdp_from_active_port_within(
            port,
            "/devtools/browser/prompt",
            Duration::from_millis(300),
        )
        .await;
        assert_eq!(result, Err(ActivePortError::AwaitingApproval));
        assert!(
            !server.await.unwrap(),
            "HTTP discovery must not run while the prompt is open"
        );
    }

    #[test]
    fn auto_connect_wait_stays_below_client_read_timeout() {
        let client_floor =
            crate::connection::read_timeout_for(&serde_json::json!({}), "auto-connect-floor");
        assert!(AUTO_CONNECT_WS_VERIFY_TIMEOUT < client_floor);
    }

    #[cfg(unix)]
    mod sweep {
        use super::super::*;
        use std::os::unix::fs::symlink;

        fn dead_pid() -> u32 {
            let mut child = Command::new("true").spawn().unwrap();
            child.wait().unwrap();
            child.id()
        }

        fn local_lock(pid: u32) -> Option<String> {
            Some(format!("{}-{pid}", local_hostname().unwrap()))
        }

        fn profile(root: &Path, prefix: &str, lock: Option<String>) -> PathBuf {
            let path = root.join(format!("{prefix}{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            if let Some(target) = lock {
                symlink(target, path.join("SingletonLock")).unwrap();
            }
            path
        }

        #[test]
        fn classifies_temp_profiles() {
            use TempProfileState::*;
            let root = tempfile::tempdir().unwrap();
            let chrome = "agent-browser-chrome-";
            let cases = [
                (chrome, local_lock(dead_pid()), Stale),
                ("agent-browser-profile-", None, Stale),
                (chrome, local_lock(std::process::id()), Active),
                (chrome, Some("elsewhere-1".into()), Skip),
                (chrome, Some("garbage".into()), Skip),
                ("unrelated-", None, Skip),
            ];
            for (case, (prefix, lock, expected)) in cases.into_iter().enumerate() {
                let path = profile(root.path(), prefix, lock);
                let state = classify_temp_profile(&path, Duration::ZERO);
                assert_eq!(state, expected, "case {case}");
            }
            let stale = profile(root.path(), chrome, None);
            assert_eq!(classify_temp_profile(&stale, STALE_PROFILE_MIN_AGE), Recent);
            let link = root
                .path()
                .join(format!("{chrome}{}", uuid::Uuid::new_v4()));
            symlink(&stale, &link).unwrap();
            assert_eq!(classify_temp_profile(&link, Duration::ZERO), Skip);
            let named = root.path().join("agent-browser-profile-work");
            std::fs::create_dir(&named).unwrap();
            assert_eq!(classify_temp_profile(&named, Duration::ZERO), Skip);
        }

        #[test]
        fn sweep_removes_stale_profiles_up_to_the_cap_and_keeps_live_ones() {
            let root = tempfile::tempdir().unwrap();
            let count = STALE_PROFILE_MAX_PER_SWEEP + 5;
            for _ in 0..count {
                profile(root.path(), "agent-browser-profile-", None);
                let live = local_lock(std::process::id());
                profile(root.path(), "agent-browser-chrome-", live);
            }

            sweep_stale_temp_profiles(root.path(), Duration::ZERO);

            let left = |kind: &str| {
                std::fs::read_dir(root.path())
                    .unwrap()
                    .flatten()
                    .filter(|entry| entry.file_name().to_string_lossy().contains(kind))
                    .count()
            };
            assert_eq!(left("chrome"), count);
            assert_eq!(left("profile"), 5);
        }

        #[test]
        fn spawned_sweep_removes_stale_profiles_without_touching_live_ones() {
            let root = tempfile::tempdir().unwrap();
            let stale = profile(root.path(), "agent-browser-profile-", None);
            let live = profile(
                root.path(),
                "agent-browser-chrome-",
                local_lock(std::process::id()),
            );

            spawn_stale_temp_profile_sweep(root.path().to_path_buf(), Duration::ZERO)
                .expect("sweep thread")
                .join()
                .unwrap();

            assert!(!stale.exists(), "stale profile should be swept");
            assert!(live.exists(), "live profile must survive the sweep");
        }

        #[test]
        fn prepare_profile_preferences_sets_network_prediction_never_and_preserves_keys() {
            let root = tempfile::tempdir().unwrap();
            prepare_profile_preferences(root.path(), &[]);
            let fresh: serde_json::Value = serde_json::from_slice(
                &std::fs::read(root.path().join("Default/Preferences")).unwrap(),
            )
            .unwrap();
            assert_eq!(fresh["net"]["network_prediction_options"], 2);
            assert_eq!(
                fresh["webrtc"]["ip_handling_policy"],
                "disable_non_proxied_udp"
            );

            let custom_dir = root.path().join("Profile 1");
            std::fs::create_dir_all(&custom_dir).unwrap();
            std::fs::write(
                custom_dir.join("Preferences"),
                r#"{"browser":{"existing":true},"net":{"other":1}}"#,
            )
            .unwrap();
            prepare_profile_preferences(
                root.path(),
                &["--profile-directory=Profile 1".to_string()],
            );
            let merged: serde_json::Value =
                serde_json::from_slice(&std::fs::read(custom_dir.join("Preferences")).unwrap())
                    .unwrap();
            assert_eq!(merged["browser"]["existing"], true);
            assert_eq!(merged["net"]["other"], 1);
            assert_eq!(merged["net"]["network_prediction_options"], 2);

            // Path-traversal arguments fall back to Default instead of escaping.
            let traversal = tempfile::tempdir().unwrap();
            prepare_profile_preferences(
                traversal.path(),
                &["--profile-directory=../escape".to_string()],
            );
            assert!(traversal.path().join("Default/Preferences").is_file());

            // Symlinked profile directories (even with a trailing slash in
            // `--profile-directory`) are never followed.
            #[cfg(unix)]
            {
                let sym_root = tempfile::tempdir().unwrap();
                let outside = tempfile::tempdir().unwrap();
                std::os::unix::fs::symlink(outside.path(), sym_root.path().join("Linked")).unwrap();
                prepare_profile_preferences(
                    sym_root.path(),
                    &["--profile-directory=Linked/".to_string()],
                );
                assert!(!outside.path().join("Preferences").exists());
            }
        }
    }
}
