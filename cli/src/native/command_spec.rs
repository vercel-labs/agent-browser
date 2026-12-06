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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub action: &'static str,
    pub launches: bool,
    pub on: Protocols,
}

macro_rules! command {
    ($action:literal, $launches:expr, $protocols:expr) => {
        CommandSpec {
            action: $action,
            launches: $launches,
            on: $protocols,
        }
    };
}

pub const SPECS: &[CommandSpec] = &[
    command!("a11y", true, Protocols::CDP),
    command!("addinitscript", true, Protocols::CDP),
    command!("addscript", true, Protocols::CDP),
    command!("addstyle", true, Protocols::CDP),
    command!("auth_delete", false, Protocols::ALL),
    command!("auth_list", false, Protocols::ALL),
    command!("auth_login", true, Protocols::CDP),
    command!("auth_save", false, Protocols::ALL),
    command!("auth_show", false, Protocols::ALL),
    command!("back", true, Protocols::ALL),
    command!("boundingbox", true, Protocols::CDP_BIDI),
    command!("bringtofront", true, Protocols::CDP),
    command!("cdp_url", false, Protocols::CDP),
    command!("check", true, Protocols::CDP_BIDI),
    command!("clear", true, Protocols::CDP_BIDI),
    command!("click", true, Protocols::ALL),
    command!("clipboard", true, Protocols::CDP),
    command!("close", false, Protocols::ALL),
    command!("confirm", false, Protocols::ALL),
    command!("console", true, Protocols::CDP_BIDI),
    command!("content", true, Protocols::ALL),
    command!("cookies_clear", true, Protocols::CDP_BIDI),
    command!("cookies_get", true, Protocols::ALL),
    command!("cookies_set", true, Protocols::CDP_BIDI),
    command!("count", true, Protocols::CDP_BIDI),
    command!("credentials", true, Protocols::CDP_BIDI),
    command!("credentials_delete", false, Protocols::ALL),
    command!("credentials_get", false, Protocols::ALL),
    command!("credentials_list", false, Protocols::ALL),
    command!("credentials_set", false, Protocols::ALL),
    command!("dblclick", true, Protocols::CDP_BIDI),
    command!("deny", false, Protocols::ALL),
    command!("device", true, Protocols::CDP_BIDI),
    command!("device_list", false, Protocols::ALL),
    command!("dialog", true, Protocols::CDP_BIDI),
    command!("diff_screenshot", true, Protocols::CDP),
    command!("diff_snapshot", true, Protocols::CDP_BIDI),
    command!("diff_url", true, Protocols::CDP),
    command!("dispatch", true, Protocols::CDP_BIDI),
    command!("download", true, Protocols::CDP_BIDI),
    command!("drag", true, Protocols::CDP_BIDI),
    command!("emulatemedia", true, Protocols::CDP_BIDI),
    command!("errors", true, Protocols::CDP_BIDI),
    command!("evalhandle", true, Protocols::CDP_BIDI),
    command!("evaluate", true, Protocols::ALL),
    command!("expose", true, Protocols::CDP),
    command!("fill", true, Protocols::ALL),
    command!("find", true, Protocols::CDP_BIDI),
    command!("flow_list", false, Protocols::ALL),
    command!("flow_run", false, Protocols::ALL),
    command!("flow_save", false, Protocols::ALL),
    command!("flow_steps", false, Protocols::ALL),
    command!("focus", true, Protocols::CDP_BIDI),
    command!("forward", true, Protocols::ALL),
    command!("frame", true, Protocols::CDP_BIDI),
    command!("geolocation", true, Protocols::CDP_BIDI),
    command!("getattribute", true, Protocols::CDP_BIDI),
    command!("getbyalttext", true, Protocols::CDP_BIDI),
    command!("getbylabel", true, Protocols::CDP_BIDI),
    command!("getbyplaceholder", true, Protocols::CDP_BIDI),
    command!("getbyrole", true, Protocols::CDP_BIDI),
    command!("getbytestid", true, Protocols::CDP_BIDI),
    command!("getbytext", true, Protocols::CDP_BIDI),
    command!("getbytitle", true, Protocols::CDP_BIDI),
    command!("gettext", true, Protocols::CDP_BIDI),
    command!("har_start", true, Protocols::CDP_BIDI),
    command!("har_stop", false, Protocols::CDP_BIDI),
    command!("headers", true, Protocols::CDP_BIDI),
    command!("highlight", true, Protocols::CDP_BIDI),
    command!("hover", true, Protocols::ALL),
    command!("innerhtml", true, Protocols::CDP_BIDI),
    command!("innertext", true, Protocols::CDP_BIDI),
    command!("input_keyboard", true, Protocols::CDP_BIDI),
    command!("input_mouse", true, Protocols::CDP_BIDI),
    command!("input_touch", true, Protocols::CDP_BIDI),
    command!("inputvalue", true, Protocols::CDP_BIDI),
    command!("inserttext", true, Protocols::CDP_BIDI),
    command!("inspect", true, Protocols::CDP),
    command!("ischecked", true, Protocols::CDP_BIDI),
    command!("isenabled", true, Protocols::CDP_BIDI),
    command!("isvisible", true, Protocols::CDP_BIDI),
    command!("keyboard", true, Protocols::CDP_BIDI),
    command!("keydown", true, Protocols::CDP_BIDI),
    command!("keyup", true, Protocols::CDP_BIDI),
    command!("launch", true, Protocols::ALL),
    command!("locale", true, Protocols::CDP_BIDI),
    command!("mainframe", true, Protocols::CDP_BIDI),
    command!("mouse", true, Protocols::CDP_BIDI),
    command!("mousedown", true, Protocols::CDP_BIDI),
    command!("mousemove", true, Protocols::CDP_BIDI),
    command!("mouseup", true, Protocols::CDP_BIDI),
    command!("multiselect", true, Protocols::CDP),
    command!("navigate", true, Protocols::ALL),
    command!("nth", true, Protocols::CDP_BIDI),
    command!("offline", true, Protocols::CDP_BIDI),
    command!("pause", true, Protocols::CDP),
    command!("pdf", true, Protocols::CDP_BIDI),
    command!("permissions", true, Protocols::CDP_BIDI),
    command!("poppy_join", true, Protocols::ALL),
    command!("press", true, Protocols::CDP_BIDI),
    command!("profiler_start", true, Protocols::CDP),
    command!("profiler_stop", true, Protocols::CDP),
    command!("pushstate", true, Protocols::CDP),
    command!("react_inspect", true, Protocols::CDP),
    command!("react_renders_start", true, Protocols::CDP),
    command!("react_renders_stop", true, Protocols::CDP),
    command!("react_suspense", true, Protocols::CDP),
    command!("react_tree", true, Protocols::CDP),
    command!("read", false, Protocols::ALL),
    command!("recording_restart", true, Protocols::CDP),
    command!("recording_start", true, Protocols::CDP),
    command!("recording_stop", true, Protocols::CDP),
    command!("reload", true, Protocols::ALL),
    command!("removeinitscript", true, Protocols::CDP),
    command!("request_detail", true, Protocols::CDP_BIDI),
    command!("requests", true, Protocols::CDP_BIDI),
    command!("responsebody", true, Protocols::CDP_BIDI),
    command!("route", true, Protocols::CDP_BIDI),
    command!("screencast_start", true, Protocols::CDP),
    command!("screencast_stop", true, Protocols::CDP),
    command!("screenshot", true, Protocols::ALL),
    command!("scroll", true, Protocols::CDP_BIDI),
    command!("scrollintoview", true, Protocols::CDP_BIDI),
    command!("select", true, Protocols::CDP_BIDI),
    command!("selectall", true, Protocols::CDP_BIDI),
    command!("session_info", false, Protocols::ALL),
    command!("set_media", true, Protocols::CDP_BIDI),
    command!("setcontent", true, Protocols::CDP),
    command!("setvalue", true, Protocols::CDP_BIDI),
    command!("snapshot", true, Protocols::ALL),
    command!("state_clean", false, Protocols::ALL),
    command!("state_clear", false, Protocols::ALL),
    command!("state_list", false, Protocols::ALL),
    command!("state_load", true, Protocols::CDP_BIDI),
    command!("state_rename", false, Protocols::ALL),
    command!("state_save", true, Protocols::CDP_BIDI),
    command!("state_show", false, Protocols::ALL),
    command!("storage_clear", true, Protocols::CDP_BIDI),
    command!("storage_get", true, Protocols::CDP_BIDI),
    command!("storage_set", true, Protocols::CDP_BIDI),
    command!("stream_disable", false, Protocols::ALL),
    command!("stream_enable", false, Protocols::ALL),
    command!("stream_status", false, Protocols::ALL),
    command!("styles", true, Protocols::CDP_BIDI),
    command!("swipe", true, Protocols::ALL),
    command!("tab_close", true, Protocols::CDP_BIDI),
    command!("tab_keep", true, Protocols::CDP),
    command!("tab_list", true, Protocols::CDP_BIDI),
    command!("tab_new", true, Protocols::CDP_BIDI),
    command!("tab_switch", true, Protocols::CDP_BIDI),
    command!("tap", true, Protocols::ALL),
    command!("timezone", true, Protocols::CDP_BIDI),
    command!("title", true, Protocols::ALL),
    command!("trace_start", true, Protocols::CDP),
    command!("trace_stop", true, Protocols::CDP),
    command!("type", true, Protocols::CDP_BIDI),
    command!("uncheck", true, Protocols::CDP_BIDI),
    command!("unroute", true, Protocols::CDP_BIDI),
    command!("upload", true, Protocols::CDP_BIDI),
    command!("url", true, Protocols::ALL),
    command!("user_agent", true, Protocols::CDP_BIDI),
    command!("useragent", true, Protocols::CDP_BIDI),
    command!("video_start", true, Protocols::CDP),
    command!("video_stop", true, Protocols::CDP),
    command!("viewport", true, Protocols::CDP_BIDI),
    command!("vitals", true, Protocols::CDP),
    command!("wait", true, Protocols::CDP_BIDI),
    command!("waitfordownload", true, Protocols::CDP_BIDI),
    command!("waitforfunction", true, Protocols::CDP_BIDI),
    command!("waitforloadstate", true, Protocols::CDP_BIDI),
    command!("waitforurl", true, Protocols::CDP_BIDI),
    command!("webmcp_cancel", false, Protocols::CDP),
    command!("webmcp_invoke", true, Protocols::CDP),
    command!("webmcp_list", true, Protocols::CDP),
    command!("webmcp_result", false, Protocols::CDP),
    command!("wheel", true, Protocols::CDP_BIDI),
    command!("window_new", true, Protocols::CDP_BIDI),
];

pub fn spec(action: &str) -> Option<&'static CommandSpec> {
    SPECS.iter().find(|entry| entry.action == action)
}

pub fn launches_browser(action: &str) -> bool {
    spec(action).is_none_or(|entry| entry.launches)
}

pub fn supports(action: &str, protocol: Protocol) -> bool {
    spec(action).is_some_and(|entry| entry.on.contains(protocol))
}

pub fn unsupported_error(action: &str, protocol: Protocol) -> Option<String> {
    if protocol == Protocol::Cdp || supports(action, protocol) {
        return None;
    }
    Some(match protocol {
        Protocol::Bidi => {
            if spec(action).is_some_and(|entry| entry.on == Protocols::CDP) {
                format!("`{action}` requires Chrome (CDP) and is not supported on Firefox")
            } else {
                format!("`{action}` is not supported on Firefox")
            }
        }
        Protocol::WebDriver => {
            format!("Action '{action}' is not supported on the WebDriver backend")
        }
        Protocol::Cdp => unreachable!(),
    })
}
