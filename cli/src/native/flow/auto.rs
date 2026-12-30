//! Distilling a passive recording into a saved flow.
//!
//! A session that records passively keeps the commands it ran and the
//! first-party JSON requests they made. When the session closes, this turns
//! them into the same file `flow save` writes, named after the page and the
//! request the flow answers with. A file is only written when the result is
//! safe to replay and useful: the caller has already dropped recordings that
//! touched a secret, met a login wall, or were saved by hand.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{json, Value};

use super::{build_flow, flow_path, host_of, validate_name, Flow, FlowRecorder, SaveInput};
use crate::native::actions::HarEntry;

/// The `provenance` an auto-saved flow carries, so a manual save of the same
/// name is never overwritten and a re-save can tell it own files apart.
pub const AUTO_PROVENANCE: &str = "auto";

/// How many auto flows one origin keeps. Manual flows are never counted.
pub const AUTO_FLOW_KEEP: usize = 20;

/// The name a save uses until it is renamed after the page and the request.
const PROVISIONAL_NAME: &str = "auto";

/// What a distillation needs besides the recording.
pub struct AutoInput<'a> {
    pub recorder: &'a FlowRecorder,
    pub entries: &'a [HarEntry],
    pub created_at: String,
    /// The page shows a password field, so the session touched an account.
    pub login_wall: bool,
    /// `AGENT_BROWSER_FLOW_AUTO=read`: a flow that writes is not saved.
    pub read_only: bool,
    /// Validated local-network reach entries per candidate start step `from`,
    /// so a narrower range's local reach never authorizes a wider range that
    /// carried public peers.
    pub candidate_local_names: &'a std::collections::HashMap<u64, Vec<(String, super::net::Reach)>>,
}

/// Candidate start steps (`last` and, when distinct, `first` navigation) that
/// automatic distillation evaluates, so the caller can resolve network reach
/// for every start host before calling [`auto_save`].
pub fn auto_candidate_starts(recorder: &FlowRecorder) -> Vec<u64> {
    let navigations: Vec<u64> = recorder
        .commands()
        .iter()
        .filter(|(_, cmd)| cmd.get("action").and_then(Value::as_str) == Some("navigate"))
        .map(|(seq, _)| *seq)
        .collect();
    let Some(&first) = navigations.first() else {
        return Vec::new();
    };
    let last = *navigations.last().unwrap_or(&first);
    let mut candidates = vec![last];
    if first != last {
        candidates.push(first);
    }
    candidates
}

/// Writes the flow a passive recording describes and returns its name and
/// path, or nothing when the recording makes no flow worth keeping.
pub fn auto_save(input: AutoInput<'_>) -> Option<(String, PathBuf)> {
    let mut flow = distill(&input)?;
    // A flow with no input answers the same thing every run: reading the page
    // costs the agent one call and keeps no stale copy of the site's data.
    if flow.params.is_empty() {
        return None;
    }
    if input.read_only && !flow.writes.is_empty() {
        return None;
    }
    let (name, existing) = claim_name(&flow, &auto_name(&flow))?;
    if let Some((path, prior)) = existing {
        if same_shape(&prior, &flow) {
            // The session added nothing: keep the file, its verified stamp and
            // the tier a run learned, and only move it to the back of the LRU.
            touch(&path);
            return Some((name, path));
        }
    }
    flow.name = name.clone();
    flow.provenance = AUTO_PROVENANCE.to_string();
    let path = super::write_flow(&flow).ok()?;
    evict_oldest(&flow.origin);
    Some((name, path))
}

/// The flow the recording describes, if one is there to build.
fn distill(input: &AutoInput<'_>) -> Option<Flow> {
    if !input.recorder.has_interactive_step() || input.entries.is_empty() {
        return None;
    }
    if input.recorder.commands().iter().any(|(_, cmd)| {
        cmd.get("action")
            .and_then(Value::as_str)
            .is_some_and(|action| crate::native::actions::command_carries_script(action, cmd))
    }) {
        return None;
    }
    let candidates = auto_candidate_starts(input.recorder);
    if candidates.is_empty() {
        return None;
    }
    let mut best: Option<Flow> = None;
    for from in candidates {
        let Some(flow) = build_from(input, from) else {
            continue;
        };
        // The range that starts at the last navigation can leave out a write an
        // earlier step made, such as a cart a checkout page reads back. The
        // whole session covers more, so it wins when it keeps more.
        let better = best.as_ref().is_none_or(|chosen| {
            flow.writes.len() > chosen.writes.len() || flow.params.len() > chosen.params.len()
        });
        if better {
            best = Some(flow);
        }
    }
    best
}

