use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Value};
use url::Url;

use super::super::bidi::client::BidiClient;
use super::super::bidi::session::{BidiLink, SessionEnd, CORE_CONTEXT_EVENTS};
use super::appium::AppiumManager;
use super::client::{WebDriverClient, ELEMENT_KEY};
use super::driver::DriverProcess;
use crate::native::browser::format_tab_id;
use crate::native::connect::Endpoint;
use crate::native::element::{
    intercepted_error, not_actionable_error, parse_ref, RefMap, ACTIONABILITY_JS, BLOCKER_AT_JS,
};

const BIDI_GUARD_TIMEOUT: Duration = Duration::from_secs(5);
const BIDI_UPGRADE_TIMEOUT: Duration = Duration::from_secs(8);

/// An element the browser handed out, with the iframe elements leading to its frame from the top.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ElementHandle {
    pub frames: Vec<String>,
    pub id: String,
}

pub(crate) enum OwnedDriver {
    Local(DriverProcess),
    Appium(AppiumManager),
}

/// A session opened from an endpoint: a BiDi socket when the endpoint offered one, else WebDriver.
#[allow(clippy::large_enum_variant)]
pub enum Opened {
    Classic(WebDriverSession),
    Bidi { link: BidiLink },
}

/// Browser commands backed by a WebDriver session.
pub struct WebDriverSession {
    pub(super) client: WebDriverClient,
    owned_driver: Option<OwnedDriver>,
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
    /// The last snapshot on this session, the implicit baseline of `diff snapshot`.
    pub(super) baseline: Option<SnapshotBaseline>,
    /// The frames the caller selected, which every element lookup and action starts from.
    pub(super) active_frames: Vec<String>,
    /// The stable `tN` id of each open window handle, kept across reordering by the driver.
    pub(super) tab_ids: Vec<(String, String)>,
    /// The next tab number to hand out. Ids are never reused, so a closed tab stays recognizable.
    pub(super) next_tab_id: u64,
}

/// A rendered snapshot kept as the implicit baseline for `diff snapshot`.
pub(super) struct SnapshotBaseline {
    pub(super) tree: String,
    pub(super) frame: Option<String>,
    pub(super) scope: String,
}

/// An element kept for id stability, with the snapshot that last saw it.
pub(super) struct RetainedElement {
    pub(super) handle: ElementHandle,
    pub(super) seen: u64,
}

/// Elements kept for id stability. A page that churns past this starts over rather than
/// letting the retained handles grow without bound.
pub(super) const MAX_RETAINED_ELEMENTS: usize = 100_000;

impl WebDriverSession {
    pub fn new(client: WebDriverClient) -> Self {
        Self::with_driver(client, None)
    }

    pub(crate) fn with_driver(client: WebDriverClient, owned_driver: Option<OwnedDriver>) -> Self {
        Self {
            client,
            owned_driver,
            elements: HashMap::new(),
            handles: HashMap::new(),
            next_id: 1,
            generation: 0,
            document: None,
            baseline: None,
            active_frames: Vec::new(),
            tab_ids: Vec::new(),
            next_tab_id: 1,
        }
    }

    /// Opens a session through the module-level [`open`], so both entry points share one path.
    pub async fn open(
        endpoint: &Endpoint,
        capabilities: Value,
        owned_driver: Option<OwnedDriver>,
    ) -> Result<Opened, String> {
        crate::native::webdriver::backend::open(endpoint, capabilities, owned_driver).await
    }

    #[cfg(test)]
    pub fn stub() -> Self {
        Self::new(WebDriverClient::new_stub())
    }

    pub fn is_headless(&self) -> bool {
        matches!(
            self.owned_driver.as_ref(),
            Some(OwnedDriver::Local(driver)) if driver.headless
        )
    }

    /// Whether the driver this session spawned has exited, so callers can stop before their own
    /// timeouts. A session attached to a remote endpoint has no process of ours and never does.
    pub fn has_exited(&mut self) -> bool {
        if self.client.is_dead() {
            return true;
        }
        match self.owned_driver.as_mut() {
            Some(OwnedDriver::Local(driver)) => driver.has_exited(),
            Some(OwnedDriver::Appium(manager)) => manager.has_exited(),
            None => false,
        }
    }

    /// Assigns a stable `tN` id to every open handle, keeping the id a handle already has, so a
    /// driver that reorders `/window/handles` cannot rename the tabs under the caller.
    pub(super) fn sync_tabs(&mut self, handles: &[String]) -> Vec<(String, String)> {
        let mut tabs = Vec::with_capacity(handles.len());
        for handle in handles {
            let existing = self
                .tab_ids
                .iter()
                .find(|(_, open)| open == handle)
                .map(|(id, _)| id.clone());
            let stable = match existing {
                Some(id) => id,
                None => {
                    let id = format_tab_id(self.next_tab_id as u32);
                    self.next_tab_id += 1;
                    id
                }
            };
            tabs.push((stable, handle.clone()));
        }
        self.tab_ids = tabs.clone();
        tabs
    }

