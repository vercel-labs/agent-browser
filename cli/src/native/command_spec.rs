#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Cdp,
    Bidi,
    WebDriver,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Protocols(u8);

impl Protocols {
    pub const CDP: Self = Self(1);
    pub const BIDI: Self = Self(2);
    pub const WEBDRIVER: Self = Self(4);
    pub const CDP_BIDI: Self = Self(Self::CDP.0 | Self::BIDI.0);
    pub const CDP_WEBDRIVER: Self = Self(Self::CDP.0 | Self::WEBDRIVER.0);
    pub const ALL: Self = Self(Self::CDP.0 | Self::BIDI.0 | Self::WEBDRIVER.0);

    pub const fn contains(self, protocol: Protocol) -> bool {
        let bit = match protocol {
            Protocol::Cdp => Self::CDP.0,
            Protocol::Bidi => Self::BIDI.0,
            Protocol::WebDriver => Self::WEBDRIVER.0,
        };
        self.0 & bit != 0
    }
}

/// A page command with one implementation shared by CDP, WebDriver BiDi, and WebDriver Classic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageCommand {
    GetText,
    InnerText,
    InnerHtml,
    InputValue,
    GetAttribute,
    IsVisible,
    IsEnabled,
    IsChecked,
    BoundingBox,
    Styles,
    Focus,
    Clear,
    SelectAll,
    Highlight,
    Dispatch,
    ScrollIntoView,
    SetValue,
    Count,
    Url,
    Title,
    StorageGet,
    StorageSet,
    StorageClear,
    Wait,
    WaitForUrl,
    WaitForLoadState,
    WaitForFunction,
}

/// How an action runs: by each protocol's own handler, or by the shared page command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exec {
    Native,
    Shared(PageCommand),
}

/// Trust boundary of a daemon action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    /// Stays inside the browser session without host process spawn, host file I/O, or security/daemon mutation.
    Browser,
    /// Touches host files, spawns host processes, changes launch/security state, or accesses host credentials.
    Host,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub action: &'static str,
    pub launches: bool,
    pub on: Protocols,
    pub exec: Exec,
    pub boundary: Boundary,
}

macro_rules! command {
    ($action:literal, $launches:expr, $protocols:expr) => {
        CommandSpec {
            action: $action,
            launches: $launches,
            on: $protocols,
            exec: Exec::Native,
            boundary: Boundary::Browser,
        }
    };
    ($action:literal, $launches:expr, $protocols:expr, host) => {
        CommandSpec {
            action: $action,
            launches: $launches,
            on: $protocols,
            exec: Exec::Native,
            boundary: Boundary::Host,
        }
    };
    ($action:literal, $launches:expr, $protocols:expr, $shared:ident) => {
        CommandSpec {
            action: $action,
            launches: $launches,
            on: $protocols,
            exec: Exec::Shared(PageCommand::$shared),
            boundary: Boundary::Browser,
        }
    };
}

