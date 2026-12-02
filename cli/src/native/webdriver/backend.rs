use std::collections::HashMap;

use serde_json::{json, Value};

use super::client::{WebDriverClient, ELEMENT_KEY};
use crate::native::element::{
    intercepted_error, not_actionable_error, parse_ref, RefMap, ACTIONABILITY_JS, BLOCKER_AT_JS,
};

/// An element the browser handed out, with the iframe elements leading to its frame from the top.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ElementHandle {
    pub frames: Vec<String>,
    pub id: String,
}

/// Browser commands backed by a WebDriver session.
pub struct WebDriverBackend {
    pub(super) client: WebDriverClient,
    /// Durable ids of the elements snapshots have seen, which refs record as their node id.
    pub(super) elements: HashMap<ElementHandle, i64>,
    /// The element behind each durable id, so a ref resolves without a scan.
    pub(super) handles: HashMap<i64, RetainedElement>,
    /// The next id to hand out. Ids are never reused, so a pruned id can only read as stale.
    pub(super) next_id: i64,
    /// Counts snapshots, so pruning can tell which ids the current one saw.
    pub(super) generation: u64,
    /// The document root the retained ids belong to.
    pub(super) document: Option<String>,
}

/// An element kept for id stability, with the snapshot that last saw it.
pub(super) struct RetainedElement {
    pub(super) handle: ElementHandle,
    pub(super) seen: u64,
}

/// Elements kept for id stability. A page that churns past this starts over rather than
/// letting the retained handles grow without bound.
pub(super) const MAX_RETAINED_ELEMENTS: usize = 100_000;

impl WebDriverBackend {
    pub fn new(client: WebDriverClient) -> Self {
        Self {
            client,
            elements: HashMap::new(),
            handles: HashMap::new(),
            next_id: 1,
            generation: 0,
            document: None,
        }
    }

    /// The WebDriver session id, which scopes refs the way a CDP session does.
    pub fn session_key(&self) -> Result<String, String> {
        self.client
            .session_id_pub()
            .map(String::from)
            .ok_or("No active WebDriver session".to_string())
    }

    pub(super) fn durable_id(&mut self, handle: &ElementHandle) -> i64 {
        if let Some(id) = self.elements.get(handle).copied() {
            if let Some(entry) = self.handles.get_mut(&id) {
                entry.seen = self.generation;
            }
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.handles.insert(
            id,
            RetainedElement {
                handle: handle.clone(),
                seen: self.generation,
            },
        );
        self.elements.insert(handle.clone(), id);
        id
    }

    /// The element behind a durable id, or `None` once its handle was pruned.
    pub(super) fn element_for_id(&self, id: i64) -> Option<&ElementHandle> {
        self.handles
            .get(&id)
            .map(|entry| &entry.handle)
            .filter(|handle| self.elements.get(*handle) == Some(&id))
    }

    /// Drops retained handles. Ids keep counting up, so a ref into a pruned id reads as stale
    /// instead of resolving to whichever element took the number.
    pub(super) fn reset_elements(&mut self) {
        self.elements.clear();
        self.handles.clear();
    }

    /// Drops handles the current snapshot did not see once the retained set passes `cap`, and
    /// forgets their durable refs. Ids for elements still on the page survive, so refs stay put.
    pub(super) fn prune_elements(&mut self, ref_map: &mut RefMap, session: &str, cap: usize) {
        if self.handles.len() <= cap {
            return;
        }
        let generation = self.generation;
        let stale: Vec<i64> = self
            .handles
            .iter()
            .filter(|(_, entry)| entry.seen != generation)
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            if let Some(entry) = self.handles.remove(&id) {
                self.elements.remove(&entry.handle);
            }
        }
        ref_map.retain_durable_refs(session, None, |id| self.handles.contains_key(&id));
    }

    /// Returns to the top-level frame, then descends into the frame at the end of `frames`, so a
    /// command that could not switch back cannot leave later work in a stale frame.
    pub(super) async fn enter(client: &WebDriverClient, frames: &[String]) -> Result<(), String> {
        client.switch_to_frame(None).await?;
        for frame in frames {
            client.switch_to_frame(Some(frame)).await?;
        }
        Ok(())
    }

