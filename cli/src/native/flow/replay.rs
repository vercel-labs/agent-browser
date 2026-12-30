//! The replay tier: the recorded commands run once, requests read from what they sent.

use super::*;
use crate::native::command_spec::{self, Protocol};

/// Tier 3: the recorded commands with the run's params swapped in. A param
/// whose recorded value no command contains cannot be replayed: the browser
/// would answer with the recorded value instead.
pub fn replay_commands(flow: &Flow, cmd_params: &[(String, String)]) -> Result<Vec<Value>, String> {
    let given = |name: &str| cmd_params.iter().find(|(k, _)| k == name).map(|(_, v)| v);
    // Every param with a recorded example is a swap candidate, in the flow's
    // order: a value that stands twice in a path keeps its own segment even
    // when this run leaves the param alone.
    let swaps: Vec<(String, String)> = flow
        .params
        .iter()
        .filter_map(|p| {
            let example = p.example.as_deref().filter(|e| !e.is_empty())?;
            Some((p.name.clone(), example.to_string()))
        })
        .collect();
    // Every placeholder takes the run's value, or the recorded example when
    // the run gives none.
    let values: HashMap<String, String> = flow
        .params
        .iter()
        .filter_map(|p| {
            let value = given(&p.name).cloned().or_else(|| p.example.clone())?;
            Some((p.name.clone(), value))
        })
        .collect();
    let opens_page = flow.steps.iter().any(|s| s.command["action"] == "navigate");
    // A flow recorded on an already open page starts from that page, so its
    // start URL is part of what the replay sends.
    let start = (!opens_page).then(|| json!({ "action": "navigate", "url": flow.start_url }));
    let mut recorded = serde_json::to_string(
        &flow
            .steps
            .iter()
            .map(|s| s.command.clone())
            .collect::<Vec<_>>(),
    )
    .unwrap_or_default();
    if start.is_some() {
        recorded.push(' ');
        recorded.push_str(&flow.start_url);
    }
    for p in &flow.params {
        if given(&p.name).is_none()
            && p.example.is_none()
            && recorded.contains(&format!("{{{{{}}}}}", p.name))
        {
            return Err(format!(
                "missing --param {}: the recording did not keep the typed value",
                p.name
            ));
        }
    }
    // Only a param this run changes has to be found back in the commands: one
    // it leaves alone would send its recorded value anyway.
    if let Some((name, example)) = flow.params.iter().find_map(|p| {
        let example = p.example.as_deref().filter(|e| !e.is_empty())?;
        let changed = given(&p.name).is_some_and(|value| value.as_str() != example);
        (changed && !swap_in_commands(flow, &swaps, &p.name))
            .then(|| (p.name.clone(), example.to_string()))
    }) {
        let shown = hint_example(&name, Some(&example)).unwrap_or_default();
        return Err(format!(
            "param '{}' is not in the recorded commands, so a replay would return the recorded value {}",
            name, shown
        ));
    }
    if flow.steps.iter().any(|s| s.command["redacted"] == true) {
        return Err(
            "the recording typed a secret, which is not stored, so the commands cannot be replayed"
                .to_string(),
        );
    }
    // The replay opens the start URL itself; one whose credential was not
    // stored would land on a login or error page.
    if start.is_some() && is_redacted_url(&flow.start_url) {
        return Err(
            "the start URL carried a credential, which is not stored, so the commands cannot be replayed"
                .to_string(),
        );
    }
    Ok(replayed_steps(flow)
        .into_iter()
        .map(|step| match step {
            Some((_, step)) => step.command.clone(),
            // A flow recorded on an already open page starts with the URL it
            // was recorded on.
            None => json!({ "action": "navigate", "url": flow.start_url }),
        })
        .map(|cmd| render_command(&interaction_only(cmd), None, &swaps, &values))
        .collect())
}

/// Whether a swap finds its recorded value in a command a replay sends. Every
/// command is templatized with the whole swap list, so the placeholders looked
/// for are exactly the ones a replay would fill: a param that would stay
/// recorded is refused, and one that fills a field is never reported missing.
fn swap_in_commands(flow: &Flow, swaps: &[(String, String)], name: &str) -> bool {
    let placeholder = format!("{{{{{}}}}}", name);
    replayed_steps(flow).into_iter().any(|step| {
        let cmd = match step {
            Some((_, step)) => step.command.clone(),
            None => json!({ "action": "navigate", "url": flow.start_url }),
        };
        holds_placeholder(&interaction_only(cmd), None, &placeholder, swaps)
    })
}

/// Whether a command holds the placeholder once its fields are templatized:
/// the same fields, in the same slots, that `render_command` fills.
fn holds_placeholder(
    v: &Value,
    key: Option<&str>,
    placeholder: &str,
    swaps: &[(String, String)],
) -> bool {
    match v {
        Value::String(text) if fillable(key) => {
            template::templatize(text, swaps, slot_of(key)).contains(placeholder)
        }
        Value::Array(items) => items
            .iter()
            .any(|i| holds_placeholder(i, key, placeholder, swaps)),
        Value::Object(map) => map
            .iter()
            .any(|(k, i)| holds_placeholder(i, Some(k), placeholder, swaps)),
        _ => false,
    }
}

/// The recorded step behind each command a replay sends, in order, with its
/// 1-based place in the flow, which is the number a write's `step` names. The
/// navigation a replay adds for a flow recorded on an already open page has
/// no step.
fn replayed_steps(flow: &Flow) -> Vec<Option<(usize, &Step)>> {
    let opens_page = flow.steps.iter().any(|s| s.command["action"] == "navigate");
    let mut steps: Vec<Option<(usize, &Step)>> = if opens_page { Vec::new() } else { vec![None] };
    steps.extend(
        flow.steps
            .iter()
            .enumerate()
            .filter(|(_, s)| s.ok)
            .map(|(at, s)| Some((at + 1, s))),
    );
    steps
}

/// The fields of a command a replay sends. Session settings, plugins, restore
/// options and connection targets recorded with a command or written into a
/// flow file are dropped, so a replay runs under the session it was started in.
const INTERACTION_KEYS: &[&str] = &[
    "action",
    "selector",
    "url",
    "waitUntil",
    "headers",
    "value",
    "values",
    "text",
    "key",
    "clear",
    "delay",
    "timeout",
    "amount",
    "direction",
    "x",
    "y",
    "loadState",
    "state",
    "compact",
    "delta",
    "full",
    "interactive",
    "maxDepth",
    "urls",
    "exact",
    "name",
    "role",
    "locator",
    "index",
    "by",
    "smooth",
    "attribute",
    "names",
    "event",
    "eventInit",
    "subaction",
    "label",
    "placeholder",
    "testId",
    "eventType",
    "tabId",
    "button",
    "clickCount",
    "modifiers",
    "newTab",
    "inputMode",
    "seed",
];

/// A recorded command with only its interaction fields. Script fields stay so
/// the replay check still refuses the command instead of running it without them.
fn interaction_only(mut cmd: Value) -> Value {
    if let Some(obj) = cmd.as_object_mut() {
        obj.retain(|k, _| {
            INTERACTION_KEYS.contains(&k.as_str()) || SCRIPT_KEYS.contains(&k.as_str())
        });
    }
    cmd
}

/// Fields a replay never reads a param into. The verb of a command stays the
/// command's own, so a param whose value reads `click` cannot turn a fill into
/// one.
const FIXED_KEYS: &[&str] = &["action"];

/// Whether a command field takes a param at all.
fn fillable(key: Option<&str>) -> bool {
    !key.is_some_and(|k| FIXED_KEYS.contains(&k))
}

/// The slot a command field is written in.
fn slot_of(key: Option<&str>) -> Slot {
    if key.is_some_and(|k| URL_KEYS.contains(&k)) {
        Slot::Url
    } else {
        Slot::Raw
    }
}