pub const SPECS: &[CommandSpec] = &[
    command!("a11y", true, Protocols::CDP),
    command!("addinitscript", true, Protocols::CDP, host),
    command!("addscript", true, Protocols::CDP_WEBDRIVER),
    command!("addstyle", true, Protocols::CDP_WEBDRIVER),
    command!("auth_delete", false, Protocols::ALL, host),
    command!("auth_list", false, Protocols::ALL, host),
    command!("auth_login", true, Protocols::CDP, host),
    command!("auth_save", false, Protocols::ALL, host),
    command!("auth_show", false, Protocols::ALL, host),
    command!("back", true, Protocols::ALL),
    command!("boundingbox", true, Protocols::ALL, BoundingBox),
    command!("bringtofront", true, Protocols::CDP_WEBDRIVER),
    command!("cdp_url", false, Protocols::CDP, host),
    command!("check", true, Protocols::ALL),
    command!("clear", true, Protocols::ALL, Clear),
    command!("click", true, Protocols::ALL),
    command!("clipboard", true, Protocols::CDP, host),
    command!("close", false, Protocols::ALL),
    command!("confirm", false, Protocols::ALL, host),
    command!("console", true, Protocols::CDP_BIDI),
    command!("content", true, Protocols::ALL),
    command!("cookies_clear", true, Protocols::ALL),
    command!("cookies_get", true, Protocols::ALL),
    command!("cookies_set", true, Protocols::ALL),
    command!("count", true, Protocols::ALL, Count),
    command!("credentials", true, Protocols::CDP_BIDI),
    command!("credentials_delete", false, Protocols::ALL, host),
    command!("credentials_get", false, Protocols::ALL, host),
    command!("credentials_list", false, Protocols::ALL, host),
    command!("credentials_set", false, Protocols::ALL, host),
    command!("dblclick", true, Protocols::ALL),
    command!("deny", false, Protocols::ALL, host),
    command!("device", true, Protocols::CDP_BIDI),
    command!("device_list", false, Protocols::ALL),
    command!("dialog", true, Protocols::ALL),
    command!("diff_screenshot", true, Protocols::ALL, host),
    command!("diff_snapshot", true, Protocols::ALL, host),
    command!("diff_url", true, Protocols::ALL, host),
    command!("dispatch", true, Protocols::ALL, Dispatch),
    command!("download", true, Protocols::CDP_BIDI, host),
    command!("drag", true, Protocols::ALL),
    command!("emulatemedia", true, Protocols::CDP_BIDI),
    command!("errors", true, Protocols::CDP_BIDI),
    command!("evalhandle", true, Protocols::CDP_BIDI),
    command!("evaluate", true, Protocols::ALL),
    command!("expose", true, Protocols::CDP, host),
    command!("fill", true, Protocols::ALL),
    command!("find", true, Protocols::CDP_BIDI),
    command!("flow_list", false, Protocols::ALL, host),
    command!("flow_run", false, Protocols::ALL, host),
    command!("flow_save", false, Protocols::ALL, host),
    command!("flow_steps", false, Protocols::ALL, host),
    command!("focus", true, Protocols::ALL, Focus),
    command!("forward", true, Protocols::ALL),
    command!("frame", true, Protocols::ALL),
    command!("geolocation", true, Protocols::CDP_BIDI),
    command!("getattribute", true, Protocols::ALL, GetAttribute),
    command!("getbyalttext", true, Protocols::CDP_BIDI),
    command!("getbylabel", true, Protocols::CDP_BIDI),
    command!("getbyplaceholder", true, Protocols::CDP_BIDI),
    command!("getbyrole", true, Protocols::CDP_BIDI),
    command!("getbytestid", true, Protocols::CDP_BIDI),
    command!("getbytext", true, Protocols::CDP_BIDI),
    command!("getbytitle", true, Protocols::CDP_BIDI),
    command!("gettext", true, Protocols::ALL, GetText),
    command!("har_start", true, Protocols::CDP_BIDI),
    command!("har_stop", false, Protocols::CDP_BIDI, host),
    command!("headers", true, Protocols::CDP_BIDI),
    command!("highlight", true, Protocols::ALL, Highlight),
    command!("hover", true, Protocols::ALL),
    command!("innerhtml", true, Protocols::ALL, InnerHtml),
    command!("innertext", true, Protocols::ALL, InnerText),
    command!("input_keyboard", true, Protocols::CDP_BIDI),
    command!("input_mouse", true, Protocols::CDP_BIDI),
    command!("input_touch", true, Protocols::CDP_BIDI),
    command!("inputvalue", true, Protocols::ALL, InputValue),
    command!("inserttext", true, Protocols::ALL),
    command!("inspect", true, Protocols::CDP, host),
    command!("ischecked", true, Protocols::ALL, IsChecked),
    command!("isenabled", true, Protocols::ALL, IsEnabled),
    command!("isvisible", true, Protocols::ALL, IsVisible),
    command!("keyboard", true, Protocols::ALL),
    command!("keydown", true, Protocols::ALL),
    command!("keyup", true, Protocols::ALL),
    command!("launch", true, Protocols::ALL, host),
    command!("locale", true, Protocols::CDP_BIDI),
    command!("mainframe", true, Protocols::ALL),
    command!("mouse", true, Protocols::ALL),
    command!("mousedown", true, Protocols::ALL),
    command!("mousemove", true, Protocols::ALL),
    command!("mouseup", true, Protocols::ALL),
    command!("multiselect", true, Protocols::CDP_WEBDRIVER),
    command!("navigate", true, Protocols::ALL),
    command!("nth", true, Protocols::CDP_BIDI),
    command!("offline", true, Protocols::CDP_BIDI),
    command!("pause", true, Protocols::CDP, host),
    command!("pdf", true, Protocols::ALL, host),
    command!("permissions", true, Protocols::CDP_BIDI),
    command!("poppy_join", true, Protocols::ALL, host),
    command!("press", true, Protocols::ALL),
    command!("profiler_start", true, Protocols::CDP, host),
    command!("profiler_stop", true, Protocols::CDP, host),
    command!("pushstate", true, Protocols::CDP),
    command!("react_inspect", true, Protocols::CDP),
    command!("react_renders_start", true, Protocols::CDP),
    command!("react_renders_stop", true, Protocols::CDP),
    command!("react_suspense", true, Protocols::CDP),
    command!("react_tree", true, Protocols::CDP),
    command!("read", false, Protocols::ALL, host),
    command!("recording_restart", true, Protocols::CDP, host),
    command!("recording_start", true, Protocols::CDP, host),
    command!("recording_stop", true, Protocols::CDP, host),
    command!("reload", true, Protocols::ALL),
    command!("removeinitscript", true, Protocols::CDP, host),
    command!("request_detail", true, Protocols::CDP_BIDI),
    command!("requests", true, Protocols::CDP_BIDI),
    command!("responsebody", true, Protocols::CDP_BIDI),
    command!("route", true, Protocols::CDP_BIDI),
    command!("screencast_start", true, Protocols::CDP, host),
    command!("screencast_stop", true, Protocols::CDP, host),
    command!("screenshot", true, Protocols::ALL, host),
    command!("scroll", true, Protocols::ALL),
    command!("scrollintoview", true, Protocols::ALL, ScrollIntoView),
    command!("select", true, Protocols::ALL),
    command!("selectall", true, Protocols::ALL, SelectAll),
    command!("session_info", false, Protocols::ALL, host),
    command!("set_media", true, Protocols::CDP_BIDI),
    command!("setcontent", true, Protocols::CDP_WEBDRIVER),
    command!("setvalue", true, Protocols::ALL, SetValue),
    command!("snapshot", true, Protocols::ALL),
    command!("state_clean", false, Protocols::ALL, host),
    command!("state_clear", false, Protocols::ALL, host),
    command!("state_list", false, Protocols::ALL, host),
    command!("state_load", true, Protocols::ALL, host),
    command!("state_rename", false, Protocols::ALL, host),
    command!("state_save", true, Protocols::ALL, host),
    command!("state_show", false, Protocols::ALL, host),
    command!("storage_clear", true, Protocols::ALL, StorageClear),
    command!("storage_get", true, Protocols::ALL, StorageGet),
    command!("storage_set", true, Protocols::ALL, StorageSet),
    command!("stream_disable", false, Protocols::ALL, host),
    command!("stream_enable", false, Protocols::ALL, host),
    command!("stream_status", false, Protocols::ALL, host),
    command!("styles", true, Protocols::ALL, Styles),
    command!("swipe", true, Protocols::ALL),
    command!("tab_close", true, Protocols::ALL),
    command!("tab_keep", true, Protocols::CDP),
    command!("tab_list", true, Protocols::ALL),
    command!("tab_new", true, Protocols::ALL),
    command!("tab_switch", true, Protocols::ALL),
    command!("tap", true, Protocols::ALL),
    command!("timezone", true, Protocols::CDP_BIDI),
    command!("title", true, Protocols::ALL, Title),
    command!("trace_start", true, Protocols::CDP, host),
    command!("trace_stop", true, Protocols::CDP, host),
    command!("type", true, Protocols::ALL),
    command!("uncheck", true, Protocols::ALL),
    command!("unroute", true, Protocols::CDP_BIDI),
    command!("upload", true, Protocols::ALL, host),
    command!("url", true, Protocols::ALL, Url),
    command!("user_agent", true, Protocols::CDP_BIDI),
    command!("useragent", true, Protocols::CDP_BIDI),
    command!("video_start", true, Protocols::CDP, host),
    command!("video_stop", true, Protocols::CDP, host),
    command!("viewport", true, Protocols::ALL),
    command!("vitals", true, Protocols::CDP),
    command!("wait", true, Protocols::ALL, Wait),
    command!("waitfordownload", true, Protocols::CDP_BIDI, host),
    command!("waitforfunction", true, Protocols::ALL, WaitForFunction),
    command!("waitforloadstate", true, Protocols::ALL, WaitForLoadState),
    command!("waitforurl", true, Protocols::ALL, WaitForUrl),
    command!("webmcp_cancel", false, Protocols::CDP),
    command!("webmcp_invoke", true, Protocols::CDP),
    command!("webmcp_list", true, Protocols::CDP),
    command!("webmcp_result", false, Protocols::CDP),
    command!("wheel", true, Protocols::ALL),
    command!("window_new", true, Protocols::ALL),
];