/// Build the flow for the steps from `from` on, with the typed values the
/// recorder kept as its params.
fn build_from(input: &AutoInput<'_>, from: u64) -> Option<Flow> {
    let commands: Vec<(u64, Value)> = input
        .recorder
        .commands()
        .iter()
        .filter(|(seq, _)| *seq >= from)
        .cloned()
        .collect();
    if commands.is_empty() || input.recorder.has_unkept_overflow(from) {
        return None;
    }
    let (flow, _report) = build_flow(SaveInput {
        name: PROVISIONAL_NAME,
        recorder: input.recorder,
        commands: &commands,
        description: None,
        entries: input.entries,
        params: &[],
        output: None,
        created_at: input.created_at.clone(),
        login_wall: input.login_wall,
        local_names: input
            .candidate_local_names
            .get(&from)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
    })
    .ok()?;
    // A typed value that reached no saved request fills nothing, so a run
    // would send the recorded value and the flow would answer with traffic the
    // session never made. The recording is skipped instead.
    if !every_typed_param_reaches_a_request(&flow) {
        return None;
    }
    // An answer that says the call failed is an outage or a rejected input,
    // not the task itself: keeping it would overwrite a healthy flow with a
    // flow that records the failure.
    if answers_a_soft_failure(input, from) {
        return None;
    }
    Some(flow)
}

/// Whether any answer the kept steps captured reports a failure of its own: an
/// `ok` or `success` of `false` at the root, or a root `error`/`errors` that
/// carries something. A page-level envelope such as
/// `{"ok":false,"error":"maintenance","data":null}` never becomes a flow.
fn answers_a_soft_failure(input: &AutoInput<'_>, from: u64) -> bool {
    input.entries.iter().any(|entry| {
        input
            .recorder
            .request_tags
            .get(&entry.request_id)
            .is_some_and(|seq| *seq >= from)
            && entry.response_body.as_deref().is_some_and(is_soft_failure)
    })
}

/// Whether a recorded body says the call it answers failed.
fn is_soft_failure(body: &str) -> bool {
    let Ok(Value::Object(answer)) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let says = |key: &str| answer.get(key).and_then(Value::as_bool) == Some(false);
    if says("ok") || says("success") {
        return true;
    }
    ["error", "errors"].iter().any(|key| {
        answer.get(*key).is_some_and(|value| match value {
            Value::Null => false,
            Value::Bool(flag) => *flag,
            Value::String(text) => !text.is_empty(),
            Value::Array(items) => !items.is_empty(),
            Value::Object(map) => !map.is_empty(),
            Value::Number(_) => true,
        })
    })
}

/// Whether every param the recording read from a field lands in at least one
/// request the flow sends: its URL, body, or a header that is not the page's
/// own `Referer` or `Origin`. A param that reaches none would be dropped from
/// a run, leaving the recorded value behind in the request it belongs to, so
/// the flow is not saved.
fn every_typed_param_reaches_a_request(flow: &Flow) -> bool {
    flow.params
        .iter()
        .filter(|param| param.source == super::ParamSource::Typed)
        .all(|param| {
            let placeholder = format!("{{{{{}}}}}", param.name);
            flow.requests().any(|req| {
                req.url.contains(&placeholder)
                    || req
                        .body
                        .as_deref()
                        .is_some_and(|body| body.contains(&placeholder))
                    || req.headers.iter().any(|(name, value)| {
                        !name.eq_ignore_ascii_case("referer")
                            && !name.eq_ignore_ascii_case("origin")
                            && value.contains(&placeholder)
                    })
            })
        })
}

/// The name a distilled flow gets: the page it starts on and the request it
/// answers with, so `table` and `rows` read as `table-rows`.
fn auto_name(flow: &Flow) -> String {
    let start = path_label(&flow.start_url)
        .or_else(|| host_of(&flow.start_url).map(|host| slug(&host).replace('.', "-")));
    let output = flow
        .request(&flow.output)
        .and_then(|req| path_label(&req.url));
    let name = match (start, output) {
        (Some(start), Some(output)) if start != output => format!("{start}-{output}"),
        (Some(start), _) => start,
        (None, Some(output)) => output,
        (None, None) => PROVISIONAL_NAME.to_string(),
    };
    if validate_name(&name).is_ok() {
        name
    } else {
        PROVISIONAL_NAME.to_string()
    }
}