    /// Resolves `@eN`, `eN`, `ref=eN` or a CSS selector in the top-level frame to an element.
    async fn resolve(&self, ref_map: &RefMap, selector: &str) -> Result<ElementHandle, String> {
        let Some(ref_id) = parse_ref(selector) else {
            let id = self.client.find_element("css selector", selector).await?;
            return Ok(ElementHandle {
                frames: Vec::new(),
                id,
            });
        };
        let entry = ref_map
            .get(&ref_id)
            .ok_or_else(|| format!("Unknown ref: {ref_id}"))?;
        entry
            .backend_node_id
            .and_then(|id| self.element_for_id(id).cloned())
            .ok_or_else(|| stale_ref(&ref_id))
    }

    /// Performs `action` on the element inside its frame, then returns to the top-level frame.
    /// A ref whose element or frame left the page reports that the page changed.
    async fn perform(
        &self,
        ref_map: &RefMap,
        selector: &str,
        action: Action<'_>,
    ) -> Result<(), String> {
        let handle = self.resolve(ref_map, selector).await?;
        let result = async {
            Self::enter(&self.client, &handle.frames).await?;
            if let Action::Fill(value) = action {
                self.client.clear_element(&handle.id).await?;
                return self.client.send_keys(&handle.id, value).await;
            }
            let element = json!({ ELEMENT_KEY: handle.id });
            if let Action::Click = action {
                let preflight = self
                    .client
                    .execute_script(&click_preflight_js(), vec![element.clone()])
                    .await?;
                if preflight["elementClick"].as_bool() == Some(true) {
                    return self.client.click_element(&handle.id).await;
                }
                if let Some(reason) = preflight["reason"].as_str() {
                    return Err(not_actionable_error(selector, reason));
                }
                if let Some(blocker) = preflight["blocker"].as_str() {
                    return Err(intercepted_error(selector, blocker));
                }
                if !handle.frames.is_empty() {
                    if let (Some(x), Some(y), Some(vw), Some(vh)) = (
                        preflight["x"].as_f64(),
                        preflight["y"].as_f64(),
                        preflight["vw"].as_f64(),
                        preflight["vh"].as_f64(),
                    ) {
                        self.check_ancestor_blockers(&handle.frames, selector, x, y, vw, vh)
                            .await?;
                    }
                }
            } else {
                self.client
                    .execute_script(
                        "arguments[0].scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });",
                        vec![element.clone()],
                    )
                    .await?;
            }
            let mut steps = vec![json!({
                "type": "pointerMove", "duration": 0, "origin": element, "x": 0, "y": 0
            })];
            if let Action::Click = action {
                steps.push(json!({ "type": "pointerDown", "button": 0 }));
                steps.push(json!({ "type": "pointerUp", "button": 0 }));
            }
            let pointer = json!({ "actions": [{
                "type": "pointer", "id": "mouse",
                "parameters": { "pointerType": "mouse" },
                "actions": steps,
            }] });
            self.client
                .execute_actions(&self.session_key()?, &pointer)
                .await
        }
        .await;
        if !handle.frames.is_empty() {
            let _ = self.client.switch_to_frame(None).await;
        }
        result.map_err(|error| match parse_ref(selector) {
            Some(ref_id) if is_stale(&error) => stale_ref(&ref_id),
            _ => error,
        })
    }