    /// The WebDriver session id, which scopes refs the way a CDP session does.
    pub fn session_key(&self) -> Result<String, String> {
        self.client.session_id().map(String::from)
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

    /// Resolves `@eN`, `eN`, `ref=eN` or a CSS selector in the caller's frame chain to an element.
    async fn resolve(&self, ref_map: &RefMap, selector: &str) -> Result<ElementHandle, String> {
        let Some(ref_id) = parse_ref(selector) else {
            if !self.active_frames.is_empty() {
                Self::enter(&self.client, &self.active_frames).await?;
            }
            let id = self.client.find_element("css selector", selector).await?;
            return Ok(ElementHandle {
                frames: self.active_frames.clone(),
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

    /// The client behind the session, for commands that are one plain W3C call.
    pub(super) fn client(&self) -> &WebDriverClient {
        &self.client
    }

    /// Resolves `@eN`, `eN`, `ref=eN` or a CSS selector to the element and its frame chain.
    pub(super) async fn element_handle(
        &self,
        ref_map: &RefMap,
        selector: &str,
    ) -> Result<ElementHandle, String> {
        self.resolve(ref_map, selector).await
    }

    /// Switches the session back to the caller's frame chain after an action ran in an element's
    /// frame. A chain the driver can no longer enter is forgotten, so later work does not build on it.
    async fn restore_frames(&mut self, from: &[String]) -> Result<(), String> {
        if from == self.active_frames.as_slice() {
            return Ok(());
        }
        self.restore_active_frames().await
    }

    /// Forgets the caller's frame chain, which a navigation or a tab switch has already reset.
    pub(super) fn clear_frames(&mut self) {
        self.active_frames.clear();
    }

    /// Runs `script` in the element's frame with the element as `arguments[0]`, then returns to
    /// the caller's frame chain. A gone element or frame in a ref reports that the page changed.
    pub(super) async fn call_on_element(
        &mut self,
        ref_map: &RefMap,
        selector: &str,
        script: &str,
        args: Vec<Value>,
    ) -> Result<Value, String> {
        let handle = self.resolve(ref_map, selector).await?;
        self.check_on_element(&handle, script, args)
            .await
            .map_err(|error| match parse_ref(selector) {
                Some(ref_id) if is_stale(&error) => stale_ref(&ref_id),
                _ => error,
            })
    }

    /// Runs `script` on an element the caller already resolved, in that element's frame.
    pub(super) async fn check_on_element(
        &mut self,
        handle: &ElementHandle,
        script: &str,
        args: Vec<Value>,
    ) -> Result<Value, String> {
        let mut call_args = Vec::with_capacity(args.len() + 1);
        call_args.push(json!({ ELEMENT_KEY: handle.id }));
        call_args.extend(args);
        let result = async {
            Self::enter(&self.client, &handle.frames).await?;
            self.client.execute_script(script, call_args).await
        }
        .await;
        self.restore_frames(&handle.frames).await?;
        result
    }

    /// Whether the element is an `<input type="file">`, checked in its own frame.
    pub(super) async fn is_file_input(&mut self, handle: &ElementHandle) -> Result<bool, String> {
        let script = "return arguments[0].localName === 'input' && arguments[0].type === 'file';";
        self.check_on_element(handle, script, vec![])
            .await
            .map(|value| value.as_bool() == Some(true))
    }

    /// Types `text` into the element after switching to its frame.
    pub(super) async fn send_keys_to(
        &mut self,
        ref_map: &RefMap,
        selector: &str,
        text: &str,
    ) -> Result<(), String> {
        let handle = self.resolve(ref_map, selector).await?;
        self.send_keys_to_handle(&handle, text)
            .await
            .map_err(|error| match parse_ref(selector) {
                Some(ref_id) if is_stale(&error) => stale_ref(&ref_id),
                _ => error,
            })
    }

    /// Sends keys to an already resolved element in its own frame.
    pub(super) async fn send_keys_to_handle(
        &mut self,
        handle: &ElementHandle,
        text: &str,
    ) -> Result<(), String> {
        let result = async {
            Self::enter(&self.client, &handle.frames).await?;
            self.client.send_keys(&handle.id, text).await
        }
        .await;
        self.restore_frames(&handle.frames).await?;
        result
    }

    /// Dispatches W3C action sources to the session.
    pub(super) async fn run_actions(&self, sources: Value) -> Result<(), String> {
        self.client
            .execute_actions(&json!({ "actions": sources }))
            .await
    }

    /// Inserts `text` at the caret of the focused element, refusing a target that cannot take it.
    pub async fn insert_text(&mut self, text: &str) -> Result<Value, String> {
        Self::enter(&self.client, &self.active_frames).await?;
        self.client
            .execute_script(insert_text_js(), vec![json!(text)])
            .await
    }

    /// Performs `action` on the element inside its frame, then returns to the caller's frame
    /// chain. A ref whose element or frame left the page reports that the page changed.
    async fn perform(
        &mut self,
        ref_map: &RefMap,
        selector: &str,
        action: Action<'_>,
    ) -> Result<(), String> {
        let handle = self.resolve(ref_map, selector).await?;
        self.perform_handle(&handle, selector, action).await
    }

    async fn perform_handle(
        &mut self,
        handle: &ElementHandle,
        selector: &str,
        action: Action<'_>,
    ) -> Result<(), String> {
        let result = async {
            Self::enter(&self.client, &handle.frames).await?;
            if let Action::Fill(value) = action {
                self.client.clear_element(&handle.id).await?;
                return self.client.send_keys(&handle.id, value).await;
            }
            let element = json!({ ELEMENT_KEY: handle.id });
            if matches!(action, Action::Click(_)) {
                let preflight = self
                    .client
                    .execute_script(&click_preflight_js(), vec![element.clone()])
                    .await?;
                if let Action::Click(1) = action {
                    if preflight["elementClick"].as_bool() == Some(true) {
                        return self.client.click_element(&handle.id).await;
                    }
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
            let mut steps = vec![pointer_move(0.0, 0.0, element, 0)?];
            if let Action::Click(count) = action {
                for _ in 0..count.max(1) {
                    steps.push(json!({ "type": "pointerDown", "button": 0 }));
                    steps.push(json!({ "type": "pointerUp", "button": 0 }));
                }
            }
            let pointer = json!({ "actions": [{
                "type": "pointer", "id": "mouse",
                "parameters": { "pointerType": "mouse" },
                "actions": steps,
            }] });
            self.client.execute_actions(&pointer).await
        }
        .await;
        self.restore_frames(&handle.frames).await?;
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

    /// Screenshots one element inside its own frame, then returns to the caller's frame chain.
    pub async fn element_screenshot(
        &mut self,
        ref_map: &RefMap,
        selector: &str,
    ) -> Result<String, String> {
        let handle = self.element_handle(ref_map, selector).await?;
        let result = async {
            Self::enter(&self.client, &handle.frames).await?;
            self.client.element_screenshot(&handle.id).await
        }
        .await;
        self.restore_frames(&handle.frames).await?;
        result.map_err(|error| match parse_ref(selector) {
            Some(ref_id) if is_stale(&error) => stale_ref(&ref_id),
            _ => error,
        })
    }

    /// Scrolls the element into view and clicks its center with a pointer action, which also
    /// reaches elements in open shadow roots, where WebDriver Element Click fails.
    pub async fn click(&mut self, ref_map: &RefMap, selector: &str) -> Result<(), String> {
        self.perform(ref_map, selector, Action::Click(1)).await
    }

    /// Clicks the element's center `count` times, so a double click is two pointer pairs.
    pub async fn click_count(
        &mut self,
        ref_map: &RefMap,
        selector: &str,
        count: u8,
    ) -> Result<(), String> {
        self.perform(ref_map, selector, Action::Click(count)).await
    }

    /// Clicks an already resolved element using the same actionability checks as `click`.
    pub(super) async fn click_handle(
        &mut self,
        handle: &ElementHandle,
        selector: &str,
        count: u8,
    ) -> Result<(), String> {
        self.perform_handle(handle, selector, Action::Click(count))
            .await
    }

    /// Scrolls the element into view and moves the pointer to its center.
    pub async fn hover(&mut self, ref_map: &RefMap, selector: &str) -> Result<(), String> {
        self.perform(ref_map, selector, Action::Hover).await
    }

    /// Clears the field and types `value` into it.
    pub async fn fill(
        &mut self,
        ref_map: &RefMap,
        selector: &str,
        value: &str,
    ) -> Result<(), String> {
        self.perform(ref_map, selector, Action::Fill(value)).await
    }

    pub async fn close(mut self) -> Result<(), String> {
        let result = self.client.delete_session().await;
        let _ = self.owned_driver.take();
        result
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

    /// Scrolls the element into view and measures its point in the top-level viewport.
    pub(super) async fn top_level_point(
        &self,
        handle: &ElementHandle,
    ) -> Result<(f64, f64), String> {
        self.measure_top_level_point(handle, true).await
    }

    /// Measures a visible point without scrolling and leaves the session at the top level.
    pub(super) async fn visible_top_level_point(
        &self,
        handle: &ElementHandle,
    ) -> Result<(f64, f64), String> {
        self.measure_top_level_point(handle, false).await
    }

    async fn measure_top_level_point(
        &self,
        handle: &ElementHandle,
        scroll: bool,
    ) -> Result<(f64, f64), String> {
        Self::enter(&self.client, &handle.frames).await?;
        let script = "const [el, scroll] = arguments; \
                      if (scroll) el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); \
                      const r = el.getBoundingClientRect(); \
                      if (r.width <= 0 || r.height <= 0) return null; \
                      return { x: Math.floor(r.x + r.width / 2), y: Math.floor(r.y + r.height / 2), \
                               vw: window.innerWidth || document.documentElement.clientWidth, \
                               vh: window.innerHeight || document.documentElement.clientHeight };";
        let center = self
            .client
            .execute_script(
                script,
                vec![json!({ ELEMENT_KEY: handle.id }), json!(scroll)],
            )
            .await?;
        let (Some(mut x), Some(mut y), Some(mut vw), Some(mut vh)) = (
            center["x"].as_f64(),
            center["y"].as_f64(),
            center["vw"].as_f64(),
            center["vh"].as_f64(),
        ) else {
            return Err("Could not measure a point on the drag element".to_string());
        };
        let in_bounds = |x: f64, y: f64, width: f64, height: f64| {
            x >= 0.0 && y >= 0.0 && x < width && y < height
        };
        let viewport_error =
            || "The drag source and target do not share a stable top-level viewport".to_string();
        if !in_bounds(x, y, vw, vh) {
            return Err(viewport_error());
        }
        let script = ancestor_blocker_js();
        for frame_id in handle.frames.iter().rev() {
            self.client.switch_to_parent_frame().await?;
            let mapped = self
                .client
                .execute_script(
                    &script,
                    vec![
                        json!({ ELEMENT_KEY: frame_id }),
                        json!(x),
                        json!(y),
                        json!(vw),
                        json!(vh),
                    ],
                )
                .await?;
            let (Some(px), Some(py), Some(pvw), Some(pvh)) = (
                mapped["x"].as_f64(),
                mapped["y"].as_f64(),
                mapped["vw"].as_f64(),
                mapped["vh"].as_f64(),
            ) else {
                return Err("Could not map the point out of its frame".to_string());
            };
            if !in_bounds(px, py, pvw, pvh) {
                return Err(viewport_error());
            }
            if let Some(blocker) = mapped["blocker"].as_str() {
                return Err(format!("The drag point is covered by {blocker}"));
            }
            x = px;
            y = py;
            vw = pvw;
            vh = pvh;
        }
        Ok((x, y))
    }

    /// Dispatches W3C action sources inside `frames`, then returns to the caller's frame chain.
    pub(super) async fn run_actions_in(
        &mut self,
        frames: &[String],
        sources: Value,
    ) -> Result<(), String> {
        let result = async {
            Self::enter(&self.client, frames).await?;
            self.run_actions(sources).await
        }
        .await;
        self.restore_frames(frames).await?;
        result
    }

    /// Returns the session to the caller's frame chain after a command dispatched at the top level.
    pub(super) async fn restore_active_frames(&mut self) -> Result<(), String> {
        let result = Self::enter(&self.client, &self.active_frames).await;
        if result.is_err() {
            self.active_frames.clear();
        }
        result
    }
}

/// Opens a W3C session and upgrades it to the BiDi socket the endpoint negotiated.
///
/// A driver that rejects the BiDi capability gets one retry without it, and a socket
/// that fails its guards within the upgrade deadline is closed. Either way the HTTP
/// session stays on the same client, so a refused upgrade costs a round trip, not the session.
pub async fn open(
    endpoint: &Endpoint,
    capabilities: Value,
    owned_driver: Option<OwnedDriver>,
) -> Result<Opened, String> {
    let (retry_without_bidi, negotiated) = request_bidi(&capabilities);
    let client = match WebDriverClient::new_session(endpoint, negotiated).await {
        Ok(client) => client,
        Err(error) if retry_without_bidi && error.rejects_bidi_capability() => {
            WebDriverClient::new_session(endpoint, capabilities)
                .await
                .map_err(String::from)?
        }
        Err(error) => return Err(error.to_string()),
    };

    if let Some(target) = bidi_target(endpoint, client.negotiated_capabilities()) {
        let upgrade = tokio::time::timeout(BIDI_UPGRADE_TIMEOUT, async {
            let bidi = BidiClient::connect_with_options(
                target.as_str(),
                &crate::native::connect::headers_on_origin(
                    endpoint.url(),
                    &target,
                    endpoint.headers(),
                ),
                endpoint.trust(),
            )
            .await?;
            if let Err(error) = bind_bidi(&bidi).await {
                bidi.close().await;
                return Err(error);
            }
            Ok(bidi)
        })
        .await;
        if let Ok(Ok(bidi)) = upgrade {
            return Ok(Opened::Bidi {
                link: BidiLink::new(
                    bidi,
                    SessionEnd::HttpDelete(Box::new(client), owned_driver),
                    true,
                ),
            });
        }
    }
    Ok(Opened::Classic(WebDriverSession::with_driver(
        client,
        owned_driver,
    )))
}

/// Proves the socket is bound to the HTTP session, and that the core context events this daemon
/// relies on are subscribed, before it is handed out. No `session.new` is sent.
async fn bind_bidi(client: &BidiClient) -> Result<(), String> {
    let tree = client
        .send_timeout("browsingContext.getTree", json!({}), BIDI_GUARD_TIMEOUT)
        .await?;
    if tree.get("contexts").and_then(Value::as_array).is_none() {
        return Err("the BiDi socket reported no browsing contexts".to_string());
    }
    client
        .send_timeout(
            "session.subscribe",
            json!({ "events": CORE_CONTEXT_EVENTS }),
            BIDI_GUARD_TIMEOUT,
        )
        .await?;
    Ok(())
}

/// Tries BiDi before Classic within each caller preference, without changing explicit socket settings.
/// The flag permits one retry of the original capabilities when BiDi was not explicitly requested.
fn request_bidi(capabilities: &Value) -> (bool, Value) {
    let Some(object) = capabilities.as_object() else {
        return (false, capabilities.clone());
    };
    if object.contains_key("webSocketUrl") {
        return (false, capabilities.clone());
    }
    if !object.contains_key("alwaysMatch") && !object.contains_key("firstMatch") {
        return (
            true,
            json!({
                "alwaysMatch": capabilities,
                "firstMatch": [{ "webSocketUrl": true }, {}],
            }),
        );
    }
    match object.get("alwaysMatch") {
        None => {}
        Some(Value::Object(always)) if !always.contains_key("webSocketUrl") => {}
        Some(_) => return (false, capabilities.clone()),
    }
    let arms = match object.get("firstMatch") {
        None => &[][..],
        Some(Value::Array(arms)) if arms.iter().all(Value::is_object) => arms.as_slice(),
        Some(_) => return (false, capabilities.clone()),
    };
    let caller_requires_bidi = arms
        .iter()
        .filter_map(|arm| arm.get("webSocketUrl"))
        .any(|requested| requested != &Value::Bool(false));
    let mut injected = false;
    let mut next_first = Vec::with_capacity(arms.len().max(1) * 2);
    for arm in arms {
        if arm.get("webSocketUrl").is_some() {
            next_first.push(arm.clone());
        } else {
            let mut preferred = arm.clone();
            preferred["webSocketUrl"] = Value::Bool(true);
            next_first.push(preferred);
            next_first.push(arm.clone());
            injected = true;
        }
    }
    if next_first.is_empty() {
        next_first.push(json!({ "webSocketUrl": true }));
        next_first.push(json!({}));
        injected = true;
    }
    if !injected {
        return (false, capabilities.clone());
    }
    let mut wrapped = object.clone();
    wrapped.insert("firstMatch".to_string(), Value::Array(next_first));
    (injected && !caller_requires_bidi, Value::Object(wrapped))
}

/// The socket a session negotiated, refused when it would downgrade a secure endpoint to plaintext.
fn bidi_target(endpoint: &Endpoint, capabilities: &Value) -> Option<Url> {
    let raw = capabilities.get("webSocketUrl").and_then(Value::as_str)?;
    let target = endpoint.url().join(raw).ok()?;
    if !matches!(target.scheme(), "ws" | "wss") {
        return None;
    }
    if matches!(endpoint.url().scheme(), "https" | "wss") && target.scheme() == "ws" {
        return None;
    }
    Some(target)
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

/// Reports whether the focused element took the inserted text, so a target that cannot be
/// edited fails instead of reporting a fake success.
fn insert_text_js() -> &'static str {
    r#"
const el = document.activeElement;
if (!el) return { error: 'no element has focus' };
const tag = el.localName;
const field = tag === 'input' || tag === 'textarea';
if (!field && !el.isContentEditable) {
    return { error: 'the focused element is not editable' };
}
const read = () => (field ? el.value : el.textContent) || '';
const before = read();
let handled = false;
try {
    handled = document.execCommand('insertText', false, arguments[0]);
} catch (error) {
    handled = false;
}
if (read() === before && !handled) {
    return { error: 'the browser did not insert the text' };
}
return { inserted: true };
"#
}

/// An interaction with one element.
#[derive(Clone, Copy)]
enum Action<'a> {
    Click(u8),
    Hover,
    Fill(&'a str),
}

/// Rounds a coordinate to the integer a W3C action requires.
pub(super) fn whole(value: f64) -> Result<i64, String> {
    let rounded = value.round();
    if !rounded.is_finite() || rounded < i64::MIN as f64 || rounded >= -(i64::MIN as f64) {
        return Err(format!("{value} is not a usable integer coordinate"));
    }
    Ok(rounded as i64)
}

/// Serializes a W3C pointer move with integer coordinates.
pub(super) fn pointer_move(x: f64, y: f64, origin: Value, duration: u64) -> Result<Value, String> {
    Ok(json!({
        "type": "pointerMove",
        "x": whole(x)?,
        "y": whole(y)?,
        "origin": origin,
        "duration": duration,
    }))
}

/// Whether a WebDriver error means the element or its frame is no longer in the page.
pub(super) fn is_stale(error: &str) -> bool {
    [
        "stale element reference",
        "no such element",
        "no such frame",
    ]
    .iter()
    .any(|code| {
        error == *code
            || error
                .strip_prefix(*code)
                .is_some_and(|detail| detail.starts_with(": "))
    })
}

fn stale_ref(ref_id: &str) -> String {
    format!("Stale ref @{ref_id}: the page changed since the snapshot. Run snapshot again and use a fresh ref.")
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut backend = WebDriverSession::new(WebDriverClient::new_stub());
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
        let mut backend = WebDriverSession::new(WebDriverClient::new_stub());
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
        let mut backend = WebDriverSession::new(WebDriverClient::new_stub());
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

    use futures_util::{SinkExt, StreamExt};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    use tokio_tungstenite::tungstenite::Message;

    struct CapturedRequest {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: Value,
    }

    impl CapturedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }
    }

    async fn read_request(stream: &mut TcpStream) -> CapturedRequest {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&buf);
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buf.len() >= end + 4 + length {
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&buf);
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let mut request_line = head.lines().next().unwrap_or("").split_whitespace();
        let method = request_line.next().unwrap_or("").to_string();
        let path = request_line.next().unwrap_or("").to_string();
        let headers = head
            .lines()
            .skip(1)
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.trim().to_string(), value.trim().to_string()))
            })
            .collect();
        let body = serde_json::from_str(body).unwrap_or(Value::Null);
        CapturedRequest {
            method,
            path,
            headers,
            body,
        }
    }

    async fn write_response(stream: &mut TcpStream, status: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    async fn scripted_http(
        replies: Vec<(&'static str, String)>,
    ) -> (u16, JoinHandle<Vec<CapturedRequest>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in replies {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                requests.push(read_request(&mut stream).await);
                write_response(&mut stream, status, &body).await;
            }
            requests
        });
        (port, handle)
    }

    async fn finish(handle: JoinHandle<Vec<CapturedRequest>>) -> Vec<CapturedRequest> {
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("the mock WebDriver server did not finish")
            .expect("the mock WebDriver server task failed")
    }

    fn endpoint(port: u16, headers: Vec<(String, String)>) -> Endpoint {
        Endpoint::parse(&port.to_string(), headers, Default::default()).unwrap()
    }

    fn session_body(session_id: &str, capabilities: Value) -> String {
        json!({ "value": { "sessionId": session_id, "capabilities": capabilities } }).to_string()
    }

    async fn accept_websocket(stream: TcpStream) -> (Vec<(String, String)>, Vec<Value>) {
        let captured = Arc::new(StdMutex::new(Vec::new()));
        let headers = captured.clone();
        let Ok(mut websocket) =
            accept_hdr_async(stream, move |request: &Request, response: Response| {
                *headers.lock().unwrap() = request
                    .headers()
                    .iter()
                    .map(|(name, value)| {
                        (
                            name.as_str().to_string(),
                            value.to_str().unwrap_or_default().to_string(),
                        )
                    })
                    .collect();
                Ok(response)
            })
            .await
        else {
            return (Vec::new(), Vec::new());
        };

        let mut messages = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_millis(500), websocket.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    let Ok(value) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    let method = value["method"].as_str().unwrap_or_default();
                    if matches!(method, "browsingContext.getTree" | "session.subscribe") {
                        let result = if method == "browsingContext.getTree" {
                            json!({ "contexts": [] })
                        } else {
                            json!({})
                        };
                        let reply = json!({
                            "type": "success",
                            "id": value["id"].clone(),
                            "result": result,
                        });
                        let _ = websocket.send(Message::Text(reply.to_string())).await;
                    }
                    messages.push(value);
                }
                Ok(Some(Ok(_))) => {}
                _ => break,
            }
        }
        let headers = captured.lock().unwrap().clone();
        (headers, messages)
    }

    fn authorization(headers: &[(String, String)]) -> Option<&str> {
        headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.as_str())
    }

    /// The driver's answer decides the protocol: no socket capability keeps the HTTP session, and a
    /// driver that refuses the capability gets one retry and then a working HTTP session.
    #[tokio::test]
    async fn test_open_keeps_http_and_retries_a_rejected_bidi_capability() {
        let (port, server) = scripted_http(vec![
            (
                "400 Bad Request",
                r#"{"value":{"error":"invalid argument","message":"unknown capability webSocketUrl"}}"#
                    .to_string(),
            ),
            (
                "200 OK",
                session_body("s2", json!({ "browserName": "safari" })),
            ),
        ])
        .await;

        let opened = open(
            &endpoint(port, Vec::new()),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        .unwrap();
        let Opened::Classic(session) = opened else {
            panic!("a refused socket must keep the HTTP session");
        };
        assert_eq!(session.session_key().unwrap(), "s2");

        let requests = finish(server).await;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].path, "/session");
        assert_eq!(
            requests[0].body["capabilities"]["firstMatch"],
            json!([{ "webSocketUrl": true }, {}])
        );
        assert_eq!(
            requests[1].body,
            json!({ "capabilities": { "alwaysMatch": { "browserName": "safari" } } }),
            "the retry must repeat the caller's request exactly"
        );
    }

    /// Some drivers refuse the socket while creating the session instead of calling it an invalid
    /// argument, so that refusal is classified the same way and gets the same single retry.
    #[tokio::test]
    async fn test_open_retries_a_socket_refused_as_session_not_created() {
        let (port, server) = scripted_http(vec![
            (
                "500 Internal Server Error",
                r#"{"value":{"error":"session not created","message":"unknown capability: webSocketUrl"}}"#
                    .to_string(),
            ),
            (
                "200 OK",
                session_body("s2", json!({ "browserName": "safari" })),
            ),
        ])
        .await;

        let opened = open(
            &endpoint(port, Vec::new()),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        .unwrap();
        let Opened::Classic(session) = opened else {
            panic!("a refused socket must keep the HTTP session");
        };
        assert_eq!(session.session_key().unwrap(), "s2");

        let requests = finish(server).await;
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].body,
            json!({ "capabilities": { "alwaysMatch": { "browserName": "safari" } } })
        );
    }

    /// A caller who asked for the socket gets their refusal after one request, because a retry could
    /// only repeat the requirement the driver just refused.
    #[tokio::test]
    async fn test_open_does_not_retry_a_caller_required_socket() {
        let (port, server) = scripted_http(vec![(
            "400 Bad Request",
            r#"{"value":{"error":"invalid argument","message":"unknown capability webSocketUrl"}}"#
                .to_string(),
        )])
        .await;

        let error = match open(
            &endpoint(port, Vec::new()),
            json!({ "alwaysMatch": { "browserName": "safari", "webSocketUrl": true } }),
            None,
        )
        .await
        {
            Ok(_) => panic!("a refused socket must not open"),
            Err(error) => error,
        };
        assert!(error.contains("invalid argument"), "got: {error}");
        assert_eq!(finish(server).await.len(), 1);
    }

    /// Every caller arm reaches the driver in one request, in the caller's order with its own socket
    /// arm ahead of it, and an answer without a socket still opens a usable session.
    #[tokio::test]
    async fn test_open_keeps_every_arm_in_the_callers_order() {
        let (port, server) = scripted_http(vec![(
            "200 OK",
            session_body("s1", json!({ "browserName": "safari" })),
        )])
        .await;

        let opened = open(
            &endpoint(port, Vec::new()),
            json!({
                "alwaysMatch": { "acceptInsecureCerts": false },
                "firstMatch": [{ "platformName": "mac" }, { "browserName": "chrome" }],
            }),
            None,
        )
        .await
        .unwrap();
        let Opened::Classic(session) = opened else {
            panic!("a driver that offers no socket must keep the HTTP session");
        };
        assert_eq!(session.session_key().unwrap(), "s1");

        let requests = finish(server).await;
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].body["capabilities"]["firstMatch"],
            json!([
                { "platformName": "mac", "webSocketUrl": true },
                { "platformName": "mac" },
                { "browserName": "chrome", "webSocketUrl": true },
                { "browserName": "chrome" },
            ])
        );
    }

    /// An ordinary session failure must surface instead of being retried as a capability problem.
    #[tokio::test]
    async fn test_open_does_not_retry_a_real_session_failure() {
        let (port, server) = scripted_http(vec![(
            "500 Internal Server Error",
            r#"{"value":{"error":"session not created","message":"browser crashed"}}"#.to_string(),
        )])
        .await;

        let error = match open(
            &endpoint(port, Vec::new()),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        {
            Ok(_) => panic!("a failed session must not open"),
            Err(error) => error,
        };
        assert!(error.contains("session not created"), "got: {error}");
        assert_eq!(finish(server).await.len(), 1);
    }

    /// A negotiated socket on the endpoint's own origin carries the endpoint headers, is marked
    /// bound so no `session.new` is sent, and hands its teardown the HTTP session.
    #[tokio::test]
    async fn test_open_upgrades_to_a_bound_same_origin_bidi_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut http, _) = listener.accept().await.unwrap();
            let request = read_request(&mut http).await;
            let body = session_body(
                "s1",
                json!({
                    "browserName": "safari",
                    "webSocketUrl": format!("ws://127.0.0.1:{port}/session"),
                }),
            );
            write_response(&mut http, "200 OK", &body).await;
            let (stream, _) = listener.accept().await.unwrap();
            let (headers, messages) = accept_websocket(stream).await;
            (request, headers, messages)
        });

        let opened = open(
            &endpoint(
                port,
                vec![("authorization".to_string(), "Bearer secret".to_string())],
            ),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        .unwrap();
        let Opened::Bidi { link } = opened else {
            panic!("a negotiated socket must be used");
        };
        assert!(link.bound, "a WebDriver socket belongs to the HTTP session");
        let SessionEnd::HttpDelete(client, driver) = link.end else {
            panic!("the HTTP session must be deleted on close");
        };
        assert_eq!(client.session_id().unwrap(), "s1");
        assert!(driver.is_none());

        let (request, headers, messages) = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request.path, "/session");
        assert_eq!(request.header("authorization"), Some("Bearer secret"));
        assert_eq!(authorization(&headers), Some("Bearer secret"));
        let methods: Vec<&str> = messages
            .iter()
            .filter_map(|message| message["method"].as_str())
            .collect();
        assert!(methods.contains(&"browsingContext.getTree"), "{methods:?}");
        assert!(methods.contains(&"session.subscribe"), "{methods:?}");
        assert!(
            !methods.contains(&"session.new"),
            "open must not bind again"
        );
    }

    /// A socket on another port is another origin, so the endpoint's credentials stay off it.
    #[tokio::test]
    async fn test_open_withholds_headers_from_a_cross_origin_bidi_socket() {
        let websocket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let websocket_port = websocket.local_addr().unwrap().port();
        let websocket_server = tokio::spawn(async move {
            let (stream, _) = websocket.accept().await.unwrap();
            accept_websocket(stream).await
        });
        let (port, server) = scripted_http(vec![(
            "200 OK",
            session_body(
                "s1",
                json!({
                    "browserName": "safari",
                    "webSocketUrl": format!("ws://127.0.0.1:{websocket_port}/session"),
                }),
            ),
        )])
        .await;

        let opened = open(
            &endpoint(
                port,
                vec![("authorization".to_string(), "Bearer secret".to_string())],
            ),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        .unwrap();
        assert!(matches!(opened, Opened::Bidi { .. }));

        let requests = finish(server).await;
        assert_eq!(requests[0].header("authorization"), Some("Bearer secret"));
        let (headers, _) = tokio::time::timeout(Duration::from_secs(2), websocket_server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(authorization(&headers), None);
    }

    /// A failed socket keeps the session the endpoint already created, so later commands still work.
    #[tokio::test]
    async fn test_open_falls_back_to_the_same_client_when_the_socket_fails() {
        let dead_port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let (port, server) = scripted_http(vec![
            (
                "200 OK",
                session_body(
                    "s1",
                    json!({
                        "browserName": "safari",
                        "webSocketUrl": format!("ws://127.0.0.1:{dead_port}/session"),
                    }),
                ),
            ),
            ("200 OK", r#"{"value":"Example"}"#.to_string()),
        ])
        .await;

        let opened = open(
            &endpoint(port, Vec::new()),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        .unwrap();
        let Opened::Classic(session) = opened else {
            panic!("an unreachable socket must fall back to HTTP");
        };
        assert_eq!(session.get_title().await.unwrap(), "Example");

        let requests = finish(server).await;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].path, "/session/s1/title");
    }

    /// Close deletes the session it opened exactly once, then forgets it.
    #[tokio::test]
    async fn test_close_deletes_the_opened_session_once() {
        let (port, server) = scripted_http(vec![
            ("200 OK", session_body("s1", json!({}))),
            ("200 OK", r#"{"value":null}"#.to_string()),
        ])
        .await;

        let opened = open(
            &endpoint(port, Vec::new()),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        .unwrap();
        let Opened::Classic(session) = opened else {
            panic!("no socket was offered");
        };
        session.close().await.unwrap();

        let requests = finish(server).await;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, "DELETE");
        assert_eq!(requests[1].path, "/session/s1");
    }

    /// A secure endpoint never hands its socket to plaintext, and headers stay on its own port.
    #[test]
    fn test_bidi_target_refuses_a_secure_downgrade() {
        let endpoint = Endpoint::parse(
            "https://grid.test:4444/wd/hub",
            vec![("authorization".to_string(), "Bearer secret".to_string())],
            Default::default(),
        )
        .unwrap();

        assert!(bidi_target(
            &endpoint,
            &json!({ "webSocketUrl": "ws://grid.test:4444/session" })
        )
        .is_none());
        assert!(bidi_target(&endpoint, &json!({ "browserName": "safari" })).is_none());

        let target = bidi_target(
            &endpoint,
            &json!({ "webSocketUrl": "wss://grid.test:4444/session" }),
        )
        .expect("a secure socket is allowed");
        assert_eq!(
            authorization(&crate::native::connect::headers_on_origin(
                endpoint.url(),
                &target,
                endpoint.headers()
            )),
            Some("Bearer secret")
        );
        assert!(crate::native::connect::headers_on_origin(
            endpoint.url(),
            &Url::parse("wss://grid.test:5555/session").unwrap(),
            endpoint.headers()
        )
        .is_empty());
        assert!(crate::native::connect::headers_on_origin(
            endpoint.url(),
            &Url::parse("ws://grid.test:4444/session").unwrap(),
            endpoint.headers()
        )
        .is_empty());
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

        let backend =
            WebDriverSession::new(WebDriverClient::new_stub_with_session(port, "s1".into()));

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
            WebDriverSession::new(WebDriverClient::new_stub_with_session(port, "s1".into()));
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
        assert!(tree.tree.contains("Go"), "got: {}", tree.tree);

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

        let mut backend =
            WebDriverSession::new(WebDriverClient::new_stub_with_session(port, "s1".into()));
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

    /// Each caller arm keeps its rank: the socket request is a copy of that arm placed ahead of it,
    /// so a driver that cannot create the socket session still reaches the caller's arm.
    #[test]
    fn test_request_bidi_puts_a_socket_arm_before_each_caller_arm() {
        let (retry, caps) = request_bidi(&json!({ "browserName": "safari" }));
        assert!(retry);
        assert_eq!(
            caps,
            json!({
                "alwaysMatch": { "browserName": "safari" },
                "firstMatch": [{ "webSocketUrl": true }, {}],
            })
        );

        let (retry, caps) = request_bidi(&json!({
            "alwaysMatch": { "browserName": "safari" },
            "firstMatch": [{ "platformName": "mac" }],
        }));
        assert!(retry);
        assert_eq!(
            caps,
            json!({
                "alwaysMatch": { "browserName": "safari" },
                "firstMatch": [
                    { "platformName": "mac", "webSocketUrl": true },
                    { "platformName": "mac" },
                ],
            })
        );

        let (retry, caps) = request_bidi(&json!({
            "firstMatch": [{ "platformName": "mac" }, { "browserName": "chrome" }],
        }));
        assert!(retry);
        assert_eq!(
            caps["firstMatch"],
            json!([
                { "platformName": "mac", "webSocketUrl": true },
                { "platformName": "mac" },
                { "browserName": "chrome", "webSocketUrl": true },
                { "browserName": "chrome" },
            ])
        );

        let (retry, caps) = request_bidi(&json!({ "alwaysMatch": { "browserName": "safari" } }));
        assert!(retry);
        assert_eq!(caps["firstMatch"], json!([{ "webSocketUrl": true }, {}]));

        let (retry, caps) = request_bidi(&json!({ "firstMatch": [] }));
        assert!(retry);
        assert_eq!(caps["firstMatch"], json!([{ "webSocketUrl": true }, {}]));
    }

    /// A caller who set `webSocketUrl` keeps their request as written, and a caller who asked for the
    /// socket is never retried without it, since the retry could only repeat the same requirement.
    #[test]
    fn test_request_bidi_keeps_a_caller_socket_setting() {
        let (retry, caps) = request_bidi(&json!({ "alwaysMatch": { "webSocketUrl": false } }));
        assert!(!retry);
        assert_eq!(caps, json!({ "alwaysMatch": { "webSocketUrl": false } }));

        let (retry, caps) = request_bidi(&json!({ "browserName": "safari", "webSocketUrl": true }));
        assert!(!retry);
        assert_eq!(
            caps,
            json!({ "browserName": "safari", "webSocketUrl": true })
        );

        let (retry, caps) = request_bidi(&json!({ "firstMatch": [{ "webSocketUrl": false }] }));
        assert!(!retry);
        assert_eq!(caps, json!({ "firstMatch": [{ "webSocketUrl": false }] }));

        let (retry, caps) = request_bidi(&json!({
            "firstMatch": [{ "webSocketUrl": true }, { "platformName": "mac" }],
        }));
        assert!(!retry);
        assert_eq!(
            caps["firstMatch"],
            json!([
                { "webSocketUrl": true },
                { "platformName": "mac", "webSocketUrl": true },
                { "platformName": "mac" },
            ])
        );
    }

    /// Input this daemon cannot read as arms is passed through untouched, so the driver reports the
    /// malformed request instead of receiving a rewritten one.
    #[test]
    fn test_request_bidi_passes_malformed_capabilities_through() {
        for malformed in [
            json!("safari"),
            json!([{ "browserName": "safari" }]),
            json!({ "firstMatch": "mac" }),
            json!({ "firstMatch": [{}, "mac"] }),
            json!({ "alwaysMatch": "safari" }),
        ] {
            let (retry, caps) = request_bidi(&malformed);
            assert!(!retry, "{malformed}");
            assert_eq!(caps, malformed);
        }
    }

    /// A driver may list windows in any order, so the id a handle got the first time must follow
    /// that handle rather than its position in the list.
    #[test]
    fn test_tab_ids_follow_handles_across_reordering() {
        let mut session = WebDriverSession::stub();
        assert_eq!(
            session.sync_tabs(&["a".to_string(), "b".to_string()]),
            vec![
                ("t1".to_string(), "a".to_string()),
                ("t2".to_string(), "b".to_string())
            ]
        );
        assert_eq!(
            session.sync_tabs(&["b".to_string(), "a".to_string(), "c".to_string()]),
            vec![
                ("t2".to_string(), "b".to_string()),
                ("t1".to_string(), "a".to_string()),
                ("t3".to_string(), "c".to_string()),
            ]
        );
        assert_eq!(
            session.sync_tabs(&["a".to_string(), "c".to_string()]),
            vec![
                ("t1".to_string(), "a".to_string()),
                ("t3".to_string(), "c".to_string())
            ]
        );
    }
}
