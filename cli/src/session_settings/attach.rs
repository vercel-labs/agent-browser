//! The one place that says where a setting can take effect: in the browser
//! this daemon launches, or in the browser it attached to.
//!
//! The planner reads `reach` to decide whether a patch changes the session,
//! waits for the attach, or is ignored, and the Firefox attach code applies
//! what `reach` calls in place.

use super::running::Connection;
use super::spec::{Key, RESTORE_UNIT};

/// The engine whose attached browser agent-browser drives over WebDriver BiDi.
pub(super) const FIREFOX: &str = "firefox";

/// Where a setting can take effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Where {
    /// Relaunches a local browser; takes effect in place in any attached browser without reconnecting.
    AttachInPlace,
    /// Relaunches a local browser or attached Firefox; takes effect in place in any other attached browser.
    NonFirefoxAttachInPlace,
    /// Only in a browser this daemon launches.
    Launch,
    /// In any attached browser, once the session attaches again.
    Attach,
    /// In place in an attached Firefox; ignored in any other attached browser.
    FirefoxOnly,
    /// In place in an attached Firefox; otherwise once the session attaches again.
    FirefoxOrAttach,
    /// The engine selector, which an attach that drives Firefox has to record.
    Engine,
}

/// Where `key` can take effect.
pub fn placement(key: Key) -> Where {
    if RESTORE_UNIT.contains(&key) {
        return Where::Attach;
    }
    match key {
        Key::UserAgent => Where::FirefoxOnly,
        Key::DownloadPath => Where::FirefoxOrAttach,
        Key::Engine => Where::Engine,
        Key::SmoothScrolling => Where::AttachInPlace,
        Key::Capture => Where::NonFirefoxAttachInPlace,
        Key::AllowFileAccess
        | Key::Args
        | Key::ExecutablePath
        | Key::Extensions
        | Key::Headed
        | Key::HideScrollbars
        | Key::NoXvfb
        | Key::Profile
        | Key::Proxy
        | Key::ProxyBypass
        | Key::ProxyUsername
        | Key::ProxyPassword
        | Key::StorageState
        | Key::Webgpu => Where::Launch,
        Key::Cdp
        | Key::CdpHeaders
        | Key::AutoConnect
        | Key::Provider
        | Key::Device
        | Key::IgnoreHttpsErrors
        | Key::Webmcp
        | Key::CaCert
        | Key::ClearCaCert
        | Key::InitScripts
        | Key::Enable
        | Key::Plugins
        | Key::ColorScheme
        | Key::AllowedDomains
        | Key::ActionPolicy
        | Key::ConfirmActions
        | Key::IdleTimeout
        | Key::DefaultTimeout
        | Key::NoAutoDialog
        | Key::PinTab
        | Key::Debug
        | Key::RestoreKey
        | Key::RestoreSave
        | Key::RestoreCheckUrl
        | Key::RestoreCheckText
        | Key::RestoreCheckFn => Where::Attach,
    }
}

/// What a plan knows about the engine of the browser the session attaches to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    /// Firefox, which agent-browser drives over WebDriver BiDi.
    Firefox,
    /// Any other browser, attached over CDP.
    Other,
    /// A `cdp` target the session has not attached to yet, which may turn out to be Firefox.
    Undetected,
}

/// What a session attached to a browser driven by `engine` does with a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Reported as ignored: nothing in the attached browser changes.
    Ignored,
    /// It takes effect through a launch, or through a fresh attach.
    Launch,
    /// The browser takes it in place, without reconnecting.
    InPlace,
    /// Carried into the attach, which keeps it for an engine that takes it and
    /// reports it as ignored otherwise.
    Awaiting,
}

/// How the browser this session attaches to takes `key`, where `selects_firefox` says
/// whether the session records Firefox as its engine or the request names it.
pub fn reach(key: Key, engine: Engine, selects_firefox: bool) -> Reach {
    match placement(key) {
        Where::Launch => Reach::Ignored,
        Where::AttachInPlace => Reach::InPlace,
        Where::NonFirefoxAttachInPlace => match engine {
            Engine::Firefox => Reach::Launch,
            Engine::Other | Engine::Undetected => Reach::InPlace,
        },
        Where::Attach => Reach::Launch,
        Where::FirefoxOnly => match engine {
            Engine::Firefox => Reach::InPlace,
            Engine::Other => Reach::Ignored,
            Engine::Undetected => Reach::Awaiting,
        },
        Where::FirefoxOrAttach => match engine {
            Engine::Firefox => Reach::InPlace,
            Engine::Other | Engine::Undetected => Reach::Launch,
        },
        Where::Engine if selects_firefox => Reach::Launch,
        Where::Engine => Reach::Ignored,
    }
}

/// Whether a patch leaves the session on the browser it already drives, or
/// moves it to another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transition {
    Reuse,
    Replace,
}

/// The browser a patch lands the session on, decided once before any setting
/// is, so every setting sees the same destination whatever order the patch
/// names them in.
#[derive(Clone, Debug, PartialEq)]
pub struct Destination {
    pub transition: Transition,
    pub to: Connection,
    pub engine: Engine,
    pub selects_firefox: bool,
    pub ambient_targets: bool,
}

impl Destination {
    /// Whether the patch leaves the session on another browser.
    pub fn replaces(&self) -> bool {
        self.transition == Transition::Replace
    }

    /// Whether the destination is a browser agent-browser does not launch.
    pub fn is_external(&self) -> bool {
        self.to != Connection::Local
    }

    /// What a session attached to the destination does with `key`.
    pub fn reach(&self, key: Key) -> Reach {
        if self.to == Connection::Local {
            return Reach::Launch;
        }
        reach(key, self.engine, self.selects_firefox)
    }

    /// The destination with the engine an attach or a preflight found.
    pub fn with_engine(&self, engine: Engine) -> Destination {
        Destination {
            engine,
            selects_firefox: self.selects_firefox || engine == Engine::Firefox,
            ..self.clone()
        }
    }
}