/// The last named segment of a URL's path as a slug, skipping a file name that
/// only says the URL is a directory's default page.
fn path_label(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let mut segments: Vec<&str> = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    while let Some(segment) = segments.pop() {
        let stem = segment
            .rsplit_once('.')
            .filter(|(stem, _)| !stem.is_empty())
            .map(|(stem, _)| stem)
            .unwrap_or(segment);
        let label = slug(stem);
        if !label.is_empty() && label != "index" {
            return Some(label);
        }
    }
    None
}

/// A URL segment or a host as a flow name allows it: lower-case letters,
/// digits, and single dashes.
fn slug(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// The name to save under, and the auto flow already there, if any. An
/// existing flow the user saved by hand keeps its name: the save moves to
/// `<name>-auto`, and a manual flow there too means nothing is written.
fn claim_name(flow: &Flow, base: &str) -> Option<(String, Option<(PathBuf, Flow)>)> {
    let mut name = base.to_string();
    loop {
        let path = flow_path(&flow.origin, &name).ok()?;
        match read_flow(&path) {
            Some(prior) if prior.provenance == AUTO_PROVENANCE => {
                return Some((name, Some((path, prior))));
            }
            // A file that says nothing about auto saving is the user's, or one
            // a newer release wrote: it is never overwritten.
            Some(_) => {
                if name.ends_with("-auto") {
                    return None;
                }
                name = format!("{name}-auto");
            }
            // Something is there that does not parse as a flow this build
            // knows. Reading it is no proof it is free, so it counts as used.
            None if path.exists() => {
                if name.ends_with("-auto") {
                    return None;
                }
                name = format!("{name}-auto");
            }
            None => return Some((name, None)),
        }
    }
}

/// Whether two flows send the same requests with the same params and expect
/// the same answers, so a re-save of the same session keeps the file it already
/// wrote. A response whose shape drifted is a different flow: the new one is
/// written, and the stale stamp goes with it.
fn same_shape(a: &Flow, b: &Flow) -> bool {
    let shape = |flow: &Flow| {
        // A run sends the headers the file records, so a request whose headers
        // changed is not the same request. Without them, a session whose
        // traffic changed only in a header would keep the old file and replay
        // the header values it holds.
        let requests: Vec<String> = flow
            .requests()
            .map(|req| {
                let headers: Vec<String> = req
                    .headers
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}"))
                    .collect();
                format!(
                    "{} {} {} {}",
                    req.method,
                    req.url,
                    req.body.as_deref().unwrap_or(""),
                    headers.join("\n")
                )
            })
            .collect();
        let params: Vec<String> = flow.params.iter().map(|p| p.name.clone()).collect();
        // What the output request is, by what it sends rather than by the
        // position it happened to have: repeating the same task with one extra
        // `snapshot` or `wait` renumbers the steps, and the answer a run checks
        // is the same one either way.
        let output = flow.request(&flow.output).map(|req| {
            json!({
                "method": req.method,
                "url": req.url,
                "body": req.body,
                "signature": req.expect.signature,
                "list": req.expect.list,
                "okFlags": req.expect.ok_flags,
            })
            .to_string()
        });
        // The same for the writes, which carry positional ids too.
        let writes: Vec<String> = flow
            .writes
            .iter()
            .map(|write| format!("{} {} {:?}", write.method, write.url, write.kind))
            .collect();
        (output, params, requests, writes)
    };
    shape(a) == shape(b)
}