pub fn spec(action: &str) -> Option<&'static CommandSpec> {
    SPECS.iter().find(|entry| entry.action == action)
}

/// Returns the trust boundary for `action`, failing closed to `Boundary::Host` for unknown actions.
pub fn boundary(action: &str) -> Boundary {
    spec(action).map_or(Boundary::Host, |entry| entry.boundary)
}

pub fn launches_browser(action: &str) -> bool {
    spec(action).is_none_or(|entry| entry.launches)
}

pub fn supports(action: &str, protocol: Protocol) -> bool {
    spec(action).is_some_and(|entry| entry.on.contains(protocol))
}

/// The shared page command that runs `action` on every protocol, if any.
pub fn shared(action: &str) -> Option<PageCommand> {
    match spec(action)?.exec {
        Exec::Shared(command) => Some(command),
        Exec::Native => None,
    }
}

/// Whether a WebDriver Classic session sends `action` to its backend instead of the protocol-neutral path.
pub fn webdriver_dispatched(action: &str) -> bool {
    spec(action).is_some_and(|entry| {
        entry.on.contains(Protocol::WebDriver)
            && entry.launches
            && !matches!(action, "launch" | "poppy_join")
    })
}

pub fn unsupported_error(action: &str, protocol: Protocol) -> Option<String> {
    if protocol == Protocol::Cdp || supports(action, protocol) {
        return None;
    }
    Some(match protocol {
        Protocol::Bidi => {
            if spec(action).is_some_and(|entry| entry.on == Protocols::CDP) {
                format!(
                    "action_unsupported: `{action}` requires Chrome (CDP) and is not supported on BiDi"
                )
            } else {
                format!("action_unsupported: `{action}` is not supported on BiDi")
            }
        }
        Protocol::WebDriver => {
            format!(
                "action_unsupported: Action '{action}' is not supported on the WebDriver backend"
            )
        }
        Protocol::Cdp => unreachable!(),
    })
}