    pub async fn is_connection_alive(&self) -> bool {
        matches!(
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                self.client.get_window_handles(),
            )
            .await,
            Ok(Ok(_))
        )
    }

    pub async fn navigate(&self, url: &str) -> Result<(), String> {
        self.client.navigate(url).await
    }

    pub async fn get_url(&self) -> Result<String, String> {
        self.client.get_url().await
    }

    pub async fn get_title(&self) -> Result<String, String> {
        self.client.get_title().await
    }

    pub async fn get_content(&self) -> Result<String, String> {
        self.client.get_page_source().await
    }

    /// Evaluates `script` as an expression in the page's global scope, or falls back to a
    /// WebDriver function body when `script` is a statement list.
    pub async fn evaluate(&self, script: &str) -> Result<Value, String> {
        let trimmed = script.trim();
        let starts_with_return = trimmed.strip_prefix("return").is_some_and(|rest| {
            rest.chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '$')
        });
        if starts_with_return {
            return self.client.execute_script(script, vec![]).await;
        }
        let expr = trimmed.strip_suffix(';').unwrap_or(trimmed).trim_end();
        if self.compiles_as_expression(expr).await {
            self.client
                .execute_script(&format!("return (\n{expr}\n);"), vec![])
                .await
        } else {
            self.client.execute_script(script, vec![]).await
        }
    }

    /// Reports whether `expr` compiles as an expression, without running it. The probe answers
    /// `true` only when it compiled, because the WebDriver algorithm lets a driver report an
    /// unparseable function body as a plain `null`, and other drivers report it as an error.
    async fn compiles_as_expression(&self, expr: &str) -> bool {
        let probe = format!("void (function () {{\nreturn (\n{expr}\n);\n}});\nreturn true;");
        matches!(
            self.client.execute_script(&probe, vec![]).await,
            Ok(Value::Bool(true))
        )
    }

    pub async fn screenshot(&self) -> Result<String, String> {
        self.client.screenshot().await
    }

    /// Scrolls the element into view and clicks its center with a pointer action, which also
    /// reaches elements in open shadow roots, where WebDriver Element Click fails.
    pub async fn click(&self, ref_map: &RefMap, selector: &str) -> Result<(), String> {
        self.perform(ref_map, selector, Action::Click).await
    }

    /// Scrolls the element into view and moves the pointer to its center.
    pub async fn hover(&self, ref_map: &RefMap, selector: &str) -> Result<(), String> {
        self.perform(ref_map, selector, Action::Hover).await
    }

    /// Clears the field and types `value` into it.
    pub async fn fill(&self, ref_map: &RefMap, selector: &str, value: &str) -> Result<(), String> {
        self.perform(ref_map, selector, Action::Fill(value)).await
    }

    pub async fn close(&mut self) -> Result<(), String> {
        self.client.delete_session().await
    }

    pub async fn back(&self) -> Result<(), String> {
        self.client.back().await
    }

    pub async fn forward(&self) -> Result<(), String> {
        self.client.forward().await
    }

    pub async fn reload(&self) -> Result<(), String> {
        self.client.refresh().await
    }

    pub async fn get_cookies(&self) -> Result<Value, String> {
        self.client.get_cookies().await
    }

    /// Maps an in-frame click point up through `frames` and rejects if an ancestor overlay covers it.
    async fn check_ancestor_blockers(
        &self,
        frames: &[String],
        selector: &str,
        mut x: f64,
        mut y: f64,
        mut vw: f64,
        mut vh: f64,
    ) -> Result<(), String> {
        let script = ancestor_blocker_js();
        for frame_id in frames.iter().rev() {
            self.client.switch_to_parent_frame().await?;
            let frame_el = json!({ ELEMENT_KEY: frame_id });
            let mapped = self
                .client
                .execute_script(
                    &script,
                    vec![frame_el, json!(x), json!(y), json!(vw), json!(vh)],
                )
                .await?;
            if let Some(blocker) = mapped["blocker"].as_str() {
                return Err(intercepted_error(selector, blocker));
            }
            let (Some(px), Some(py), Some(pvw), Some(pvh)) = (
                mapped["x"].as_f64(),
                mapped["y"].as_f64(),
                mapped["vw"].as_f64(),
                mapped["vh"].as_f64(),
            ) else {
                break;
            };
            x = px;
            y = py;
            vw = pvw;
            vh = pvh;
        }
        Self::enter(&self.client, frames).await
    }
}