fn read_flow(path: &Path) -> Option<Flow> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Move a file to the back of the LRU without touching what it says.
fn touch(path: &Path) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Drop the oldest auto flows of an origin beyond [`AUTO_FLOW_KEEP`]. A flow
/// the user saved by hand is never a candidate.
fn evict_oldest(origin: &str) {
    let Ok(sample) = flow_path(origin, PROVISIONAL_NAME) else {
        return;
    };
    let Some(dir) = sample.parent() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut autos: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter(super::is_flow_file)
        .filter_map(|entry| {
            let path = entry.path();
            if read_flow(&path)?.provenance != AUTO_PROVENANCE {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    if autos.len() <= AUTO_FLOW_KEEP {
        return;
    }
    autos.sort_by_key(|a| a.0);
    let excess = autos.len() - AUTO_FLOW_KEEP;
    for (_, path) in autos.drain(..excess) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::native::flow::{FieldTraits, FlowRecorder};

    fn entry(id: &str, url: &str, rtype: &str, mime: &str, body: &str) -> HarEntry {
        HarEntry {
            request_id: id.to_string(),
            method: "GET".to_string(),
            url: url.to_string(),
            resource_type: rtype.to_string(),
            status: Some(200),
            mime_type: mime.to_string(),
            response_body_size: body.len() as i64,
            response_body: Some(body.to_string()),
            http_version: "HTTP/2.0".to_string(),
            ..HarEntry::default()
        }
    }

    fn post(id: &str, url: &str, body: &str, response: &str) -> HarEntry {
        HarEntry {
            method: "POST".to_string(),
            post_data: Some(body.to_string()),
            request_body_size: body.len() as i64,
            ..entry(id, url, "Fetch", "application/json", response)
        }
    }

    /// A passive session: `steps` are commands, and `tags` name the entries
    /// each of them made, by step index.
    struct Session {
        recorder: FlowRecorder,
        entries: Vec<HarEntry>,
    }

    impl Session {
        fn new() -> Session {
            let mut recorder = FlowRecorder::default();
            recorder.begin_passive(None);
            Session {
                recorder,
                entries: Vec::new(),
            }
        }

        fn step(&mut self, action: &str, cmd: serde_json::Value) -> &mut Session {
            self.recorder
                .begin_command(action, &cmd, None, None)
                .expect("a passive step");
            self
        }

        fn fill(&mut self, selector: &str, value: &str, hint: &str) -> &mut Session {
            let traits = FieldTraits {
                input_type: "text".to_string(),
                autocomplete: String::new(),
                hint: hint.to_string(),
                opaque: false,
            };
            self.recorder
                .begin_command(
                    "fill",
                    &json!({ "action": "fill", "selector": selector, "value": value }),
                    None,
                    Some(&traits),
                )
                .expect("a passive fill");
            self
        }

        fn made(&mut self, entry: HarEntry) -> &mut Session {
            self.recorder.tag_now(&entry.request_id);
            self.entries.push(entry);
            self
        }

        fn save(&self) -> Option<(String, PathBuf)> {
            let empty = std::collections::HashMap::new();
            auto_save(AutoInput {
                recorder: &self.recorder,
                entries: &self.entries,
                created_at: "2026-12-12T00:00:00Z".to_string(),
                login_wall: false,
                read_only: false,
                candidate_local_names: &empty,
            })
        }
    }

    fn watch_flows() -> (crate::test_utils::EnvGuard<'static>, tempfile::TempDir) {
        let guard = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_FLOWS_DIR"]);
        let dir = tempfile::tempdir().unwrap();
        guard.set("AGENT_BROWSER_FLOWS_DIR", dir.path().to_str().unwrap());
        (guard, dir)
    }

    /// A page whose search box debounces a `fetch` of the rows it shows.
    fn table_session() -> Session {
        table_session_answering(r#"{"rows":[{"id":1,"name":"Kettle"}],"total":1}"#)
    }

    /// The same page and the same request, with the answer the site sent.
    fn table_session_answering(body: &str) -> Session {
        let mut s = Session::new();
        s.step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/table/" }),
        )
        .made(entry(
            "doc",
            "https://shop.test/table/",
            "Document",
            "text/html",
            "<html></html>",
        ));
        s.fill("#search", "Kettle", "search items").made(entry(
            "rows",
            "https://shop.test/table/api/rows?q=Kettle",
            "Fetch",
            "application/json",
            body,
        ));
        s.step("wait", json!({ "action": "wait", "ms": 300 }));
        s
    }

    fn written(dir: &std::path::Path, name: &str) -> Value {
        let path = dir.join("shop.test").join(format!("{name}.json"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn names(dir: &std::path::Path) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(dir.join("shop.test"))
            .unwrap()
            .flatten()
            .map(|e| {
                e.file_name()
                    .to_string_lossy()
                    .trim_end_matches(".json")
                    .to_string()
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn a_search_and_its_debounced_fetch_become_a_named_flow() {
        let (_guard, dir) = watch_flows();
        let (name, path) = table_session().save().expect("a flow");
        assert_eq!(name, "table-rows");
        assert_eq!(path.file_name().unwrap(), "table-rows.json");
        let flow = written(dir.path(), "table-rows");
        assert_eq!(flow["provenance"], "auto");
        assert_eq!(flow["startUrl"], "https://shop.test/table/");
        assert_eq!(flow["params"][0]["name"], "search");
        assert_eq!(
            flow["steps"][1]["requests"][0]["url"],
            "https://shop.test/table/api/rows?q={{search}}"
        );
        assert!(flow["writes"].as_array().unwrap().is_empty());
        // Nothing was recorded before the user acted.
        assert_eq!(flow["steps"][0]["requests"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn opening_and_snapshotting_writes_nothing() {
        let (_guard, dir) = watch_flows();
        let mut s = Session::new();
        s.step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/table/" }),
        )
        .made(entry(
            "doc",
            "https://shop.test/table/",
            "Document",
            "text/html",
            "<html></html>",
        ));
        s.step("snapshot", json!({ "action": "snapshot" }));
        assert!(s.save().is_none());
        assert!(!dir.path().join("shop.test").exists());
    }

    #[test]
    fn a_flow_with_no_parameter_is_not_saved() {
        let (_guard, dir) = watch_flows();
        let mut s = Session::new();
        s.step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/table/" }),
        );
        s.step(
            "click",
            json!({ "action": "click", "selector": "#refresh" }),
        )
        .made(entry(
            "rows",
            "https://shop.test/table/api/rows",
            "Fetch",
            "application/json",
            r#"{"rows":[{"id":1,"name":"Kettle"}]}"#,
        ));
        assert!(s.save().is_none());
        assert!(!dir.path().join("shop.test").exists());
    }

    #[test]
    fn a_read_only_session_saves_no_flow_that_writes() {
        let (_guard, dir) = watch_flows();
        let mut s = Session::new();
        s.step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/table/" }),
        );
        s.fill("#search", "Kettle", "search items").made(post(
            "rows",
            "https://shop.test/table/api/search",
            r#"{"q":"Kettle"}"#,
            r#"{"rows":[{"id":1,"name":"Kettle"}]}"#,
        ));
        let empty = std::collections::HashMap::new();
        let input = AutoInput {
            recorder: &s.recorder,
            entries: &s.entries,
            created_at: "2026-12-12T00:00:00Z".to_string(),
            login_wall: false,
            read_only: true,
            candidate_local_names: &empty,
        };
        assert!(auto_save(input).is_none());
        assert!(!dir.path().join("shop.test").exists());
        // The same session saves when the environment allows a write.
        assert!(s.save().is_some());
    }

    #[test]
    fn a_typed_value_that_stays_literal_is_not_saved() {
        let (_guard, dir) = watch_flows();
        let mut s = Session::new();
        s.step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/table/" }),
        );
        s.fill("#search", "Kettle", "search items").made(post(
            "rows",
            "https://shop.test/table/api/search",
            r#"{"q":"Kettle and more"}"#,
            r#"{"rows":[{"id":1,"name":"Kettle"}]}"#,
        ));
        assert!(s.save().is_none());
        assert!(!dir.path().join("shop.test").exists());
    }

    #[test]
    fn a_checkout_keeps_the_cart_write_from_before_the_last_page() {
        let (_guard, dir) = watch_flows();
        let mut s = Session::new();
        s.step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/checkout/" }),
        );
        s.step("click", json!({ "action": "click", "selector": "#add" }))
            .made(post(
                "cart",
                "https://shop.test/api/cart/add",
                r#"{"item":"kettle"}"#,
                r#"{"cart":["kettle"]}"#,
            ));
        s.step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/checkout/checkout.html" }),
        );
        for (selector, value) in [
            ("#name", "Ana"),
            ("#email", "ana@example.test"),
            ("#street", "Main 1"),
            ("#city", "Lima"),
            ("#postcode", "15001"),
        ] {
            s.fill(selector, value, selector);
        }
        s.made(post(
            "order",
            "https://shop.test/api/order",
            r#"{"name":"Ana","email":"ana@example.test","street":"Main 1","city":"Lima","postcode":"15001"}"#,
            r#"{"orderId":"ord-1","total":42}"#,
        ));
        let (name, _path) = s.save().expect("a flow");
        assert_eq!(name, "checkout-order");
        let flow = written(dir.path(), "checkout-order");
        let urls: Vec<String> = flow["writes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["url"].as_str().unwrap().to_string())
            .collect();
        assert!(
            urls.iter().any(|u| u.ends_with("/api/cart/add")),
            "{urls:?}"
        );
        // The order is sent from the last field the user filled.
        assert_eq!(flow["output"], "s8r1");
        // Every typed field is a param the run must be given.
        let params: Vec<&str> = flow["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(params.len(), 5, "{params:?}");
    }

    #[test]
    fn a_manual_flow_of_the_same_name_is_never_overwritten() {
        let (_guard, dir) = watch_flows();
        let dir = dir.path().join("shop.test");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("table-rows.json"),
            r#"{"version":1,"name":"table-rows","origin":"shop.test","startUrl":"https://shop.test/table/","provenance":"observed","steps":[]}"#,
        )
        .unwrap();
        let (name, path) = table_session().save().expect("a flow");
        assert_eq!(name, "table-rows-auto");
        assert_eq!(path.file_name().unwrap(), "table-rows-auto.json");
        assert_eq!(
            serde_json::from_str::<Value>(
                &std::fs::read_to_string(dir.join("table-rows.json")).unwrap()
            )
            .unwrap()["provenance"],
            "observed"
        );
        // A manual flow in the fallback name too: nothing is written.
        std::fs::write(
            dir.join("table-rows-auto.json"),
            r#"{"version":1,"name":"table-rows-auto","origin":"shop.test","startUrl":"https://shop.test/table/","provenance":"observed","steps":[]}"#,
        )
        .unwrap();
        assert!(table_session().save().is_none());
    }

    #[test]
    fn a_session_that_adds_nothing_keeps_the_verified_flow() {
        let (_guard, dir) = watch_flows();
        table_session().save().expect("a flow");
        let path = dir.path().join("shop.test").join("table-rows.json");
        let mut flow: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        flow["verifiedAt"] = json!("2026-12-12T01:00:00Z");
        std::fs::write(&path, flow.to_string()).unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));

        let (name, saved) = table_session().save().expect("the same flow");
        assert_eq!(name, "table-rows");
        assert_eq!(saved, path);
        let flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(flow["verifiedAt"], "2026-12-12T01:00:00Z");
        assert!(std::fs::metadata(&path).unwrap().modified().unwrap() > before);
    }

    #[test]
    fn a_session_whose_request_headers_drifted_replaces_the_stale_flow() {
        let (_guard, dir) = watch_flows();
        table_session().save().expect("a flow");
        let path = dir.path().join("shop.test").join("table-rows.json");
        let mut flow: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        flow["verifiedAt"] = json!("2026-12-12T01:00:00Z");
        std::fs::write(&path, flow.to_string()).unwrap();

        // The same page and the same request, now sent with another version
        // header: a run has to send the new value, not the one the old file
        // holds.
        let mut s = table_session();
        s.entries[1]
            .request_headers
            .push(("X-Api-Version".to_string(), "2026-02-01".to_string()));
        let (name, saved) = s.save().expect("a flow");
        assert_eq!(name, "table-rows");
        assert_eq!(saved, path);
        let flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            flow["steps"][1]["requests"][0]["headers"]["X-Api-Version"],
            "2026-02-01"
        );
        assert_eq!(flow["verifiedAt"], Value::Null);
    }

    #[test]
    fn the_oldest_auto_flows_go_first_and_manual_ones_stay() {
        let (_guard, dir) = watch_flows();
        let origin = dir.path().join("shop.test");
        std::fs::create_dir_all(&origin).unwrap();
        for i in 0..AUTO_FLOW_KEEP {
            let path = origin.join(format!("old{i}.json"));
            std::fs::write(
                &path,
                format!(
                    r#"{{"version":1,"name":"old{i}","origin":"shop.test","startUrl":"https://shop.test/table/","provenance":"auto","steps":[]}}"#
                ),
            )
            .unwrap();
            let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000 + i as u64);
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(at)
                .unwrap();
        }
        std::fs::write(
            origin.join("mine.json"),
            r#"{"version":1,"name":"mine","origin":"shop.test","startUrl":"https://shop.test/table/","provenance":"observed","steps":[]}"#,
        )
        .unwrap();
        table_session().save().expect("a flow");
        let names = names(dir.path());
        assert_eq!(
            names.iter().filter(|n| n.starts_with("old")).count(),
            AUTO_FLOW_KEEP - 1,
            "{names:?}"
        );
        assert!(!names.contains(&"old0".to_string()), "{names:?}");
        assert!(names.contains(&"mine".to_string()), "{names:?}");
        assert!(names.contains(&"table-rows".to_string()), "{names:?}");
    }

    #[test]
    fn a_flow_name_reads_the_page_and_the_request_it_answers() {
        let (_guard, _dir) = watch_flows();
        let (name, _path) = table_session().save().expect("a flow");
        assert_eq!(name, "table-rows");
    }

    #[test]
    fn a_page_named_after_its_file_uses_its_directory() {
        assert_eq!(
            path_label("https://shop.test/checkout/checkout.html"),
            Some("checkout".to_string())
        );
        assert_eq!(
            path_label("https://shop.test/table/index.html"),
            Some("table".to_string())
        );
        assert_eq!(path_label("https://shop.test/"), None);
        assert_eq!(slug("Merry-Go Round"), "merry-go-round");
    }

    /// A quantity or a state code is one or two characters, which is too short
    /// to replace inside a request. The value stays literal there and the step
    /// keeps the recorded value, and the flow exposes no param for it: a param
    /// a run could change would fill nothing, so the run would send the
    /// recorded value and an approved write would carry the old one while the
    /// page showed the new one.
    #[test]
    fn a_short_typed_value_is_not_a_param() {
        let (_guard, dir) = watch_flows();
        let mut s = Session::new();
        s.step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/checkout/" }),
        );
        s.fill("#name", "Ana", "name");
        s.fill("#qty", "2", "quantity").made(post(
            "order",
            "https://shop.test/api/order",
            r#"{"name":"Ana","qty":2}"#,
            r#"{"orderId":"ord-1"}"#,
        ));
        let (name, _path) = s.save().expect("a flow that types a short value");
        assert_eq!(name, "checkout-order");
        let flow = written(dir.path(), "checkout-order");
        let params: Vec<&str> = flow["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            params,
            vec!["name"],
            "a param the requests do not fill is not exposed: {}",
            flow["params"]
        );
        // The step fills the recorded value, which is what the write carries.
        assert_eq!(
            flow["steps"][2]["command"]["value"], "2",
            "{}",
            flow["steps"][2]["command"]
        );
        let body = flow["steps"][2]["requests"][0]["body"].as_str().unwrap();
        assert!(body.contains("\"qty\":2"), "{body}");
        assert!(body.contains("\"name\":\"{{name}}\""), "{body}");
        assert_eq!(flow["writes"][0]["method"], "POST");
        assert_eq!(flow["writes"][0]["url"], "https://shop.test/api/order");
    }

    /// A short value alone leaves the flow with no param a run can change, so
    /// there is nothing to retarget and nothing is saved: a flow that quietly
    /// sends the recorded value is worse than no flow.
    #[test]
    fn a_short_typed_value_alone_saves_no_flow() {
        let (_guard, dir) = watch_flows();
        let mut s = Session::new();
        s.step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/checkout/" }),
        );
        s.fill("#qty", "2", "quantity").made(post(
            "order",
            "https://shop.test/api/order?qty=2",
            r#"{"qty":2}"#,
            r#"{"orderId":"ord-1"}"#,
        ));
        assert!(s.save().is_none());
        assert!(!dir.path().join("shop.test").exists());
    }

    /// The same task with one extra read-only command is the same flow: the
    /// steps are numbered differently, which must not rewrite the file or drop
    /// the stamp that says a run earned the flow.
    #[test]
    fn an_extra_read_step_keeps_the_verified_flow() {
        let (_guard, dir) = watch_flows();
        table_session().save().expect("a flow");
        let path = dir.path().join("shop.test").join("table-rows.json");
        let mut flow: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        flow["verifiedAt"] = json!("2026-12-12T01:00:00Z");
        std::fs::write(&path, flow.to_string()).unwrap();
        // The same page and request, with a snapshot in the middle.
        let mut s = Session::new();
        s.step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/table/" }),
        )
        .made(entry(
            "doc",
            "https://shop.test/table/",
            "Document",
            "text/html",
            "<html></html>",
        ));
        s.step("snapshot", json!({ "action": "snapshot" }));
        s.fill("#search", "Kettle", "search items").made(entry(
            "rows",
            "https://shop.test/table/api/rows?q=Kettle",
            "Fetch",
            "application/json",
            r#"{"rows":[{"id":1,"name":"Kettle"}],"total":1}"#,
        ));
        s.step("wait", json!({ "action": "wait", "ms": 300 }));
        let (name, saved) = s.save().expect("the same flow");
        assert_eq!(name, "table-rows");
        assert_eq!(saved, path, "the file is reused, not rewritten");
        let flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            flow["verifiedAt"], "2026-12-12T01:00:00Z",
            "an extra read step does not unverify the flow"
        );
    }

    #[test]
    fn a_fill_that_reached_no_request_is_not_saved() {
        let (_guard, dir) = watch_flows();
        let mut s = Session::new();
        s.step(
            "navigate",
            json!({ "action": "navigate", "url": "https://shop.test/table/" }),
        );
        // The search box only asks for suggestions: the value the user typed
        // never leaves the page, so a flow could not send it anywhere.
        s.fill("#search", "Kettle", "search items").made(entry(
            "tips",
            "https://shop.test/api/recommendations",
            "Fetch",
            "application/json",
            r#"{"items":[{"id":1,"name":"Kettle"}]}"#,
        ));
        assert!(s.save().is_none());
        assert!(!dir.path().join("shop.test").exists());
    }

    #[test]
    fn a_file_this_build_cannot_read_is_never_overwritten() {
        let (_guard, dir) = watch_flows();
        let origin = dir.path().join("shop.test");
        std::fs::create_dir_all(&origin).unwrap();
        // A flow a newer release wrote: reading it fails, so it is not free.
        std::fs::write(
            origin.join("table-rows.json"),
            r#"{"version":99,"future":true}"#,
        )
        .unwrap();
        let (name, path) = table_session().save().expect("a flow");
        assert_eq!(name, "table-rows-auto");
        assert_eq!(path.file_name().unwrap(), "table-rows-auto.json");
        assert_eq!(
            std::fs::read_to_string(origin.join("table-rows.json")).unwrap(),
            r#"{"version":99,"future":true}"#
        );
        // The fallback name is taken by something unreadable too: nothing is
        // written at all.
        std::fs::write(origin.join("table-rows-auto.json"), r#"{"version":99}"#).unwrap();
        assert!(table_session().save().is_none());
    }

    #[test]
    fn an_outage_answer_never_replaces_a_healthy_flow() {
        let (_guard, dir) = watch_flows();
        table_session().save().expect("a flow");
        let path = dir.path().join("shop.test").join("table-rows.json");
        let mut flow: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        flow["verifiedAt"] = json!("2026-12-12T01:00:00Z");
        std::fs::write(&path, flow.to_string()).unwrap();
        let healthy = std::fs::read_to_string(&path).unwrap();

        // The site answers from its outage page: the session is not a task.
        assert!(
            table_session_answering(r#"{"ok":false,"error":"maintenance","data":null}"#)
                .save()
                .is_none()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), healthy);
        let flow: Value = serde_json::from_str(&healthy).unwrap();
        assert_eq!(flow["verifiedAt"], "2026-12-12T01:00:00Z");

        // A rejected input, and a refused call, are failures too.
        for body in [
            r#"{"success":false,"errors":["bad search"],"rows":[]}"#,
            r#"{"rows":[{"id":1,"name":"Kettle"}],"error":{"code":500}}"#,
        ] {
            assert!(table_session_answering(body).save().is_none(), "{body}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), healthy, "{body}");
        }
        // A body that reports success is saved as usual.
        let (_name, saved) = table_session_answering(
            r#"{"rows":[{"id":1,"name":"Kettle"}],"total":1,"ok":true,"error":null}"#,
        )
        .save()
        .expect("a flow");
        assert_eq!(saved, path);
    }

    #[test]
    fn a_drifted_answer_replaces_the_stale_flow() {
        let (_guard, dir) = watch_flows();
        table_session().save().expect("a flow");
        let path = dir.path().join("shop.test").join("table-rows.json");
        let mut flow: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        flow["verifiedAt"] = json!("2026-12-12T01:00:00Z");
        std::fs::write(&path, flow.to_string()).unwrap();

        // The site renamed the list its answer carries, so the file on disk no
        // longer describes what a run will get.
        let (name, saved) = table_session_answering(r#"{"items":[{"id":1,"name":"Kettle"}]}"#)
            .save()
            .expect("a flow");
        assert_eq!(name, "table-rows");
        assert_eq!(saved, path);
        let flow: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(flow["verifiedAt"], Value::Null);
        assert_eq!(
            flow["steps"][1]["requests"][0]["expect"]["signature"]["object"]["items"]["array"]
                ["object"]["id"]["scalar"],
            "number"
        );
    }
}
