use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Value};
use url::Url;

use super::super::bidi::client::BidiClient;
use super::super::bidi::session::{BidiLink, SessionEnd, CORE_CONTEXT_EVENTS};
use super::appium::AppiumManager;
use super::client::{ProtocolError, WebDriverClient, ELEMENT_KEY};
use super::driver::DriverProcess;
use crate::native::browser::format_tab_id;
use crate::native::connect::{is_loopback_url, Endpoint};
use crate::native::cookies::Cookie;
use crate::native::dom_walk::DOM_ACCESS_JS;
use crate::native::element::{
    actionability_js, blocker_at_js, intercepted_error, not_actionable_error, parse_ref, RefMap,
};
use crate::native::error_code;
use crate::native::state::StorageEntry;

const BIDI_GUARD_TIMEOUT: Duration = Duration::from_secs(5);
const BIDI_UPGRADE_TIMEOUT: Duration = Duration::from_secs(8);
const IS_FILE_INPUT_JS: &str =
    "return arguments[0].localName === 'input' && arguments[0].type === 'file';";
/// Atomically checks focus ownership and editability on `arguments[0]`, writes `arguments[1]`
/// literally, and fires `input` and `change`, returning an error message or null.
const FILL_JS: &str = r#"
const el = arguments[0];
const value = arguments[1];
const nonTextTypes = new Set(['button', 'checkbox', 'color', 'file', 'hidden', 'image', 'radio', 'range', 'reset', 'submit']);
if (el.localName === 'input' && el.type === 'file') return 'Cannot fill a file input; use upload instead';
if (el instanceof HTMLInputElement && nonTextTypes.has(el.type)) return `Cannot fill <input type="${el.type}">`;
if (el.matches(':disabled') || el.readOnly) return 'Element is disabled or read-only';
el.focus();
let a = el.getRootNode().activeElement;
while (a && a.shadowRoot && a.shadowRoot.activeElement) a = a.shadowRoot.activeElement;
if (a !== el) return 'Element could not receive focus';
if (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement) {
    const proto = el instanceof HTMLInputElement ? HTMLInputElement.prototype : HTMLTextAreaElement.prototype;
    Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, value);
} else if (el.isContentEditable) {
    el.textContent = value;
} else {
    return 'Element is not editable';
}
el.dispatchEvent(new Event('input', { bubbles: true }));
el.dispatchEvent(new Event('change', { bubbles: true }));
return null;
"#;
/// Atomically checks focus ownership (focusing when `arguments[2]` is true) and types
/// `arguments[1]` into `arguments[0]`, re-checking focus after every keydown so a handler cannot
/// redirect insertion to another element.
const TYPE_JS: &str = r#"
const el = arguments[0];
const text = arguments[1];
const focusFirst = Boolean(arguments[2]);
const isDelayed = Boolean(arguments[3]);
const clearFirst = Boolean(arguments[4]);
const nonTextTypes = new Set(['button', 'checkbox', 'color', 'file', 'hidden', 'image', 'radio', 'range', 'reset', 'submit']);
const dateTypes = new Set(['date', 'datetime-local', 'month', 'time', 'week']);
const ownsFocus = () => {
    let a = el.getRootNode().activeElement;
    while (a && a.shadowRoot && a.shadowRoot.activeElement) a = a.shadowRoot.activeElement;
    return a === el;
};
if (el.localName === 'input' && el.type === 'file') return 'Cannot type into a file input; use upload instead';
if (el instanceof HTMLInputElement && dateTypes.has(el.type)) return `Cannot type into <input type="${el.type}">; use fill instead`;
if (el instanceof HTMLInputElement && nonTextTypes.has(el.type)) return `Cannot type into <input type="${el.type}">`;
if (el.matches(':disabled') || el.readOnly) return 'Element is disabled or read-only';
const isField = el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement;
if (!isField && !el.isContentEditable) return 'Element is not editable';
if (text.includes('\t')) return 'Tab control characters are not supported in Classic type; use press Tab instead';
if (el instanceof HTMLInputElement && (text.includes('\n') || text.includes('\r'))) {
    return 'Enter control characters are not supported in Classic type on <input>; use press Enter instead';
}
if (el instanceof HTMLInputElement && el.type === 'number' && isDelayed) {
    return 'Delayed typing into <input type="number"> is not supported in Classic mode; use fill or type without --delay';
}
if (focusFirst) el.focus();
if (!ownsFocus()) return focusFirst ? 'Element could not receive focus' : 'Element lost focus while typing';
const setter = isField
    ? Object.getOwnPropertyDescriptor(
        el instanceof HTMLInputElement ? HTMLInputElement.prototype : HTMLTextAreaElement.prototype,
        'value'
    ).set
    : null;
if (el instanceof HTMLInputElement && el.type === 'number') {
    const prev = el.value;
    if (!text.length) {
        if (clearFirst) {
            setter.call(el, '');
            el.dispatchEvent(new Event('input', { bubbles: true }));
            el.dispatchEvent(new Event('change', { bubbles: true }));
        }
        return null;
    }
    let accepted = '';
    for (const ch of text) {
        if (!ownsFocus()) return 'Element lost focus while typing';
        const allowed = el.dispatchEvent(new KeyboardEvent('keydown', { key: ch, bubbles: true, cancelable: true }));
        if (!ownsFocus()) return 'Element lost focus while typing';
        if (allowed) accepted += ch;
        el.dispatchEvent(new KeyboardEvent('keyup', { key: ch, bubbles: true }));
    }
    const base = clearFirst ? '' : el.value;
    if (accepted.length && !/^-?(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+-]?\d+)?$/.test(base + accepted)) {
        return 'Invalid numeric value for <input type="number">';
    }
    if (clearFirst) {
        setter.call(el, '');
        el.dispatchEvent(new Event('input', { bubbles: true }));
        el.dispatchEvent(new Event('change', { bubbles: true }));
    }
    if (!accepted.length) return null;
    const next = base + accepted;
    setter.call(el, next);
    if (el.value !== next) {
        setter.call(el, prev);
        return 'Browser rejected numeric input value';
    }
    el.dispatchEvent(new InputEvent('input', { bubbles: true, data: accepted, inputType: 'insertText' }));
    return null;
}
if (clearFirst) {
    if (isField) {
        setter.call(el, '');
    } else {
        el.textContent = '';
    }
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
}
if (!text.length) return null;
for (const ch of text) {
    if (!ownsFocus()) return 'Element lost focus while typing';
    const key = ch === '\n' || ch === '\r' ? 'Enter' : ch;
    const down = new KeyboardEvent('keydown', { key, bubbles: true, cancelable: true });
    const allowed = el.dispatchEvent(down);
    if (!ownsFocus()) return 'Element lost focus while typing';
    if (allowed) {
        if (isField) {
            const cur = el.value;
            const start = typeof el.selectionStart === 'number' ? el.selectionStart : cur.length;
            const end = typeof el.selectionEnd === 'number' ? el.selectionEnd : cur.length;
            setter.call(el, cur.slice(0, start) + ch + cur.slice(end));
            try { el.setSelectionRange(start + ch.length, start + ch.length); } catch (_) {}
            el.dispatchEvent(new InputEvent('input', { bubbles: true, data: ch, inputType: 'insertText' }));
        } else {
            const sel = el.ownerDocument.getSelection();
            const node = el.ownerDocument.createTextNode(ch);
            if (sel && sel.rangeCount > 0 && el.contains(sel.getRangeAt(0).commonAncestorContainer)) {
                const range = sel.getRangeAt(0);
                range.deleteContents();
                range.insertNode(node);
                range.setStartAfter(node);
                range.collapse(true);
                sel.removeAllRanges();
                sel.addRange(range);
            } else {
                el.appendChild(node);
            }
            el.dispatchEvent(new InputEvent('input', { bubbles: true, data: ch, inputType: 'insertText' }));
        }
    }
    el.dispatchEvent(new KeyboardEvent('keyup', { key, bubbles: true }));
}
return null;
"#;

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