/// Scrolls the target element into view and checks actionability and hit-test blockers.
fn click_preflight_js() -> String {
    format!(
        r#"
const el = arguments[0];
if (el.localName === 'option') return {{ elementClick: true }};
el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
const rect = el.getClientRects()[0] || el.getBoundingClientRect();
const vw = window.innerWidth || document.documentElement.clientWidth;
const vh = window.innerHeight || document.documentElement.clientHeight;
const left = Math.max(0, Math.min(rect.left, rect.right));
const right = Math.min(vw, Math.max(rect.left, rect.right));
const top = Math.max(0, Math.min(rect.top, rect.bottom));
const bottom = Math.min(vh, Math.max(rect.top, rect.bottom));
const inView = rect.width > 0 && rect.height > 0 && right > left && bottom > top;
const notActionable = {ACTIONABILITY_JS};
const reason = notActionable(el, inView);
if (reason) return {{ reason }};
const x = Math.floor((left + right) / 2);
const y = Math.floor((top + bottom) / 2);
const blockerAt = {BLOCKER_AT_JS};
const root = el.getRootNode && el.getRootNode();
const blocker = blockerAt(document, el, x, y, false)
    || (root && root !== document && root.elementFromPoint ? blockerAt(root, el, x, y, false) : null);
return {{ blocker, x, y, vw, vh }};
"#
    )
}

/// Maps a point from a child frame into the parent frame containing `arguments[0]` and checks blockers.
fn ancestor_blocker_js() -> String {
    format!(
        r#"
const [fe, x, y, vw, vh] = arguments;
const r = fe.getBoundingClientRect();
const style = getComputedStyle(fe);
const scaleX = fe.offsetWidth > 0 ? r.width / fe.offsetWidth : 1;
const scaleY = fe.offsetHeight > 0 ? r.height / fe.offsetHeight : 1;
const borderLeft = parseFloat(style.borderLeftWidth) || 0;
const borderTop = parseFloat(style.borderTopWidth) || 0;
const padLeft = parseFloat(style.paddingLeft) || 0;
const padTop = parseFloat(style.paddingTop) || 0;
const padRight = parseFloat(style.paddingRight) || 0;
const padBottom = parseFloat(style.paddingBottom) || 0;
const contentLeft = r.x + (borderLeft + padLeft) * scaleX;
const contentTop = r.y + (borderTop + padTop) * scaleY;
const contentWidth = Math.max(0, fe.clientWidth - padLeft - padRight);
const contentHeight = Math.max(0, fe.clientHeight - padTop - padBottom);
const renderedWidth = contentWidth * scaleX;
const renderedHeight = contentHeight * scaleY;
const px = Math.floor(contentLeft + (vw > 0 ? x * (renderedWidth / vw) : 0));
const py = Math.floor(contentTop + (vh > 0 ? y * (renderedHeight / vh) : 0));
const pvw = window.innerWidth || document.documentElement.clientWidth;
const pvh = window.innerHeight || document.documentElement.clientHeight;
const blockerAt = {BLOCKER_AT_JS};
const root = fe.getRootNode && fe.getRootNode();
const blocker = blockerAt(document, fe, px, py, false)
    || (root && root !== document && root.elementFromPoint ? blockerAt(root, fe, px, py, false) : null);
return {{ blocker, x: px, y: py, vw: pvw, vh: pvh }};
"#
    )
}

/// An interaction with one element.
#[derive(Clone, Copy)]
enum Action<'a> {
    Click,
    Hover,
    Fill(&'a str),
}

/// Whether a WebDriver error means the element or its frame is no longer in the page.
fn is_stale(error: &str) -> bool {
    [
        "stale element reference",
        "no such element",
        "no such frame",
    ]
    .iter()
    .any(|code| error.starts_with(code))
}

fn stale_ref(ref_id: &str) -> String {
    format!("Stale ref @{ref_id}: the page changed since the snapshot. Run snapshot again and use a fresh ref.")
}

