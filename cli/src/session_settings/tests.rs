use std::collections::{BTreeSet, HashMap};

use serde_json::{json, Value};

use super::running::SecurityView;
use super::*;
use crate::flags::{split_launch_args, try_parse_flags, Flags};
use crate::test_utils::EnvGuard;

/// A path that is absolute on every platform; a bare `/x` is not on Windows.
fn absolute_path(name: &str) -> String {
    std::env::temp_dir()
        .join(name)
        .to_str()
        .expect("temp dir is valid UTF-8")
        .to_string()
}

/// Flags with no environment and an empty config file, so nothing is set.
fn blank_flags() -> Flags {
    let names: Vec<String> = std::env::vars()
        .map(|(name, _)| name)
        .filter(|name| name.starts_with("AGENT_BROWSER_"))
        .collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let guard = EnvGuard::new(&refs);
    for name in &refs {
        guard.remove(name);
    }
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.json");
    std::fs::write(&config, "{}").unwrap();
    let args = vec![
        "--config".to_string(),
        config.to_string_lossy().into_owned(),
    ];
    try_parse_flags(&args).unwrap()
}

/// Every option set to a distinct value.
pub(crate) fn full_flags() -> Flags {
    let mut f = blank_flags();
    f.headed = true;
    f.cli_headed = true;
    f.debug = true;
    f.executable_path = Some("/bin/chrome".to_string());
    f.cdp = Some("ws://127.0.0.1:9333/devtools".to_string());
    f.cli_cdp = true;
    f.cdp_headers = Some(r#"{"Authorization":"Bearer x"}"#.to_string());
    f.extensions = vec!["/ext/a".to_string(), "/ext/b".to_string()];
    f.init_scripts = vec!["/init/a.js".to_string()];
    f.enable = vec!["react-devtools".to_string()];
    f.profile = Some("/profile".to_string());
    f.state = Some("/state.json".to_string());
    f.proxy = Some(parse_proxy("http://user:pw@proxy.example:8080"));
    f.proxy_bypass = Some("localhost".to_string());
    f.args = Some("--no-first-run,--window-size=1280,720".to_string());
    f.user_agent = Some("ua/1".to_string());
    f.provider = Some("browserless".to_string());
    f.cli_provider = true;
    f.ignore_https_errors = true;
    f.ca_cert = Some("/ca.pem".to_string());
    f.clear_ca_cert = true;
    f.allow_file_access = true;
    f.hide_scrollbars = false;
    f.cli_hide_scrollbars = true;
    f.webgpu = true;
    f.cli_webgpu = true;
    f.smooth_scrolling = true;
    f.cli_smooth_scrolling = true;
    f.no_webmcp = true;
    f.cli_no_webmcp = true;
    f.no_xvfb = true;
    f.device = Some("iPhone 15".to_string());
    f.auto_connect = true;
    f.cli_auto_connect = true;
    f.stealth_attach = true;
    f.cli_stealth_attach = true;
    f.pin_tab = true;
    f.cli_pin_tab = true;
    f.restore = Some("work".to_string());
    f.restore_save = Some("always".to_string());
    f.restore_check_url = Some("https://x.test/".to_string());
    f.restore_check_text = Some("Welcome".to_string());
    f.restore_check_fn = Some("() => true".to_string());
    f.color_scheme = Some("dark".to_string());
    f.download_path = Some("/downloads".to_string());
    f.capture = Some(vec!["flow".to_string()]);
    f.flow_auto = Some("read".to_string());
    f.allowed_domains = Some(vec!["a.test".to_string(), "*.b.test".to_string()]);
    f.action_policy = Some("/policy.json".to_string());
    f.confirm_actions = Some("click,fill".to_string());
    f.engine = Some("chrome".to_string());
    f.idle_timeout = Some("120000".to_string());
    f.default_timeout = Some(7000);
    f.no_auto_dialog = true;
    f.plugins = vec![serde_json::from_value(json!({"name": "p", "path": "/p"})).unwrap()];
    f
}

fn set(patch: &Patch, key: Key) -> Value {
    match patch.get(key) {
        Some(Requested::Set(v)) => v.clone(),
        other => panic!("{:?} not set: {:?}", key, other),
    }
}

// ---- option table ----

#[test]
fn table_has_one_row_per_key_in_key_order() {
    assert_eq!(SPECS.len(), Key::ALL.len());
    for (row, key) in SPECS.iter().zip(Key::ALL) {
        assert_eq!(row.key, *key);
        assert_eq!(spec(*key).key, *key);
    }
}

#[test]
fn table_names_are_unique_kebab_case() {
    let mut seen = BTreeSet::new();
    for row in SPECS {
        assert!(seen.insert(row.name), "duplicate name {}", row.name);
        assert!(
            row.name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "{} is not kebab-case",
            row.name
        );
        assert!(row.flag.is_empty() || row.flag.starts_with("--"));
        assert_eq!(spec_by_name(row.name).map(|s| s.key), Some(row.key));
    }
}

#[test]
fn only_security_settings_are_secured() {
    let secured: Vec<Key> = SPECS
        .iter()
        .filter(|s| s.persist == Persist::Secured)
        .map(|s| s.key)
        .collect();
    assert_eq!(
        secured,
        vec![Key::AllowedDomains, Key::ActionPolicy, Key::ConfirmActions]
    );
}

#[test]
fn credentials_are_secret() {
    let secret: Vec<Key> = SPECS.iter().filter(|s| s.secret).map(|s| s.key).collect();
    assert_eq!(secret, vec![Key::CdpHeaders, Key::ProxyPassword]);
}

#[test]
fn launch_class_is_what_changes_the_browser() {
    for key in [Key::Profile, Key::Args, Key::Engine, Key::Proxy, Key::Cdp] {
        assert_eq!(spec(key).effect, Effect::Launch, "{:?}", key);
    }
    for key in [
        Key::DefaultTimeout,
        Key::IdleTimeout,
        Key::PinTab,
        Key::NoAutoDialog,
    ] {
        assert_eq!(spec(key).effect, Effect::Live, "{:?}", key);
    }
}

// ---- Patch::from_flags ----

#[test]
fn blank_flags_make_a_noop_patch() {
    let patch = Patch::from_flags(&blank_flags());
    assert!(patch.is_noop());
    assert_eq!(patch.to_wire(), None);
}

#[test]
fn full_flags_set_every_key() {
    let patch = Patch::from_flags(&full_flags());
    let present: BTreeSet<Key> = patch.iter().map(|(k, _)| k).collect();
    let all: BTreeSet<Key> = Key::ALL.iter().copied().collect();
    assert_eq!(
        present.difference(&all).count() + all.difference(&present).count(),
        0,
        "missing from the patch: {:?}",
        all.difference(&present).collect::<Vec<_>>()
    );
}

#[test]
fn every_value_has_the_shape_its_row_declares() {
    for (key, requested) in Patch::from_flags(&full_flags()).iter() {
        if let Requested::Set(v) = requested {
            assert!(spec(key).shape.accepts(v), "{:?} = {}", key, v);
        }
    }
}

/// Mirrors the `DaemonOptions` built in `main.rs`: each field that struct
/// forwards to the daemon is present in the patch with the same value.
#[test]
fn patch_carries_every_daemon_options_field() {
    let f = full_flags();
    let p = Patch::from_flags(&f);
    let parsed = f.proxy.as_ref().unwrap();

    assert_eq!(set(&p, Key::Headed), json!(true)); // headed
    assert_eq!(set(&p, Key::Debug), json!(true)); // debug
    assert_eq!(set(&p, Key::ExecutablePath), json!("/bin/chrome")); // executable_path
    assert_eq!(set(&p, Key::Extensions), json!(f.extensions)); // extensions
    assert_eq!(set(&p, Key::InitScripts), json!(f.init_scripts)); // init_scripts
    assert_eq!(set(&p, Key::Enable), json!(f.enable)); // enable
    assert_eq!(
        set(&p, Key::Args),
        json!(split_launch_args(f.args.as_deref().unwrap()))
    ); // args
    assert_eq!(set(&p, Key::UserAgent), json!("ua/1")); // user_agent
    assert_eq!(set(&p, Key::Proxy), json!(parsed.server.as_str()));
    assert_eq!(set(&p, Key::ProxyBypass), json!("localhost")); // proxy_bypass
    assert_eq!(
        set(&p, Key::ProxyUsername),
        json!(parsed.username.as_ref().unwrap().as_str())
    );
    assert_eq!(
        set(&p, Key::ProxyPassword),
        json!(parsed.password.as_ref().unwrap().as_str())
    );
    assert_eq!(set(&p, Key::IgnoreHttpsErrors), json!(true)); // ignore_https_errors
    assert_eq!(set(&p, Key::AllowFileAccess), json!(true)); // allow_file_access
    assert_eq!(set(&p, Key::HideScrollbars), json!(false)); // hide_scrollbars
    assert_eq!(set(&p, Key::Webgpu), json!(true)); // webgpu
    assert_eq!(set(&p, Key::SmoothScrolling), json!(true));
    assert_eq!(set(&p, Key::Profile), json!("/profile")); // profile
    assert_eq!(set(&p, Key::StorageState), json!("/state.json")); // state
    assert_eq!(set(&p, Key::Provider), json!("browserless")); // provider
    assert_eq!(set(&p, Key::Device), json!("iPhone 15")); // device
    assert_eq!(set(&p, Key::RestoreKey), json!("work")); // session_name
    assert_eq!(set(&p, Key::RestoreSave), json!("always")); // restore_save
    assert_eq!(set(&p, Key::RestoreCheckUrl), json!("https://x.test/")); // restore_check_url
    assert_eq!(set(&p, Key::RestoreCheckText), json!("Welcome")); // restore_check_text
    assert_eq!(set(&p, Key::RestoreCheckFn), json!("() => true")); // restore_check_fn
    assert_eq!(set(&p, Key::DownloadPath), json!("/downloads")); // download_path
    assert_eq!(set(&p, Key::Capture), json!(["flow"])); // capture
    assert_eq!(set(&p, Key::AllowedDomains), json!(["a.test", "*.b.test"])); // allowed_domains
    assert_eq!(set(&p, Key::ActionPolicy), json!("/policy.json")); // action_policy
    assert_eq!(set(&p, Key::ConfirmActions), json!("click,fill")); // confirm_actions
    assert_eq!(set(&p, Key::Engine), json!("chrome")); // engine
    assert_eq!(set(&p, Key::AutoConnect), json!(true)); // auto_connect
    assert_eq!(set(&p, Key::PinTab), json!(true)); // pin_tab
    assert_eq!(set(&p, Key::IdleTimeout), json!("120000")); // idle_timeout
    assert_eq!(set(&p, Key::DefaultTimeout), json!(7000)); // default_timeout
    assert_eq!(set(&p, Key::Cdp), json!("ws://127.0.0.1:9333/devtools")); // cdp
    assert_eq!(
        set(&p, Key::CdpHeaders),
        json!(r#"{"Authorization":"Bearer x"}"#)
    ); // cdp_headers
    assert_eq!(set(&p, Key::NoAutoDialog), json!(true)); // no_auto_dialog
    assert_eq!(
        set(&p, Key::Plugins),
        serde_json::to_value(&f.plugins).unwrap()
    ); // plugins
}

/// Mirrors the fields the launch envelope builders in `main.rs` attach.
#[test]
fn patch_carries_every_launch_envelope_field() {
    let f = full_flags();
    let p = Patch::from_flags(&f);

    // headless: !headed
    assert_eq!(set(&p, Key::Headed), json!(f.headed));
    // initScripts, enable
    assert_eq!(set(&p, Key::InitScripts), json!(["/init/a.js"]));
    assert_eq!(set(&p, Key::Enable), json!(["react-devtools"]));
    // webmcp: !no_webmcp, sent when set on the command line
    assert_eq!(set(&p, Key::Webmcp), json!(false));
    // allowedDomains, pinTab
    assert_eq!(set(&p, Key::AllowedDomains), json!(["a.test", "*.b.test"]));
    assert_eq!(set(&p, Key::PinTab), json!(true));
    // restoreKey, restoreSave, restoreCheck*
    assert_eq!(set(&p, Key::RestoreKey), json!("work"));
    // ignoreHTTPSErrors, caCert, clearCaCert
    assert_eq!(set(&p, Key::IgnoreHttpsErrors), json!(true));
    assert_eq!(set(&p, Key::CaCert), json!("/ca.pem"));
    assert_eq!(set(&p, Key::ClearCaCert), json!(true));
    // colorScheme, downloadPath
    assert_eq!(set(&p, Key::ColorScheme), json!("dark"));
    assert_eq!(set(&p, Key::DownloadPath), json!("/downloads"));
    // hideScrollbars, webgpu, noXvfb
    assert_eq!(set(&p, Key::HideScrollbars), json!(false));
    assert_eq!(set(&p, Key::Webgpu), json!(true));
    assert_eq!(set(&p, Key::SmoothScrolling), json!(true));
    assert_eq!(set(&p, Key::NoXvfb), json!(true));
    // executablePath, profile, storageState, userAgent, args, extensions
    assert_eq!(set(&p, Key::ExecutablePath), json!("/bin/chrome"));
    assert_eq!(set(&p, Key::Profile), json!("/profile"));
    assert_eq!(set(&p, Key::StorageState), json!("/state.json"));
    assert_eq!(set(&p, Key::UserAgent), json!("ua/1"));
    assert_eq!(
        set(&p, Key::Args),
        json!(["--no-first-run", "--window-size=1280,720"])
    );
    assert_eq!(set(&p, Key::Extensions), json!(["/ext/a", "/ext/b"]));
    // proxy { server, username, password, bypass }
    assert_eq!(set(&p, Key::Proxy), json!("http://proxy.example:8080"));
    assert_eq!(set(&p, Key::ProxyUsername), json!("user"));
    assert_eq!(set(&p, Key::ProxyPassword), json!("pw"));
    assert_eq!(set(&p, Key::ProxyBypass), json!("localhost"));
    // engine, provider, autoConnect, cdpUrl, cdpHeaders
    assert_eq!(set(&p, Key::Engine), json!("chrome"));
    assert_eq!(set(&p, Key::Provider), json!("browserless"));
    assert_eq!(set(&p, Key::AutoConnect), json!(true));
    assert_eq!(set(&p, Key::Cdp), json!("ws://127.0.0.1:9333/devtools"));
}

#[test]
fn proxy_without_credentials_sets_no_credentials() {
    let mut f = blank_flags();
    f.proxy = Some(parse_proxy("socks5://proxy.example:1080"));
    let p = Patch::from_flags(&f);
    assert_eq!(set(&p, Key::Proxy), json!("socks5://proxy.example:1080"));
    assert_eq!(p.get(Key::ProxyUsername), Some(&Requested::Default));
    assert_eq!(p.get(Key::ProxyPassword), Some(&Requested::Default));
}

#[test]
fn proxy_credentials_follow_the_effective_proxy_source() {
    let keys = [
        "AGENT_BROWSER_PROXY",
        "AGENT_BROWSER_PROXY_USERNAME",
        "AGENT_BROWSER_PROXY_PASSWORD",
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ];
    let env = EnvGuard::new(&keys);
    for key in keys {
        env.remove(key);
    }
    env.set("AGENT_BROWSER_PROXY_USERNAME", "ambient-user");
    env.set("AGENT_BROWSER_PROXY_PASSWORD", "ambient-password");
    env.set("HTTP_PROXY", "http://standard:8080");
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("proxy.json");
    let parsed = |args: &[&str]| {
        let mut argv = vec![
            "--config".to_string(),
            config.to_string_lossy().into_owned(),
        ];
        argv.extend(args.iter().map(|arg| arg.to_string()));
        let flags = try_parse_flags(&argv).unwrap();
        let patch = Patch::from_flags(&flags);
        let wire = patch.to_wire().unwrap();
        let wire = Patch::from_wire(Some(&wire)).unwrap();
        Running::defaults().plan(&wire).next.launch_options()
    };
    let check = |options: crate::native::cdp::chrome::LaunchOptions, server, username, password| {
        assert_eq!(options.proxy.as_deref(), Some(server));
        assert_eq!(options.proxy_username.as_deref(), username);
        assert_eq!(options.proxy_password.as_deref(), password);
    };
    std::fs::write(&config, "{}").unwrap();
    check(parsed(&[]), "http://standard:8080", None, None);
    std::fs::write(&config, r#"{"proxy":"http://configured:8080"}"#).unwrap();
    check(
        parsed(&[]),
        "http://configured:8080",
        Some("ambient-user"),
        Some("ambient-password"),
    );
    env.set("AGENT_BROWSER_PROXY", "http://env:8080");
    check(
        parsed(&[]),
        "http://env:8080",
        Some("ambient-user"),
        Some("ambient-password"),
    );
    check(
        parsed(&["--proxy", "http://different:8080"]),
        "http://different:8080",
        None,
        None,
    );
    env.set("AGENT_BROWSER_PROXY", "http://inline-user@env:8080");
    check(parsed(&[]), "http://env:8080", Some("inline-user"), None);
}

#[test]
fn obscura_clears_an_unset_proxy_bypass() {
    let mut f = blank_flags();
    f.engine = Some("obscura".to_string());
    assert_eq!(
        Patch::from_flags(&f).get(Key::ProxyBypass),
        Some(&Requested::Default)
    );
    f.engine = Some("chrome".to_string());
    assert_eq!(Patch::from_flags(&f).get(Key::ProxyBypass), None);
}

#[test]
fn no_auto_connect_resets_the_connection_and_beats_env_and_config() {
    let mut f = blank_flags();
    f.auto_connect = true;
    assert_eq!(set(&Patch::from_flags(&f), Key::AutoConnect), json!(true));

    // An env or config `auto_connect` is already folded into the flag.
    f.no_auto_connect = true;
    f.auto_connect = false;
    assert_eq!(
        Patch::from_flags(&f).get(Key::AutoConnect),
        Some(&Requested::Default)
    );

    f.no_auto_connect = false;
    assert_eq!(Patch::from_flags(&f).get(Key::AutoConnect), None);
}

/// A command that names no target at all is not a switch back to a local
/// browser; it is what follows a daemon restart. Only a reset names a target
/// as cleared, and that tells the daemon the caller means to go local.
#[test]
fn a_connection_reset_is_told_apart_from_a_command_that_names_no_target() {
    assert!(
        !Patch::from_flags(&blank_flags()).clears_connection_targets(),
        "a targetless command is not a reset"
    );

    let mut f = blank_flags();
    f.no_auto_connect = true;
    assert!(Patch::from_flags(&f).clears_connection_targets());

    let mut f = blank_flags();
    f.cdp = Some(String::new());
    f.cli_cdp = true;
    assert!(Patch::from_flags(&f).clears_connection_targets());

    let mut f = blank_flags();
    f.provider = Some(String::new());
    f.cli_provider = true;
    assert!(Patch::from_flags(&f).clears_connection_targets());

    let mut f = blank_flags();
    f.cdp = Some("ws://a.example/cdp".to_string());
    f.cli_cdp = true;
    assert!(
        !Patch::from_flags(&f).clears_connection_targets(),
        "naming a browser is not a local switch"
    );
}

#[test]
fn restore_checks_clear_when_a_restore_key_is_set() {
    let mut f = blank_flags();
    f.restore = Some("work".to_string());
    let p = Patch::from_flags(&f);
    assert_eq!(set(&p, Key::RestoreSave), json!("auto"));
    assert_eq!(p.get(Key::RestoreCheckUrl), Some(&Requested::Default));
    assert_eq!(p.get(Key::RestoreCheckText), Some(&Requested::Default));
    assert_eq!(p.get(Key::RestoreCheckFn), Some(&Requested::Default));

    f.restore = None;
    f.session_name = Some("legacy".to_string());
    assert_eq!(
        set(&Patch::from_flags(&f), Key::RestoreKey),
        json!("legacy")
    );
}

#[test]
fn only_explicit_booleans_are_sent() {
    let mut f = blank_flags();
    // Defaults: nothing to say.
    assert!(Patch::from_flags(&f).is_noop());

    // Hiding scrollbars is the default; turning it off is news.
    f.hide_scrollbars = false;
    assert_eq!(
        set(&Patch::from_flags(&f), Key::HideScrollbars),
        json!(false)
    );

    // An explicit choice of the default is still a choice.
    f.hide_scrollbars = true;
    f.cli_hide_scrollbars = true;
    assert_eq!(
        set(&Patch::from_flags(&f), Key::HideScrollbars),
        json!(true)
    );

    let mut s = blank_flags();
    s.smooth_scrolling = true;
    assert_eq!(
        set(&Patch::from_flags(&s), Key::SmoothScrolling),
        json!(true)
    );

    let mut t = blank_flags();
    t.cli_smooth_scrolling = true;
    assert_eq!(
        set(&Patch::from_flags(&t), Key::SmoothScrolling),
        json!(false)
    );

    // An explicit --no-pin-tab reaches a session that was pinned before.
    let mut g = blank_flags();
    g.cli_pin_tab = true;
    assert_eq!(set(&Patch::from_flags(&g), Key::PinTab), json!(false));

    // A bare false flag is absence, not a request.
    let mut h = blank_flags();
    h.ignore_https_errors = false;
    h.allow_file_access = false;
    assert!(Patch::from_flags(&h).is_noop());
}

// ---- wire ----

#[test]
fn wire_round_trips_the_full_patch() {
    let patch = Patch::from_flags(&full_flags());
    let wire = patch.to_wire().unwrap();
    assert_eq!(Patch::from_wire(Some(&wire)).unwrap(), patch);
}

#[test]
fn wire_uses_row_names_and_null_for_defaults() {
    let mut f = blank_flags();
    f.restore = Some("work".to_string());
    f.profile = Some("/p".to_string());
    let wire = Patch::from_flags(&f).to_wire().unwrap();
    assert_eq!(wire["profile"], json!("/p"));
    assert_eq!(wire["restore-key"], json!("work"));
    assert_eq!(wire["restore-check-url"], Value::Null);
}

#[test]
fn absent_wire_is_a_noop_patch() {
    assert!(Patch::from_wire(None).unwrap().is_noop());
    assert!(Patch::from_wire(Some(&json!({}))).unwrap().is_noop());
}

#[test]
fn wire_rejects_bad_input() {
    assert_eq!(
        Patch::from_wire(Some(&json!([1]))),
        Err(SettingsError::NotAnObject)
    );
    assert_eq!(
        Patch::from_wire(Some(&json!({"nope": 1}))),
        Err(SettingsError::UnknownKey("nope".to_string()))
    );
    assert!(matches!(
        Patch::from_wire(Some(&json!({"headed": "yes"}))),
        Err(SettingsError::Invalid(Key::Headed, _))
    ));
    assert!(matches!(
        Patch::from_wire(Some(&json!({"args": [1]}))),
        Err(SettingsError::Invalid(Key::Args, _))
    ));
    assert!(matches!(
        Patch::from_wire(Some(&json!({"default-timeout": -1}))),
        Err(SettingsError::Invalid(Key::DefaultTimeout, _))
    ));
}

// ---- Running views, seeded from a lookup ----

fn seeded(pairs: &[(&str, &str)]) -> Running {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Running::from_lookup(|name| map.get(name).cloned())
}

#[test]
fn defaults_view() {
    let r = seeded(&[]);
    let o = r.launch_options();
    assert!(o.headless);
    assert!(o.args.is_empty());
    assert!(o.extensions.is_none());
    assert!(!o.allow_file_access);
    assert!(!o.ignore_https_errors);
    assert!(o.hide_scrollbars);
    assert!(!o.webgpu);
    assert!(!o.smooth_scrolling);
    assert!(o.webmcp);
    assert!(!o.no_xvfb);
    assert!(!o.restrict_webrtc);
    assert_eq!(r.connection(), Connection::Local);
    assert_eq!(r.default_timeout_ms(), 25_000);
    assert_eq!(r.engine(), None);
    assert!(!r.pin_tab());
    assert!(!r.no_auto_dialog());
    assert_eq!(r.security(), SecurityView::default());
    assert_eq!(r.restore().save, "auto");
    assert_eq!(r.restore().key, None);
    assert!(r.enable_features().is_empty());
    assert!(r.init_scripts().is_empty());
    assert_eq!(r.extensions_file_contents(), None);
}

#[test]
fn launch_options_view_reads_every_launch_variable() {
    let r = seeded(&[
        ("AGENT_BROWSER_HEADED", "true"),
        ("AGENT_BROWSER_EXECUTABLE_PATH", "/bin/chrome"),
        ("AGENT_BROWSER_PROXY", "http://proxy:1"),
        ("AGENT_BROWSER_PROXY_BYPASS", "localhost"),
        ("AGENT_BROWSER_PROXY_USERNAME", "u"),
        ("AGENT_BROWSER_PROXY_PASSWORD", "p"),
        ("AGENT_BROWSER_PROFILE", "/profile"),
        ("AGENT_BROWSER_ALLOW_FILE_ACCESS", "1"),
        (
            "AGENT_BROWSER_ARGS",
            "--disable-features=A,B,--no-first-run\n--window-size=1280,720",
        ),
        ("AGENT_BROWSER_EXTENSIONS", " /e/a, /e/b\n/e/c "),
        ("AGENT_BROWSER_STATE", "/state.json"),
        ("AGENT_BROWSER_USER_AGENT", "ua"),
        ("AGENT_BROWSER_IGNORE_HTTPS_ERRORS", "true"),
        ("AGENT_BROWSER_COLOR_SCHEME", "dark"),
        ("AGENT_BROWSER_DOWNLOAD_PATH", "/dl"),
        ("AGENT_BROWSER_HIDE_SCROLLBARS", "no"),
        ("AGENT_BROWSER_WEBGPU", "1"),
        ("AGENT_BROWSER_SMOOTH_SCROLLING", "1"),
        ("AGENT_BROWSER_NO_WEBMCP", "yes"),
        ("AGENT_BROWSER_NO_XVFB", "true"),
        ("AGENT_BROWSER_ALLOWED_DOMAINS", "example.com"),
    ]);
    let o = r.launch_options();
    assert!(!o.headless);
    assert_eq!(o.executable_path.as_deref(), Some("/bin/chrome"));
    assert_eq!(o.proxy.as_deref(), Some("http://proxy:1"));
    assert_eq!(o.proxy_bypass.as_deref(), Some("localhost"));
    assert_eq!(o.proxy_username.as_deref(), Some("u"));
    assert_eq!(o.proxy_password.as_deref(), Some("p"));
    assert_eq!(o.profile.as_deref(), Some("/profile"));
    assert!(o.allow_file_access);
    assert_eq!(
        o.args,
        vec![
            "--disable-features=A,B",
            "--no-first-run",
            "--window-size=1280,720"
        ]
    );
    assert_eq!(
        o.extensions,
        Some(vec!["/e/a".into(), "/e/b".into(), "/e/c".into()])
    );
    assert_eq!(o.storage_state.as_deref(), Some("/state.json"));
    assert_eq!(o.user_agent.as_deref(), Some("ua"));
    assert!(o.ignore_https_errors);
    assert_eq!(o.color_scheme.as_deref(), Some("dark"));
    assert_eq!(o.download_path.as_deref(), Some("/dl"));
    assert!(!o.hide_scrollbars);
    assert!(o.webgpu);
    assert!(o.smooth_scrolling);
    assert!(!o.webmcp);
    assert!(o.no_xvfb);
    assert!(o.restrict_webrtc);
    assert_eq!(o.ca_cert, None);
    assert_eq!(o.viewport_size, None);
    assert!(!o.use_real_keychain);
}

#[test]
fn boolean_spellings_match_each_variable() {
    // `1` or `true` only.
    assert!(!seeded(&[("AGENT_BROWSER_HEADED", "yes")]).headed());
    assert!(
        !seeded(&[("AGENT_BROWSER_WEBGPU", "yes")])
            .launch_options()
            .webgpu
    );
    assert!(
        seeded(&[("AGENT_BROWSER_WEBGPU", "true")])
            .launch_options()
            .webgpu
    );
    assert!(
        !seeded(&[("AGENT_BROWSER_SMOOTH_SCROLLING", "yes")])
            .launch_options()
            .smooth_scrolling
    );
    assert!(
        seeded(&[("AGENT_BROWSER_SMOOTH_SCROLLING", "true")])
            .launch_options()
            .smooth_scrolling
    );
    // `1`, `true` or `yes`.
    assert!(seeded(&[("AGENT_BROWSER_PIN_TAB", "yes")]).pin_tab());
    assert!(!seeded(&[("AGENT_BROWSER_PIN_TAB", "on")]).pin_tab());
    assert!(seeded(&[("AGENT_BROWSER_NO_AUTO_DIALOG", "true")]).no_auto_dialog());
    assert!(seeded(&[("AGENT_BROWSER_NO_WEBMCP", "0")]).webmcp());
    // Hiding scrollbars turns off for `0`, `false`, `no` and empty, any case.
    for off in ["0", "false", "No", "FALSE", ""] {
        assert!(!seeded(&[("AGENT_BROWSER_HIDE_SCROLLBARS", off)]).hide_scrollbars());
    }
    assert!(seeded(&[("AGENT_BROWSER_HIDE_SCROLLBARS", "1")]).hide_scrollbars());
    assert!(seeded(&[("AGENT_BROWSER_HIDE_SCROLLBARS", "anything")]).hide_scrollbars());
}

/// A seeded `Running` with the given connection keys set directly.
fn connected(pairs: &[(Key, Value)]) -> Running {
    let mut r = seeded(&[]);
    for (key, value) in pairs {
        r.set(*key, value.clone());
    }
    r
}

#[test]
fn connection_keys_are_not_seeded_from_the_environment() {
    let r = seeded(&[
        ("AGENT_BROWSER_CDP", "9222"),
        ("AGENT_BROWSER_CDP_HEADERS", r#"{"A":"b"}"#),
        ("AGENT_BROWSER_AUTO_CONNECT", "1"),
        ("AGENT_BROWSER_PROVIDER", "kernel"),
    ]);
    assert_eq!(r.connection(), Connection::Local);
    assert_eq!(r.cdp_headers(), None);
    assert_eq!(r.provider(), None);
}

#[test]
fn device_is_still_seeded_from_the_environment() {
    let r = seeded(&[("AGENT_BROWSER_IOS_DEVICE", "iPhone 15")]);
    assert_eq!(
        r.get(Key::Device).and_then(Value::as_str),
        Some("iPhone 15")
    );
}

#[test]
fn connection_view_follows_precedence() {
    assert_eq!(
        connected(&[(Key::Cdp, json!("9222"))]).connection(),
        Connection::Cdp("9222".into())
    );
    assert_eq!(
        connected(&[(Key::Provider, json!("kernel"))]).connection(),
        Connection::Provider("kernel".into())
    );
    assert_eq!(
        connected(&[
            (Key::Provider, json!("kernel")),
            (Key::AutoConnect, json!(true)),
            (Key::Cdp, json!("9222")),
        ])
        .connection(),
        Connection::Cdp("9222".into())
    );
    assert_eq!(
        connected(&[
            (Key::Provider, json!("kernel")),
            (Key::AutoConnect, json!(true)),
        ])
        .connection(),
        Connection::AutoConnect
    );
}

#[test]
fn timeout_views() {
    assert_eq!(
        seeded(&[("AGENT_BROWSER_DEFAULT_TIMEOUT", "7000")]).default_timeout_ms(),
        7000
    );
    assert_eq!(
        seeded(&[("AGENT_BROWSER_DEFAULT_TIMEOUT", "soon")]).default_timeout_ms(),
        25_000
    );
    assert_eq!(
        seeded(&[]).idle_timeout(),
        Some(IdleTimeout {
            ms: DEFAULT_IDLE_TIMEOUT_MS,
            is_default: true
        })
    );
    assert_eq!(
        seeded(&[("AGENT_BROWSER_IDLE_TIMEOUT_MS", " 5000 ")]).idle_timeout(),
        Some(IdleTimeout {
            ms: 5000,
            is_default: false
        })
    );
    assert_eq!(
        seeded(&[("AGENT_BROWSER_IDLE_TIMEOUT_MS", "0")]).idle_timeout(),
        None
    );
    assert_eq!(
        seeded(&[("AGENT_BROWSER_IDLE_TIMEOUT_MS", "x")])
            .idle_timeout()
            .map(|t| t.is_default),
        Some(true)
    );
}

#[test]
fn security_view() {
    let policy = absolute_path("policy.json");
    let r = seeded(&[
        ("AGENT_BROWSER_ALLOWED_DOMAINS", " a.test , ,*.b.test "),
        ("AGENT_BROWSER_CONFIRM_ACTIONS", "click,fill"),
        ("AGENT_BROWSER_ACTION_POLICY", policy.as_str()),
    ]);
    assert_eq!(
        r.security(),
        SecurityView {
            allowed_domains: Some(vec!["a.test".into(), "*.b.test".into()]),
            action_policy_path: Some(policy.clone()),
            confirm_actions: Some("click,fill".into()),
        }
    );
}

#[test]
fn blank_or_separator_only_allowed_domains_seed_nothing() {
    for raw in ["", "  ", " , "] {
        let r = seeded(&[("AGENT_BROWSER_ALLOWED_DOMAINS", raw)]);
        assert_eq!(r.security().allowed_domains, None, "{raw:?}");
        assert!(!r.launch_options().restrict_webrtc);
    }
}

#[test]
fn headed_for_plugin_providers_accepts_any_value_but_off_spellings() {
    for on in ["1", "true", "yes", "on", "anything"] {
        assert!(
            seeded(&[("AGENT_BROWSER_HEADED", on)]).plugin_provider_headed(),
            "{on}"
        );
    }
    for off in ["0", "false", "No", ""] {
        assert!(
            !seeded(&[("AGENT_BROWSER_HEADED", off)]).plugin_provider_headed(),
            "{off}"
        );
    }
    assert!(!seeded(&[]).plugin_provider_headed());
    // The launch path keeps its own, stricter rule.
    assert!(!seeded(&[("AGENT_BROWSER_HEADED", "yes")]).headed());
}

#[test]
fn provider_view_ignores_connection_precedence() {
    let r = connected(&[(Key::Provider, json!("kernel")), (Key::Cdp, json!("9222"))]);
    assert_eq!(r.provider().as_deref(), Some("kernel"));
    assert_eq!(r.connection(), Connection::Cdp("9222".into()));
}

#[test]
fn legacy_policy_variable_applies_only_when_the_current_one_is_unset() {
    let old = absolute_path("old.json");
    let new = absolute_path("new.json");
    let legacy = seeded(&[("AGENT_BROWSER_POLICY", old.as_str())]);
    assert_eq!(
        legacy.security().action_policy_path.as_deref(),
        Some(old.as_str())
    );
    let both = seeded(&[
        ("AGENT_BROWSER_POLICY", old.as_str()),
        ("AGENT_BROWSER_ACTION_POLICY", new.as_str()),
    ]);
    assert_eq!(
        both.security().action_policy_path.as_deref(),
        Some(new.as_str())
    );
}

#[test]
fn restore_view() {
    let r = seeded(&[
        ("AGENT_BROWSER_SESSION_NAME", "work"),
        ("AGENT_BROWSER_RESTORE_SAVE", "never"),
        ("AGENT_BROWSER_RESTORE_CHECK_URL", "https://x.test/"),
        ("AGENT_BROWSER_RESTORE_CHECK_TEXT", "Hi"),
        ("AGENT_BROWSER_RESTORE_CHECK_FN", "() => 1"),
    ]);
    let v = r.restore();
    assert_eq!(v.key.as_deref(), Some("work"));
    assert_eq!(v.save, "never");
    assert_eq!(v.check_url.as_deref(), Some("https://x.test/"));
    assert_eq!(v.check_text.as_deref(), Some("Hi"));
    assert_eq!(v.check_fn.as_deref(), Some("() => 1"));
}

#[test]
fn script_lists_split_on_commas_and_newlines() {
    let r = seeded(&[
        ("AGENT_BROWSER_ENABLE", "react-devtools, other\n,"),
        ("AGENT_BROWSER_INIT_SCRIPTS", " /a.js,/b.js "),
    ]);
    assert_eq!(r.enable_features(), vec!["react-devtools", "other"]);
    assert_eq!(r.init_scripts(), vec!["/a.js", "/b.js"]);
}

#[test]
fn extensions_file_keeps_the_trimmed_original_value() {
    let r = seeded(&[("AGENT_BROWSER_EXTENSIONS", " /e/a, /e/b ")]);
    assert_eq!(r.extensions_file_contents(), Some("/e/a, /e/b"));
    assert_eq!(
        seeded(&[("AGENT_BROWSER_EXTENSIONS", "  ")]).extensions_file_contents(),
        None
    );
}

#[test]
fn cdp_headers_view_is_the_raw_value() {
    let raw = r#"{"Authorization":"Bearer x"}"#;
    assert_eq!(
        connected(&[(Key::CdpHeaders, json!(raw))])
            .cdp_headers()
            .as_deref(),
        Some(raw)
    );
}

#[test]
fn engine_view() {
    assert_eq!(
        seeded(&[("AGENT_BROWSER_ENGINE", "lightpanda")])
            .engine()
            .as_deref(),
        Some("lightpanda")
    );
}

#[test]
fn seeding_from_the_process_environment_reads_the_same_names() {
    let guard = EnvGuard::new(&["AGENT_BROWSER_PROFILE"]);
    guard.set("AGENT_BROWSER_PROFILE", "/from-env");
    assert_eq!(
        Running::from_env().launch_options().profile.as_deref(),
        Some("/from-env")
    );
}

#[test]
fn debug_output_never_contains_secrets() {
    let r = seeded(&[
        (
            "AGENT_BROWSER_PROXY",
            "http://user:hunter2@proxy.example:8080",
        ),
        ("AGENT_BROWSER_PROXY_PASSWORD", "hunter2"),
        ("AGENT_BROWSER_PROXY_USERNAME", "user"),
        (
            "AGENT_BROWSER_CDP_HEADERS",
            r#"{"Authorization":"Bearer s3cret"}"#,
        ),
    ]);
    let out = format!("{:?} {:#?}", r, r);
    for secret in ["hunter2", "s3cret"] {
        assert!(!out.contains(secret), "{secret} leaked: {out}");
    }
    assert!(out.contains("proxy.example"));

    let mut f = full_flags();
    f.proxy = Some(parse_proxy("http://user:hunter2@proxy.example:8080"));
    f.cdp_headers = Some(r#"{"Authorization":"Bearer s3cret"}"#.to_string());
    let patch = format!("{:?}", Patch::from_flags(&f));
    for secret in ["hunter2", "s3cret"] {
        assert!(!patch.contains(secret), "{secret} leaked: {patch}");
    }
    // The values themselves are untouched.
    assert_eq!(
        r.launch_options().proxy_password.as_deref(),
        Some("hunter2")
    );
}

// ---- Running::plan ----

fn patch_of(entries: &[(Key, Requested)]) -> Patch {
    Patch::from_entries(entries.iter().cloned())
}

fn is(key: Key, value: Value) -> (Key, Requested) {
    (key, Requested::Set(value))
}

fn running_with(entries: &[(Key, Value)]) -> Running {
    let mut r = Running::defaults();
    for (key, value) in entries {
        r.set(*key, value.clone());
    }
    r
}

fn changed_keys(plan: &super::plan::Plan) -> Vec<Key> {
    plan.changes.iter().map(|c| c.key).collect()
}

#[test]
fn headers_sent_with_a_provider_or_auto_connect_are_free_on_the_next_command() {
    // Env or config `cdpHeaders` ride on every command, whatever the target.
    for target in [
        is(Key::Provider, json!("browserbox")),
        is(Key::AutoConnect, json!(true)),
    ] {
        let patch = patch_of(&[target.clone(), is(Key::CdpHeaders, json!(r#"{"A":"b"}"#))]);
        let first = connected(&[]).plan(&patch);
        assert!(first.relaunch, "{:?}", target.0);
        let second = first.next.plan(&patch);
        assert!(
            second.changes.is_empty() && !second.relaunch,
            "{:?}: {:?}",
            target.0,
            second.changes.iter().map(|c| c.key).collect::<Vec<_>>()
        );
    }
}

#[test]
fn plan_table_running_by_patch() {
    struct Case {
        name: &'static str,
        running: Vec<(Key, Value)>,
        patch: Vec<(Key, Requested)>,
        changed: Vec<Key>,
        relaunch: bool,
    }
    let cases = vec![
        Case {
            name: "an empty patch changes nothing",
            running: vec![(Key::Profile, json!("/a"))],
            patch: vec![],
            changed: vec![],
            relaunch: false,
        },
        Case {
            name: "a key the patch does not name is left alone",
            running: vec![(Key::Profile, json!("/a")), (Key::Headed, json!(true))],
            patch: vec![is(Key::Args, json!(["--x"]))],
            changed: vec![Key::Args],
            relaunch: true,
        },
        Case {
            name: "equal value is free",
            running: vec![(Key::Profile, json!("/a"))],
            patch: vec![is(Key::Profile, json!("/a"))],
            changed: vec![],
            relaunch: false,
        },
        Case {
            name: "a different launch value relaunches",
            running: vec![(Key::Profile, json!("/a"))],
            patch: vec![is(Key::Profile, json!("/b"))],
            changed: vec![Key::Profile],
            relaunch: true,
        },
        Case {
            name: "a live value applies without a relaunch",
            running: vec![(Key::DefaultTimeout, json!(5000))],
            patch: vec![is(Key::DefaultTimeout, json!(9000))],
            changed: vec![Key::DefaultTimeout],
            relaunch: false,
        },
        Case {
            name: "the default is equal to nothing running",
            running: vec![],
            patch: vec![
                is(Key::Headed, json!(false)),
                is(Key::HideScrollbars, json!(true)),
                is(Key::Webmcp, json!(true)),
                is(Key::RestoreSave, json!("auto")),
            ],
            changed: vec![],
            relaunch: false,
        },
        Case {
            name: "turning a default-true setting off is a change",
            running: vec![],
            patch: vec![is(Key::HideScrollbars, json!(false))],
            changed: vec![Key::HideScrollbars],
            relaunch: true,
        },
        Case {
            name: "smooth scrolling off is the default and free",
            running: vec![],
            patch: vec![is(Key::SmoothScrolling, json!(false))],
            changed: vec![],
            relaunch: false,
        },
        Case {
            name: "smooth scrolling on relaunches a local session",
            running: vec![],
            patch: vec![is(Key::SmoothScrolling, json!(true))],
            changed: vec![Key::SmoothScrolling],
            relaunch: true,
        },
        Case {
            name: "an explicit reset of a set value is a change",
            running: vec![(Key::ProxyBypass, json!("localhost"))],
            patch: vec![(Key::ProxyBypass, Requested::Default)],
            changed: vec![Key::ProxyBypass],
            relaunch: true,
        },
        Case {
            name: "an auto-connect reset of an attached session relaunches locally",
            running: vec![(Key::AutoConnect, json!(true))],
            patch: vec![(Key::AutoConnect, Requested::Default)],
            changed: vec![Key::AutoConnect],
            relaunch: true,
        },
        Case {
            name: "a reset of a key another target already displaced is reported once",
            running: vec![(Key::AutoConnect, json!(true))],
            patch: vec![
                is(Key::Cdp, json!("9447")),
                (Key::AutoConnect, Requested::Default),
            ],
            changed: vec![Key::Cdp, Key::AutoConnect],
            relaunch: true,
        },
        Case {
            name: "an auto-connect reset of a local session is free",
            running: vec![],
            patch: vec![(Key::AutoConnect, Requested::Default)],
            changed: vec![],
            relaunch: false,
        },
        Case {
            name: "an explicit reset of an unset value is free",
            running: vec![],
            patch: vec![(Key::ProxyBypass, Requested::Default)],
            changed: vec![],
            relaunch: false,
        },
        Case {
            name: "live and launch changes together relaunch once",
            running: vec![
                (Key::Profile, json!("/a")),
                (Key::NoAutoDialog, json!(false)),
            ],
            patch: vec![
                is(Key::Profile, json!("/b")),
                is(Key::NoAutoDialog, json!(true)),
            ],
            changed: vec![Key::Profile, Key::NoAutoDialog],
            relaunch: true,
        },
        Case {
            name: "security settings follow their effect class",
            running: vec![],
            patch: vec![
                is(Key::AllowedDomains, json!(["a.test"])),
                is(Key::ActionPolicy, json!("/policy.json")),
                is(Key::ConfirmActions, json!("click")),
            ],
            changed: vec![Key::AllowedDomains, Key::ActionPolicy, Key::ConfirmActions],
            relaunch: true,
        },
        Case {
            name: "only live changes leave the browser alone",
            running: vec![],
            patch: vec![
                is(Key::ActionPolicy, json!("/policy.json")),
                is(Key::ConfirmActions, json!("click")),
                is(Key::IdleTimeout, json!("60000")),
                is(Key::PinTab, json!(true)),
            ],
            changed: vec![
                Key::ActionPolicy,
                Key::ConfirmActions,
                Key::IdleTimeout,
                Key::PinTab,
            ],
            relaunch: false,
        },
    ];
    for case in cases {
        let plan = running_with(&case.running).plan(&patch_of(&case.patch));
        assert_eq!(changed_keys(&plan), case.changed, "{}", case.name);
        assert_eq!(plan.relaunch, case.relaunch, "{}", case.name);
        assert_eq!(plan.is_empty(), case.changed.is_empty() && !case.relaunch);
    }
}

#[test]
fn plan_is_pure_and_next_holds_the_requested_values() {
    let running = running_with(&[(Key::Profile, json!("/a")), (Key::Args, json!(["--x"]))]);
    let before = running.clone();
    let plan = running.plan(&patch_of(&[
        is(Key::Profile, json!("/b")),
        (Key::Args, Requested::Default),
    ]));

    assert_eq!(
        running, before,
        "planning must not touch the running values"
    );
    assert_eq!(plan.next.get(Key::Profile), Some(&json!("/b")));
    assert_eq!(plan.next.get(Key::Args), None);
    assert_eq!(
        plan.changes[0],
        super::plan::Change {
            key: Key::Profile,
            requested: Requested::Set(json!("/b")),
            running: Some(json!("/a")),
            effect: super::spec::Effect::Launch,
            in_place: false,
        }
    );
}

#[test]
fn a_forced_relaunch_needs_no_change() {
    let mut flags = blank_flags();
    flags.relaunch = true;
    let patch = Patch::from_flags(&flags);
    assert!(!patch.is_noop());

    let plan = running_with(&[(Key::Profile, json!("/a"))]).plan(&patch);
    assert!(plan.changes.is_empty());
    assert!(plan.relaunch);
    assert!(!plan.is_empty());

    let wire = patch.to_wire().unwrap();
    assert_eq!(wire, json!({"relaunch": true}));
    assert_eq!(Patch::from_wire(Some(&wire)).unwrap(), patch);
}

#[test]
fn changing_proxy_drops_only_inherited_credentials() {
    let running = running_with(&[
        (Key::Proxy, json!("http://old-proxy:8080")),
        (Key::ProxyUsername, json!("old-user")),
        (Key::ProxyPassword, json!("old-password")),
    ]);
    assert_eq!(running.plan(&Patch::default()).next, running);

    let mut flags = blank_flags();
    for (proxy, username, password) in [
        ("http://new-proxy:8080", None, None),
        ("http://new-user@new-proxy:8080", Some("new-user"), None),
        (
            "http://new-user:new-password@new-proxy:8080",
            Some("new-user"),
            Some("new-password"),
        ),
    ] {
        flags.proxy = Some(parse_proxy(proxy));
        let patch = Patch::from_flags(&flags);
        let wire = patch.to_wire().unwrap();
        let patch = Patch::from_wire(Some(&wire)).unwrap();
        let plan = running.plan(&patch);
        let options = plan.next.launch_options();
        assert!(plan.relaunch);
        assert!(plan.ignored.is_empty());
        assert_eq!(options.proxy.as_deref(), Some("http://new-proxy:8080"));
        assert_eq!(options.proxy_username.as_deref(), username);
        assert_eq!(options.proxy_password.as_deref(), password);
        assert!(plan.next.plan(&patch).is_empty());
    }
}

#[test]
fn a_connection_target_displaces_the_others() {
    let running = running_with(&[
        (Key::Cdp, json!("9222")),
        (Key::CdpHeaders, json!(r#"{"Authorization":"x"}"#)),
    ]);
    let plan = running.plan(&patch_of(&[is(Key::Provider, json!("browserless"))]));

    assert_eq!(
        changed_keys(&plan),
        vec![Key::Provider, Key::Cdp, Key::CdpHeaders]
    );
    assert!(plan.relaunch);
    assert_eq!(
        plan.next.connection(),
        Connection::Provider("browserless".to_string())
    );
    assert_eq!(plan.next.get(Key::CdpHeaders), None);
}

#[test]
fn no_ca_cert_drops_the_trust_in_effect() {
    let running = running_with(&[(Key::CaCert, json!("/ca.pem"))]);
    let plan = running.plan(&patch_of(&[is(Key::ClearCaCert, json!(true))]));
    assert_eq!(changed_keys(&plan), vec![Key::ClearCaCert]);
    assert!(plan.relaunch);
    assert_eq!(plan.next.get(Key::CaCert), None);
    assert_eq!(
        plan.next.get(Key::ClearCaCert),
        None,
        "a one-shot is not kept"
    );

    let none_in_effect = Running::defaults().plan(&patch_of(&[is(Key::ClearCaCert, json!(true))]));
    assert!(none_in_effect.is_empty());
}

#[test]
fn planning_keeps_the_seed_shims_in_step() {
    let plan = Running::defaults().plan(&patch_of(&[
        is(Key::Extensions, json!(["/a", "/b"])),
        is(Key::Headed, json!(true)),
    ]));
    assert_eq!(plan.next.extensions_file_contents(), Some("/a,/b"));
    assert!(plan.next.plugin_provider_headed());
}

#[test]
fn changes_report_redacted_values() {
    let running = running_with(&[(Key::ProxyPassword, json!("old-secret"))]);
    let plan = running.plan(&patch_of(&[
        is(Key::ProxyPassword, json!("new-secret")),
        is(Key::CdpHeaders, json!(r#"{"Authorization":"Bearer t"}"#)),
        is(Key::Proxy, json!("http://user:pw@proxy.example:8080")),
    ]));

    let reported: Vec<Value> = plan.changes.iter().map(|c| c.to_json(true)).collect();
    let text = serde_json::to_string(&reported).unwrap();
    for secret in ["old-secret", "new-secret", "Bearer t", "user:pw"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    let password = reported
        .iter()
        .find(|c| c["option"] == "proxy-password")
        .unwrap();
    assert_eq!(password["requested"], json!("<redacted>"));
    assert_eq!(password["running"], json!("<redacted>"));
    assert_eq!(password["effect"], json!("relaunch"));
    assert_eq!(password["applied"], json!(true));
}

#[test]
fn change_json_names_the_class_and_whether_it_took_effect() {
    let plan = Running::defaults().plan(&patch_of(&[
        is(Key::Profile, json!("/b")),
        is(Key::DefaultTimeout, json!(9000)),
    ]));
    let launch = plan.changes[0].to_json(false);
    assert_eq!(launch["option"], json!("profile"));
    assert_eq!(launch["requested"], json!("/b"));
    assert_eq!(launch["running"], Value::Null);
    assert_eq!(launch["effect"], json!("relaunch"));
    assert_eq!(launch["applied"], json!(false));
    let live = plan.changes[1].to_json(true);
    assert_eq!(live["effect"], json!("live"));
}

#[test]
fn launch_identity_follows_launch_settings_only() {
    let base = running_with(&[(Key::Profile, json!("/a"))]);
    let live_change = base
        .plan(&patch_of(&[is(Key::DefaultTimeout, json!(9000))]))
        .next;
    let launch_change = base.plan(&patch_of(&[is(Key::Profile, json!("/b"))])).next;

    assert_eq!(base.launch_identity(), live_change.launch_identity());
    assert_ne!(base.launch_identity(), launch_change.launch_identity());
}

#[test]
fn a_session_started_from_the_same_settings_plans_nothing() {
    let mut flags = blank_flags();
    flags.profile = Some("/work/profile".to_string());
    flags.args = Some("--lang=en-US,--no-first-run".to_string());
    flags.headed = true;
    flags.cli_headed = true;
    flags.default_timeout = Some(7000);
    flags.idle_timeout = Some("120000".to_string());

    let started = seeded(&[
        ("AGENT_BROWSER_PROFILE", "/work/profile"),
        ("AGENT_BROWSER_ARGS", "--lang=en-US,--no-first-run"),
        ("AGENT_BROWSER_HEADED", "1"),
        ("AGENT_BROWSER_DEFAULT_TIMEOUT", "7000"),
        ("AGENT_BROWSER_IDLE_TIMEOUT_MS", "120000"),
    ]);

    assert!(started.plan(&Patch::from_flags(&flags)).is_empty());
}

#[test]
fn a_value_marked_changed_in_place_is_a_change_even_when_equal() {
    let running = running_with(&[(Key::CaCert, json!("/ca.pem"))]);
    let mut patch = patch_of(&[is(Key::CaCert, json!("/ca.pem"))]);
    assert!(running.plan(&patch).is_empty());

    patch.mark_changed_in_place(Key::CaCert);
    let plan = running.plan(&patch);
    assert_eq!(changed_keys(&plan), vec![Key::CaCert]);
    assert!(plan.relaunch);
}

// ---- review fixes ----

#[test]
fn cdp_headers_do_not_follow_the_session_to_another_endpoint() {
    let running = running_with(&[
        (Key::Cdp, json!("wss://a.example/cdp")),
        (Key::CdpHeaders, json!(r#"{"Authorization":"Bearer a"}"#)),
    ]);

    let moved = running.plan(&patch_of(&[is(Key::Cdp, json!("wss://b.example/cdp"))]));
    assert_eq!(changed_keys(&moved), vec![Key::Cdp, Key::CdpHeaders]);
    assert_eq!(moved.next.cdp_headers(), None);

    let same = running.plan(&patch_of(&[is(Key::Cdp, json!("wss://a.example/cdp"))]));
    assert!(same.is_empty());
    assert!(same.next.cdp_headers().is_some());

    let with_headers = running.plan(&patch_of(&[
        is(Key::Cdp, json!("wss://b.example/cdp")),
        is(Key::CdpHeaders, json!(r#"{"Authorization":"Bearer b"}"#)),
    ]));
    assert_eq!(
        with_headers.next.cdp_headers().as_deref(),
        Some(r#"{"Authorization":"Bearer b"}"#)
    );
}

#[test]
fn cdp_urls_are_reported_without_userinfo_or_query() {
    let url = "wss://user:pw@host.example:9222/devtools/browser/abc?token=SECRET#frag";
    let plan = Running::defaults().plan(&patch_of(&[is(Key::Cdp, json!(url))]));
    let reported = plan.changes[0].to_json(true);
    assert_eq!(
        reported["requested"],
        json!("wss://host.example:9222/devtools/browser/abc?<redacted>")
    );
    for leaked in ["SECRET", "user:pw", "frag"] {
        assert!(!reported.to_string().contains(leaked), "{reported}");
    }
    assert!(!format!("{:?}", plan.next).contains("SECRET"));
    assert!(!format!("{:?}", patch_of(&[is(Key::Cdp, json!(url))])).contains("SECRET"));
    assert_eq!(super::spec::redact_url("9222"), "9222");
    assert_eq!(
        super::spec::redact_url("http://127.0.0.1:9222/json/version"),
        "http://127.0.0.1:9222/json/version"
    );
}

#[test]
fn storage_state_displaces_an_inherited_profile_and_extensions() {
    let running = running_with(&[
        (Key::Profile, json!("/p")),
        (Key::Extensions, json!(["/e"])),
    ]);
    let plan = running.plan(&patch_of(&[is(Key::StorageState, json!("/s.json"))]));
    assert_eq!(
        changed_keys(&plan),
        vec![Key::StorageState, Key::Profile, Key::Extensions]
    );
    assert_eq!(plan.next.get(Key::Profile), None);
    assert_eq!(plan.next.get(Key::Extensions), None);
    assert!(plan.relaunch);

    // And the other way round: the one set last wins.
    let back = plan.next.plan(&patch_of(&[is(Key::Profile, json!("/p"))]));
    assert_eq!(back.next.get(Key::StorageState), None);
}

#[test]
fn a_conflict_inside_one_patch_is_left_for_the_launch_to_reject() {
    let plan = Running::defaults().plan(&patch_of(&[
        is(Key::Profile, json!("/p")),
        is(Key::StorageState, json!("/s.json")),
    ]));
    assert_eq!(plan.next.get(Key::Profile), Some(&json!("/p")));
    assert_eq!(plan.next.get(Key::StorageState), Some(&json!("/s.json")));
}

#[test]
fn security_settings_cannot_be_cleared_with_a_null() {
    for name in ["allowed-domains", "action-policy", "confirm-actions"] {
        let wire = json!({ name: null });
        assert!(
            matches!(
                Patch::from_wire(Some(&wire)),
                Err(SettingsError::Invalid(_, _))
            ),
            "{name}"
        );
    }
    assert!(Patch::from_wire(Some(&json!({"proxy-bypass": null}))).is_ok());
}

#[test]
fn a_patch_without_launch_settings_keeps_only_live_ones() {
    let patch = patch_of(&[
        is(Key::Profile, json!("/p")),
        is(Key::DefaultTimeout, json!(5000)),
    ]);
    let live = patch.without_launch_settings();
    assert!(live.get(Key::Profile).is_none());
    assert!(live.get(Key::DefaultTimeout).is_some());
}

#[test]
fn attached_browser_settings_follow_the_placement_table() {
    let attached_firefox = running_with(&[
        (Key::Cdp, json!("http://127.0.0.1:9333")),
        (Key::Engine, json!("firefox")),
    ]);
    let plan = attached_firefox.plan(&patch_of(&[
        is(Key::UserAgent, json!("AttachedUA/1")),
        is(Key::Profile, json!("/profile")),
    ]));
    assert_eq!(changed_keys(&plan), vec![Key::UserAgent]);
    assert_eq!(plan.changes[0].effect, super::spec::Effect::Live);
    assert!(!plan.relaunch, "an in-place change needs no new browser");
    assert_eq!(plan.next.user_agent().as_deref(), Some("AttachedUA/1"));
    assert_eq!(
        plan.ignored.iter().map(|c| c.key).collect::<Vec<_>>(),
        vec![Key::Profile]
    );

    let cleared = plan
        .next
        .plan(&patch_of(&[(Key::UserAgent, Requested::Default)]));
    assert_eq!(changed_keys(&cleared), vec![Key::UserAgent]);
    assert_eq!(cleared.changes[0].effect, super::spec::Effect::Live);
    assert_eq!(cleared.next.user_agent(), None);

    let launch_only = attached_firefox.plan(&patch_of(&[is(Key::Args, json!(["--x"]))]));
    assert!(launch_only.is_empty());
    assert_eq!(launch_only.ignored[0].key, Key::Args);

    // A browser attached over CDP is unchanged: the same request is ignored.
    let attached_chrome =
        running_with(&[(Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x"))]);
    let plan = attached_chrome.plan(&patch_of(&[is(Key::UserAgent, json!("AttachedUA/1"))]));
    assert!(plan.is_empty());
    assert_eq!(plan.ignored[0].key, Key::UserAgent);
    assert_eq!(plan.next, attached_chrome);
}

#[test]
fn capture_turns_on_in_place_in_the_browser_the_session_already_drives() {
    let capture = patch_of(&[is(Key::Capture, json!(["flow"]))]);

    // A local browser the session already runs takes it in place, after the
    // gates: no relaunch, and nothing in the pre-gate pass.
    let local = Running::defaults();
    let plan = local.plan(&capture);
    assert!(
        !plan.relaunch,
        "capture must not relaunch a running browser"
    );
    assert_eq!(changed_keys(&plan), vec![Key::Capture]);
    assert_eq!(plan.changes[0].effect, Effect::Live);
    assert!(plan.changes[0].in_place);
    assert!(plan.next.captures_flow());
    assert!(
        plan.live_only(&local).changes.is_empty(),
        "capture must wait for the policy gates"
    );
    assert_eq!(
        plan.in_place_only(&local)
            .changes
            .iter()
            .map(|change| change.key)
            .collect::<Vec<_>>(),
        vec![Key::Capture]
    );

    // An attached CDP browser takes it in place too, without reconnecting.
    let attached = running_with(&[(Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x"))]);
    let plan = attached.plan(&capture);
    assert!(
        !plan.relaunch,
        "capture must not reconnect an attached browser"
    );
    assert_eq!(plan.changes[0].effect, Effect::Live);
    assert!(plan.changes[0].in_place);
    assert!(plan.next.captures_flow());
    assert!(plan.ignored.is_empty());
    assert!(plan.live_only(&attached).changes.is_empty());

    // Attaching to a new target still goes through the attach, which refuses
    // a protocol that cannot record a flow.
    let moved = Running::defaults().plan(&patch_of(&[
        is(Key::Cdp, json!("9550")),
        is(Key::Capture, json!(["flow"])),
    ]));
    assert!(moved.relaunch);
    let firefox = running_with(&[
        (Key::Cdp, json!("http://127.0.0.1:9333")),
        (Key::Engine, json!("firefox")),
    ]);
    assert!(firefox.plan(&capture).relaunch);

    // A forced relaunch keeps planning the launch instead of an in-place change.
    let forced = Patch::from_wire(Some(&json!({ "capture": ["flow"], "relaunch": true }))).unwrap();
    assert!(local.plan(&forced).relaunch);
}

#[test]
fn a_later_command_sets_the_flow_auto_mode_in_place() {
    // AGENT_BROWSER_FLOW_AUTO is read on every command, so the value a running
    // session is used with reaches it without closing it.
    let off = patch_of(&[is(Key::FlowAuto, json!("0"))]);
    let plan = Running::defaults().plan(&off);
    assert!(!plan.relaunch, "the mode never relaunches a browser");
    assert_eq!(changed_keys(&plan), vec![Key::FlowAuto]);
    assert_eq!(plan.changes[0].effect, Effect::Live);
    assert!(plan.changes[0].in_place);
    assert_eq!(plan.next.flow_auto().as_deref(), Some("0"));

    // The environment travels the same way, including to a session that is
    // already recording and would otherwise save a flow on close.
    let from_env = Patch::from_flags(&parse_with_env(&[("AGENT_BROWSER_FLOW_AUTO", "0")], &[]));
    assert_eq!(from_env.to_wire().unwrap()["flow-auto"], "0");
    let recording = running_with(&[(Key::FlowAuto, json!("1"))]);
    assert_eq!(
        recording.plan(&from_env).next.flow_auto().as_deref(),
        Some("0")
    );
    let narrowed = Patch::from_flags(&parse_with_env(&[("AGENT_BROWSER_FLOW_AUTO", "read")], &[]));
    assert_eq!(
        recording.plan(&narrowed).next.flow_auto().as_deref(),
        Some("read")
    );

    // A command without the variable leaves the session's mode alone, as the
    // other environment settings do.
    assert!(Patch::from_flags(&parse_with_env(&[], &[])).is_noop());
    assert_eq!(recording.flow_auto().as_deref(), Some("1"));
}

#[test]
fn a_user_agent_for_a_new_target_waits_for_the_attach_to_name_its_engine() {
    let plan = Running::defaults().plan(&patch_of(&[
        is(Key::Cdp, json!("9550")),
        is(Key::UserAgent, json!("ProbeUA/5")),
    ]));
    assert!(plan.relaunch);
    assert_eq!(changed_keys(&plan), vec![Key::Cdp, Key::UserAgent]);
    assert!(plan.ignored.is_empty());
    assert_eq!(
        plan.awaiting_engine
            .iter()
            .map(|change| change.key)
            .collect::<Vec<_>>(),
        vec![Key::UserAgent]
    );
    assert_eq!(plan.next.user_agent().as_deref(), Some("ProbeUA/5"));

    let attached = running_with(&[
        (Key::Cdp, json!("http://127.0.0.1:9333")),
        (Key::Engine, json!("firefox")),
    ]);
    let effect = |plan: &super::plan::Plan, key: Key| {
        plan.changes
            .iter()
            .find(|change| change.key == key)
            .map(|change| change.effect)
    };

    let moved = attached.plan(&patch_of(&[
        is(Key::Cdp, json!("http://127.0.0.1:9444")),
        is(Key::UserAgent, json!("ProbeUA/5")),
    ]));
    assert_eq!(effect(&moved, Key::UserAgent), Some(Effect::Launch));
    assert_eq!(
        moved
            .awaiting_engine
            .iter()
            .map(|change| change.key)
            .collect::<Vec<_>>(),
        vec![Key::UserAgent]
    );

    let named = attached.plan(&patch_of(&[
        is(Key::Cdp, json!("http://127.0.0.1:9444")),
        is(Key::Engine, json!("firefox")),
        is(Key::UserAgent, json!("ProbeUA/5")),
    ]));
    assert_eq!(effect(&named, Key::UserAgent), Some(Effect::Live));
    assert!(named.awaiting_engine.is_empty());
}

#[test]
fn only_a_cdp_target_waits_for_its_engine() {
    for target in [
        is(Key::Provider, json!("browserbase")),
        is(Key::AutoConnect, json!(true)),
    ] {
        let plan =
            Running::defaults().plan(&patch_of(&[target, is(Key::UserAgent, json!("ProbeUA/5"))]));
        assert!(plan.awaiting_engine.is_empty());
        assert_eq!(
            plan.ignored.iter().map(|c| c.key).collect::<Vec<_>>(),
            vec![Key::UserAgent]
        );
        assert_eq!(plan.next.user_agent(), None, "nothing reaches the provider");
    }
}

#[test]
fn a_patch_for_an_attached_firefox_splits_into_session_and_in_place_changes() {
    let attached_firefox = running_with(&[
        (Key::Cdp, json!("http://127.0.0.1:9333")),
        (Key::Engine, json!("firefox")),
    ]);
    let plan = attached_firefox.plan(&patch_of(&[
        is(Key::UserAgent, json!("AttachedUA/1")),
        is(Key::DownloadPath, json!("/tmp/downloads")),
        is(Key::ColorScheme, json!("dark")),
        is(Key::DefaultTimeout, json!(5000)),
    ]));

    let live = plan.live_only(&attached_firefox);
    assert_eq!(changed_keys(&live), vec![Key::DefaultTimeout]);
    assert_eq!(live.next.user_agent(), None);
    assert_eq!(live.next.launch_options().download_path, None);
    assert_eq!(live.next.color_scheme(), None);
    assert_eq!(live.next.default_timeout_ms(), 5000);
    assert!(!live.relaunch);

    let in_place = plan.in_place_only(&attached_firefox);
    assert_eq!(
        changed_keys(&in_place),
        vec![Key::UserAgent, Key::DownloadPath]
    );
    assert_eq!(in_place.next.user_agent().as_deref(), Some("AttachedUA/1"));
    assert_eq!(
        in_place.next.launch_options().download_path.as_deref(),
        Some("/tmp/downloads")
    );
    assert!(!in_place.relaunch);
}

#[test]
fn a_non_launch_patch_keeps_restore_policy_only_for_the_running_key() {
    let unit = |key: Option<&str>| {
        let mut entries = vec![
            is(Key::RestoreSave, json!("never")),
            is(Key::RestoreCheckUrl, json!("**/x")),
        ];
        if let Some(k) = key {
            entries.push(is(Key::RestoreKey, json!(k)));
        }
        patch_of(&entries)
    };
    // A different key: policy and checks must not reach the running key.
    let live = unit(Some("new")).without_launch_settings_for(Some("old"));
    for key in RESTORE_UNIT {
        assert!(live.get(key).is_none(), "{key:?}");
    }
    let live = unit(Some("new")).without_launch_settings_for(None);
    assert!(live.get(Key::RestoreSave).is_none());
    // The same key, or no key in the patch: they apply to the running session.
    for patch in [unit(Some("old")), unit(None)] {
        let live = patch.without_launch_settings_for(Some("old"));
        assert!(live.get(Key::RestoreSave).is_some());
        assert!(live.get(Key::RestoreCheckUrl).is_some());
        assert!(live.get(Key::RestoreKey).is_none());
    }
    // A caller that cannot name the running key sends none of the unit.
    let live = unit(Some("old")).without_launch_settings();
    assert!(live.get(Key::RestoreSave).is_none());
}

#[test]
fn local_only_settings_are_ignored_for_external_sessions() {
    for target in [
        (Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x")),
        (Key::Provider, json!("browserbase")),
        (Key::AutoConnect, json!(true)),
    ] {
        let running = running_with(&[target]);
        let plan = running.plan(&patch_of(&[
            is(Key::Args, json!(["--x"])),
            is(Key::Profile, json!("/p")),
            is(Key::ExecutablePath, json!("/chrome")),
            is(Key::Extensions, json!(["/e"])),
            is(Key::Proxy, json!("http://proxy:1")),
            is(Key::UserAgent, json!("ua")),
            is(Key::IgnoreHttpsErrors, json!(true)),
        ]));

        // Only the setting that also applies to an external browser changes.
        assert_eq!(changed_keys(&plan), vec![Key::IgnoreHttpsErrors]);
        let ignored: Vec<Key> = plan.ignored.iter().map(|c| c.key).collect();
        assert_eq!(
            ignored,
            vec![
                Key::Profile,
                Key::Args,
                Key::ExecutablePath,
                Key::Extensions,
                Key::Proxy,
                Key::UserAgent
            ]
        );
        assert_eq!(plan.next.get(Key::Args), None);
        assert!(plan.ignored[0].to_ignored_json()["reason"].is_string());

        let only_local = running.plan(&patch_of(&[is(Key::Args, json!(["--x"]))]));
        assert!(
            !only_local.relaunch,
            "env args never start a new cloud session"
        );
        assert!(only_local.is_empty());
    }
}

#[test]
fn external_connections_drop_inherited_engines_and_preserve_explicit_firefox() {
    let targets = [
        (Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x")),
        (Key::AutoConnect, json!(true)),
        (Key::Provider, json!("browserbase")),
    ];

    for (key, target) in targets {
        let plan = Running::defaults().plan(&patch_of(&[
            is(key, target.clone()),
            is(Key::Engine, json!("firefox")),
        ]));
        assert_eq!(plan.next.get(Key::Engine), Some(&json!("firefox")));
        assert!(!plan.ignored.iter().any(|change| change.key == Key::Engine));

        let inherited = running_with(&[(Key::Engine, json!("firefox"))]);
        let plan = inherited.plan(&patch_of(&[is(key, target.clone())]));
        assert_eq!(plan.next.get(Key::Engine), None);
        assert!(plan
            .ignored
            .iter()
            .any(|change| { change.key == Key::Engine && change.requested == Requested::Default }));

        let attached = running_with(&[(key, target.clone()), (Key::Engine, json!("firefox"))]);
        let plan = attached.plan(&Patch::default());
        assert_eq!(plan.next, attached);

        let plan = attached.plan(&patch_of(&[is(key, target.clone())]));
        assert_eq!(plan.next, attached);

        let (changed_key, changed_target) = match key {
            Key::Cdp | Key::AutoConnect => {
                (Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/y"))
            }
            Key::Provider => (Key::Provider, json!("lambdatest")),
            _ => unreachable!(),
        };
        let plan = attached.plan(&patch_of(&[is(changed_key, changed_target.clone())]));
        assert_eq!(plan.next.get(Key::Engine), None);
        assert!(plan
            .ignored
            .iter()
            .any(|change| { change.key == Key::Engine && change.requested == Requested::Default }));

        let plan = attached.plan(&patch_of(&[
            is(changed_key, changed_target),
            is(Key::Engine, json!("firefox")),
        ]));
        assert_eq!(plan.next.get(Key::Engine), Some(&json!("firefox")));
        assert!(!plan.ignored.iter().any(|change| change.key == Key::Engine));
    }

    for requested in [
        Requested::Set(json!("chrome")),
        Requested::Set(json!("lightpanda")),
        Requested::Default,
    ] {
        let inherited = running_with(&[(Key::Engine, json!("firefox"))]);
        let plan = inherited.plan(&patch_of(&[
            is(Key::Provider, json!("browserbase")),
            (Key::Engine, requested),
        ]));
        assert_ne!(plan.next.engine().as_deref(), Some("firefox"));
    }

    for key in [Key::Cdp, Key::AutoConnect] {
        let target = match key {
            Key::Cdp => json!("ws://127.0.0.1:9999/devtools/browser/x"),
            Key::AutoConnect => json!(true),
            _ => unreachable!(),
        };
        for engine in ["chrome", "lightpanda"] {
            let running = running_with(&[(Key::Engine, json!(engine))]);
            let plan = running.plan(&patch_of(&[is(key, target.clone())]));
            assert_eq!(plan.next.get(Key::Engine), None, "{key:?} {engine}");
            assert!(
                plan.ignored.iter().any(|change| {
                    change.key == Key::Engine && change.requested == Requested::Default
                }),
                "{key:?} {engine}"
            );
        }
    }
}

#[test]
fn external_firefox_can_switch_to_the_default_engine() {
    let endpoint = "http://127.0.0.1:9333";
    let running = running_with(&[(Key::Cdp, json!(endpoint)), (Key::Engine, json!("firefox"))]);
    for requested in [Requested::Set(json!("chrome")), Requested::Default] {
        for target in [endpoint, "http://127.0.0.1:9444"] {
            let patch = patch_of(&[
                is(Key::Cdp, json!(target)),
                (Key::Engine, requested.clone()),
            ]);
            let plan = running.plan(&patch);
            assert!(plan.relaunch);
            assert_eq!(plan.next.engine(), None);
            assert_eq!(plan.next.connection(), Connection::Cdp(target.to_string()));
            assert!(plan.changes.iter().any(|change| change.key == Key::Engine));
            assert!(plan.next.plan(&patch).is_empty());
        }
    }
    let same = running.plan(&patch_of(&[is(Key::Engine, json!("firefox"))]));
    assert!(same.is_empty());
    assert_eq!(same.next, running);

    let generic = running_with(&[(Key::Cdp, json!(endpoint))]);
    let plan = generic.plan(&patch_of(&[is(Key::Engine, json!("chrome"))]));
    assert!(plan.is_empty());
    assert_eq!(plan.next, generic);
    assert_eq!(plan.ignored.len(), 1);
    assert_eq!(plan.ignored[0].key, Key::Engine);
}

#[test]
fn local_only_settings_apply_to_a_local_session() {
    let plan = Running::defaults().plan(&patch_of(&[is(Key::Args, json!(["--x"]))]));
    assert!(plan.relaunch && plan.ignored.is_empty());

    // A target set by the same patch makes the local-only keys inert.
    let plan = Running::defaults().plan(&patch_of(&[
        is(Key::Provider, json!("browserbase")),
        is(Key::Args, json!(["--x"])),
    ]));
    assert_eq!(plan.ignored.len(), 1);
}

#[test]
fn no_xvfb_can_be_turned_off() {
    let mut flags = blank_flags();
    flags.no_xvfb_set = true;
    flags.no_xvfb = false;
    let patch = Patch::from_flags(&flags);
    assert_eq!(patch.get(Key::NoXvfb), Some(&Requested::Set(json!(false))));

    let running = running_with(&[(Key::NoXvfb, json!(true))]);
    assert_eq!(changed_keys(&running.plan(&patch)), vec![Key::NoXvfb]);
    assert!(Patch::from_flags(&blank_flags()).get(Key::NoXvfb).is_none());
}

#[test]
fn inherited_local_settings_are_dropped_when_the_session_goes_external() {
    let local = [
        (Key::StorageState, json!("/s.json")),
        (Key::Profile, json!("/p")),
        (Key::Extensions, json!(["/e"])),
        (Key::Proxy, json!("http://proxy:1")),
        (Key::ProxyUsername, json!("user")),
        (Key::ProxyPassword, json!("pw")),
        (Key::ExecutablePath, json!("/chrome")),
        (Key::Args, json!(["--x"])),
    ];
    for target in [
        (Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x")),
        (Key::Provider, json!("browserbase")),
        (Key::AutoConnect, json!(true)),
    ] {
        let running = running_with(&local);
        let plan = running.plan(&patch_of(&[is(target.0, target.1.clone())]));
        for (key, _) in &local {
            assert_eq!(plan.next.get(*key), None, "{key:?} survives {:?}", target.0);
        }
        let dropped: Vec<Key> = plan.ignored.iter().map(|c| c.key).collect();
        assert!(dropped.contains(&Key::StorageState) && dropped.contains(&Key::ProxyPassword));
        // Switching target relaunches once; dropping the values adds nothing.
        assert_eq!(changed_keys(&plan), vec![target.0]);
    }
}

#[test]
fn local_settings_are_kept_while_the_session_stays_local() {
    let running = running_with(&[
        (Key::StorageState, json!("/s.json")),
        (Key::ProxyUsername, json!("user")),
    ]);
    let plan = running.plan(&patch_of(&[is(Key::DefaultTimeout, json!(5000))]));
    assert_eq!(plan.next.get(Key::StorageState), Some(&json!("/s.json")));
    assert_eq!(plan.next.get(Key::ProxyUsername), Some(&json!("user")));
    assert!(plan.ignored.is_empty());
}

#[test]
fn an_empty_provider_resets_the_session_to_local() {
    let running = running_with(&[(Key::Cdp, json!("9222"))]);
    let plan = running.plan(&patch_of(&[is(Key::Provider, json!(""))]));
    assert_eq!(plan.next.connection(), Connection::Local);
    assert!(plan.relaunch);
}

// ---- ambient connection entries ----

fn ambient_flags(cdp: Option<&str>, provider: Option<&str>, headers: Option<&str>) -> Flags {
    let mut f = blank_flags();
    f.cdp = cdp.map(str::to_string);
    f.provider = provider.map(str::to_string);
    f.cdp_headers = headers.map(str::to_string);
    f
}

#[test]
fn environment_connection_values_are_ambient_and_flags_are_explicit() {
    let p = Patch::from_flags(&ambient_flags(Some("9222"), None, None));
    assert!(p.is_ambient(Key::Cdp));

    let mut f = ambient_flags(Some("9222"), Some("ios"), Some(r#"{"A":"b"}"#));
    f.cli_cdp = true;
    f.cli_cdp_headers = true;
    f.cli_provider = true;
    let p = Patch::from_flags(&f);
    for key in [Key::Cdp, Key::Provider, Key::CdpHeaders] {
        assert!(!p.is_ambient(key), "{key:?}");
        assert!(p.get(key).is_some(), "{key:?}");
    }
}

#[test]
fn an_ambient_target_does_not_replace_the_session_target() {
    let running = running_with(&[(Key::Cdp, json!("ws://a.example/cdp"))]);
    let patch = Patch::from_flags(&ambient_flags(Some("ws://b.example/cdp"), None, None));
    let plan = running.plan(&patch);
    assert!(plan.changes.is_empty() && !plan.relaunch);
    assert_eq!(
        plan.next.connection(),
        Connection::Cdp("ws://a.example/cdp".to_string())
    );

    let provider = Patch::from_flags(&ambient_flags(None, Some("ios"), None));
    let plan = running.plan(&provider);
    assert!(plan.changes.is_empty() && !plan.relaunch);
}

#[test]
fn an_ambient_target_applies_to_a_session_without_one() {
    let patch = Patch::from_flags(&ambient_flags(Some("ws://b.example/cdp"), None, None));
    let plan = Running::defaults().plan(&patch);
    assert_eq!(changed_keys(&plan), vec![Key::Cdp]);
    assert_eq!(
        plan.next.connection(),
        Connection::Cdp("ws://b.example/cdp".to_string())
    );
}

#[test]
fn an_explicit_target_replaces_the_session_target_and_beats_an_ambient_one() {
    let running = running_with(&[(Key::Cdp, json!("ws://a.example/cdp"))]);
    let mut f = ambient_flags(Some("ws://env.example/cdp"), Some("ios"), None);
    f.cli_provider = true;
    let plan = running.plan(&Patch::from_flags(&f));
    assert_eq!(
        plan.next.connection(),
        Connection::Provider("ios".to_string())
    );
}

#[test]
fn an_explicit_reset_lets_an_ambient_target_apply() {
    // `--no-auto-connect` clears the session target, so the env endpoint that
    // is processed after it applies to the now target-less session.
    let running = running_with(&[(Key::AutoConnect, json!(true))]);
    let mut f = ambient_flags(Some("ws://env.example/cdp"), None, None);
    f.no_auto_connect = true;
    let plan = running.plan(&Patch::from_flags(&f));
    assert_eq!(
        plan.next.connection(),
        Connection::Cdp("ws://env.example/cdp".to_string())
    );

    // `-p ""` resets a provider the same way.
    let running = running_with(&[(Key::Provider, json!("ios"))]);
    let mut f = ambient_flags(Some("ws://env.example/cdp"), Some(""), None);
    f.cli_provider = true;
    let plan = running.plan(&Patch::from_flags(&f));
    assert_eq!(
        plan.next.connection(),
        Connection::Cdp("ws://env.example/cdp".to_string())
    );
}

#[test]
fn a_reset_reapplies_the_ambient_target_the_session_already_runs() {
    // `-p ""` clears the running endpoint, and the same endpoint as a default
    // applies again to the now target-less session.
    let running = running_with(&[(Key::Cdp, json!("ws://env.example/cdp"))]);
    let mut f = ambient_flags(Some("ws://env.example/cdp"), Some(""), None);
    f.cli_provider = true;
    let plan = running.plan(&Patch::from_flags(&f));
    assert_eq!(
        plan.next.connection(),
        Connection::Cdp("ws://env.example/cdp".to_string())
    );
}

#[test]
fn headers_never_reach_a_session_that_stays_on_another_endpoint() {
    let attached = running_with(&[(Key::Cdp, json!("ws://a.example/cdp"))]);
    // The default endpoint B is skipped because the session stays on A, and
    // the environment headers given for B are dropped with it.
    let f = ambient_flags(Some("ws://b.example/cdp"), None, Some(ENV_HEADERS));
    let (headers, changes) = headers_after(&attached, &f);
    assert_eq!(
        attached.plan(&Patch::from_flags(&f)).next.connection(),
        Connection::Cdp("ws://a.example/cdp".to_string())
    );
    assert_eq!(headers, None);
    assert!(changes.is_empty(), "{changes:?}");

    // Command-line headers name B too, so they are dropped with it instead of
    // reaching the retained endpoint A.
    let mut f = ambient_flags(Some("ws://b.example/cdp"), None, Some(OWN_HEADERS));
    f.cli_cdp_headers = true;
    let plan = attached.plan(&Patch::from_flags(&f));
    assert_eq!(
        plan.next.connection(),
        Connection::Cdp("ws://a.example/cdp".to_string())
    );
    assert_eq!(plan.next.cdp_headers(), None);
    assert!(plan.changes.is_empty() && !plan.relaunch);

    // Headers alone, with no other endpoint named, update the attached one.
    let mut f = blank_flags();
    f.cdp_headers = Some(OWN_HEADERS.to_string());
    f.cli_cdp_headers = true;
    let plan = attached.plan(&Patch::from_flags(&f));
    assert_eq!(plan.next.cdp_headers().as_deref(), Some(OWN_HEADERS));

    // The default endpoint when it is the attached one takes them.
    let mut f = ambient_flags(Some("ws://a.example/cdp"), None, Some(OWN_HEADERS));
    f.cli_cdp_headers = true;
    let plan = attached.plan(&Patch::from_flags(&f));
    assert_eq!(plan.next.cdp_headers().as_deref(), Some(OWN_HEADERS));
}

const ENV_HEADERS: &str = r#"{"Authorization":"env"}"#;
const OWN_HEADERS: &str = r#"{"Authorization":"own"}"#;

#[test]
fn command_line_headers_join_an_ambient_endpoint_that_attaches() {
    // The environment names the endpoint and the session has none yet, so the
    // endpoint attaches. `--cdp-headers` belong to it and must be kept.
    let mut f = ambient_flags(Some("ws://b.example/cdp"), None, Some(OWN_HEADERS));
    f.cli_cdp_headers = true;
    let plan = Running::defaults().plan(&Patch::from_flags(&f));
    assert_eq!(
        plan.next.connection(),
        Connection::Cdp("ws://b.example/cdp".to_string())
    );
    assert_eq!(plan.next.cdp_headers().as_deref(), Some(OWN_HEADERS));
    let keys = changed_keys(&plan);
    assert!(
        keys.contains(&Key::Cdp) && keys.contains(&Key::CdpHeaders),
        "{keys:?}"
    );

    // The same when an explicit reset clears the running target first.
    let running = running_with(&[(Key::Provider, json!("ios"))]);
    let mut f = ambient_flags(Some("ws://b.example/cdp"), Some(""), Some(OWN_HEADERS));
    f.cli_provider = true;
    f.cli_cdp_headers = true;
    let plan = running.plan(&Patch::from_flags(&f));
    assert_eq!(
        plan.next.connection(),
        Connection::Cdp("ws://b.example/cdp".to_string())
    );
    assert_eq!(plan.next.cdp_headers().as_deref(), Some(OWN_HEADERS));
}

#[test]
fn command_line_headers_do_not_replace_a_skipped_endpoints_own_headers() {
    // The env names B but the session stays on A: `--cdp-headers` belongs to
    // B, so A keeps the headers it already had.
    let attached = running_with(&[
        (Key::Cdp, json!("ws://a.example/cdp")),
        (Key::CdpHeaders, json!(r#"{"Authorization":"a"}"#)),
    ]);
    let mut f = ambient_flags(Some("ws://b.example/cdp"), None, Some(OWN_HEADERS));
    f.cli_cdp_headers = true;
    let plan = attached.plan(&Patch::from_flags(&f));
    assert_eq!(
        plan.next.cdp_headers().as_deref(),
        Some(r#"{"Authorization":"a"}"#)
    );
    assert!(plan.changes.is_empty() && !plan.relaunch);
}

fn headers_after(running: &Running, f: &Flags) -> (Option<String>, Vec<Key>) {
    let plan = running.plan(&Patch::from_flags(f));
    (plan.next.cdp_headers(), changed_keys(&plan))
}

#[test]
fn env_headers_are_ambient_and_explicit_ones_are_not() {
    let p = Patch::from_flags(&ambient_flags(Some("9222"), None, Some(ENV_HEADERS)));
    assert!(p.is_ambient(Key::CdpHeaders));
    let mut f = ambient_flags(Some("9222"), None, Some(OWN_HEADERS));
    f.cli_cdp_headers = true;
    assert!(!Patch::from_flags(&f).is_ambient(Key::CdpHeaders));
    // A blank value names nothing.
    let p = Patch::from_flags(&ambient_flags(Some("9222"), None, Some("  ")));
    assert!(p.get(Key::CdpHeaders).is_none());
}

#[test]
fn env_headers_never_replace_the_headers_of_a_session_attached_by_connect() {
    // `connect wss://a --cdp-headers A`, then a plain command in a shell with
    // an env endpoint and env headers: nothing changes.
    let running = running_with(&[
        (Key::Cdp, json!("wss://a.example/cdp")),
        (Key::CdpHeaders, json!(OWN_HEADERS)),
    ]);
    let f = ambient_flags(Some("wss://env.example/cdp"), None, Some(ENV_HEADERS));
    let (headers, changes) = headers_after(&running, &f);
    assert_eq!(headers.as_deref(), Some(OWN_HEADERS));
    assert!(changes.is_empty(), "{changes:?}");

    // Attached with no headers, env headers and no env endpoint.
    let running = running_with(&[(Key::Cdp, json!("wss://a.example/cdp"))]);
    let f = ambient_flags(None, None, Some(ENV_HEADERS));
    let (headers, changes) = headers_after(&running, &f);
    assert_eq!(headers, None);
    assert!(changes.is_empty(), "{changes:?}");

    // Same for a session on a provider.
    let running = running_with(&[(Key::Provider, json!("ios"))]);
    assert!(headers_after(&running, &f).1.is_empty());
}

#[test]
fn env_headers_go_with_an_endpoint_the_command_names() {
    // An explicit --cdp.
    let mut f = ambient_flags(Some("wss://b.example/cdp"), None, Some(ENV_HEADERS));
    f.cli_cdp = true;
    let running = running_with(&[(Key::Cdp, json!("wss://a.example/cdp"))]);
    assert_eq!(headers_after(&running, &f).0.as_deref(), Some(ENV_HEADERS));

    // An ambient endpoint that applies to a session with no target.
    let f = ambient_flags(Some("wss://b.example/cdp"), None, Some(ENV_HEADERS));
    assert_eq!(
        headers_after(&Running::defaults(), &f).0.as_deref(),
        Some(ENV_HEADERS)
    );

    // `connect` names its endpoint in the launch envelope: its patch keeps the
    // env headers as explicit ones.
    let patch = Patch::from_flags(&f).without_ambient_connection();
    assert!(patch.get(Key::Cdp).is_none() && !patch.is_ambient(Key::CdpHeaders));
    let plan = Running::defaults().plan(&patch);
    assert_eq!(plan.next.cdp_headers().as_deref(), Some(ENV_HEADERS));
}

#[test]
fn rotated_env_headers_reconnect_only_on_the_same_ambient_endpoint() {
    let running = running_with(&[
        (Key::Cdp, json!("wss://a.example/cdp")),
        (Key::CdpHeaders, json!(r#"{"A":"old"}"#)),
    ]);
    // Same endpoint: the rotation applies.
    let same = ambient_flags(Some("wss://a.example/cdp"), None, Some(ENV_HEADERS));
    let (headers, changes) = headers_after(&running, &same);
    assert_eq!(headers.as_deref(), Some(ENV_HEADERS));
    assert_eq!(changes, vec![Key::CdpHeaders]);
    // A different env endpoint: dropped, the session keeps its headers.
    let other = ambient_flags(Some("wss://b.example/cdp"), None, Some(ENV_HEADERS));
    let (headers, changes) = headers_after(&running, &other);
    assert_eq!(headers.as_deref(), Some(r#"{"A":"old"}"#));
    assert!(changes.is_empty(), "{changes:?}");
}

#[test]
fn effective_targets_resolve_flags_over_defaults_and_defaults_by_precedence() {
    let t = |f: &Flags| effective_targets(f);
    // Two defaults: cdp wins over auto-connect over provider.
    let both = ambient_flags(Some("9222"), Some("ios"), None);
    assert_eq!(t(&both).cdp.as_deref(), Some("9222"));
    assert_eq!(t(&both).provider, None);
    let mut auto = ambient_flags(None, Some("ios"), None);
    auto.auto_connect = true;
    assert!(t(&auto).auto_connect && t(&auto).provider.is_none());

    // An explicit target drops every default.
    let mut f = ambient_flags(Some("9222"), Some("ios"), None);
    f.cli_provider = true;
    assert_eq!((t(&f).cdp, t(&f).provider.as_deref()), (None, Some("ios")));
    let mut f = ambient_flags(Some("9222"), Some("ios"), None);
    f.cli_cdp = true;
    assert_eq!((t(&f).cdp.as_deref(), t(&f).provider), (Some("9222"), None));

    // An explicit blank provider names nothing, so the default stays.
    let mut f = ambient_flags(Some("9222"), Some(""), None);
    f.cli_provider = true;
    assert_eq!(t(&f).cdp.as_deref(), Some("9222"));
    assert_eq!(t(&f).provider.as_deref(), Some(""));
}

#[test]
fn blank_ambient_values_name_nothing_and_one_ambient_target_wins() {
    let p = Patch::from_flags(&ambient_flags(Some("  "), None, None));
    assert!(p.get(Key::Cdp).is_none());

    let p = Patch::from_flags(&ambient_flags(Some("9222"), Some("ios"), None));
    assert!(p.get(Key::Cdp).is_some());
    assert!(p.get(Key::Provider).is_none());
}

#[test]
fn ambient_marks_survive_the_wire_and_reject_unknown_names() {
    let patch = Patch::from_flags(&ambient_flags(Some("9222"), None, None));
    let wire = patch.to_wire().unwrap();
    assert_eq!(wire["ambient"], json!(["cdp"]));
    let with_headers =
        json!({"cdp": "9222", "cdp-headers": "{}", "ambient": ["cdp", "cdp-headers"]});
    assert!(Patch::from_wire(Some(&with_headers))
        .unwrap()
        .is_ambient(Key::CdpHeaders));
    let back = Patch::from_wire(Some(&wire)).unwrap();
    assert_eq!(back, patch);
    assert!(back.is_ambient(Key::Cdp));

    // No field: everything is explicit.
    let plain = json!({"cdp": "9222"});
    assert!(!Patch::from_wire(Some(&plain)).unwrap().is_ambient(Key::Cdp));

    for bad in [json!("cdp"), json!(["headed"]), json!([1]), json!(["nope"])] {
        let wire = json!({"cdp": "9222", "ambient": bad});
        assert!(Patch::from_wire(Some(&wire)).is_err(), "{bad}");
    }
}

#[test]
fn without_ambient_connection_keeps_explicit_entries() {
    let mut f = ambient_flags(Some("9222"), None, None);
    f.headed = true;
    f.cli_headed = true;
    let p = Patch::from_flags(&f).without_ambient_connection();
    assert!(p.get(Key::Cdp).is_none());
    assert!(p.get(Key::Headed).is_some());
    assert!(p.to_wire().unwrap().get("ambient").is_none());
}

// ---- where the connection markers come from ----

/// Parses `args` with the given environment and an empty config file.
fn parse_with_env(env: &[(&str, &str)], args: &[&str]) -> Flags {
    let all: Vec<String> = std::env::vars()
        .map(|(name, _)| name)
        .filter(|name| name.starts_with("AGENT_BROWSER_"))
        .collect();
    let mut names: Vec<&str> = all.iter().map(String::as_str).collect();
    names.extend(env.iter().map(|(k, _)| *k));
    let guard = EnvGuard::new(&names);
    for name in &names {
        guard.remove(name);
    }
    for (k, v) in env {
        guard.set(k, v);
    }
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.json");
    std::fs::write(&config, "{}").unwrap();
    let mut argv = vec![
        "--config".to_string(),
        config.to_string_lossy().into_owned(),
    ];
    argv.extend(args.iter().map(|a| a.to_string()));
    try_parse_flags(&argv).unwrap()
}

#[test]
fn connection_flags_set_their_marker_and_environment_values_do_not() {
    let f = parse_with_env(&[], &["--cdp", "9222"]);
    assert!(f.cli_cdp && !f.cli_provider);
    let f = parse_with_env(&[], &["-p", "ios"]);
    assert!(f.cli_provider && !f.cli_cdp);
    let f = parse_with_env(&[], &["--provider", "ios"]);
    assert!(f.cli_provider);

    let f = parse_with_env(
        &[
            ("AGENT_BROWSER_CDP", "9222"),
            ("AGENT_BROWSER_PROVIDER", "ios"),
        ],
        &[],
    );
    assert_eq!(f.cdp.as_deref(), Some("9222"));
    assert_eq!(f.provider.as_deref(), Some("ios"));
    assert!(!f.cli_cdp && !f.cli_provider);
}

#[test]
fn parsed_flags_and_environment_reach_the_wire_as_explicit_and_ambient() {
    let env = [("AGENT_BROWSER_CDP", "9222")];
    let wire = Patch::from_flags(&parse_with_env(&env, &["get", "url"]))
        .to_wire()
        .unwrap();
    assert_eq!(wire["cdp"], "9222");
    assert_eq!(wire["ambient"], json!(["cdp"]));

    let wire = Patch::from_flags(&parse_with_env(&env, &["--cdp", "9333", "get", "url"]))
        .to_wire()
        .unwrap();
    assert_eq!(wire["cdp"], "9333");
    assert!(wire.get("ambient").is_none());

    // A provider on the command line drops the environment cdp.
    let wire = Patch::from_flags(&parse_with_env(&env, &["-p", "ios", "get", "url"]))
        .to_wire()
        .unwrap();
    assert_eq!(wire["provider"], "ios");
    assert!(wire.get("cdp").is_none() && wire.get("ambient").is_none());
}

#[test]
fn a_replaced_target_receives_an_equal_in_place_setting_again() {
    let attached = running_with(&[
        (Key::Cdp, json!("http://127.0.0.1:9333")),
        (Key::Engine, json!("firefox")),
        (Key::UserAgent, json!("ProbeUA/5")),
        (Key::DownloadPath, json!("/tmp/downloads")),
    ]);
    let plan = attached.plan(&patch_of(&[
        is(Key::Cdp, json!("http://127.0.0.1:9444")),
        is(Key::Engine, json!("firefox")),
        is(Key::UserAgent, json!("ProbeUA/5")),
        is(Key::DownloadPath, json!("/tmp/downloads")),
    ]));
    assert_eq!(
        changed_keys(&plan),
        vec![Key::Cdp, Key::UserAgent, Key::DownloadPath]
    );
    assert!(plan.changes[1..].iter().all(|change| change.in_place));

    let reused = attached.plan(&patch_of(&[
        is(Key::Engine, json!("firefox")),
        is(Key::UserAgent, json!("ProbeUA/5")),
        is(Key::DownloadPath, json!("/tmp/downloads")),
    ]));
    assert!(reused.is_empty());
    assert_eq!(reused.next, attached);

    let same_target = patch_of(&[is(Key::UserAgent, json!("ProbeUA/5"))]);
    assert_eq!(
        attached.destination(&same_target).transition,
        Transition::Reuse
    );
    let recovered = attached.plan_with_transition(&same_target, Engine::Bidi, Transition::Replace);
    assert_eq!(changed_keys(&recovered), vec![Key::UserAgent]);
    assert!(recovered.changes[0].in_place);

    let mut flags = blank_flags();
    flags.relaunch = true;
    let forced = Patch::from_flags(&flags).with_envelope(&patch_of(&[
        is(Key::Engine, json!("firefox")),
        is(Key::UserAgent, json!("ProbeUA/5")),
    ]));
    let replaced = attached.plan(&forced);
    assert_eq!(changed_keys(&replaced), vec![Key::UserAgent]);
    assert!(replaced.changes[0].in_place);
    assert!(replaced.relaunch);
}

#[test]
fn a_probed_firefox_takes_a_setting_a_target_it_has_not_attached_to_cannot() {
    let attached = running_with(&[
        (Key::Cdp, json!("http://127.0.0.1:9333")),
        (Key::Engine, json!("firefox")),
    ]);
    let patch = patch_of(&[
        is(Key::Cdp, json!("http://127.0.0.1:9444")),
        is(Key::UserAgent, json!("ProbeUA/5")),
    ]);
    let waiting = attached.plan(&patch);
    assert_eq!(waiting.awaiting_engine.len(), 1);
    assert_eq!(waiting.next.engine(), None);

    let probed = attached.plan_with_engine(&patch, Engine::Bidi);
    assert!(probed.awaiting_engine.is_empty());
    assert_eq!(probed.next.engine().as_deref(), Some("firefox"));
    assert!(probed.ignored.is_empty());
    let user_agent = probed
        .changes
        .iter()
        .find(|change| change.key == Key::UserAgent)
        .expect("the user agent is planned");
    assert!(user_agent.in_place);

    let other = attached.plan_with_engine(&patch, Engine::Other);
    assert_eq!(other.next.engine(), None);
    assert_eq!(other.next.user_agent(), None);
    assert!(other
        .ignored
        .iter()
        .any(|change| change.key == Key::UserAgent));
    assert!(other
        .ignored
        .iter()
        .any(|change| change.key == Key::Engine && change.requested == Requested::Default));
}

#[test]
fn launch_only_options_are_ignored_and_dropped_for_an_external_session() {
    for target in [
        (Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x")),
        (Key::Provider, json!("browserbase")),
        (Key::AutoConnect, json!(true)),
    ] {
        let plan = running_with(std::slice::from_ref(&target)).plan(&patch_of(&[
            is(Key::AllowFileAccess, json!(true)),
            is(Key::Webgpu, json!(true)),
        ]));
        let ignored: Vec<Key> = plan.ignored.iter().map(|change| change.key).collect();
        assert_eq!(ignored, vec![Key::AllowFileAccess, Key::Webgpu]);
        assert_eq!(plan.next.get(Key::AllowFileAccess), None);
        assert_eq!(plan.next.get(Key::Webgpu), None);

        let plan = running_with(&[
            target.clone(),
            (Key::AllowFileAccess, json!(true)),
            (Key::Webgpu, json!(true)),
        ])
        .plan(&patch_of(&[is(Key::DefaultTimeout, json!(5000))]));
        let ignored: Vec<Key> = plan.ignored.iter().map(|change| change.key).collect();
        assert_eq!(ignored, vec![Key::AllowFileAccess, Key::Webgpu]);
        assert_eq!(plan.next.get(Key::AllowFileAccess), None);
        assert_eq!(plan.next.get(Key::Webgpu), None);
    }
}

#[test]
fn headed_and_no_xvfb_are_normalized_for_an_attached_browser_not_a_provider() {
    for target in [
        (Key::Cdp, json!("ws://127.0.0.1:9999/devtools/browser/x")),
        (Key::Provider, json!("browserbase")),
    ] {
        let mut running = Running::defaults();
        running.set(target.0, target.1.clone());
        running.assign(Key::Headed, json!(true));
        running.assign(Key::NoXvfb, json!(true));
        running.assign(Key::HideScrollbars, json!(false));
        let plan = running.plan(&patch_of(&[is(Key::DefaultTimeout, json!(5000))]));
        let ignored: Vec<Key> = plan.ignored.iter().map(|change| change.key).collect();
        if target.0 == Key::Provider {
            assert!(ignored.is_empty(), "{:?}", ignored);
            assert_eq!(plan.next.get(Key::Headed), Some(&json!(true)));
            assert_eq!(plan.next.get(Key::NoXvfb), Some(&json!(true)));
            assert_eq!(plan.next.get(Key::HideScrollbars), Some(&json!(false)));
            assert!(plan.next.plugin_provider_headed());
        } else {
            assert_eq!(ignored, vec![Key::Headed, Key::NoXvfb, Key::HideScrollbars]);
            assert_eq!(plan.next.get(Key::Headed), None);
            assert_eq!(plan.next.get(Key::NoXvfb), None);
            assert_eq!(plan.next.get(Key::HideScrollbars), None);
            assert!(!plan.next.plugin_provider_headed());
        }
    }
}

#[test]
fn smooth_scrolling_applies_in_place_on_an_attached_browser() {
    let mut running = Running::defaults();
    running.set(Key::Cdp, json!("ws://127.0.0.1:9333/devtools/browser/x"));
    let patch = patch_of(&[is(Key::SmoothScrolling, json!(true))]);
    let plan = running.plan(&patch);
    assert!(plan.ignored.is_empty(), "{:?}", plan.ignored);
    assert_eq!(changed_keys(&plan), vec![Key::SmoothScrolling]);
    assert!(!plan.relaunch);
    assert!(plan.changes[0].in_place);
    assert_eq!(plan.changes[0].effect, super::spec::Effect::Live);
    assert!(plan.next.smooth_scrolling());
}

#[test]
fn an_envelope_target_wins_and_is_never_ambient() {
    let mut flags = ambient_flags(Some("9222"), None, None);
    flags.relaunch = true;
    let wire = Patch::from_flags(&flags);
    assert!(wire.is_ambient(Key::Cdp));
    let merged = wire.with_envelope(&patch_of(&[
        is(Key::Cdp, json!("9333")),
        is(Key::DownloadPath, json!("/d")),
    ]));
    assert!(!merged.is_ambient(Key::Cdp));
    assert_eq!(merged.value(Key::Cdp), Some(&json!("9333")));
    assert!(merged.forces_relaunch());
    let plan = Running::defaults().plan(&merged);
    assert_eq!(changed_keys(&plan), vec![Key::Cdp, Key::DownloadPath]);
    assert_eq!(plan.next.connection(), Connection::Cdp("9333".to_string()));
}

#[test]
fn an_envelope_target_displaces_the_other_connection_keys() {
    let wire = patch_of(&[
        is(Key::Provider, json!("browserbox")),
        is(Key::AutoConnect, json!(true)),
        is(Key::CdpHeaders, json!(r#"{"Authorization":"Bearer x"}"#)),
    ]);
    let merged = wire.with_envelope(&patch_of(&[is(Key::Cdp, json!("9333"))]));
    assert_eq!(merged.value(Key::Provider), None);
    assert_eq!(merged.value(Key::AutoConnect), None);
    assert!(merged.get(Key::CdpHeaders).is_some());
    let plan = Running::defaults().plan(&merged);
    assert_eq!(plan.next.connection(), Connection::Cdp("9333".to_string()));

    let wire = patch_of(&[
        is(Key::Cdp, json!("9333")),
        is(Key::CdpHeaders, json!(r#"{"Authorization":"Bearer x"}"#)),
    ]);
    let merged = wire.with_envelope(&patch_of(&[is(Key::Provider, json!("browserbox"))]));
    assert_eq!(merged.value(Key::Cdp), None);
    assert_eq!(merged.get(Key::CdpHeaders), None);
    let plan = Running::defaults().plan(&merged);
    assert_eq!(
        plan.next.connection(),
        Connection::Provider("browserbox".to_string())
    );
}

#[test]
fn stealth_attach_reattaches_an_attached_browser() {
    let mut flags = blank_flags();
    flags.stealth_attach = true;
    flags.cli_stealth_attach = true;
    assert_eq!(
        set(&Patch::from_flags(&flags), Key::StealthAttach),
        json!(true)
    );
    // An explicit false reaches a session that attached with it on.
    let mut off = blank_flags();
    off.cli_stealth_attach = true;
    assert_eq!(
        set(&Patch::from_flags(&off), Key::StealthAttach),
        json!(false)
    );
    assert!(seeded(&[("AGENT_BROWSER_STEALTH_ATTACH", "1")]).stealth_attach());
    assert!(!seeded(&[]).stealth_attach());

    let mut running = Running::defaults();
    running.set(Key::Cdp, json!("ws://127.0.0.1:9333/devtools/browser/x"));
    let plan = running.plan(&patch_of(&[is(Key::StealthAttach, json!(true))]));
    assert!(plan.ignored.is_empty(), "{:?}", plan.ignored);
    assert_eq!(changed_keys(&plan), vec![Key::StealthAttach]);
    assert!(plan.relaunch);
    assert!(plan.next.stealth_attach());
}