impl OwnedDriver {
    fn is_safari(&self) -> bool {
        matches!(self, OwnedDriver::Local(process) if process.driver.is_safari())
    }

    fn owns_process(&self) -> bool {
        match self {
            OwnedDriver::Local(_) => true,
            OwnedDriver::Appium(manager) => manager.owns_process(),
        }
    }
}

/// A session opened from an endpoint: a BiDi socket when the endpoint offered one, else WebDriver.
#[allow(clippy::large_enum_variant)]
pub enum Opened {
    Classic(WebDriverSession),
    Bidi { link: BidiLink },
}

/// Which window `--pin-tab` holds a Classic session to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ClassicPinState {
    Off,
    Bound(String),
    Gone,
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
    /// The frame chain `document` was snapshotted from.
    pub(super) document_frames: Vec<String>,
    /// The frames the caller selected, which every element lookup and action starts from.
    pub(super) active_frames: Vec<String>,
    /// The stable `tN` id of each open window handle, kept across reordering by the driver.
    pub(super) tab_ids: Vec<(String, String)>,
    /// The next tab number to hand out. Ids are never reused, so a closed tab stays recognizable.
    pub(super) next_tab_id: u64,
    /// The window `--pin-tab` keeps the session on.
    pub(super) pin: ClassicPinState,
    /// Cookies observed across paths and earlier origins in this session, keyed by
    /// `(name, lowercase_domain, path)`, reconciled against live `GET /cookie` reads so
    /// `state save` keeps non-current-path cookies without sending network requests.
    pub(super) observed_cookies: HashMap<(String, String, String), Cookie>,
    /// `localStorage` captured from earlier origins before departure or tab close, keyed by
    /// origin string, so `state save` keeps prior-origin storage without reopening pages.
    pub(super) observed_origins: HashMap<String, Vec<StorageEntry>>,
    #[cfg(test)]
    owned_stub: bool,
}

/// Cap on observed cookies retained across paths and origins for `state save`.
const MAX_OBSERVED_COOKIES: usize = 2048;