/// CDP-backed backend constants for unsupported actions on WebDriver
pub const WEBDRIVER_UNSUPPORTED_ACTIONS: &[&str] = &[
    // axe-core frame injection currently relies on CDP execution contexts.
    "a11y",
    "screencast_start",
    "screencast_stop",
    "trace_start",
    "trace_stop",
    "profiler_start",
    "profiler_stop",
    "route",
    "unroute",
    "expose",
    "addscript",
    "addinitscript",
    "network",
    "har_start",
    "har_stop",
    "events_start",
    "events_read",
    "events_ack",
    "events_list",
    "events_stop",
    "tab_keep",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unsupported_actions() {
        assert!(WEBDRIVER_UNSUPPORTED_ACTIONS.contains(&"a11y"));
        assert!(WEBDRIVER_UNSUPPORTED_ACTIONS.contains(&"screencast_start"));
        assert!(WEBDRIVER_UNSUPPORTED_ACTIONS.contains(&"trace_start"));
        assert!(WEBDRIVER_UNSUPPORTED_ACTIONS.contains(&"events_start"));
        assert!(WEBDRIVER_UNSUPPORTED_ACTIONS.contains(&"events_read"));
        assert!(WEBDRIVER_UNSUPPORTED_ACTIONS.contains(&"events_ack"));
        assert!(WEBDRIVER_UNSUPPORTED_ACTIONS.contains(&"events_list"));
        assert!(WEBDRIVER_UNSUPPORTED_ACTIONS.contains(&"events_stop"));
        assert!(!WEBDRIVER_UNSUPPORTED_ACTIONS.contains(&"navigate"));
    }

    /// An element or frame that left the page must report a stale ref, while an ordinary
    /// interaction failure keeps its own message.
    #[test]
    fn test_only_gone_elements_count_as_stale() {
        assert!(is_stale("stale element reference: element is stale"));
        assert!(is_stale("no such element: element is not known"));
        assert!(is_stale("no such frame: frame was removed"));
        assert!(!is_stale(
            "element not interactable: could not bring element into view"
        ));
        assert!(!is_stale(
            "move target out of bounds: coordinates are out of bounds"
        ));
    }

    /// Refs resolve through the id index, and a reset leaves old ids unresolvable rather than
    /// pointing at whichever element took their place.
    #[test]
    fn test_element_ids_resolve_until_they_are_reset() {
        let mut backend = WebDriverBackend::new(WebDriverClient::new(4444));
        let first = ElementHandle {
            frames: Vec::new(),
            id: "a".to_string(),
        };
        let second = ElementHandle {
            frames: vec!["frame".to_string()],
            id: "b".to_string(),
        };
        let first_id = backend.durable_id(&first);
        let second_id = backend.durable_id(&second);
        assert_eq!(backend.element_for_id(first_id), Some(&first));
        assert_eq!(backend.element_for_id(second_id), Some(&second));
        assert_eq!(backend.element_for_id(second_id + 1), None);

        backend.reset_elements();
        assert_eq!(backend.element_for_id(first_id), None);
        assert_eq!(backend.element_for_id(second_id), None);
        let reassigned = backend.durable_id(&first);
        assert!(
            reassigned > second_id,
            "ids must not be reused: {reassigned}"
        );
        assert_eq!(backend.element_for_id(reassigned), Some(&first));
    }

    /// Pruning drops handles the current snapshot did not see and their refs with them, while
    /// elements still on the page keep their ids so their refs survive.
    #[test]
    fn test_pruning_keeps_live_ids_and_forgets_pruned_refs() {
        let mut backend = WebDriverBackend::new(WebDriverClient::new(4444));
        let mut ref_map = RefMap::new();
        ref_map.observe_document("s", None, Some("loader"));
        let old = ElementHandle {
            frames: Vec::new(),
            id: "old".to_string(),
        };
        let live = ElementHandle {
            frames: Vec::new(),
            id: "live".to_string(),
        };

        backend.generation = 1;
        let old_id = backend.durable_id(&old);
        ref_map.remember_durable_ref("s", None, old_id, "e1");

        backend.generation = 2;
        let live_id = backend.durable_id(&live);
        ref_map.remember_durable_ref("s", None, live_id, "e2");

        backend.prune_elements(&mut ref_map, "s", 1);

        assert_eq!(backend.element_for_id(old_id), None);
        assert_eq!(backend.element_for_id(live_id), Some(&live));
        assert_eq!(ref_map.durable_ref("s", None, old_id), None);
        assert_eq!(ref_map.durable_ref("s", None, live_id), Some("e2"));
        assert!(
            backend.durable_id(&old) > live_id,
            "a pruned id must not be reused"
        );
    }

    /// Two refs that resolved to the same id would target the wrong element on every action.
    #[test]
    fn test_durable_ids_are_stable_and_distinct() {
        let mut backend = WebDriverBackend::new(WebDriverClient::new(4444));
        let first = ElementHandle {
            frames: Vec::new(),
            id: "a".to_string(),
        };
        let second = ElementHandle {
            frames: vec!["frame".to_string()],
            id: "a".to_string(),
        };
        let first_id = backend.durable_id(&first);
        let second_id = backend.durable_id(&second);
        assert_ne!(first_id, second_id);
        assert_eq!(backend.durable_id(&first), first_id);
        assert_eq!(backend.durable_id(&second), second_id);
    }

    async fn mock_webdriver_server(
        expected: Vec<(&'static str, &'static str)>,
    ) -> (u16, tokio::task::JoinHandle<Vec<(String, Value)>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, resp_body) in expected {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0_u8; 4096];
                loop {
                    let n = stream.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(hdr_end) = text.find("\r\n\r\n") {
                        let content_len = text[..hdr_end]
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if buf.len() >= hdr_end + 4 + content_len {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&buf);
                let (headers, body) = text.split_once("\r\n\r\n").unwrap();
                let req_line = headers.lines().next().unwrap().to_string();
                let payload: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                requests.push((req_line, payload));
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            requests
        });
        (port, handle)
    }

    /// The compile probe decides the form, so a driver that reports an unparseable body as `null`
    /// and one that reports it as an error both run the script as a function body, while a runtime
    /// error from a real expression is returned instead of being retried.
    #[tokio::test]
    async fn test_evaluate_probes_the_script_before_choosing_a_form() {
        let (port, server) = mock_webdriver_server(vec![
            ("200 OK", r#"{"value":true}"#),
            ("200 OK", r#"{"value":2}"#),
            ("200 OK", r#"{"value":"Title"}"#),
            ("200 OK", r#"{"value":null}"#),
            ("200 OK", r#"{"value":42}"#),
            (
                "500 Internal Server Error",
                r#"{"value":{"error":"javascript error","message":"Unexpected keyword 'const'"}}"#,
            ),
            ("200 OK", r#"{"value":1}"#),
            ("200 OK", r#"{"value":true}"#),
            (
                "500 Internal Server Error",
                r#"{"value":{"error":"javascript error","message":"ReferenceError: missing is not defined"}}"#,
            ),
        ])
        .await;

        let backend = WebDriverBackend::new(WebDriverClient::new_with_session(port, "s1".into()));

        assert_eq!(backend.evaluate("1 + 1").await.unwrap(), json!(2));
        assert_eq!(
            backend.evaluate("return document.title").await.unwrap(),
            json!("Title")
        );
        assert_eq!(
            backend.evaluate("const x = 42; return x").await.unwrap(),
            json!(42)
        );
        assert_eq!(
            backend.evaluate("const y = 1; return y").await.unwrap(),
            json!(1)
        );
        let runtime_err = backend.evaluate("missing()").await.unwrap_err();
        assert!(runtime_err.contains("ReferenceError"));

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 9);
        let script = |index: usize| reqs[index].1["script"].as_str().unwrap().to_string();
        assert!(script(0).starts_with("void (function () {\nreturn (\n1 + 1\n);\n});"));
        assert_eq!(script(1), "return (\n1 + 1\n);");
        assert!(!script(1).contains("eval"));
        assert_eq!(script(2), "return document.title");
        assert!(script(3).starts_with("void (function () {\nreturn (\nconst x = 42; return x\n);"));
        assert_eq!(script(4), "const x = 42; return x");
        assert!(script(5).starts_with("void (function () {\nreturn (\nconst y = 1; return y\n);"));
        assert_eq!(script(6), "const y = 1; return y");
        assert!(script(7).starts_with("void (function () {\nreturn (\nmissing()\n);"));
        assert_eq!(script(8), "return (\nmissing()\n);");
    }

    /// Each frame is walked after the driver switched to it, so walking a child frame must not
    /// send the session back to the top and read the main document twice.
    #[tokio::test]
    async fn test_snapshot_walks_a_child_frame_without_returning_to_the_top() {
        const KEY: &str = "element-6066-11e4-a52e-4f735466cecf";
        let (port, server) = mock_webdriver_server(vec![
            ("200 OK", r#"{"value":null}"#),
            ("200 OK", r#"{"value":{"nodes":[[-1,"RootWebArea","",{"element-6066-11e4-a52e-4f735466cecf":"doc-top"}],[0,"Iframe","",{"element-6066-11e4-a52e-4f735466cecf":"frame-1"}]],"doc":{"element-6066-11e4-a52e-4f735466cecf":"doc-top"}}}"#),
            ("200 OK", r#"{"value":null}"#),
            ("200 OK", r#"{"value":{"nodes":[[-1,"RootWebArea","",{"element-6066-11e4-a52e-4f735466cecf":"doc-child"}],[0,"button","Go",{"element-6066-11e4-a52e-4f735466cecf":"btn-1"}]],"doc":{"element-6066-11e4-a52e-4f735466cecf":"doc-child"}}}"#),
            ("200 OK", r#"{"value":null}"#),
            ("200 OK", r#"{"value":null}"#),
            ("200 OK", r#"{"value":{"doc":{"element-6066-11e4-a52e-4f735466cecf":"doc-top"},"url":"https://example.test/"}}"#),
        ])
        .await;

        let mut backend =
            WebDriverBackend::new(WebDriverClient::new_with_session(port, "s1".into()));
        let options = crate::native::snapshot::SnapshotOptions {
            selector: None,
            interactive: false,
            compact: false,
            depth: None,
            urls: false,
        };
        let (tree, url) = backend
            .snapshot(&options, &mut RefMap::new())
            .await
            .unwrap();

        assert_eq!(url, "https://example.test/");
        assert!(tree.contains("Go"), "got: {tree}");

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 7);
        assert!(reqs[0].0.contains("/frame"));
        assert_eq!(reqs[0].1["id"], Value::Null);
        assert!(reqs[2].0.contains("/frame"));
        assert_eq!(reqs[2].1["id"][KEY], "frame-1");
        assert!(
            reqs[3].0.contains("/execute/sync"),
            "the walker must run in the frame the driver entered, not after a reset: {:?}",
            reqs.iter().map(|r| r.0.as_str()).collect::<Vec<_>>()
        );
        assert!(reqs[4].0.contains("/frame/parent"));
        assert!(reqs[6].1["script"]
            .as_str()
            .unwrap()
            .contains("location.href"));
    }

    /// Covered elements return an intercepted-click error instead of dispatching pointer actions.
    #[tokio::test]
    async fn test_click_rejects_covered_element_before_actions() {
        let (port, server) = mock_webdriver_server(vec![
            (
                "200 OK",
                r#"{"value":{"element-6066-11e4-a52e-4f735466cecf":"el-1"}}"#,
            ),
            ("200 OK", r#"{"value":null}"#),
            ("200 OK", r#"{"value":{"blocker":"div#modal"}}"#),
        ])
        .await;

        let backend = WebDriverBackend::new(WebDriverClient::new_with_session(port, "s1".into()));
        let err = backend
            .click(&RefMap::new(), "#btn")
            .await
            .expect_err("covered element click must fail");
        assert!(err.contains("covered by <div#modal>"), "got: {err}");

        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(
            reqs[1].0.contains("/frame"),
            "enter must start from the top"
        );
        assert!(reqs[2].0.contains("/execute/sync"));
    }
}
