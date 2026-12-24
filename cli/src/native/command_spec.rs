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
    ($action:literal, $launches:expr, $protocols:expr, $boundary:expr) => {
        CommandSpec {
            action: $action,
            launches: $launches,
            on: $protocols,
            exec: Exec::Native,
            boundary: $boundary,
        }
    };
    ($action:literal, $launches:expr, $protocols:expr, $boundary:expr, $shared:ident) => {
        CommandSpec {
            action: $action,
            launches: $launches,
            on: $protocols,
            exec: Exec::Shared(PageCommand::$shared),
            boundary: $boundary,
        }
    };
}

pub const SPECS: &[CommandSpec] = &[
    command!("a11y", true, Protocols::CDP, Boundary::Browser),
    command!("addinitscript", true, Protocols::CDP, Boundary::Host),
    command!(
        "addscript",
        true,
        Protocols::CDP_WEBDRIVER,
        Boundary::Browser
    ),
    command!(
        "addstyle",
        true,
        Protocols::CDP_WEBDRIVER,
        Boundary::Browser
    ),
    command!("auth_delete", false, Protocols::ALL, Boundary::Host),
    command!("auth_list", false, Protocols::ALL, Boundary::Host),
    command!("auth_login", true, Protocols::CDP, Boundary::Host),
    command!("auth_save", false, Protocols::ALL, Boundary::Host),
    command!("auth_show", false, Protocols::ALL, Boundary::Host),
    command!("back", true, Protocols::ALL, Boundary::Browser),
    command!(
        "boundingbox",
        true,
        Protocols::ALL,
        Boundary::Browser,
        BoundingBox
    ),
    command!(
        "bringtofront",
        true,
        Protocols::CDP_WEBDRIVER,
        Boundary::Browser
    ),
    command!("cdp_url", false, Protocols::CDP, Boundary::Host),
    command!("check", true, Protocols::ALL, Boundary::Browser),
    command!("clear", true, Protocols::ALL, Boundary::Browser, Clear),
    command!("click", true, Protocols::ALL, Boundary::Browser),
    command!("clipboard", true, Protocols::CDP, Boundary::Host),
    command!("close", false, Protocols::ALL, Boundary::Browser),
    command!("confirm", false, Protocols::ALL, Boundary::Host),
    command!("console", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("content", true, Protocols::ALL, Boundary::Browser),
    command!("cookies_clear", true, Protocols::ALL, Boundary::Browser),
    command!("cookies_get", true, Protocols::ALL, Boundary::Browser),
    command!("cookies_set", true, Protocols::ALL, Boundary::Browser),
    command!("count", true, Protocols::ALL, Boundary::Browser, Count),
    command!("credentials", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("credentials_delete", false, Protocols::ALL, Boundary::Host),
    command!("credentials_get", false, Protocols::ALL, Boundary::Host),
    command!("credentials_list", false, Protocols::ALL, Boundary::Host),
    command!("credentials_set", false, Protocols::ALL, Boundary::Host),
    command!("dblclick", true, Protocols::ALL, Boundary::Browser),
    command!("deny", false, Protocols::ALL, Boundary::Host),
    command!("device", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("device_list", false, Protocols::ALL, Boundary::Browser),
    command!("dialog", true, Protocols::ALL, Boundary::Browser),
    command!("diff_screenshot", true, Protocols::ALL, Boundary::Host),
    command!("diff_snapshot", true, Protocols::ALL, Boundary::Host),
    command!("diff_url", true, Protocols::ALL, Boundary::Host),
    command!(
        "dispatch",
        true,
        Protocols::ALL,
        Boundary::Browser,
        Dispatch
    ),
    command!("download", true, Protocols::CDP_BIDI, Boundary::Host),
    command!("drag", true, Protocols::ALL, Boundary::Browser),
    command!("emulatemedia", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("errors", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("evalhandle", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("evaluate", true, Protocols::ALL, Boundary::Browser),
    command!("expose", true, Protocols::CDP, Boundary::Host),
    command!("fill", true, Protocols::ALL, Boundary::Browser),
    command!("find", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("flow_list", false, Protocols::ALL, Boundary::Host),
    command!("flow_run", false, Protocols::ALL, Boundary::Host),
    command!("flow_save", false, Protocols::ALL, Boundary::Host),
    command!("flow_steps", false, Protocols::ALL, Boundary::Host),
    command!("focus", true, Protocols::ALL, Boundary::Browser, Focus),
    command!("forward", true, Protocols::ALL, Boundary::Browser),
    command!("frame", true, Protocols::ALL, Boundary::Browser),
    command!("geolocation", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!(
        "getattribute",
        true,
        Protocols::ALL,
        Boundary::Browser,
        GetAttribute
    ),
    command!("getbyalttext", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("getbylabel", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!(
        "getbyplaceholder",
        true,
        Protocols::CDP_BIDI,
        Boundary::Browser
    ),
    command!("getbyrole", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("getbytestid", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("getbytext", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("getbytitle", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("gettext", true, Protocols::ALL, Boundary::Browser, GetText),
    command!("har_start", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("har_stop", false, Protocols::CDP_BIDI, Boundary::Host),
    command!("headers", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!(
        "highlight",
        true,
        Protocols::ALL,
        Boundary::Browser,
        Highlight
    ),
    command!("hover", true, Protocols::ALL, Boundary::Browser),
    command!(
        "innerhtml",
        true,
        Protocols::ALL,
        Boundary::Browser,
        InnerHtml
    ),
    command!(
        "innertext",
        true,
        Protocols::ALL,
        Boundary::Browser,
        InnerText
    ),
    command!(
        "input_keyboard",
        true,
        Protocols::CDP_BIDI,
        Boundary::Browser
    ),
    command!("input_mouse", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("input_touch", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!(
        "inputvalue",
        true,
        Protocols::ALL,
        Boundary::Browser,
        InputValue
    ),
    command!("inserttext", true, Protocols::ALL, Boundary::Browser),
    command!("inspect", true, Protocols::CDP, Boundary::Host),
    command!(
        "ischecked",
        true,
        Protocols::ALL,
        Boundary::Browser,
        IsChecked
    ),
    command!(
        "isenabled",
        true,
        Protocols::ALL,
        Boundary::Browser,
        IsEnabled
    ),
    command!(
        "isvisible",
        true,
        Protocols::ALL,
        Boundary::Browser,
        IsVisible
    ),
    command!("keyboard", true, Protocols::ALL, Boundary::Browser),
    command!("keydown", true, Protocols::ALL, Boundary::Browser),
    command!("keyup", true, Protocols::ALL, Boundary::Browser),
    command!("launch", true, Protocols::ALL, Boundary::Host),
    command!("locale", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("mainframe", true, Protocols::ALL, Boundary::Browser),
    command!("mouse", true, Protocols::ALL, Boundary::Browser),
    command!("mousedown", true, Protocols::ALL, Boundary::Browser),
    command!("mousemove", true, Protocols::ALL, Boundary::Browser),
    command!("mouseup", true, Protocols::ALL, Boundary::Browser),
    command!(
        "multiselect",
        true,
        Protocols::CDP_WEBDRIVER,
        Boundary::Browser
    ),
    command!("navigate", true, Protocols::ALL, Boundary::Browser),
    command!("nth", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("offline", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("pause", true, Protocols::CDP, Boundary::Host),
    command!("pdf", true, Protocols::ALL, Boundary::Host),
    command!("permissions", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("poppy_join", true, Protocols::ALL, Boundary::Host),
    command!("press", true, Protocols::ALL, Boundary::Browser),
    command!("profiler_start", true, Protocols::CDP, Boundary::Host),
    command!("profiler_stop", true, Protocols::CDP, Boundary::Host),
    command!("pushstate", true, Protocols::CDP, Boundary::Browser),
    command!("react_inspect", true, Protocols::CDP, Boundary::Browser),
    command!(
        "react_renders_start",
        true,
        Protocols::CDP,
        Boundary::Browser
    ),
    command!(
        "react_renders_stop",
        true,
        Protocols::CDP,
        Boundary::Browser
    ),
    command!("react_suspense", true, Protocols::CDP, Boundary::Browser),
    command!("react_tree", true, Protocols::CDP, Boundary::Browser),
    command!("read", false, Protocols::ALL, Boundary::Host),
    command!("recording_restart", true, Protocols::CDP, Boundary::Host),
    command!("recording_start", true, Protocols::CDP, Boundary::Host),
    command!("recording_stop", true, Protocols::CDP, Boundary::Host),
    command!("reload", true, Protocols::ALL, Boundary::Browser),
    command!("removeinitscript", true, Protocols::CDP, Boundary::Host),
    command!(
        "request_detail",
        true,
        Protocols::CDP_BIDI,
        Boundary::Browser
    ),
    command!("requests", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("responsebody", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("route", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("screencast_start", true, Protocols::CDP, Boundary::Host),
    command!("screencast_stop", true, Protocols::CDP, Boundary::Host),
    command!("screenshot", true, Protocols::ALL, Boundary::Host),
    command!("scroll", true, Protocols::ALL, Boundary::Browser),
    command!(
        "scrollintoview",
        true,
        Protocols::ALL,
        Boundary::Browser,
        ScrollIntoView
    ),
    command!("select", true, Protocols::ALL, Boundary::Browser),
    command!(
        "selectall",
        true,
        Protocols::ALL,
        Boundary::Browser,
        SelectAll
    ),
    command!("session_info", false, Protocols::ALL, Boundary::Host),
    command!("set_media", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!(
        "setcontent",
        true,
        Protocols::CDP_WEBDRIVER,
        Boundary::Browser
    ),
    command!(
        "setvalue",
        true,
        Protocols::ALL,
        Boundary::Browser,
        SetValue
    ),
    command!("snapshot", true, Protocols::ALL, Boundary::Browser),
    command!("state_clean", false, Protocols::ALL, Boundary::Host),
    command!("state_clear", false, Protocols::ALL, Boundary::Host),
    command!("state_list", false, Protocols::ALL, Boundary::Host),
    command!("state_load", true, Protocols::ALL, Boundary::Host),
    command!("state_rename", false, Protocols::ALL, Boundary::Host),
    command!("state_save", true, Protocols::ALL, Boundary::Host),
    command!("state_show", false, Protocols::ALL, Boundary::Host),
    command!(
        "storage_clear",
        true,
        Protocols::ALL,
        Boundary::Browser,
        StorageClear
    ),
    command!(
        "storage_get",
        true,
        Protocols::ALL,
        Boundary::Browser,
        StorageGet
    ),
    command!(
        "storage_set",
        true,
        Protocols::ALL,
        Boundary::Browser,
        StorageSet
    ),
    command!("stream_disable", false, Protocols::ALL, Boundary::Host),
    command!("stream_enable", false, Protocols::ALL, Boundary::Host),
    command!("stream_status", false, Protocols::ALL, Boundary::Host),
    command!("styles", true, Protocols::ALL, Boundary::Browser, Styles),
    command!("swipe", true, Protocols::ALL, Boundary::Browser),
    command!("tab_close", true, Protocols::ALL, Boundary::Browser),
    command!("tab_keep", true, Protocols::CDP, Boundary::Browser),
    command!("tab_list", true, Protocols::ALL, Boundary::Browser),
    command!("tab_new", true, Protocols::ALL, Boundary::Browser),
    command!("tab_switch", true, Protocols::ALL, Boundary::Browser),
    command!("tap", true, Protocols::ALL, Boundary::Browser),
    command!("timezone", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("title", true, Protocols::ALL, Boundary::Browser, Title),
    command!("trace_start", true, Protocols::CDP, Boundary::Host),
    command!("trace_stop", true, Protocols::CDP, Boundary::Host),
    command!("type", true, Protocols::ALL, Boundary::Browser),
    command!("uncheck", true, Protocols::ALL, Boundary::Browser),
    command!("unroute", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("upload", true, Protocols::ALL, Boundary::Host),
    command!("url", true, Protocols::ALL, Boundary::Browser, Url),
    command!("user_agent", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("useragent", true, Protocols::CDP_BIDI, Boundary::Browser),
    command!("video_start", true, Protocols::CDP, Boundary::Host),
    command!("video_stop", true, Protocols::CDP, Boundary::Host),
    command!("viewport", true, Protocols::ALL, Boundary::Browser),
    command!("vitals", true, Protocols::CDP, Boundary::Browser),
    command!("wait", true, Protocols::ALL, Boundary::Browser, Wait),
    command!("waitfordownload", true, Protocols::CDP_BIDI, Boundary::Host),
    command!(
        "waitforfunction",
        true,
        Protocols::ALL,
        Boundary::Browser,
        WaitForFunction
    ),
    command!(
        "waitforloadstate",
        true,
        Protocols::ALL,
        Boundary::Browser,
        WaitForLoadState
    ),
    command!(
        "waitforurl",
        true,
        Protocols::ALL,
        Boundary::Browser,
        WaitForUrl
    ),
    command!("webmcp_cancel", false, Protocols::CDP, Boundary::Browser),
    command!("webmcp_invoke", true, Protocols::CDP, Boundary::Browser),
    command!("webmcp_list", true, Protocols::CDP, Boundary::Browser),
    command!("webmcp_result", false, Protocols::CDP, Boundary::Browser),
    command!("wheel", true, Protocols::ALL, Boundary::Browser),
    command!("window_new", true, Protocols::ALL, Boundary::Browser),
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
