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
        return Err(format!(
            "param '{}' is not in the recorded commands, so a replay would return the recorded value {}",
            name, example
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
            Some(step) => step.command.clone(),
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
            Some(step) => step.command.clone(),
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

/// The recorded step behind each command a replay sends, in order. The
/// navigation a replay adds for a flow recorded on an already open page has
/// no step.
fn replayed_steps(flow: &Flow) -> Vec<Option<&Step>> {
    let opens_page = flow.steps.iter().any(|s| s.command["action"] == "navigate");
    let mut steps: Vec<Option<&Step>> = if opens_page { Vec::new() } else { vec![None] };
    steps.extend(flow.steps.iter().filter(|s| s.ok).map(Some));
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

/// Check that every command a replay would send is a plain interaction, is
/// supported by the active protocol, and keeps every URL on the flow's site.
pub fn check_replay_commands(
    flow: &Flow,
    commands: &[Value],
    protocol: Option<Protocol>,
) -> Result<(), String> {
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
/// every request that falls back to it reads from that capture.
pub async fn send(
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
        // writes no kept request covers; each must be approved.
        for w in flow.replay_only_writes() {
            if let Err(reason) = browser.write_approved(w) {
                return fail(Failure::unavailable(format!(
                    "replaying the recorded commands would also send {} {} ({}): {}",
                    w.method, w.url, w.id, reason
                )));
            }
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
    browser.ensure_browser().await.map_err(Err)?;
    let mark = browser.begin_capture().await.map_err(Err)?;
    let steps = replayed_steps(flow);
    let commands = match replay_commands(flow, params) {
        Ok(c) => c,
        Err(e) => {
            browser.end_capture().await;
            return Err(Ok(e));
        }
    };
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
        let recorded = steps
            .get(i)
            .and_then(|step| *step)
            .map(|step| step.requests.as_slice())
            .unwrap_or_default();
        let expected: Vec<&Request> = recorded
            .iter()
            .filter(|r| policy.allows_url(&r.url) && !is_telemetry(&r.url))
            .collect();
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
            // answers before the next command touches it.
            if quiet >= 2 || Instant::now() >= deadline {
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