/// Cap on observed origin storage snapshots retained across navigations for `state save`.
const MAX_OBSERVED_ORIGINS: usize = 128;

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
            document_frames: Vec::new(),
            active_frames: Vec::new(),
            tab_ids: Vec::new(),
            next_tab_id: 1,
            pin: ClassicPinState::Off,
            observed_cookies: HashMap::new(),
            observed_origins: HashMap::new(),
            #[cfg(test)]
            owned_stub: false,
        }
    }

    /// Reconciles observed cookies against a live `GET /cookie` snapshot for `current_url`.
    /// Entries covered by `current_url` are replaced by the live jar; entries outside
    /// `current_url` (other paths or origins) are preserved.
    pub(super) fn reconcile_cookies<F>(
        &mut self,
        current_url: Option<&Url>,
        live: &[Cookie],
        matches_url: F,
    ) where
        F: Fn(&Cookie, &Url) -> bool,
    {
        if let Some(url) = current_url {
            self.observed_cookies
                .retain(|_, cookie| !matches_url(cookie, url));
        }
        for cookie in live {
            self.upsert_observed_cookie(cookie.clone());
        }
    }

    /// Upserts one cookie into the observed set, or removes it when `deleting` is true.
    pub(super) fn record_set_cookie(&mut self, cookie: Cookie, deleting: bool) {
        let key = (
            cookie.name.clone(),
            cookie.domain.to_ascii_lowercase(),
            cookie.path.clone(),
        );
        if deleting {
            self.observed_cookies.remove(&key);
        } else {
            self.upsert_observed_cookie(cookie);
        }
    }

    /// Drops observed cookies scoped to `current_url` (or all when no URL is known).
    pub(super) fn clear_observed_cookies<F>(&mut self, current_url: Option<&Url>, matches_url: F)
    where
        F: Fn(&Cookie, &Url) -> bool,
    {
        if let Some(url) = current_url {
            self.observed_cookies
                .retain(|_, cookie| !matches_url(cookie, url));
        } else {
            self.observed_cookies.clear();
        }
    }

    /// Records the latest `localStorage` for `origin`, removing it when empty.
    pub(super) fn record_origin_local_storage(
        &mut self,
        origin: String,
        entries: Vec<StorageEntry>,
    ) {
        if entries.is_empty() {
            self.observed_origins.remove(&origin);
            return;
        }
        if !self.observed_origins.contains_key(&origin)
            && self.observed_origins.len() >= MAX_OBSERVED_ORIGINS
        {
            return;
        }
        self.observed_origins.insert(origin, entries);
    }

    /// Merges `entries` into any cached `localStorage` for `origin` (matching `setItem`
    /// semantics so pre-existing keys on that origin are not dropped by `state load`).
    pub(super) fn merge_origin_local_storage(
        &mut self,
        origin: String,
        entries: Vec<StorageEntry>,
    ) {
        if entries.is_empty() {
            return;
        }
        if !self.observed_origins.contains_key(&origin)
            && self.observed_origins.len() >= MAX_OBSERVED_ORIGINS
        {
            return;
        }
        let target = self.observed_origins.entry(origin).or_default();
        for entry in entries {
            if let Some(existing) = target.iter_mut().find(|item| item.name == entry.name) {
                existing.value = entry.value;
            } else {
                target.push(entry);
            }
        }
    }

    fn upsert_observed_cookie(&mut self, cookie: Cookie) {
        let key = (
            cookie.name.clone(),
            cookie.domain.to_ascii_lowercase(),
            cookie.path.clone(),
        );
        if !self.observed_cookies.contains_key(&key)
            && self.observed_cookies.len() >= MAX_OBSERVED_COOKIES
        {
            return;
        }
        self.observed_cookies.insert(key, cookie);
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

    /// A stub session that reports a driver agent-browser owns.
    #[cfg(test)]
    pub fn stub_owned() -> Self {
        let mut session = Self::stub();
        session.owned_stub = true;
        session
    }

    /// Whether agent-browser owns the driver process this session talks to.
    pub(crate) fn is_owned_session(&self) -> bool {
        #[cfg(test)]
        if self.owned_stub {
            return true;
        }
        self.owned_driver
            .as_ref()
            .is_some_and(OwnedDriver::owns_process)
    }

    /// Whether the session drives iOS through Appium XCUITest, which lacks wheel input and web-element pointer origins.
    pub(super) fn is_ios_appium(&self) -> bool {
        let capabilities = self.client.negotiated_capabilities();
        let matches_cap = |key: &str, value: &str| {
            capabilities
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|found| found.eq_ignore_ascii_case(value))
        };
        matches!(self.owned_driver, Some(OwnedDriver::Appium(_)))
            || matches_cap("platformName", "ios")
            || matches_cap("automationName", "xcuitest")
            || matches_cap("appium:automationName", "xcuitest")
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

    /// Whether the session's window is gone until the caller explicitly binds another one.
    pub(super) fn is_pinned_tab_gone(&self) -> bool {
        self.pin == ClassicPinState::Gone
    }

    /// The current pin state.
    pub(super) fn pin_state(&self) -> &ClassicPinState {
        &self.pin
    }

    /// Holds the session to `handle`.
    pub(super) fn bind_pin(&mut self, handle: String) {
        self.pin = ClassicPinState::Bound(handle);
    }

    /// Marks the bound window as gone until an explicit tab switch or creation.
    pub(super) fn mark_pinned_tab_gone(&mut self) {
        self.pin = ClassicPinState::Gone;
    }

    /// Releases the pin.
    pub(super) fn set_pin_off(&mut self) {
        self.pin = ClassicPinState::Off;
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
            if let Err(err) = client.switch_to_frame(Some(frame)).await {
                if client.switch_to_frame(None).await.is_err() {
                    client.mark_dead();
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Resolves `@eN`, `eN`, `ref=eN` or a CSS selector in the caller's frame chain to an element.
    async fn resolve(&mut self, ref_map: &RefMap, selector: &str) -> Result<ElementHandle, String> {
        let Some(ref_id) = parse_ref(selector) else {
            if !self.active_frames.is_empty() {
                self.restore_active_frames().await?;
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
    /// A ref is checked in the page first, so a gone element fails with `stale_ref`.
    pub(super) async fn element_handle(
        &mut self,
        ref_map: &RefMap,
        selector: &str,
    ) -> Result<ElementHandle, String> {
        if parse_ref(selector).is_some() {
            self.call_on_element(ref_map, selector, "return true;", vec![])
                .await?;
        }
        self.resolve(ref_map, selector).await
    }

    /// Enters `frames`, clearing `active_frames` when entering the caller's own frame chain fails
    /// (since `Self::enter` has already reset the driver to top level or marked it dead).
    pub(super) async fn enter_frame(&mut self, frames: &[String]) -> Result<(), String> {
        let result = Self::enter(&self.client, frames).await;
        if frames == self.active_frames.as_slice() {
            match result {
                Ok(()) => self.client.set_frames_dirty(false),
                Err(_) => self.active_frames.clear(),
            }
        }
        result
    }

    /// Switches the session back to the caller's frame chain after an action ran in an element's
    /// frame. A chain the driver can no longer enter is forgotten, so later work does not build on it.
    pub(super) async fn restore_frames(&mut self, from: &[String]) -> Result<(), String> {
        if from == self.active_frames.as_slice() {
            return Ok(());
        }
        self.restore_active_frames().await
    }

    /// Forgets the caller's frame chain, which a navigation or a tab switch has already reset.
    pub(super) fn clear_frames(&mut self) {
        self.active_frames.clear();
        self.client.set_frames_dirty(false);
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
            self.enter_frame(&handle.frames).await?;
            self.client.execute_script(script, call_args).await
        }
        .await;
        self.restore_frames(&handle.frames).await?;
        result
    }

    /// Whether the element is an `<input type="file">`, checked in its own frame.
    pub(super) async fn is_file_input(&mut self, handle: &ElementHandle) -> Result<bool, String> {
        self.check_on_element(handle, IS_FILE_INPUT_JS, vec![])
            .await
            .map(|value| value.as_bool() == Some(true))
    }

    /// Rejects `<input type="file">` targets for text-entry commands so file selection stays
    /// behind `upload`'s policy, confirmation, and remote-host checks.
    async fn reject_file_input_in_frame(&self, handle: &ElementHandle) -> Result<(), String> {
        let element = json!({ ELEMENT_KEY: handle.id });
        let is_file = self
            .client
            .execute_script(IS_FILE_INPUT_JS, vec![element])
            .await?
            .as_bool()
            == Some(true);
        if is_file {
            return Err("Cannot enter text into a file input; use `upload` instead".to_string());
        }
        Ok(())
    }

    /// Types `text` into a non-file element after switching to its frame.
    pub(super) async fn send_keys_to(
        &mut self,
        ref_map: &RefMap,
        selector: &str,
        text: &str,
    ) -> Result<(), String> {
        self.type_to(ref_map, selector, text, None, false).await
    }

    /// Inserts `text` into `handle` via element-bound script calls so focus checks and insertion
    /// happen atomically without session-wide key actions or the upload-only `/value` endpoint.
    async fn focus_and_type(
        &self,
        handle: &ElementHandle,
        text: &str,
        delay_ms: Option<u64>,
        clear: bool,
    ) -> Result<(), String> {
        if text.contains('\t') {
            return Err(
                "Tab control characters are not supported in Classic type; use press Tab instead"
                    .to_string(),
            );
        }
        let target = json!({ ELEMENT_KEY: handle.id });
        match delay_ms.filter(|delay| *delay > 0) {
            Some(delay) if !text.is_empty() => {
                if text.contains('\n') || text.contains('\r') {
                    let check = self
                        .client
                        .execute_script(
                            "return arguments[0] instanceof HTMLInputElement;",
                            vec![target.clone()],
                        )
                        .await?;
                    if check.as_bool() == Some(true) {
                        return Err(
                            "Enter control characters are not supported in Classic type on <input>; use press Enter instead"
                                .to_string(),
                        );
                    }
                }
                for (index, ch) in text.chars().enumerate() {
                    let outcome = self
                        .client
                        .execute_script(
                            TYPE_JS,
                            vec![
                                target.clone(),
                                json!(ch.to_string()),
                                json!(index == 0),
                                json!(true),
                                json!(clear && index == 0),
                            ],
                        )
                        .await?;
                    if let Some(reason) = outcome.as_str() {
                        return Err(reason.to_string());
                    }
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                Ok(())
            }
            _ => {
                let outcome = self
                    .client
                    .execute_script(
                        TYPE_JS,
                        vec![target, json!(text), json!(true), json!(false), json!(clear)],
                    )
                    .await?;
                match outcome.as_str() {
                    Some(reason) => Err(reason.to_string()),
                    None => Ok(()),
                }
            }
        }
    }

    /// Types `text` into a non-file element, optionally clearing first and pausing `delay_ms`
    /// between characters.
    pub(super) async fn type_to(
        &mut self,
        ref_map: &RefMap,
        selector: &str,
        text: &str,
        delay_ms: Option<u64>,
        clear: bool,
    ) -> Result<(), String> {
        let handle = self.resolve(ref_map, selector).await?;
        let result = async {
            self.enter_frame(&handle.frames).await?;
            self.reject_file_input_in_frame(&handle).await?;
            self.focus_and_type(&handle, text, delay_ms, clear).await
        }
        .await;
        self.restore_frames(&handle.frames).await?;
        result.map_err(|error| match parse_ref(selector) {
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
            self.enter_frame(&handle.frames).await?;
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
        self.restore_active_frames().await?;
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
        let mut frame_dirty = false;
        let result = async {
            self.enter_frame(&handle.frames).await?;
            if let Action::Fill(value) = action {
                self.reject_file_input_in_frame(handle).await?;
                let outcome = self
                    .client
                    .execute_script(FILL_JS, vec![json!({ ELEMENT_KEY: handle.id }), json!(value)])
                    .await?;
                return match outcome.as_str() {
                    Some(reason) => Err(reason.to_string()),
                    None => Ok(()),
                };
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
                        frame_dirty = true;
                        self.check_ancestor_blockers(&handle.frames, selector, x, y, vw, vh)
                            .await?;
                        frame_dirty = false;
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
        if frame_dirty {
            self.restore_active_frames().await?;
        } else {
            self.restore_frames(&handle.frames).await?;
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

    /// Screenshots one element inside its own frame, then returns to the caller's frame chain.
    pub async fn element_screenshot(
        &mut self,
        ref_map: &RefMap,
        selector: &str,
    ) -> Result<String, String> {
        let handle = self.element_handle(ref_map, selector).await?;
        let result = async {
            self.enter_frame(&handle.frames).await?;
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

    /// Writes `value` into the field literally, without key actions.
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

    /// Measures the element's bounding box in top-level viewport CSS coordinates, lifting boxes
    /// out of nested or scaled iframes and restoring the caller's frame chain afterwards.
    pub(crate) async fn bounding_box(
        &mut self,
        ref_map: &RefMap,
        selector: &str,
    ) -> Result<Value, String> {
        let handle = self.resolve(ref_map, selector).await?;
        let mut left_active_frames = false;
        let measured = self
            .measure_top_level_bounding_box(&handle, selector, &mut left_active_frames)
            .await
            .map_err(|error| match parse_ref(selector) {
                Some(ref_id) if is_stale(&error) => stale_ref(&ref_id),
                _ => error,
            });
        let restore = if left_active_frames {
            self.restore_active_frames().await
        } else {
            Ok(())
        };
        match (measured, restore) {
            (result, Ok(())) => result,
            (Ok(_), Err(restore)) => Err(restore),
            (Err(error), Err(restore)) => Err(format!(
                "{error} (also failed to restore browser context: {restore})"
            )),
        }
    }

    async fn measure_top_level_bounding_box(
        &mut self,
        handle: &ElementHandle,
        target: &str,
        left_active_frames: &mut bool,
    ) -> Result<Value, String> {
        let different_frame = handle.frames != self.active_frames;
        if different_frame || self.client.frames_dirty() {
            if different_frame {
                *left_active_frames = true;
            }
            self.enter_frame(&handle.frames).await?;
        }
        let probe_script = classic_bounding_box_probe_js();
        let local = self
            .client
            .execute_script(&probe_script, vec![json!({ ELEMENT_KEY: handle.id })])
            .await?;
        let (Some(mut x), Some(mut y), Some(mut width), Some(mut height)) = (
            local["x"].as_f64(),
            local["y"].as_f64(),
            local["width"].as_f64(),
            local["height"].as_f64(),
        ) else {
            return Err(format!("Could not get bounding box for: {target}"));
        };
        let has_box = local["hasBox"]
            .as_bool()
            .unwrap_or(width > 0.0 || height > 0.0);
        if handle.frames.is_empty() || !has_box {
            return Ok(json!({ "x": x, "y": y, "width": width, "height": height }));
        }
        let (Some(mut vw), Some(mut vh)) = (local["vw"].as_f64(), local["vh"].as_f64()) else {
            return Err(format!(
                "Could not map bounding box out of frame for: {target}"
            ));
        };
        let ancestor_script = ancestor_bounding_box_js();
        *left_active_frames = true;
        for frame_id in handle.frames.iter().rev() {
            self.client.switch_to_parent_frame().await?;
            let mapped = self
                .client
                .execute_script(
                    &ancestor_script,
                    vec![
                        json!({ ELEMENT_KEY: frame_id }),
                        json!(x),
                        json!(y),
                        json!(width),
                        json!(height),
                        json!(vw),
                        json!(vh),
                    ],
                )
                .await?;
            if let Some(reason) = mapped["error"].as_str() {
                return Err(format!(
                    "Could not map bounding box out of frame for {target}: {reason}"
                ));
            }
            let (Some(px), Some(py), Some(pw), Some(ph), Some(pvw), Some(pvh)) = (
                mapped["x"].as_f64(),
                mapped["y"].as_f64(),
                mapped["width"].as_f64(),
                mapped["height"].as_f64(),
                mapped["vw"].as_f64(),
                mapped["vh"].as_f64(),
            ) else {
                return Err(format!(
                    "Could not map bounding box out of frame for: {target}"
                ));
            };
            x = px;
            y = py;
            width = pw;
            height = ph;
            vw = pvw;
            vh = pvh;
        }
        Ok(json!({ "x": x, "y": y, "width": width, "height": height }))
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
            self.enter_frame(frames).await?;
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
            if self.client.switch_to_frame(None).await.is_err() {
                self.client.mark_dead();
            }
            self.active_frames.clear();
        } else {
            self.client.set_frames_dirty(false);
        }
        result
    }

    /// Restores the caller's frame chain when an earlier command may have been cancelled inside another frame.
    pub(super) async fn ensure_active_frames(&mut self) -> Result<(), String> {
        if self.client.frames_dirty() {
            self.restore_active_frames().await
        } else {
            Ok(())
        }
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
    let safari = owned_driver.as_ref().is_some_and(OwnedDriver::is_safari);
    let client = match WebDriverClient::new_session(endpoint, negotiated).await {
        Ok(client) => client,
        Err(error) if retry_without_bidi && error.rejects_bidi_capability() => {
            WebDriverClient::new_session(endpoint, capabilities)
                .await
                .map_err(|error| session_creation_error(error, safari))?
        }
        Err(error) => return Err(session_creation_error(error, safari)),
    };

    if let Some(target) = bidi_target(
        endpoint,
        client.negotiated_capabilities(),
        owned_driver.as_ref().is_some_and(OwnedDriver::owns_process),
    ) {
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

/// Reports a refused session, naming Safari's automation setting only when the
/// refusal came from the Safari this launch started.
fn session_creation_error(error: ProtocolError, safari: bool) -> String {
    if safari && error.is_remote_automation_disabled() {
        error_code::remote_automation_disabled()
    } else {
        error.to_string()
    }
}

/// Proves the socket is bound to the HTTP session, and that the core context events this daemon
/// relies on are subscribed, before it is handed out. No `session.new` is sent.
async fn bind_bidi(client: &BidiClient) -> Result<(), String> {
    let tree = client
        .send_timeout("browsingContext.getTree", json!({}), BIDI_GUARD_TIMEOUT)
        .await?;
    let Some(contexts) = tree.get("contexts").and_then(Value::as_array) else {
        return Err("the BiDi socket reported no browsing contexts".to_string());
    };
    client
        .send_timeout(
            "session.subscribe",
            json!({ "events": CORE_CONTEXT_EVENTS }),
            BIDI_GUARD_TIMEOUT,
        )
        .await?;
    if let Some(context) = contexts
        .first()
        .and_then(|ctx| ctx.get("context"))
        .and_then(Value::as_str)
    {
        client
            .send_timeout(
                "script.callFunction",
                json!({
                    "functionDeclaration": "() => true",
                    "target": { "context": context, "sandbox": "agent-browser" },
                    "awaitPromise": false,
                }),
                BIDI_GUARD_TIMEOUT,
            )
            .await?;
    }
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

/// The socket a session negotiated, pinned to the configured endpoint's host,
/// effective port, and transport security so an untrusted server cannot pivot
/// the daemon to another host or local port. A loopback endpoint may also pivot
/// to another loopback port for a driver it owns, or to a `/session` socket.
fn bidi_target(
    endpoint: &Endpoint,
    capabilities: &Value,
    allow_ephemeral_loopback_port: bool,
) -> Option<Url> {
    let raw = capabilities.get("webSocketUrl").and_then(Value::as_str)?;
    let target = endpoint.url().join(raw).ok()?;
    if !matches!(target.scheme(), "ws" | "wss")
        || !target.username().is_empty()
        || target.password().is_some()
    {
        return None;
    }
    let secure_endpoint = matches!(endpoint.url().scheme(), "https" | "wss");
    let secure_target = target.scheme() == "wss";
    if secure_endpoint != secure_target {
        return None;
    }
    if allow_ephemeral_loopback_port && is_loopback_url(endpoint.url()) {
        if !is_loopback_url(&target) {
            return None;
        }
    } else if !(is_loopback_url(endpoint.url())
        && is_loopback_url(&target)
        && crate::native::connect::is_bidi_session_url(target.as_str()))
    {
        let same_host = endpoint
            .url()
            .host_str()
            .zip(target.host_str())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
        if !same_host || endpoint.url().port_or_known_default() != target.port_or_known_default() {
            return None;
        }
    }
    Some(target)
}

/// Scrolls the target element into view and checks actionability and hit-test blockers.
fn click_preflight_js() -> String {
    let blocker = blocker_at_js();
    let actionability = actionability_js();
    format!(
        r#"
{DOM_ACCESS_JS}
const el = arguments[0];
if (get(el, 'localName') === 'option') return {{ elementClick: true }};
call(el, 'scrollIntoView', {{ block: 'center', inline: 'center', behavior: 'instant' }});
const rect = call(el, 'getClientRects')[0] || call(el, 'getBoundingClientRect');
const docEl = get(document, 'documentElement');
const vw = window.innerWidth || get(docEl, 'clientWidth');
const vh = window.innerHeight || get(docEl, 'clientHeight');
const left = Math.max(0, Math.min(rect.left, rect.right));
const right = Math.min(vw, Math.max(rect.left, rect.right));
const top = Math.max(0, Math.min(rect.top, rect.bottom));
const bottom = Math.min(vh, Math.max(rect.top, rect.bottom));
const inView = rect.width > 0 && rect.height > 0 && right > left && bottom > top;
const notActionable = {actionability};
const reason = notActionable(el, inView);
if (reason) return {{ reason }};
const x = Math.floor((left + right) / 2);
const y = Math.floor((top + bottom) / 2);
const blockerAt = {blocker};
const root = call(el, 'getRootNode');
const blocker = blockerAt(document, el, x, y, false)
    || (root && root !== document && get(root, 'elementFromPoint') ? blockerAt(root, el, x, y, false) : null);
return {{ blocker, x, y, vw, vh }};
"#
    )
}

/// Probes an element's frame-local bounding box and its frame viewport using prototype-safe DOM
/// accessors so form controls named after DOM properties cannot clobber the measurement.
pub(crate) fn classic_bounding_box_probe_js() -> String {
    format!(
        r#"
{DOM_ACCESS_JS}
const el = arguments[0];
const r = call(el, 'getBoundingClientRect');
if (!r) return null;
const rects = call(el, 'getClientRects');
const hasBox = rects ? rects.length > 0 : (r.width > 0 || r.height > 0);
const docEl = get(document, 'documentElement');
const vw = window.innerWidth || (docEl ? get(docEl, 'clientWidth') : 0);
const vh = window.innerHeight || (docEl ? get(docEl, 'clientHeight') : 0);
return {{ x: r.x, y: r.y, width: r.width, height: r.height, hasBox, vw, vh }};
"#
    )
}

/// Maps a bounding box from a child frame into the parent frame containing `arguments[0]`,
/// rejecting rotated, skewed, mirrored, 3D-transformed, or detached frames using the shared
/// BiDi frame transform math.
pub(crate) fn ancestor_bounding_box_js() -> String {
    let transform = crate::native::bidi::frame_transform::TRANSFORM_JS;
    format!(
        r#"
{DOM_ACCESS_JS}
{transform}
const [fe, x, y, width, height, vw, vh] = arguments;
const mapped = frameTransform(fe, {{ width: vw, height: vh }});
if (!mapped || mapped.error) {{
    return {{ error: (mapped && mapped.error) || 'the frame cannot be mapped' }};
}}
const docEl = get(document, 'documentElement');
const pvw = (mapped.viewport && mapped.viewport.width) || (docEl ? get(docEl, 'clientWidth') : 0);
const pvh = (mapped.viewport && mapped.viewport.height) || (docEl ? get(docEl, 'clientHeight') : 0);
return {{
    x: mapped.originX + x * mapped.scaleX,
    y: mapped.originY + y * mapped.scaleY,
    width: width * mapped.scaleX,
    height: height * mapped.scaleY,
    vw: pvw,
    vh: pvh,
}};
"#
    )
}

/// Maps a point from a child frame into the parent frame containing `arguments[0]` and checks blockers.
fn ancestor_blocker_js() -> String {
    let blocker = blocker_at_js();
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
const blockerAt = {blocker};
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
pub(crate) fn whole(value: f64) -> Result<i64, String> {
    let rounded = value.round();
    if !rounded.is_finite() || rounded < i64::MIN as f64 || rounded >= -(i64::MIN as f64) {
        return Err(format!("{value} is not a usable integer coordinate"));
    }
    Ok(rounded as i64)
}

/// Serializes a W3C pointer move with integer coordinates.
pub(crate) fn pointer_move(x: f64, y: f64, origin: Value, duration: u64) -> Result<Value, String> {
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
    format!("stale_ref: Stale ref @{ref_id}: the page changed since the snapshot. Run snapshot again and use a fresh ref.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::test_wire::{
        spawn_http, spawn_http_ws, spawn_scripted_http, spawn_ws, HttpReply, WsHandler,
    };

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

    fn endpoint(port: u16, headers: Vec<(String, String)>) -> Endpoint {
        Endpoint::parse(&port.to_string(), headers, Default::default()).unwrap()
    }

    fn session_reply(session_id: &str, capabilities: Value) -> HttpReply {
        HttpReply::json(
            json!({ "value": { "sessionId": session_id, "capabilities": capabilities } })
                .to_string(),
        )
    }

    fn safari_socket(url: String) -> HttpReply {
        session_reply(
            "s1",
            json!({ "browserName": "safari", "webSocketUrl": url }),
        )
    }

    fn bidi_reply(message: Value) -> Option<Value> {
        let result = match message["method"].as_str()? {
            "browsingContext.getTree" => json!({ "contexts": [] }),
            "session.subscribe" => json!({}),
            _ => return None,
        };
        Some(json!({ "type": "success", "id": message["id"], "result": result }))
    }

    /// The driver's answer decides the protocol: no socket capability keeps the HTTP session, and a
    /// driver that refuses the capability gets one retry and then a working HTTP session.
    #[tokio::test]
    async fn test_open_keeps_http_and_retries_a_rejected_bidi_capability() {
        let server = spawn_scripted_http([
            HttpReply::status("400 Bad Request", r#"{"value":{"error":"invalid argument","message":"unknown capability webSocketUrl"}}"#,
            ),
            session_reply("s2", json!({ "browserName": "safari" })),
        ]).await;

        let opened = open(
            &endpoint(server.port, Vec::new()),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        .unwrap();
        let Opened::Classic(session) = opened else {
            panic!("a refused socket must keep the HTTP session");
        };
        assert_eq!(session.session_key().unwrap(), "s2");

        let requests = server.requests();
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
        let server = spawn_scripted_http([
            HttpReply::status("500 Internal Server Error", r#"{"value":{"error":"session not created","message":"unknown capability: webSocketUrl"}}"#,
            ),
            session_reply("s2", json!({ "browserName": "safari" })),
        ]).await;

        let opened = open(
            &endpoint(server.port, Vec::new()),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        .unwrap();
        let Opened::Classic(session) = opened else {
            panic!("a refused socket must keep the HTTP session");
        };
        assert_eq!(session.session_key().unwrap(), "s2");

        let requests = server.requests();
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
        let server = spawn_scripted_http([HttpReply::status(
            "400 Bad Request",
            r#"{"value":{"error":"invalid argument","message":"unknown capability webSocketUrl"}}"#,
        )])
        .await;

        let error = match open(
            &endpoint(server.port, Vec::new()),
            json!({ "alwaysMatch": { "browserName": "safari", "webSocketUrl": true } }),
            None,
        )
        .await
        {
            Ok(_) => panic!("a refused socket must not open"),
            Err(error) => error,
        };
        assert!(error.contains("invalid argument"), "got: {error}");
        assert_eq!(server.requests().len(), 1);
    }

    /// Every caller arm reaches the driver in one request, in the caller's order with its own socket
    /// arm ahead of it, and an answer without a socket still opens a usable session.
    #[tokio::test]
    async fn test_open_keeps_every_arm_in_the_callers_order() {
        let server =
            spawn_scripted_http([session_reply("s1", json!({ "browserName": "safari" }))]).await;

        let opened = open(
            &endpoint(server.port, Vec::new()),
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

        let requests = server.requests();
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
        let server = spawn_scripted_http([HttpReply::status(
            "500 Internal Server Error",
            r#"{"value":{"error":"session not created","message":"browser crashed"}}"#,
        )])
        .await;

        let error = match open(
            &endpoint(server.port, Vec::new()),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        {
            Ok(_) => panic!("a failed session must not open"),
            Err(error) => error,
        };
        assert!(error.contains("session not created"), "got: {error}");
        assert_eq!(server.requests().len(), 1);
    }

    /// A negotiated socket on the endpoint's own origin carries the endpoint headers, is marked
    /// bound so no `session.new` is sent, and hands its teardown the HTTP session.
    #[tokio::test]
    async fn test_open_upgrades_to_a_bound_same_origin_bidi_socket() {
        let server = spawn_http_ws(
            |request| {
                let host = request.header("host").unwrap();
                safari_socket(format!("ws://{host}/session"))
            },
            |request| (request.path == "/session").then(|| Box::new(bidi_reply) as WsHandler),
        )
        .await;

        let opened = open(
            &endpoint(
                server.port,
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

        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/session");
        assert_eq!(requests[0].header("authorization"), Some("Bearer secret"));
        assert_eq!(requests[1].method, "GET");
        assert_eq!(requests[1].path, "/session");
        assert_eq!(requests[1].header("authorization"), Some("Bearer secret"));
        let messages = server.messages();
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

    /// An unowned endpoint advertising a different port must not be dialed, preventing
    /// SSRF into unrelated local or private services while keeping the Classic session alive.
    #[tokio::test]
    async fn test_open_refuses_cross_port_bidi_socket_from_unowned_endpoint() {
        let websocket = spawn_ws(bidi_reply).await;
        let server = spawn_scripted_http([safari_socket(format!(
            "ws://127.0.0.1:{}/devtools/browser/x",
            websocket.port
        ))])
        .await;

        let opened = open(
            &endpoint(
                server.port,
                vec![("authorization".to_string(), "Bearer secret".to_string())],
            ),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        .unwrap();
        assert!(matches!(opened, Opened::Classic(_)));

        let requests = server.requests();
        assert_eq!(requests[0].header("authorization"), Some("Bearer secret"));
        assert!(
            websocket.requests().is_empty(),
            "cross-port webSocketUrl from an unowned endpoint must never be dialed"
        );
    }

    /// A partial BiDi server that rejects sandbox realms falls back to its working Classic session.
    #[tokio::test]
    async fn test_open_falls_back_to_classic_when_bidi_lacks_sandbox_realms() {
        let no_sandbox = |message: Value| {
            let reply = match message["method"].as_str()? {
                "browsingContext.getTree" => json!({
                    "type": "success",
                    "id": message["id"],
                    "result": { "contexts": [{ "context": "ctx-1" }] }
                }),
                "session.subscribe" => json!({
                    "type": "success",
                    "id": message["id"],
                    "result": {}
                }),
                "script.callFunction" => json!({
                    "type": "error",
                    "id": message["id"],
                    "error": "unsupported operation",
                    "message": "Sandbox realms are not supported"
                }),
                _ => return None,
            };
            Some(reply)
        };
        let server = spawn_http_ws(
            |request| {
                let host = request.header("host").unwrap();
                safari_socket(format!("ws://{host}/session"))
            },
            move |request| (request.path == "/session").then(|| Box::new(no_sandbox) as WsHandler),
        )
        .await;

        let opened = open(
            &endpoint(server.port, Vec::new()),
            json!({ "browserName": "ladybird" }),
            None,
        )
        .await
        .unwrap();
        assert!(matches!(opened, Opened::Classic(_)));
        assert!(server
            .messages()
            .iter()
            .any(|m| m["method"] == "script.callFunction"));
    }

    /// A failed socket keeps the session the endpoint already created, so later commands still work.
    #[tokio::test]
    async fn test_open_falls_back_to_the_same_client_when_the_socket_fails() {
        let server = spawn_http(|request| match request.path.as_str() {
            "/session" => {
                let host = request.header("host").unwrap();
                safari_socket(format!("ws://{host}/socket"))
            }
            "/session/s1/title" => HttpReply::json(r#"{"value":"Example"}"#),
            _ => HttpReply::status("404 Not Found", ""),
        })
        .await;

        let opened = open(
            &endpoint(server.port, Vec::new()),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        .unwrap();
        let Opened::Classic(session) = opened else {
            panic!("a rejected socket must fall back to HTTP");
        };
        assert_eq!(session.get_title().await.unwrap(), "Example");

        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1].path, "/socket");
        assert_eq!(requests[2].path, "/session/s1/title");
    }

    /// Close deletes the session it opened exactly once, then forgets it.
    #[tokio::test]
    async fn test_close_deletes_the_opened_session_once() {
        let server = spawn_scripted_http([
            session_reply("s1", json!({})),
            HttpReply::json(r#"{"value":null}"#),
        ])
        .await;

        let opened = open(
            &endpoint(server.port, Vec::new()),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        .unwrap();
        let Opened::Classic(session) = opened else {
            panic!("no socket was offered");
        };
        session.close().await.unwrap();

        let requests = server.requests();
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
            &json!({ "webSocketUrl": "ws://grid.test:4444/session" }),
            false,
        )
        .is_none());
        assert!(bidi_target(&endpoint, &json!({ "browserName": "safari" }), false).is_none());

        let target = bidi_target(
            &endpoint,
            &json!({ "webSocketUrl": "wss://grid.test:4444/session" }),
            false,
        )
        .expect("a secure same-origin socket is allowed");
        assert_eq!(
            crate::native::connect::headers_on_origin(endpoint.url(), &target, endpoint.headers())
                .as_slice(),
            endpoint.headers()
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
        assert!(bidi_target(
            &endpoint,
            &json!({ "webSocketUrl": "wss://127.0.0.1:8080/internal" }),
            false,
        )
        .is_none());
        assert!(bidi_target(
            &endpoint,
            &json!({ "webSocketUrl": "wss://grid.test:5555/session" }),
            false,
        )
        .is_none());
        assert!(bidi_target(
            &endpoint,
            &json!({ "webSocketUrl": "wss://other.test:4444/session" }),
            false,
        )
        .is_none());

        let local = Endpoint::parse("4444", Vec::new(), Default::default()).unwrap();
        assert!(bidi_target(
            &local,
            &json!({ "webSocketUrl": "ws://127.0.0.1:59213/session" }),
            false,
        )
        .is_some());
        assert!(bidi_target(
            &local,
            &json!({ "webSocketUrl": "ws://127.0.0.1:59213/devtools/browser/x" }),
            false,
        )
        .is_none());
        assert!(bidi_target(
            &local,
            &json!({ "webSocketUrl": "ws://127.0.0.1:4444/session" }),
            false,
        )
        .is_some());
        assert!(bidi_target(
            &local,
            &json!({ "webSocketUrl": "ws://127.0.0.1:59213/session" }),
            true,
        )
        .is_some());
        assert!(bidi_target(
            &local,
            &json!({ "webSocketUrl": "ws://evil.test:59213/session" }),
            true,
        )
        .is_none());
    }

    /// The compile probe decides the form, so a driver that reports an unparseable body as `null`
    /// and one that reports it as an error both run the script as a function body, while a runtime
    /// error from a real expression is returned instead of being retried.
    #[tokio::test]
    async fn test_evaluate_probes_the_script_before_choosing_a_form() {
        let server = spawn_scripted_http([
            HttpReply::json(r#"{"value":true}"#),
            HttpReply::json(r#"{"value":2}"#),
            HttpReply::json(r#"{"value":"Title"}"#),
            HttpReply::json(r#"{"value":null}"#),
            HttpReply::json(r#"{"value":42}"#),
            HttpReply::status("500 Internal Server Error", r#"{"value":{"error":"javascript error","message":"Unexpected keyword 'const'"}}"#,
            ),
            HttpReply::json(r#"{"value":1}"#),
            HttpReply::json(r#"{"value":true}"#),
            HttpReply::status("500 Internal Server Error", r#"{"value":{"error":"javascript error","message":"ReferenceError: missing is not defined"}}"#,
            ),
        ]).await;

        let backend = WebDriverSession::new(WebDriverClient::new_stub_with_session(
            server.port,
            "s1".into(),
        ));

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

        let reqs = server.requests();
        assert_eq!(reqs.len(), 9);
        let script = |index: usize| reqs[index].body["script"].as_str().unwrap().to_string();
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
        let server = spawn_scripted_http([
            HttpReply::json(r#"{"value":null}"#),
            HttpReply::json(r#"{"value":{"nodes":[[-1,"RootWebArea","",{"element-6066-11e4-a52e-4f735466cecf":"doc-top"}],[0,"Iframe","",{"element-6066-11e4-a52e-4f735466cecf":"frame-1"}]],"doc":{"element-6066-11e4-a52e-4f735466cecf":"doc-top"}}}"#),
            HttpReply::json(r#"{"value":null}"#),
            HttpReply::json(r#"{"value":{"nodes":[[-1,"RootWebArea","",{"element-6066-11e4-a52e-4f735466cecf":"doc-child"}],[0,"button","Go",{"element-6066-11e4-a52e-4f735466cecf":"btn-1"}]],"doc":{"element-6066-11e4-a52e-4f735466cecf":"doc-child"}}}"#),
            HttpReply::json(r#"{"value":null}"#),
            HttpReply::json(r#"{"value":null}"#),
            HttpReply::json(r#"{"value":{"doc":{"element-6066-11e4-a52e-4f735466cecf":"doc-top"},"url":"https://example.test/"}}"#),
        ]).await;

        let mut backend = WebDriverSession::new(WebDriverClient::new_stub_with_session(
            server.port,
            "s1".into(),
        ));
        let options = crate::native::snapshot::SnapshotOptions {
            selector: None,
            interactive: false,
            compact: false,
            depth: None,
            urls: false,
        };
        let (tree, url) = backend
            .snapshot(&options, &RefMap::new(), &mut RefMap::new())
            .await
            .unwrap();

        assert_eq!(url, "https://example.test/");
        assert!(tree.tree.contains("Go"), "got: {}", tree.tree);

        let reqs = server.requests();
        assert_eq!(reqs.len(), 7);
        assert_eq!(reqs[0].path, "/session/s1/frame");
        assert_eq!(reqs[0].body["id"], Value::Null);
        assert_eq!(reqs[2].path, "/session/s1/frame");
        assert_eq!(reqs[2].body["id"][KEY], "frame-1");
        assert!(
            reqs[3].path.contains("/execute/sync"),
            "the walker must run in the frame the driver entered, not after a reset: {:?}",
            reqs.iter().map(|r| r.path.as_str()).collect::<Vec<_>>()
        );
        assert_eq!(reqs[4].path, "/session/s1/frame/parent");
        assert!(reqs[6].body["script"]
            .as_str()
            .unwrap()
            .contains("location.href"));
    }

    /// Covered elements return an intercepted-click error instead of dispatching pointer actions.
    #[tokio::test]
    async fn test_click_rejects_covered_element_before_actions() {
        let server = spawn_scripted_http([
            HttpReply::json(r#"{"value":{"element-6066-11e4-a52e-4f735466cecf":"el-1"}}"#),
            HttpReply::json(r#"{"value":null}"#),
            HttpReply::json(r#"{"value":{"blocker":"div#modal"}}"#),
        ])
        .await;

        let mut backend = WebDriverSession::new(WebDriverClient::new_stub_with_session(
            server.port,
            "s1".into(),
        ));
        let err = backend
            .click(&RefMap::new(), "#btn")
            .await
            .expect_err("covered element click must fail");
        assert!(err.contains("covered by <div#modal>"), "got: {err}");

        let reqs = server.requests();
        assert_eq!(reqs.len(), 3);
        assert!(
            reqs[1].path.contains("/frame"),
            "enter must start from the top"
        );
        assert!(reqs[2].path.contains("/execute/sync"));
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

    #[tokio::test]
    async fn type_and_fill_reject_file_inputs_before_sending_keys() {
        let server = spawn_http(|request| match request.path.as_str() {
            "/session/s1/element" => {
                HttpReply::json(json!({ "value": { ELEMENT_KEY: "file-el" } }).to_string())
            }
            "/session/s1/execute/sync" => HttpReply::json(json!({ "value": true }).to_string()),
            _ => HttpReply::json(json!({ "value": null }).to_string()),
        })
        .await;
        let mut session = WebDriverSession::new(WebDriverClient::new_stub_with_session(
            server.port,
            "s1".to_string(),
        ));
        let ref_map = RefMap::new();

        let type_err = session
            .send_keys_to(&ref_map, "input[type=file]", "/etc/passwd")
            .await
            .unwrap_err();
        assert!(type_err.contains("upload"), "{type_err}");

        let fill_err = session
            .fill(&ref_map, "input[type=file]", "/etc/passwd")
            .await
            .unwrap_err();
        assert!(fill_err.contains("upload"), "{fill_err}");

        let paths: Vec<String> = server.requests().into_iter().map(|r| r.path).collect();
        assert!(
            !paths
                .iter()
                .any(|p| p.ends_with("/value") || p.ends_with("/clear")),
            "file input must be rejected before clear/value: {paths:?}"
        );
    }

    /// Text entry must fail before typing when the element refuses focus, rather than falling
    /// back to key actions.
    #[tokio::test]
    async fn type_fails_without_actions_when_focus_is_refused() {
        let server = spawn_http(|request| match request.path.as_str() {
            "/session/s1/element" => {
                HttpReply::json(json!({ "value": { ELEMENT_KEY: "el-1" } }).to_string())
            }
            "/session/s1/execute/sync" => {
                if request.body["script"]
                    .as_str()
                    .is_some_and(|s| s.contains("localName === 'input' && arguments[0].type"))
                {
                    HttpReply::json(json!({ "value": false }).to_string())
                } else {
                    HttpReply::json(
                        json!({ "value": "Element could not receive focus" }).to_string(),
                    )
                }
            }
            _ => HttpReply::json(json!({ "value": null }).to_string()),
        })
        .await;
        let mut session = WebDriverSession::new(WebDriverClient::new_stub_with_session(
            server.port,
            "s1".to_string(),
        ));
        let ref_map = RefMap::new();

        let err = session
            .send_keys_to(&ref_map, "#field", "hi")
            .await
            .unwrap_err();
        assert!(err.contains("could not receive focus"), "{err}");

        let paths: Vec<String> = server.requests().into_iter().map(|r| r.path).collect();
        assert!(
            !paths.iter().any(|p| p == "/session/s1/actions"),
            "refused focus must stop before key actions: {paths:?}"
        );
    }

    /// Fill writes the value literally through the fill script, keeping tabs and newlines intact
    /// and never using the element value endpoint or key actions.
    #[tokio::test]
    async fn fill_writes_literal_text_without_value_or_key_actions() {
        let server = spawn_http(|request| match request.path.as_str() {
            "/session/s1/element" => {
                HttpReply::json(json!({ "value": { ELEMENT_KEY: "el-1" } }).to_string())
            }
            "/session/s1/execute/sync" => {
                let script = request.body["script"].as_str().unwrap_or_default();
                let value = if script == IS_FILE_INPUT_JS {
                    json!(false)
                } else {
                    Value::Null
                };
                HttpReply::json(json!({ "value": value }).to_string())
            }
            _ => HttpReply::json(json!({ "value": null }).to_string()),
        })
        .await;
        let mut session = WebDriverSession::new(WebDriverClient::new_stub_with_session(
            server.port,
            "s1".to_string(),
        ));
        let ref_map = RefMap::new();

        session.fill(&ref_map, "#field", "a\tb\nc").await.unwrap();

        let requests = server.requests();
        assert!(
            requests.iter().any(|request| {
                request.path == "/session/s1/execute/sync"
                    && request.body["script"].as_str() == Some(FILL_JS)
                    && request.body["args"][1] == json!("a\tb\nc")
            }),
            "fill must send the literal text to the fill script"
        );
        let paths: Vec<String> = requests.into_iter().map(|r| r.path).collect();
        assert!(
            !paths
                .iter()
                .any(|p| p.ends_with("/value") || p.ends_with("/clear")),
            "fill must not use the element value endpoint: {paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p == "/session/s1/actions"),
            "fill must not dispatch key actions: {paths:?}"
        );
    }

    /// A driver that negotiated iOS capabilities reads as Appium XCUITest, while a Chrome session
    /// on the same path does not.
    #[tokio::test]
    async fn test_ios_appium_detection_reads_negotiated_capabilities() {
        let ios = spawn_scripted_http([session_reply(
            "s1",
            json!({ "platformName": "iOS", "browserName": "safari" }),
        )])
        .await;
        let opened = open(
            &endpoint(ios.port, Vec::new()),
            json!({ "browserName": "safari" }),
            None,
        )
        .await
        .unwrap();
        let Opened::Classic(session) = opened else {
            panic!("no socket was offered");
        };
        assert!(session.is_ios_appium());

        let chrome =
            spawn_scripted_http([session_reply("s1", json!({ "browserName": "chrome" }))]).await;
        let opened = open(
            &endpoint(chrome.port, Vec::new()),
            json!({ "browserName": "chrome" }),
            None,
        )
        .await
        .unwrap();
        let Opened::Classic(session) = opened else {
            panic!("no socket was offered");
        };
        assert!(!session.is_ios_appium());
    }

    #[tokio::test]
    async fn an_automation_refusal_is_coded_only_for_safari() {
        let server = spawn_http(|_| {
            HttpReply::status(
                "500 Internal Server Error",
                r#"{"value":{"error":"session not created","message":"Could not create a session: You must enable the 'Allow Remote Automation' option in Safari's Develop menu to control Safari via WebDriver.","stacktrace":""}}"#,
            )
        })
        .await;
        let error = WebDriverClient::new_session(&endpoint(server.port, Vec::new()), json!({}))
            .await
            .err()
            .expect("a refused session must fail");

        assert!(session_creation_error(error.clone(), true).contains("remote_automation_disabled"));
        assert!(!session_creation_error(error, false).contains("remote_automation_disabled"));
    }

    #[tokio::test]
    async fn bounding_box_lifts_nested_iframe_rect_and_skips_redundant_frame_switches() {
        let ancestor_js = ancestor_bounding_box_js();
        let server = spawn_http(move |request| match request.path.as_str() {
            "/session/s1/element" => {
                let value = request.body["value"].as_str().unwrap_or_default();
                let id = match value {
                    "#top" => "el-top",
                    "#hidden" => "el-hidden",
                    _ => "el-btn",
                };
                HttpReply::json(json!({ "value": { ELEMENT_KEY: id } }).to_string())
            }
            "/session/s1/frame" | "/session/s1/frame/parent" => {
                HttpReply::json(json!({ "value": null }).to_string())
            }
            "/session/s1/execute/sync" => {
                let script = request.body["script"].as_str().unwrap_or_default();
                let target_id = request.body["args"][0][ELEMENT_KEY]
                    .as_str()
                    .unwrap_or_default();
                let value = if script == ancestor_js {
                    let x = request.body["args"][1].as_f64().unwrap();
                    let y = request.body["args"][2].as_f64().unwrap();
                    let w = request.body["args"][3].as_f64().unwrap();
                    let h = request.body["args"][4].as_f64().unwrap();
                    match target_id {
                        // Inner frame at (32, 22) in outer, scale 1x
                        "frame-inner" => json!({
                            "x": 32.0 + x,
                            "y": 22.0 + y,
                            "width": w,
                            "height": h,
                            "vw": 320.0,
                            "vh": 140.0
                        }),
                        // Outer frame at (105, 655) in top, scale 2x
                        "frame-outer" => json!({
                            "x": 105.0 + x * 2.0,
                            "y": 655.0 + y * 2.0,
                            "width": w * 2.0,
                            "height": h * 2.0,
                            "vw": 1280.0,
                            "vh": 720.0
                        }),
                        _ => Value::Null,
                    }
                } else if target_id == "el-top" {
                    json!({ "x": 30.0, "y": 20.0, "width": 80.0, "height": 30.0, "hasBox": true, "vw": 1280.0, "vh": 720.0 })
                } else if target_id == "el-hidden" {
                    json!({ "x": 0.0, "y": 0.0, "width": 0.0, "height": 0.0, "hasBox": false, "vw": 250.0, "vh": 80.0 })
                } else {
                    json!({ "x": 12.0, "y": 8.0, "width": 90.0, "height": 24.0, "hasBox": true, "vw": 250.0, "vh": 80.0 })
                };
                HttpReply::json(json!({ "value": value }).to_string())
            }
            _ => HttpReply::json(json!({ "value": null }).to_string()),
        })
        .await;

        let mut session = WebDriverSession::new(WebDriverClient::new_stub_with_session(
            server.port,
            "s1".to_string(),
        ));
        let ref_map = RefMap::new();

        // 1. Top-level element with no active frames performs zero /frame or /frame/parent calls.
        let top = session.bounding_box(&ref_map, "#top").await.unwrap();
        assert_eq!(
            top,
            json!({ "x": 30.0, "y": 20.0, "width": 80.0, "height": 30.0 })
        );
        assert_eq!(
            server
                .requests()
                .iter()
                .filter(|r| r.path == "/session/s1/frame" || r.path == "/session/s1/frame/parent")
                .count(),
            0,
            "top-level bounding_box with clean empty active_frames must not switch frames"
        );

        // 2. Hidden element inside the already-active frame chain performs zero /frame/parent or extra restore switches.
        session.active_frames = vec!["frame-outer".to_string(), "frame-inner".to_string()];
        let before_hidden = server.requests().len();
        let hidden = session.bounding_box(&ref_map, "#hidden").await.unwrap();
        assert_eq!(
            hidden,
            json!({ "x": 0.0, "y": 0.0, "width": 0.0, "height": 0.0 })
        );
        let hidden_reqs = &server.requests()[before_hidden..];
        assert_eq!(
            hidden_reqs
                .iter()
                .filter(|r| r.path == "/session/s1/frame/parent")
                .count(),
            0
        );
        // resolve() restores active_frames once (null + outer + inner = 3); measure + post-measure add 0.
        assert_eq!(
            hidden_reqs
                .iter()
                .filter(|r| r.path == "/session/s1/frame")
                .count(),
            3,
            "hidden element in active frame must not re-enter or re-restore frames"
        );

        // 3. Laid-out element inside nested frames walks up two parents and restores active_frames.
        let before_lifted = server.requests().len();
        let lifted = session.bounding_box(&ref_map, "#btn").await.unwrap();
        assert_eq!(
            lifted,
            json!({ "x": 193.0, "y": 715.0, "width": 180.0, "height": 48.0 })
        );
        let lifted_reqs = &server.requests()[before_lifted..];
        assert_eq!(
            lifted_reqs
                .iter()
                .filter(|r| r.path == "/session/s1/frame/parent")
                .count(),
            2
        );
        assert_eq!(
            session.active_frames,
            vec!["frame-outer".to_string(), "frame-inner".to_string()]
        );
        let last_frame_enter = lifted_reqs
            .iter()
            .rfind(|r| r.path == "/session/s1/frame")
            .expect("must restore active frame chain");
        assert_eq!(
            last_frame_enter.body["id"][ELEMENT_KEY],
            json!("frame-inner")
        );
    }

    #[tokio::test]
    async fn bounding_box_preserves_both_measure_and_restore_errors() {
        let ancestor_js = ancestor_bounding_box_js();
        let frame_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let frame_calls_srv = std::sync::Arc::clone(&frame_calls);
        let server = spawn_http(move |request| match request.path.as_str() {
            "/session/s1/element" => {
                HttpReply::json(json!({ "value": { ELEMENT_KEY: "el-btn" } }).to_string())
            }
            "/session/s1/frame" => {
                let n = frame_calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // First two /frame calls are resolve()'s restore (null, frame-outer).
                // Subsequent calls happen during post-error restore_active_frames().
                if n >= 2 && request.body["id"] != Value::Null {
                    HttpReply::status(
                        "400 Bad Request",
                        r#"{"value":{"error":"no such frame","message":"frame detached during restore"}}"#,
                    )
                } else {
                    HttpReply::json(json!({ "value": null }).to_string())
                }
            }
            "/session/s1/frame/parent" => HttpReply::json(json!({ "value": null }).to_string()),
            "/session/s1/execute/sync" => {
                let script = request.body["script"].as_str().unwrap_or_default();
                let value = if script == ancestor_js {
                    json!({ "error": "the frame is rotated, skewed or mirrored" })
                } else {
                    json!({ "x": 12.0, "y": 8.0, "width": 90.0, "height": 24.0, "hasBox": true, "vw": 250.0, "vh": 80.0 })
                };
                HttpReply::json(json!({ "value": value }).to_string())
            }
            _ => HttpReply::json(json!({ "value": null }).to_string()),
        })
        .await;

        let mut session = WebDriverSession::new(WebDriverClient::new_stub_with_session(
            server.port,
            "s1".to_string(),
        ));
        session.active_frames = vec!["frame-outer".to_string()];
        let ref_map = RefMap::new();

        let err = session.bounding_box(&ref_map, "#btn").await.unwrap_err();
        assert!(
            err.contains("the frame is rotated, skewed or mirrored"),
            "must preserve primary transform refusal: {err}"
        );
        assert!(
            err.contains("also failed to restore browser context"),
            "must also preserve restore failure: {err}"
        );
        assert!(
            err.contains("frame detached during restore"),
            "must include restore error details: {err}"
        );
    }
}