/// One command with the run's values in place: every string is read once,
/// the recorded values become placeholders, and each placeholder is filled
/// with the value encoded for where it lands, a URL or plain text.
fn render_command(
    v: &Value,
    key: Option<&str>,
    swaps: &[(String, String)],
    values: &HashMap<String, String>,
) -> Value {
    match v {
        Value::String(text) if fillable(key) => {
            let slot = slot_of(key);
            let templated = template::templatize(text, swaps, slot);
            Value::String(template::bind_known(
                &template::parse(&templated),
                slot,
                values,
            ))
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|i| render_command(i, key, swaps, values))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, i)| (k.clone(), render_command(i, Some(k), swaps, values)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Commands a replay may send. Anything that runs page script, or that the
/// recorder does not know to be a plain interaction, is left out.
pub(super) const REPLAY_ACTIONS: &[&str] = &[
    "navigate",
    "click",
    "dblclick",
    "fill",
    "type",
    "press",
    "select",
    "check",
    "uncheck",
    "hover",
    "focus",
    "scroll",
    "scrollintoview",
    "wait",
    "snapshot",
    "getbyrole",
    "getbytext",
    "getbylabel",
    "getbyplaceholder",
    "getbyalttext",
    "getbytitle",
    "getbytestid",
    "nth",
    "keyboard",
    "inserttext",
    "back",
    "forward",
    "reload",
    "tab_new",
    "tab_switch",
    "gettext",
    "getattribute",
    "isvisible",
    "isenabled",
    "ischecked",
    "boundingbox",
    "innertext",
    "innerhtml",
    "inputvalue",
    "setvalue",
    "count",
    "styles",
    "clear",
    "selectall",
    "highlight",
    "tap",
    "dispatch",
    "multiselect",
    "url",
    "title",
    "waitforurl",
    "waitforloadstate",
];

const SCRIPT_KEYS: &[&str] = &["script", "expression", "function", "fn", "js", "code"];

const URL_KEYS: &[&str] = &[
    "url", "href", "src", "action", "uri", "location", "origin", "target",
];

/// A URL pattern with `*` (a `wait --url` glob): its host part is checked
/// with each `*` standing for a letter, so a pattern can only reach the
/// site's own hosts; a pattern whose host cannot be read is refused. A
/// pattern with no host is a path and stays on the page's site.
/// Forms with no readable host, such as `https:/evil.test`, are left to the
/// browser, which refuses them as invalid URLs.
fn check_glob(policy: &HostPolicy, text: &str) -> Result<(), String> {
    let refused = || format!("'{}' is not a URL on the flow's site", text.trim());
    let text: String = text
        .trim_start_matches(|c: char| c.is_control() || c == ' ')
        .replace('\\', "/");
    let rest = match text.split_once("://") {
        Some((scheme, rest))
            if matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") =>
        {
            rest
        }
        Some(_) => return Err(refused()),
        None if text.starts_with("//") => text.trim_start_matches('/'),
        None => return Ok(()),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or("");
    let host = match hostport.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => host,
        _ => hostport,
    };
    if host.is_empty() || !policy.allows_host(&host.replace('*', "a")) {
        return Err(refused());
    }
    Ok(())
}

/// Check one value the way a browser reads it: the URL parser drops tabs,
/// newlines and leading control characters, so a string that parses as an
/// http(s) URL is host-checked whatever it looks like before parsing. A value
/// under a URL key is resolved against the flow's start URL first, so
/// `//host/x`, `///host/x` and `\\host/x` are checked as the browser opens
/// them; one that does not resolve is refused.
fn check_value(
    policy: &HostPolicy,
    base: Option<&url::Url>,
    v: &Value,
    key: Option<&str>,
    scripts: &mut bool,
) -> Result<(), String> {
    match v {
        Value::String(text) => {
            let forced = key.is_some_and(|k| URL_KEYS.contains(&k));
            let parsed = match (url::Url::parse(text), forced) {
                (Ok(parsed), _) => Some(parsed),
                (Err(_), true) if text.contains('*') => {
                    check_glob(policy, text)?;
                    None
                }
                (Err(_), true) => Some(
                    base.and_then(|b| b.join(text).ok())
                        .ok_or_else(|| format!("'{}' is not a valid URL", text.trim()))?,
                ),
                (Err(_), false) => None,
            };
            if let Some(parsed) = parsed {
                match parsed.scheme() {
                    "http" | "https" => policy.check(parsed.as_str())?,
                    "about" if parsed.as_str() == "about:blank" => {}
                    scheme
                        if forced
                            || matches!(
                                scheme,
                                "ws" | "wss" | "ftp" | "file" | "javascript" | "data" | "blob"
                            ) =>
                    {
                        return Err(format!("'{}' is not an http(s) URL", text.trim()));
                    }
                    _ => {}
                }
            }
            Ok(())
        }
        Value::Array(items) => items
            .iter()
            .try_for_each(|i| check_value(policy, base, i, key, scripts)),
        Value::Object(map) => {
            for (k, item) in map {
                if SCRIPT_KEYS.contains(&k.as_str()) && item.is_string() {
                    *scripts = true;
                }
                check_value(policy, base, item, Some(k), scripts)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// CSS and Playwright selectors that pick an element by where it sits on the
/// page rather than by what it is, so a fresh page can put another control
/// there.
const POSITIONAL_SELECTORS: &[&str] = &[
    ":nth-child(",
    ":nth-of-type(",
    ":nth-last-child(",
    ":nth-last-of-type(",
    ":first-child",
    ":last-child",
    ":first-of-type",
    ":last-of-type",
    ">> nth=",
];

/// Decodes CSS backslash escapes and strips CSS comments (`/* ... */`) so an
/// escaped positional pseudo-class such as `button:\6e th-child(2)` cannot slip
/// past the literal check below, while valid escaped IDs such as `#radix-\:r1\:`
/// remain allowed.
fn normalize_css_for_positional_check(selector: &str) -> String {
    let mut out = String::with_capacity(selector.len());
    let mut chars = selector.chars().peekable();
    let mut in_quote: Option<char> = None;
    while let Some(c) = chars.next() {
        if in_quote.is_none() && c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(inner) = chars.next() {
                if inner == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
            continue;
        }
        if c == '\\' {
            let mut hex = String::new();
            while hex.len() < 6 && chars.peek().is_some_and(|ch| ch.is_ascii_hexdigit()) {
                hex.push(chars.next().unwrap());
            }
            if !hex.is_empty() {
                // CSS Syntax §4.3.7 consumes one optional whitespace after a hex escape.
                if chars
                    .peek()
                    .is_some_and(|ch| matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0c'))
                {
                    let ws = chars.next().unwrap();
                    if ws == '\r' && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                }
                if let Ok(code) = u32::from_str_radix(&hex, 16) {
                    if let Some(decoded) = char::from_u32(code).filter(|&ch| ch != '\0') {
                        out.push(decoded.to_ascii_lowercase());
                    }
                }
            } else if let Some(escaped) = chars.next() {
                out.push(escaped.to_ascii_lowercase());
            }
            continue;
        }
        if let Some(q) = in_quote {
            if c == q {
                in_quote = None;
            }
        } else if matches!(c, '"' | '\'') {
            in_quote = Some(c);
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// Whether the selector is XPath. `element.rs:1739` reads an exact lowercase
/// `xpath=` prefix as XPath and sends everything else to `querySelector`, so
/// the spellings below reach no valid CSS either: they can only fail when the
/// browser runs them, and refusing them here says why.
fn is_xpath(selector: &str) -> bool {
    selector.starts_with("xpath=")
        || selector.to_ascii_lowercase().starts_with("xpath=")
        || selector.starts_with("//")
        || selector.starts_with("(//")
        || selector.starts_with(".//")
}

/// Why a replayed command aims at a place on the page rather than at a named
/// element: a snapshot ref that only meant something in the recording, an
/// ordinal among the elements a locator matches, or a selector that counts
/// siblings. Any of them can send a write from a different control on a fresh
/// page. This reads the recorded command before it is dispatched; refusing a
/// locator that resolves to several elements at run time belongs to the
/// element resolution, not here.
fn ambiguous_target(cmd: &Value) -> Option<String> {
    let locator = cmd.get("locator").filter(|v| !v.is_null());
    // `stable_command` keeps the recorded selector beside the locator it adds,
    // so a selector only stands alone when no locator replaced it.
    if locator.is_none() {
        if let Some(selector) = cmd.get("selector").and_then(Value::as_str) {
            if let Some(reference) = crate::native::element::parse_ref(selector) {
                return Some(format!("it targets the snapshot ref @{reference}"));
            }
            if is_xpath(selector) {
                return Some("it uses an XPath selector".to_string());
            }
            let normalized = normalize_css_for_positional_check(selector);
            if POSITIONAL_SELECTORS.iter().any(|p| normalized.contains(p)) {
                return Some(format!("it picks the element by its position ({selector})"));
            }
        }
    }
    let index = locator
        .and_then(|l| l.get("index"))
        .filter(|v| !v.is_null())
        .or_else(|| cmd.get("index"))
        .filter(|v| !v.is_null());
    if let Some(index) = index {
        return Some(format!("it picks a match by index ({index})"));
    }
    // A locator that names no control cannot tell one match from another: a
    // blank name matches every unnamed control of the role, and element
    // resolution then acts on the first of them. The recorder keeps the empty
    // name of an unnamed control, so a replayed write could land on another one.
    let getbyrole = cmd.get("action").and_then(Value::as_str) == Some("getbyrole");
    let top_level_name = if getbyrole { cmd.get("name") } else { None };
    let names_nothing = locator
        .and_then(|l| l.get("name"))
        .or(top_level_name)
        .and_then(Value::as_str)
        .is_none_or(|name| name.trim().is_empty());
    if (locator.is_some() || getbyrole) && names_nothing {
        return Some(
            "its locator has an empty name, which matches every unnamed control".to_string(),
        );
    }
    None
}

/// Refuse a replay whose commands cannot tell which control they act on, when
/// the flow sends writes. Every replayed step is held to the rule: a step
/// before a write decides which record the write hits, and a replay-only write
/// the recording sends twice is listed once, at the earliest step that sent
/// it, so the later step would go unchecked. A write that names no step, or a
/// step the flow does not have, is not trusted either, which the same rule
/// covers. A flow with no writes keeps the behavior it had.
fn check_write_targets(flow: &Flow, commands: &[Value]) -> Result<(), String> {
    if flow.writes.is_empty() {
        return Ok(());
    }
    let steps = replayed_steps(flow);
    for (at, cmd) in commands.iter().enumerate() {
        let Some((number, _)) = steps.get(at).copied().flatten() else {
            continue;
        };
        if let Some(why) = ambiguous_target(cmd) {
            return Err(format!(
                "ambiguous element on step {}, on a flow that sends writes: {}; re-record with a uniquely named control or CSS id/testid",
                number, why
            ));
        }
    }
    Ok(())
}

/// Check that every command a replay would send is a plain interaction, is
/// supported by the active protocol, and keeps every URL on the flow's site.
pub fn check_replay_commands(
    flow: &Flow,
    commands: &[Value],
    protocol: Option<Protocol>,
) -> Result<(), String> {
    check_write_targets(flow, commands)?;
    let policy = HostPolicy::of(flow);
    let base = url::Url::parse(&flow.start_url).ok();
    for cmd in commands {
        let action = cmd["action"].as_str().unwrap_or("");
        if !REPLAY_ACTIONS.contains(&action) {
            return Err(format!(
                "the recorded command '{}' is not allowed in a replay",
                action
            ));
        }
        if let Some(protocol) = protocol {
            if let Some(error) = command_spec::unsupported_error(action, protocol) {
                return Err(error);
            }
        }
        if cmd.get("locator").is_some_and(|v| !v.is_null()) {
            if !super::recorder::LOCATOR_ACTIONS.contains(&action) {
                return Err(format!("`{action}` does not accept a semantic locator"));
            }
            if protocol.is_some_and(|protocol| protocol != Protocol::Cdp) {
                return Err(
                    "recorded element locators require a Chrome DevTools Protocol session"
                        .to_string(),
                );
            }
        }
        let mut scripts = false;
        check_value(&policy, base.as_ref(), cmd, None, &mut scripts)?;
        if scripts {
            return Err(format!(
                "the recorded command '{}' carries a script, which a replay does not run",
                action
            ));
        }
    }
    Ok(())
}

/// The host and path of a URL, which a replayed request shares with the
/// recording whatever the query or body holds.
fn place(u: &str) -> Option<(String, String)> {
    url::Url::parse(u)
        .ok()
        .map(|u| (u.host_str().unwrap_or("").to_string(), u.path().to_string()))
}

/// Whether two places are the same. A path segment that still has a
/// reference to fill matches any segment.
fn same_place(want: &Option<(String, String)>, got: Option<(String, String)>) -> bool {
    match (want, got) {
        (Some((wh, wp)), Some((gh, gp))) => {
            let (ws, gs): (Vec<&str>, Vec<&str>) =
                (wp.split('/').collect(), gp.split('/').collect());
            *wh == gh
                && ws.len() == gs.len()
                && ws
                    .iter()
                    .zip(&gs)
                    .all(|(w, g)| w == g || (w.contains("%7B%7B") && !g.is_empty()))
        }
        (w, g) => *w == g,
    }
}

/// Whether the capture holds the request a recorded command sent again: the
/// same method, host and path. Its query and body may hold the run's values,
/// so neither is compared.
fn sent_again(entries: &[HarEntry], recorded: &Request) -> bool {
    let want = place(&recorded.url);
    entries.iter().any(|e| {
        e.method.eq_ignore_ascii_case(&recorded.method) && same_place(&want, place(&e.url))
    })
}

/// The entry captured during a replay that stands for a recorded request:
/// same method, host and path, the same recorded query, and for requests with
/// a body the same body or GraphQL operation (one endpoint serves every
/// query). Query parameters the replay added and the recording never had,
/// such as cache-busters, are ignored. An exact URL wins; otherwise exactly
/// one entry must match, so an ambiguous or missing match is an error. A
/// reference still unfilled in the path or query matches any value.
pub fn replay_lookup<'a>(
    entries: &'a [HarEntry],
    req: &PreparedRequest,
) -> Result<&'a HarEntry, String> {
    let operation = |b: Option<&str>| {
        b.and_then(|b| serde_json::from_str::<Value>(b).ok())
            .and_then(|v| v["operationName"].as_str().map(String::from))
    };
    let want = place(&req.url);
    let want_op = operation(req.body.as_deref());
    let same_body = |e: &HarEntry| match &req.body {
        None => true,
        // A body that still has references to fill cannot be compared yet.
        Some(b) if b.contains("{{@") => true,
        Some(b) => {
            let same_json = || {
                let (a, c) = (
                    serde_json::from_str::<Value>(b).ok()?,
                    serde_json::from_str::<Value>(e.post_data.as_deref()?).ok()?,
                );
                Some(a == c)
            };
            e.post_data.as_deref() == Some(b.as_str())
                || same_json() == Some(true)
                || (want_op.is_some() && operation(e.post_data.as_deref()) == want_op)
        }
    };
    let candidates: Vec<&HarEntry> = entries
        .iter()
        .rev()
        .filter(|e| e.method == req.method && same_place(&want, place(&e.url)) && same_body(e))
        .collect();
    if let Some(exact) = candidates.iter().find(|e| e.url == req.url) {
        return Ok(exact);
    }
    let wanted_query: Vec<(String, String)> = url::Url::parse(&req.url)
        .map(|u| {
            u.query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect()
        })
        .unwrap_or_default();
    let has_query = |e: &HarEntry| {
        let pairs: Vec<(String, String)> = url::Url::parse(&e.url)
            .map(|u| {
                u.query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect()
            })
            .unwrap_or_default();
        wanted_query.iter().all(|(k, v)| {
            pairs
                .iter()
                .any(|(pk, pv)| pk == k && (v.contains("{{") || pv == v))
        })
    };
    let matching: Vec<&HarEntry> = candidates.into_iter().filter(|e| has_query(e)).collect();
    match matching.as_slice() {
        [] => Err(format!(
            "no replayed request matches {} {} with its recorded query",
            req.method, req.url
        )),
        [one] => Ok(one),
        _ => Err(format!(
            "{} {} matches several replayed requests, so none is used",
            req.method, req.url
        )),
    }
}

pub fn replay_result(
    req: &PreparedRequest,
    started: Instant,
    entry: Option<&HarEntry>,
) -> TierResult {
    // A write the replay may have sent is never drift: without a readable
    // answer its outcome is unknown, and the agent must not repeat it.
    let outcome = match entry {
        None if req.write => Err(Failure::unknown_outcome(
            "the replay may have sent the write, but it was not captured".to_string(),
        )),
        None => Err(Failure::new(
            true,
            None,
            "replaying the recorded commands did not send this request".to_string(),
        )),
        Some(e) => match (e.status, e.response_body.as_deref()) {
            (Some(status), Some(body)) if !e.response_body_base64 => {
                Ok((status as u16, body.to_string()))
            }
            _ if req.write => Err(Failure::unknown_outcome(
                "the replayed write has no readable answer".to_string(),
            )),
            (Some(status), _) => Err(Failure::new(
                true,
                Some(status as u16),
                "the replayed request has no readable body".to_string(),
            )),
            _ => Err(Failure::new(
                true,
                None,
                "the replayed request got no response".to_string(),
            )),
        },
    };
    let retry_after = entry.and_then(|e| {
        e.response_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
            .map(|(_, v)| v.clone())
    });
    with_retry_after(
        tier_result(req, Tier::Replay, started, outcome),
        retry_after,
    )
}

/// What the single replay of a run captured.
pub struct ReplayRun {
    entries: Vec<HarEntry>,
    pub(super) failure: Option<String>,
    timed_out: bool,
}

impl ReplayRun {
    /// The replay stopped because the run's time was up, not because of the site.
    pub(super) fn out_of_time(&self) -> bool {
        self.timed_out
    }
}

/// Why a replay or request stopped for lack of time, which says nothing
/// about the site.
const TIME_UP: &str = "the run's time is up";

/// How long one replayed command, and the final wait for bodies, may wait
/// for the page: the request timeout. The run's own deadline caps the sum.
const REPLAY_WAIT: Duration = Duration::from_secs(20);

/// How long a replay waits, after a command, for the requests that command
/// was recorded sending to show up. Chrome reports a request a moment after
/// the click returns, and the next command may use what it returned (a token
/// or a cookie the page keeps). A page that no longer sends one ends its wait
/// here instead of holding every later command.
const REPLAY_REQUEST_APPEAR: Duration = Duration::from_secs(2);

/// The replay tier over a browser. The recording runs at most once per run;
/// every request that falls back to it reads from that capture. Its answer is
/// judged against the session it ran in, writes and reads alike: a denial in a
/// browser this run launched is not the user's expired login.
pub async fn send(
    flow: &Flow,
    params: &[(String, String)],
    browser: &mut dyn Browser,
    run: &mut Option<ReplayRun>,
    req: &PreparedRequest,
    ctx: &SendCtx<'_>,
    run_deadline: Instant,
) -> TierResult {
    let result = replay_tier(flow, params, &mut *browser, run, req, ctx, run_deadline).await;
    require_session(
        result,
        SessionKind::Cdp,
        browser.launch_identity(),
        browser.launched_by_run(),
    )
}

async fn replay_tier(
    flow: &Flow,
    params: &[(String, String)],
    browser: &mut dyn Browser,
    run: &mut Option<ReplayRun>,
    req: &PreparedRequest,
    ctx: &SendCtx<'_>,
    run_deadline: Instant,
) -> TierResult {
    let started = Instant::now();
    let fail = |f: Failure| TierResult::fail(req, Tier::Replay, started, f);
    // A write that was already sent is only read back, never sent again.
    if req.write && ctx.ledger.already_sent(&req.id) {
        return match run.as_ref().map(|r| replay_lookup(&r.entries, req)) {
            Some(Ok(entry)) => replay_result(req, started, Some(entry)),
            Some(Err(reason)) => fail(Failure::unknown_outcome(format!(
                "the write was already sent in this run and its answer cannot be read back: {}",
                reason
            ))),
            None => fail(Failure::unknown_outcome(
                "the write was already sent in this run".to_string(),
            )),
        };
    }
    if run.is_none() {
        // A replay repeats every recorded command, so it also sends the
        // writes no kept request covers; every one of them must be approved.
        let replay_only = flow.replay_only_writes();
        if let Err(reason) = browser.writes_approved(&replay_only) {
            let listed = listed_writes(&replay_only);
            return fail(Failure::unavailable(format!(
                "replaying the recorded commands would also send {}: {}",
                listed, reason
            )));
        }
        // A write another tier already sent would go out a second time.
        if let Some(id) = ctx.ledger.first_repeated_by_replay(flow) {
            return fail(Failure::unavailable(format!(
                "replaying the recorded commands would send write {} again; it was already sent in this run",
                id
            )));
        }
        match capture(flow, params, browser, ctx.wanted, REPLAY_WAIT, run_deadline).await {
            Ok(captured) => *run = Some(captured),
            Err(Ok(reason)) => return fail(Failure::unavailable(reason)),
            // The browser or the capture could not start: a local failure,
            // not a change on the site.
            Err(Err(reason)) => return fail(Failure::unavailable(reason)),
        }
    }
    let Some(captured) = run.as_ref() else {
        return fail(Failure::unavailable("the replay did not run".to_string()));
    };
    // The replay ran the commands that send a write, even when a later
    // command failed: the capture answers it, and no capture does not say
    // the write was not sent.
    if req.write {
        return match replay_lookup(&captured.entries, req) {
            Ok(entry) => replay_result(req, started, Some(entry)),
            Err(reason) => fail(Failure::unknown_outcome(format!(
                "the replay may have sent the write, but no answer for it was captured: {}{}",
                reason,
                captured
                    .failure
                    .as_deref()
                    .map(|f| format!(" ({})", f))
                    .unwrap_or_default()
            ))),
        };
    }
    if let Some(reason) = captured.failure.clone() {
        // Running out of time says nothing about the site.
        return fail(if captured.timed_out {
            Failure::unavailable(reason)
        } else {
            Failure::drift(reason)
        });
    }
    match replay_lookup(&captured.entries, req) {
        Ok(entry) => replay_result(req, started, Some(entry)),
        Err(reason) => fail(Failure::drift(reason)),
    }
}

/// A request a later command may depend on: first-party, not telemetry, an
/// XHR/Fetch or a document, and not a stream (a long poll never finishes).
fn may_settle(e: &HarEntry, policy: &HostPolicy) -> bool {
    if !policy.allows_url(&e.url) || is_telemetry(&e.url) {
        return false;
    }
    let mime = e.mime_type.to_ascii_lowercase();
    match e.resource_type.as_str() {
        "XHR" | "Fetch" => mime.is_empty() || mime.contains("json"),
        "Document" => mime.is_empty() || mime.contains("html"),
        _ => false,
    }
}

/// Whether a replayed command can trigger a navigation or form submit whose
/// network request may only reach CDP after the command itself returns.
fn may_submit_or_navigate(cmd: &Value) -> bool {
    let action = cmd["action"].as_str().unwrap_or("");
    let effective = match action {
        "getbyrole" | "getbytext" | "getbylabel" | "getbyplaceholder" | "getbyalttext"
        | "getbytitle" | "getbytestid" | "nth" => cmd["subaction"].as_str().unwrap_or("click"),
        _ => action,
    };
    if effective == "type" {
        return cmd["text"]
            .as_str()
            .is_some_and(|t| t.contains('\n') || t.contains('\r'));
    }
    matches!(
        effective,
        "click"
            | "dblclick"
            | "tap"
            | "press"
            | "keyboard"
            | "submit"
            | "dispatch"
            | "navigate"
            | "back"
            | "forward"
            | "reload"
            | "tab_new"
            | "tab_switch"
    )
}

/// Run the recorded commands once and capture the requests they send.
/// `Err(Ok(reason))` means the replay cannot run at all, `Err(Err(reason))`
/// that it could not start.
pub(super) async fn capture(
    flow: &Flow,
    params: &[(String, String)],
    browser: &mut dyn Browser,
    wanted: &[&PreparedRequest],
    wait: Duration,
    run_deadline: Instant,
) -> Result<ReplayRun, Result<String, String>> {
    // What the replay would send is settled before the browser is touched, so
    // a replay that can never run leaves the session as it was: no launch, no
    // attach, and no request capture.
    let steps = replayed_steps(flow);
    let commands = match replay_commands(flow, params) {
        Ok(c) => c,
        Err(reason) => return Err(Ok(reason)),
    };
    if let Err(reason) = check_replay_commands(flow, &commands, None) {
        return Err(Ok(reason));
    }
    browser.ensure_browser().await.map_err(Err)?;
    let mark = browser.begin_capture().await.map_err(Err)?;
    // The session's protocol is known only once the browser runs.
    if let Err(reason) = check_replay_commands(flow, &commands, browser.protocol()) {
        browser.end_capture().await;
        return Err(Ok(reason));
    }
    let policy = HostPolicy::of(flow);
    let mut failed = None;
    let mut timed_out = false;
    for (i, c) in commands.into_iter().enumerate() {
        let mut c = c;
        if Instant::now() >= run_deadline {
            failed = Some(format!(
                "replay stopped before command {}: {}",
                i + 1,
                TIME_UP
            ));
            timed_out = true;
            break;
        }
        // A command waits on its own clock, within the run's.
        let deadline = (Instant::now() + wait).min(run_deadline);
        // Only the requests this command starts are waited on.
        let first_own = browser.captured_since(mark).await.len();
        c["id"] = json!(format!("flow-replay-{}", i + 1));
        // A page opened by the replay may still be rendering the element.
        let resp = loop {
            let left = run_deadline.saturating_duration_since(Instant::now());
            // A command that waits gets no more than the time left.
            if c["action"].as_str().is_some_and(|a| a.starts_with("wait")) {
                let own = c["timeout"].as_u64().unwrap_or(u64::MAX);
                c["timeout"] = json!(own.min(left.as_millis() as u64));
            }
            let resp = match tokio::time::timeout(left, browser.run(&c)).await {
                Ok(resp) => resp,
                Err(_) => json!({ "success": false, "error": TIME_UP }),
            };
            let missing = resp.get("error").and_then(|e| e.as_str()).is_some_and(|e| {
                e.contains("No element found")
                    || e.contains("No element at index")
                    || e.contains("Element not found")
            });
            if !missing || Instant::now() >= deadline {
                break resp;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        // The next command may depend on what this one fetched (a token or a
        // cookie the page keeps), so wait for the requests the recording says
        // this command sent to show up, then for every first-party request it
        // started to finish.
        let step_entry = steps.get(i).and_then(|step| *step);
        let has_recorded_write =
            step_entry.is_some_and(|(step_num, _)| flow.writes.iter().any(|w| w.step == step_num));
        let recorded = step_entry
            .map(|(_, step)| step.requests.as_slice())
            .unwrap_or_default();
        let expected: Vec<&Request> = recorded
            .iter()
            .filter(|r| policy.allows_url(&r.url) && !is_telemetry(&r.url))
            .collect();
        let may_start_request = has_recorded_write || may_submit_or_navigate(&c);
        let appear_by = (Instant::now() + REPLAY_REQUEST_APPEAR).min(deadline);
        let mut quiet = 0u32;
        loop {
            let seen = browser.captured_since(mark).await;
            let own = &seen[first_own.min(seen.len())..];
            let appeared = expected.iter().all(|r| sent_again(own, r));
            let settled = own
                .iter()
                .filter(|e| may_settle(e, &policy))
                .all(|e| e.loading_finished_timestamp.is_some());
            // A request that has not shown up yet still might: hold the next
            // command for it, but not past the appear window.
            let waiting = !appeared && Instant::now() < appear_by;
            quiet = if !waiting && settled { quiet + 1 } else { 0 };
            // The second poll gives the page's handler time to run with the
            // answers before the next command touches it. A quiet command (such
            // as a fill) that started no request of its own, expects none, has
            // no recorded write on its step, and cannot submit or navigate has
            // no late request or answer to wait on, so it goes on at once.
            let idle = own.is_empty() && expected.is_empty() && !may_start_request;
            if quiet >= 2 || idle || Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // The replay stops as soon as the tab leaves the flow's site.
        // Reading the tab waits on the same page, so it has the run's clock too.
        let left = run_deadline.saturating_duration_since(Instant::now());
        let tab = match tokio::time::timeout(left, browser.tab_url()).await {
            Ok(tab) => tab,
            Err(_) => {
                failed = Some(format!(
                    "replay stopped after command {}: {}",
                    i + 1,
                    TIME_UP
                ));
                timed_out = true;
                break;
            }
        };
        if let Some(url) = tab.filter(|u| u.starts_with("http")) {
            if let Err(reason) = policy.check(&url) {
                failed = Some(format!(
                    "replay stopped after command {}: {}",
                    i + 1,
                    reason
                ));
                break;
            }
        }
        if resp.get("success") != Some(&json!(true)) {
            timed_out = Instant::now() >= run_deadline;
            failed = Some(if timed_out {
                format!("replay stopped at command {}: {}", i + 1, TIME_UP)
            } else {
                format!(
                    "replaying command {} failed: {}",
                    i + 1,
                    resp.get("error")
                        .and_then(|e| e.as_str())
                        .unwrap_or("unknown error")
                )
            });
            break;
        }
    }
    // Bodies arrive on later event drains; wait within the request timeout
    // until every request that may fall back has its answer.
    let deadline = (Instant::now() + wait).min(run_deadline);
    while failed.is_none() {
        let slice = browser.captured_since(mark).await;
        let ready = |w: &&PreparedRequest| {
            replay_lookup(&slice, w).is_ok_and(|e| {
                e.response_body.is_some() || e.status.is_some_and(|s| !(200..300).contains(&s))
            })
        };
        if wanted.iter().all(ready) {
            break;
        }
        if Instant::now() >= deadline {
            if Instant::now() >= run_deadline {
                failed = Some(format!(
                    "replay stopped before every answer arrived: {}",
                    TIME_UP
                ));
                timed_out = true;
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let entries = browser.captured_since(mark).await;
    browser.end_capture().await;
    Ok(ReplayRun {
        entries,
        failure: failed,
        timed_out,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;

    fn flow(writes: Value, steps: Value) -> Flow {
        serde_json::from_value(json!({
            "version": 1,
            "name": "t",
            "origin": "a.test",
            "startUrl": "https://a.test/",
            "writes": writes,
            "steps": steps,
        }))
        .expect("fixture is not a flow")
    }

    fn open() -> Value {
        json!({ "seq": 1, "command": { "action": "navigate", "url": "https://a.test/" } })
    }

    /// The write a click sends, at the step that sent it.
    fn delete_write(step: usize) -> Value {
        json!([{
            "id": "s2r1",
            "method": "POST",
            "url": "https://a.test/api/delete",
            "kind": "explicit",
            "step": step,
        }])
    }

    fn two_step(writes: Value, command: Value) -> Flow {
        let click = json!({ "seq": 2, "command": command });
        flow(writes, json!([open(), click]))
    }

    fn check(flow: &Flow) -> Result<(), String> {
        let commands = replay_commands(flow, &[]).expect("this fixture replays");
        check_replay_commands(flow, &commands, None)
    }

    #[test]
    fn a_write_step_that_picks_among_matches_by_index_is_refused() {
        let indexed = json!({
            "action": "click",
            "selector": "@e5",
            "locator": { "role": "button", "name": "Delete", "exact": true, "index": 1 },
        });
        assert_eq!(
            check(&two_step(delete_write(2), indexed)).unwrap_err(),
            "ambiguous element on step 2, on a flow that sends writes: it picks a match by index (1); re-record with a uniquely named control or CSS id/testid"
        );
        let ordinal = json!({
            "action": "getbyrole",
            "role": "button",
            "name": "Delete",
            "index": 1,
            "subaction": "click",
        });
        assert!(check(&two_step(delete_write(2), ordinal))
            .unwrap_err()
            .contains("it picks a match by index (1)"));
    }

    #[test]
    fn a_write_step_with_a_blank_name_locator_is_refused() {
        // An empty name matches every unnamed control of the role, so element
        // resolution clicks the first and a write can land on another control.
        let blank = json!({
            "action": "click",
            "selector": "@e5",
            "locator": { "role": "button", "name": "", "exact": true },
        });
        assert_eq!(
            check(&two_step(delete_write(2), blank)).unwrap_err(),
            "ambiguous element on step 2, on a flow that sends writes: its locator has an empty name, which matches every unnamed control; re-record with a uniquely named control or CSS id/testid"
        );
        // Whitespace-only and missing names match unnamed controls just the same.
        let whitespace = json!({
            "action": "click",
            "selector": "@e5",
            "locator": { "role": "button", "name": "   ", "exact": true },
        });
        assert!(check(&two_step(delete_write(2), whitespace))
            .unwrap_err()
            .contains("its locator has an empty name"));
        let no_name = json!({
            "action": "click",
            "selector": "@e5",
            "locator": { "role": "button", "exact": true },
        });
        assert!(check(&two_step(delete_write(2), no_name))
            .unwrap_err()
            .contains("its locator has an empty name"));
        // The top-level role query resolves through the same path.
        let role_only = json!({
            "action": "getbyrole",
            "role": "button",
            "subaction": "click",
        });
        assert!(check(&two_step(delete_write(2), role_only))
            .unwrap_err()
            .contains("its locator has an empty name"));
        // A read-only flow keeps it, as before.
        let read = json!({
            "seq": 2,
            "command": {
                "action": "gettext",
                "selector": "@e6",
                "locator": { "role": "button", "name": "", "exact": true },
            },
        });
        check(&flow(json!([]), json!([open(), read]))).expect("a read replays as before");
    }

    #[test]
    fn a_write_step_that_targets_a_raw_snapshot_ref_is_refused() {
        let raw = json!({ "action": "click", "selector": "@e5" });
        assert_eq!(
            check(&two_step(delete_write(2), raw)).unwrap_err(),
            "ambiguous element on step 2, on a flow that sends writes: it targets the snapshot ref @e5; re-record with a uniquely named control or CSS id/testid"
        );
    }

    #[test]
    fn a_write_step_is_named_by_its_place_in_the_flow_not_its_sequence() {
        // A flow saved from the middle of a recording keeps the recording's
        // sequence numbers, while a write's step counts from the flow's start.
        let navigate = json!({
            "seq": 10,
            "command": { "action": "navigate", "url": "https://a.test/" },
        });
        let click = json!({
            "seq": 11,
            "command": { "action": "click", "selector": "@e5" },
        });
        let flow = flow(delete_write(2), json!([navigate, click]));
        assert!(check(&flow)
            .unwrap_err()
            .starts_with("ambiguous element on step 2,"));
    }

    #[test]
    fn read_only_steps_keep_their_ambiguous_targets() {
        let clicks = json!({
            "seq": 2,
            "command": {
                "action": "click",
                "selector": "@e5",
                "locator": { "role": "button", "name": "Delete", "exact": true, "index": 1 },
            },
        });
        let raw = json!({ "seq": 3, "command": { "action": "gettext", "selector": "@e6" } });
        check(&flow(json!([]), json!([open(), clicks, raw]))).expect("a read replays as before");
    }

    #[test]
    fn a_write_step_with_a_unique_locator_or_a_stable_selector_still_replays() {
        let unique = json!({
            "action": "click",
            "selector": "@e5",
            "locator": { "role": "button", "name": "Delete Row 2", "exact": true },
        });
        check(&two_step(delete_write(2), unique)).expect("a unique locator replays");
        let id = json!({ "action": "click", "selector": "#delete-btn" });
        check(&two_step(delete_write(2), id)).expect("a stable selector replays");
    }

    #[test]
    fn a_stable_selector_list_still_replays() {
        for selector in [
            "#delete-btn",
            "[data-testid=\"delete-row-2\"]",
            "button.row-2",
            "form button.delete",
        ] {
            let id = json!({ "action": "click", "selector": selector });
            check(&two_step(delete_write(2), id)).unwrap_or_else(|e| panic!("{selector}: {e}"));
        }
    }

    #[test]
    fn a_positional_selector_on_a_write_flow_is_refused() {
        for selector in [
            "button:nth-child(2)",
            "li:nth-of-type(2) button",
            "button:nth-last-child(1)",
            "button:first-child",
            "button:last-of-type",
            "button >> nth=1",
            "BUTTON:NTH-CHILD(2)",
        ] {
            let positional = json!({ "action": "click", "selector": selector });
            assert!(
                check(&two_step(delete_write(2), positional))
                    .unwrap_err()
                    .contains("it picks the element by its position"),
                "{selector}"
            );
        }
    }

    #[test]
    fn xpath_selectors_on_a_write_flow_are_refused() {
        for selector in [
            "xpath=//button[2]",
            "//button[2]",
            "XPATH=//button[2]",
            "(//button)[2]",
            ".//button[position()=2]",
        ] {
            let xpath = json!({ "action": "click", "selector": selector });
            assert_eq!(
                check(&two_step(delete_write(2), xpath)).unwrap_err(),
                "ambiguous element on step 2, on a flow that sends writes: it uses an XPath selector; re-record with a uniquely named control or CSS id/testid",
                "{selector}"
            );
        }
        // A read-only flow keeps every selector it had.
        let xpath = json!({ "seq": 2, "command": { "action": "gettext", "selector": "xpath=//button[2]" } });
        check(&flow(json!([]), json!([open(), xpath]))).expect("a read replays as before");
    }

    #[test]
    fn a_nested_null_index_does_not_mask_the_top_level_one() {
        let masked = json!({
            "action": "click",
            "selector": "#delete",
            "locator": { "role": "button", "name": "Delete", "exact": true, "index": null },
            "index": 1,
        });
        assert!(check(&two_step(delete_write(2), masked))
            .unwrap_err()
            .contains("it picks a match by index (1)"));
        // A null index on its own is no ordinal at all.
        let absent = json!({
            "action": "click",
            "selector": "#delete",
            "locator": { "role": "button", "name": "Delete", "exact": true, "index": null },
        });
        check(&two_step(delete_write(2), absent)).expect("a null index replays");
    }

    #[test]
    fn a_step_before_a_write_cannot_pick_by_an_ordinal_either() {
        let row = json!({
            "seq": 2,
            "command": {
                "action": "click",
                "selector": "@e7",
                "locator": { "role": "row", "name": "Row 2", "exact": true, "index": 1 },
            },
        });
        let delete = json!({
            "seq": 3,
            "command": {
                "action": "click",
                "selector": "@e9",
                "locator": { "role": "button", "name": "Delete Selected", "exact": true },
            },
        });
        assert_eq!(
            check(&flow(delete_write(3), json!([open(), row, delete]))).unwrap_err(),
            "ambiguous element on step 2, on a flow that sends writes: it picks a match by index (1); re-record with a uniquely named control or CSS id/testid"
        );
    }

    #[test]
    fn a_write_that_names_no_step_refuses_an_ambiguous_flow() {
        for step in [0, 2, 9] {
            let flow = two_step(
                delete_write(step),
                json!({ "action": "click", "selector": "@e5" }),
            );
            assert_eq!(
                check(&flow).unwrap_err(),
                "ambiguous element on step 2, on a flow that sends writes: it targets the snapshot ref @e5; re-record with a uniquely named control or CSS id/testid",
                "write step {step}"
            );
        }
    }

    #[test]
    fn a_failed_step_before_a_write_still_names_the_right_step() {
        // No navigate step, so the replay adds one and the failed step is never
        // replayed: the write is the flow's second step, and the command list
        // puts it second too.
        let failed = json!({
            "seq": 1,
            "ok": false,
            "command": { "action": "click", "selector": "@e9" },
        });
        let delete = json!({
            "seq": 2,
            "command": {
                "action": "click",
                "selector": "@e5",
                "locator": { "role": "button", "name": "Delete", "exact": true, "index": 1 },
            },
        });
        let flow = flow(delete_write(2), json!([failed, delete]));
        let commands = replay_commands(&flow, &[]).expect("this fixture replays");
        assert_eq!(commands.len(), 2, "the added navigate and the write");
        assert_eq!(commands[0]["action"], "navigate");
        assert!(check_replay_commands(&flow, &commands, None)
            .unwrap_err()
            .starts_with("ambiguous element on step 2,"));
    }

    struct ScheduledEntry {
        /// 1-based command index that triggers this entry.
        after_command: usize,
        /// Number of post-command polls during which the entry has not yet
        /// reached the capture buffer (models CDP event arrival after `run`).
        delay_polls: usize,
        /// Number of polls after appearing during which the entry is still in
        /// flight (`loading_finished_timestamp == None`).
        in_flight_polls: usize,
        entry: HarEntry,
    }

    /// Records what a replay asks of the browser.
    #[derive(Default)]
    struct Spy {
        launches: Arc<AtomicUsize>,
        captures: Arc<AtomicUsize>,
        commands: Arc<Mutex<Vec<Value>>>,
        /// Every look at the capture, the per-command settle polls included.
        probes: Arc<AtomicUsize>,
        /// What the capture holds, keyed by which command produces each entry
        /// and how many polls later it appears and finishes.
        entries: Vec<ScheduledEntry>,
        ran: usize,
        polls_since_run: usize,
        /// Whether every entry scheduled up through the latest command had
        /// appeared and finished by the time `tab_url()` ran after that command.
        tab_url_settled: Vec<bool>,
    }

    impl Spy {
        /// A spy whose capture holds `entries`, one becoming visible right
        /// after each command runs.
        fn holding(entries: Vec<HarEntry>) -> Self {
            Spy {
                entries: entries
                    .into_iter()
                    .enumerate()
                    .map(|(i, entry)| ScheduledEntry {
                        after_command: i + 1,
                        delay_polls: 0,
                        in_flight_polls: 0,
                        entry,
                    })
                    .collect(),
                ..Spy::default()
            }
        }

        fn scheduled(entries: Vec<ScheduledEntry>) -> Self {
            Spy {
                entries,
                ..Spy::default()
            }
        }
    }

    #[async_trait::async_trait]
    impl Browser for Spy {
        async fn cookie_header(&mut self, _: &str) -> Option<String> {
            None
        }

        async fn routed_response(&mut self, _: &str) -> Option<RoutedResponse> {
            None
        }

        async fn tab_url(&mut self) -> Option<String> {
            let all_settled = self
                .entries
                .iter()
                .filter(|e| e.after_command <= self.ran)
                .all(|e| {
                    e.after_command < self.ran
                        || self.polls_since_run > e.delay_polls + e.in_flight_polls
                });
            self.tab_url_settled.push(all_settled);
            None
        }

        async fn eval(&mut self, _: &str) -> Result<Value, String> {
            Err("no page".to_string())
        }

        async fn ensure_browser(&mut self) -> Result<(), String> {
            self.launches.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn begin_capture(&mut self) -> Result<usize, String> {
            self.captures.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }

        async fn run(&mut self, cmd: &Value) -> Value {
            self.commands.lock().unwrap().push(cmd.clone());
            self.ran += 1;
            self.polls_since_run = 0;
            json!({ "success": true })
        }

        async fn captured_since(&mut self, mark: usize) -> Vec<HarEntry> {
            self.probes.fetch_add(1, Ordering::SeqCst);
            let poll_idx = self.polls_since_run;
            if self.ran > 0 {
                self.polls_since_run += 1;
            }
            let visible: Vec<HarEntry> = self
                .entries
                .iter()
                .filter_map(|scheduled| {
                    if scheduled.after_command > self.ran {
                        return None;
                    }
                    if scheduled.after_command < self.ran {
                        return Some(scheduled.entry.clone());
                    }
                    if poll_idx < scheduled.delay_polls {
                        return None;
                    }
                    let mut entry = scheduled.entry.clone();
                    if poll_idx < scheduled.delay_polls + scheduled.in_flight_polls {
                        entry.loading_finished_timestamp = None;
                    }
                    Some(entry)
                })
                .collect();
            let start = mark.min(visible.len());
            visible[start..].to_vec()
        }

        async fn end_capture(&mut self) {}

        fn writes_approved(&self, _: &[&Write]) -> Result<(), String> {
            Ok(())
        }

        fn protocol(&self) -> Option<Protocol> {
            Some(Protocol::Cdp)
        }
    }

    #[tokio::test]
    async fn a_refused_replay_never_launches_the_browser() {
        let flow = two_step(
            delete_write(2),
            json!({ "action": "click", "selector": "@e5" }),
        );
        let mut browser = Spy::default();
        let wanted: &[&PreparedRequest] = &[];
        let outcome = capture(
            &flow,
            &[],
            &mut browser,
            wanted,
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(30),
        )
        .await;
        let reason = match outcome {
            Err(Ok(reason)) => reason,
            _ => panic!("the replay is refused before it runs"),
        };
        assert!(reason.contains("ambiguous element on step 2"), "{reason}");
        assert_eq!(browser.launches.load(Ordering::SeqCst), 0, "no launch");
        assert_eq!(browser.captures.load(Ordering::SeqCst), 0, "no capture");
        assert!(
            browser.commands.lock().unwrap().is_empty(),
            "no command sent"
        );
    }

    fn captured(url: &str, resource_type: &str, mime: &str) -> HarEntry {
        HarEntry {
            url: url.to_string(),
            method: "GET".to_string(),
            resource_type: resource_type.to_string(),
            mime_type: mime.to_string(),
            status: Some(200),
            loading_finished_timestamp: Some(1.0),
            ..HarEntry::default()
        }
    }

    async fn replay_of(flow: &Flow, browser: &mut Spy) -> Result<ReplayRun, String> {
        let wanted: &[&PreparedRequest] = &[];
        let outcome = capture(
            flow,
            &[],
            browser,
            wanted,
            Duration::from_secs(5),
            Instant::now() + Duration::from_secs(30),
        )
        .await;
        match outcome {
            Ok(run) => Ok(run),
            Err(_) => Err("the replay did not start".to_string()),
        }
    }

    /// A navigate and a fill that the recording says send nothing.
    fn quiet_steps() -> Flow {
        flow(
            json!([]),
            json!([
                open(),
                { "seq": 2, "command": { "action": "fill", "selector": "#q", "value": "kettle" } },
            ]),
        )
    }

    #[tokio::test]
    async fn a_command_that_sends_nothing_does_not_take_a_second_poll() {
        // The navigate sends a document and takes the deferred poll that lets
        // its handler run; the fill sends nothing, so it goes on after one.
        let mut browser = Spy::holding(vec![captured("https://a.test/", "Document", "text/html")]);
        let run = replay_of(&quiet_steps(), &mut browser)
            .await
            .expect("the replay runs");
        assert_eq!(run.entries.len(), 1);
        assert_eq!(
            browser.probes.load(Ordering::SeqCst),
            7,
            "the navigate's probe plus two polls, the fill's probe plus one, and the run's two answer reads"
        );
    }

    #[tokio::test]
    async fn a_command_that_sends_a_request_still_takes_the_second_poll() {
        // The recording expects nothing from the fill either, but the page
        // sent a request, so the next command waits for its handler.
        let mut browser = Spy::holding(vec![
            captured("https://a.test/", "Document", "text/html"),
            captured("https://a.test/beacon", "XHR", "application/json"),
        ]);
        let run = replay_of(&quiet_steps(), &mut browser)
            .await
            .expect("the replay runs");
        assert_eq!(run.entries.len(), 2);
        assert_eq!(
            browser.probes.load(Ordering::SeqCst),
            8,
            "one more poll than a fill that sends nothing: the deferred one"
        );
    }

    #[tokio::test]
    async fn a_click_catches_a_late_request_and_waits_for_it_to_settle() {
        // Plain-HTML link clicks and form submits have no kept JSON in
        // `step.requests`, and their request can reach CDP one poll after
        // `click` returns. The deferred poll catches it and waits for it to
        // finish before checking `tab_url()`.
        let steps = flow(
            json!([]),
            json!([
                open(),
                { "seq": 2, "command": { "action": "click", "selector": "#next" } },
            ]),
        );
        let mut browser = Spy::scheduled(vec![
            ScheduledEntry {
                after_command: 1,
                delay_polls: 0,
                in_flight_polls: 0,
                entry: captured("https://a.test/", "Document", "text/html"),
            },
            ScheduledEntry {
                after_command: 2,
                delay_polls: 1,
                in_flight_polls: 1,
                entry: captured("https://a.test/next", "Document", "text/html"),
            },
        ]);
        let run = replay_of(&steps, &mut browser)
            .await
            .expect("the replay runs");
        assert_eq!(run.entries.len(), 2);
        assert_eq!(
            browser.tab_url_settled,
            vec![true, true],
            "tab_url ran only after the late document request appeared and finished"
        );
    }

    #[tokio::test]
    async fn a_semantic_locator_click_keeps_the_deferred_poll() {
        let steps = flow(
            json!([]),
            json!([
                open(),
                {
                    "seq": 2,
                    "command": {
                        "action": "getbyrole",
                        "role": "button",
                        "name": "Submit",
                        "subaction": "click"
                    }
                },
            ]),
        );
        let mut browser = Spy::scheduled(vec![
            ScheduledEntry {
                after_command: 1,
                delay_polls: 0,
                in_flight_polls: 0,
                entry: captured("https://a.test/", "Document", "text/html"),
            },
            ScheduledEntry {
                after_command: 2,
                delay_polls: 1,
                in_flight_polls: 1,
                entry: captured("https://a.test/submit", "Document", "text/html"),
            },
        ]);
        let run = replay_of(&steps, &mut browser)
            .await
            .expect("the replay runs");
        assert_eq!(run.entries.len(), 2);
        assert_eq!(browser.tab_url_settled, vec![true, true]);
    }

    #[tokio::test]
    async fn a_semantic_locator_with_omitted_subaction_defaults_to_click_and_keeps_the_poll() {
        let steps = flow(
            json!([]),
            json!([
                open(),
                {
                    "seq": 2,
                    "command": {
                        "action": "getbyrole",
                        "role": "button",
                        "name": "Submit"
                    }
                },
            ]),
        );
        let mut browser = Spy::scheduled(vec![
            ScheduledEntry {
                after_command: 1,
                delay_polls: 0,
                in_flight_polls: 0,
                entry: captured("https://a.test/", "Document", "text/html"),
            },
            ScheduledEntry {
                after_command: 2,
                delay_polls: 1,
                in_flight_polls: 1,
                entry: captured("https://a.test/submit", "Document", "text/html"),
            },
        ]);
        let run = replay_of(&steps, &mut browser)
            .await
            .expect("the replay runs");
        assert_eq!(run.entries.len(), 2);
        assert_eq!(browser.tab_url_settled, vec![true, true]);
    }

    #[tokio::test]
    async fn a_type_with_newline_keeps_the_deferred_poll() {
        let steps = flow(
            json!([]),
            json!([
                open(),
                { "seq": 2, "command": { "action": "type", "selector": "#q", "text": "kettle\n" } },
            ]),
        );
        let mut browser = Spy::scheduled(vec![
            ScheduledEntry {
                after_command: 1,
                delay_polls: 0,
                in_flight_polls: 0,
                entry: captured("https://a.test/", "Document", "text/html"),
            },
            ScheduledEntry {
                after_command: 2,
                delay_polls: 1,
                in_flight_polls: 1,
                entry: captured("https://a.test/search", "Document", "text/html"),
            },
        ]);
        let run = replay_of(&steps, &mut browser)
            .await
            .expect("the replay runs");
        assert_eq!(run.entries.len(), 2);
        assert_eq!(browser.tab_url_settled, vec![true, true]);
    }

    #[tokio::test]
    async fn a_step_with_a_recorded_write_catches_a_late_request() {
        // Even a non-navigating action such as `fill` keeps the deferred poll
        // when `flow.writes` records an unkept write on that step.
        let steps = flow(
            delete_write(2),
            json!([
                open(),
                { "seq": 2, "command": { "action": "fill", "selector": "#q", "value": "kettle" } },
            ]),
        );
        let mut post_entry = captured("https://a.test/items/1", "XHR", "application/json");
        post_entry.method = "POST".to_string();
        let mut browser = Spy::scheduled(vec![
            ScheduledEntry {
                after_command: 1,
                delay_polls: 0,
                in_flight_polls: 0,
                entry: captured("https://a.test/", "Document", "text/html"),
            },
            ScheduledEntry {
                after_command: 2,
                delay_polls: 1,
                in_flight_polls: 1,
                entry: post_entry,
            },
        ]);
        let run = replay_of(&steps, &mut browser)
            .await
            .expect("the replay runs");
        assert_eq!(run.entries.len(), 2);
        assert_eq!(browser.tab_url_settled, vec![true, true]);
    }

    #[test]
    fn escaped_and_commented_positional_css_selectors_are_refused() {
        for selector in [
            r"button:\6e th-child(2)",
            r"button:\nth-child(2)",
            "button:/*x*/nth-child(2)",
            r"li:\66 irst-child",
            r#"[title="/*"]:nth-child(2)"#,
            r#"[title='/*']:nth-of-type(2)"#,
        ] {
            let flow = two_step(
                delete_write(2),
                json!({ "action": "click", "selector": selector }),
            );
            let commands = replay_commands(&flow, &[]).expect("replay commands");
            let err = check_write_targets(&flow, &commands)
                .expect_err(&format!("expected refusal for {selector}"));
            assert!(
                err.contains("picks the element by its position"),
                "{selector}: {err}"
            );
        }
        let valid_escaped_id = two_step(
            delete_write(2),
            json!({ "action": "click", "selector": r"#radix-\:r1\:" }),
        );
        let commands = replay_commands(&valid_escaped_id, &[]).expect("replay commands");
        check_write_targets(&valid_escaped_id, &commands)
            .expect("escaped non-positional id must stay allowed");
    }
}
