//! The browsing contexts Firefox reports: tabs, popups and frames, the tab each belongs to, the
//! cookie jar each uses and the one commands act on.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::native::tab_binding;

const DEFAULT_USER_CONTEXT: &str = "default";

/// A top-level browsing context.
#[derive(Debug, Clone, PartialEq)]
pub struct Tab {
    /// Stable `t<N>` number, assigned on first sight and never reused.
    pub id: u32,
    pub label: Option<String>,
    /// BiDi user context, the cookie jar Firefox reports for this tab.
    pub user_context: String,
    /// The tab that opened this one as a popup.
    opener: Option<String>,
    /// Last URL reported for this tab, used for `tab_gone` diagnostics.
    url: String,
}

#[derive(Debug, Clone)]
enum Node {
    Tab(Tab),
    Frame { parent: String },
}

/// Strict session-to-tab pin state.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PinState {
    Off,
    Unbound,
    Bound(String),
    Gone { context: String, last_url: String },
}

/// A pin taken from one registry, so the registry that replaces it after a reconnect keeps the
/// session on the same tab. Keep the two cases apart: a pin that held a live tab may follow that
/// context id into the rebuilt tree, while a pin that had already reported its tab gone stays
/// gone even if the id shows up again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinSnapshot {
    /// The pin held this tab, which the earlier registry saw open.
    Bound {
        context: String,
        /// Last URL of that tab, sanitized, reported by `tab_gone` if the reattach lost it.
        last_url: String,
    },
    /// The pin had already reported this tab gone.
    Gone { context: String, last_url: String },
}

/// Contexts that left the tree.
#[derive(Debug, Default)]
pub struct Removed {
    /// Every context that is gone, nested ones included.
    pub contexts: HashSet<String>,
    /// True when the active context was among them, so another one took over.
    pub active_changed: bool,
    /// True when the active top-level tab changed, excluding frame-only fallback.
    pub active_tab_changed: bool,
}

/// Every browsing context of one Firefox session. All questions about tab ownership, cookie
/// jars and the active context are answered here and nowhere else.
#[derive(Debug, Clone)]
pub struct Contexts {
    nodes: HashMap<String, Node>,
    active: String,
    next_tab: u32,
    owned_user_contexts: HashSet<String>,
    pin: PinState,
    follow_opened_tabs: bool,
    opened_in_background: Vec<u32>,
}

impl Default for Contexts {
    fn default() -> Self {
        Self {
            nodes: HashMap::new(),
            active: String::new(),
            next_tab: 1,
            owned_user_contexts: HashSet::new(),
            pin: PinState::Off,
            follow_opened_tabs: false,
            opened_in_background: Vec::new(),
        }
    }
}

impl Contexts {
    /// Builds the registry from a full `browsingContext.getTree` reply with its first tab active.
    pub fn from_tree(tree: &Value) -> Result<Self, String> {
        let mut contexts = Self {
            active: tree["contexts"][0]["context"]
                .as_str()
                .ok_or("Firefox reported no browsing context")?
                .to_string(),
            ..Self::default()
        };
        contexts.sync(tree);
        contexts.opened_in_background.clear();
        Ok(contexts)
    }

    /// Sets whether a popup opened by the active tab becomes active when recorded.
    pub fn set_follow_opened_tabs(&mut self, follow: bool) {
        self.follow_opened_tabs = follow;
    }

    /// True when popups opened by the active tab may become active.
    pub fn follow_opened_tabs(&self) -> bool {
        self.follow_opened_tabs
    }

    /// Drains tab ids registered in the background since the last check.
    pub fn take_background_tabs(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.opened_in_background)
    }

    /// Enables or disables strict tab pinning. Enabling binds the active tab immediately and
    /// preserves an existing `tab_gone` state; disabling clears `tab_gone` and restores a live tab.
    pub fn set_pin(&mut self, on: bool) {
        if on {
            match &self.pin {
                PinState::Bound(_) | PinState::Gone { .. } => {}
                PinState::Off | PinState::Unbound => {
                    self.pin = match self.tab_of(&self.active).map(str::to_string) {
                        Some(tab) => PinState::Bound(tab),
                        None => PinState::Unbound,
                    };
                }
            }
        } else {
            self.pin = PinState::Off;
            if !self.nodes.contains_key(&self.active) {
                self.active = self
                    .tabs()
                    .min_by_key(|(_, tab)| tab.id)
                    .map(|(context, _)| context.to_string())
                    .unwrap_or_default();
            }
        }
    }

    /// True when strict tab pinning is active on this registry.
    #[cfg(test)]
    pub fn pinned(&self) -> bool {
        !matches!(self.pin, PinState::Off)
    }

    /// The context the pin holds the session to, which `pinned()` alone does not prove: it is
    /// also true for a pin that found no tab to bind. `None` once that tab is gone.
    pub fn pinned_context(&self) -> Option<&str> {
        match &self.pin {
            PinState::Bound(tab) => Some(tab.as_str()),
            PinState::Off | PinState::Unbound | PinState::Gone { .. } => None,
        }
    }

    /// Context id and sanitized last URL once a pinned tab has been destroyed.
    pub fn pinned_gone(&self) -> Option<(&str, &str)> {
        match &self.pin {
            PinState::Gone { context, last_url } => Some((context.as_str(), last_url.as_str())),
            PinState::Off | PinState::Unbound | PinState::Bound(_) => None,
        }
    }

    /// The pin this registry holds, for the registry that replaces it after a reconnect. `None`
    /// when no tab is bound: a pin that found nothing to bind is applied afresh.
    pub fn pin_snapshot(&self) -> Option<PinSnapshot> {
        match &self.pin {
            PinState::Bound(tab) => Some(PinSnapshot::Bound {
                context: tab.clone(),
                last_url: tab_binding::sanitize_url(
                    self.tab(tab)
                        .map(|tab| tab.url.as_str())
                        .unwrap_or_default(),
                ),
            }),
            PinState::Gone { context, last_url } => Some(PinSnapshot::Gone {
                context: context.clone(),
                last_url: last_url.clone(),
            }),
            PinState::Off | PinState::Unbound => None,
        }
    }

    /// Keeps a pin from the registry this one replaced on its own tab. A pin that held a live tab
    /// follows that context id only while the rebuilt tree still reports it as a top-level tab:
    /// an id the browser now uses for a frame, or no longer has, becomes `tab_gone` rather than a
    /// pin on whatever tab is active now. A pin that was already gone stays gone, even if the
    /// browser hands the id out again.
    pub fn restore_pin(&mut self, snapshot: PinSnapshot) {
        self.pin = match snapshot {
            PinSnapshot::Gone { context, last_url } => {
                self.active.clear();
                PinState::Gone { context, last_url }
            }
            PinSnapshot::Bound { context, .. }
                if matches!(self.nodes.get(&context), Some(Node::Tab(_))) =>
            {
                self.active = context.clone();
                PinState::Bound(context)
            }
            PinSnapshot::Bound { context, last_url } => {
                self.active.clear();
                PinState::Gone { context, last_url }
            }
        };
    }

    /// Updates the last known URL for the tab `context` belongs to.
    pub fn set_url(&mut self, context: &str, url: &str) {
        if url.is_empty() {
            return;
        }
        let Some(tab) = self.tab_of(context).map(str::to_string) else {
            return;
        };
        if let Some(Node::Tab(tab)) = self.nodes.get_mut(&tab) {
            tab.url = url.to_string();
        }
    }

    /// Records one `browsingContext.Info`, a `getTree` entry or a `contextCreated` event, along
    /// with the contexts nested in it. Returns true when it became the active context: no open
    /// tab was active, or a popup the active tab just opened while `follow_opened_tabs` is enabled
    /// and the session is not pinned. While pinned to a bound or gone tab, discovered tabs and
    /// popups are recorded without taking over.
    pub fn record(&mut self, info: &Value) -> bool {
        let context = info["context"].as_str().unwrap_or_default();
        let known = self.nodes.contains_key(context);
        self.record_under(info, None);
        let adopt_allowed = match &self.pin {
            PinState::Off => true,
            PinState::Unbound => self.active.is_empty(),
            PinState::Bound(_) | PinState::Gone { .. } => false,
        };
        let adopted = adopt_allowed
            && match self.nodes.get(context) {
                Some(Node::Tab(tab)) => {
                    !self.nodes.contains_key(&self.active)
                        || (self.follow_opened_tabs
                            && !known
                            && tab.opener.as_deref() == Some(self.active_tab()))
                }
                _ => false,
            };
        if adopted {
            self.activate(context);
        } else if !known {
            if let Some(Node::Tab(tab)) = self.nodes.get(context) {
                self.opened_in_background.push(tab.id);
            }
        }
        adopted
    }

    fn record_under(&mut self, info: &Value, parent: Option<&str>) {
        let Some(context) = info["context"].as_str() else {
            return;
        };
        match info["parent"].as_str().or(parent) {
            Some(parent) => {
                if !self.record_frame(context, parent) {
                    return;
                }
            }
            None => {
                let user_context = info["userContext"]
                    .as_str()
                    .unwrap_or(DEFAULT_USER_CONTEXT)
                    .to_string();
                let url = info["url"].as_str();
                if let Some(Node::Tab(tab)) = self.nodes.get_mut(context) {
                    tab.user_context = user_context;
                    if let Some(url) = url.filter(|u| !u.is_empty()) {
                        tab.url = url.to_string();
                    }
                } else {
                    let id = self.next_tab;
                    self.next_tab += 1;
                    let opener = info["originalOpener"]
                        .as_str()
                        .and_then(|opener| self.tab_of(opener))
                        .map(str::to_string);
                    self.nodes.insert(
                        context.to_string(),
                        Node::Tab(Tab {
                            id,
                            label: None,
                            user_context,
                            opener,
                            url: url.unwrap_or_default().to_string(),
                        }),
                    );
                }
            }
        }
        for child in info["children"].as_array().into_iter().flatten() {
            self.record_under(child, Some(context));
        }
    }

    /// Records `context` as a frame under `parent`, refusing a relationship that would make it its
    /// own ancestor or replace a known tab.
    fn record_frame(&mut self, context: &str, parent: &str) -> bool {
        if matches!(self.nodes.get(context), Some(Node::Tab(_)))
            || self.ancestors(parent).any(|ancestor| ancestor == context)
        {
            return false;
        }
        self.nodes.insert(
            context.to_string(),
            Node::Frame {
                parent: parent.to_string(),
            },
        );
        true
    }

    /// Applies a `contextCreated` or `contextDestroyed` event, reporting the contexts that left
    /// the tree and whether the active context changed.
    pub fn apply(&mut self, event: &Value) -> Removed {
        let params = &event["params"];
        match event["method"].as_str() {
            Some("browsingContext.contextCreated") => {
                let previous_tab = self.active_tab_id();
                let active_changed = self.record(params);
                let active_tab_changed = active_changed
                    && previous_tab.is_some()
                    && self.active_tab_id() != previous_tab;
                Removed {
                    contexts: HashSet::new(),
                    active_changed,
                    active_tab_changed,
                }
            }
            Some("browsingContext.contextDestroyed") => {
                self.remove(params["context"].as_str().unwrap_or_default())
            }
            _ => Removed::default(),
        }
    }

    /// Replaces what is known with a full `browsingContext.getTree` reply and reports the
    /// contexts that are no longer there.
    pub fn sync(&mut self, tree: &Value) -> Removed {
        fn ids(infos: &Value, seen: &mut HashSet<String>) {
            for info in infos.as_array().into_iter().flatten() {
                if let Some(context) = info["context"].as_str() {
                    seen.insert(context.to_string());
                }
                ids(&info["children"], seen);
            }
        }
        let mut seen = HashSet::new();
        ids(&tree["contexts"], &mut seen);
        let previous_tab = self.active_tab_id();
        let mut adopted = false;
        for info in tree["contexts"].as_array().into_iter().flatten() {
            adopted |= self.record(info);
        }
        let gone = self
            .nodes
            .keys()
            .filter(|context| !seen.contains(*context))
            .cloned()
            .collect();
        let mut removed = self.drop_contexts(gone);
        removed.active_changed |= adopted;
        removed.active_tab_changed |=
            previous_tab.is_some() && self.active_tab_id() != previous_tab;
        removed
    }

    /// Drops `context` and everything nested in it.
    pub fn remove(&mut self, context: &str) -> Removed {
        let gone = self
            .nodes
            .keys()
            .filter(|id| self.ancestors(id).any(|ancestor| ancestor == context))
            .cloned()
            .collect();
        self.drop_contexts(gone)
    }

    fn drop_contexts(&mut self, gone: HashSet<String>) -> Removed {
        if gone.is_empty() {
            return Removed::default();
        }
        let previous_tab = self.active_tab_id();
        let active_tab = self.active_tab().to_string();
        let opener = self.tab(&active_tab).and_then(|tab| tab.opener.clone());
        let bound_before = match &self.pin {
            PinState::Bound(tab) => Some((
                tab.clone(),
                self.tab(tab).map(|t| t.url.clone()).unwrap_or_default(),
            )),
            PinState::Off | PinState::Unbound | PinState::Gone { .. } => None,
        };
        let removed_tab_ids: HashSet<u32> = gone
            .iter()
            .filter_map(|context| match self.nodes.get(context) {
                Some(Node::Tab(tab)) => Some(tab.id),
                _ => None,
            })
            .collect();
        if !removed_tab_ids.is_empty() {
            self.opened_in_background
                .retain(|id| !removed_tab_ids.contains(id));
        }
        self.nodes.retain(|context, _| !gone.contains(context));
        let bound_removed = bound_before
            .as_ref()
            .is_some_and(|(bound, _)| gone.contains(bound));
        let active_changed = gone.contains(&self.active) || bound_removed;
        if active_changed {
            match (&self.pin, bound_before) {
                (PinState::Off, _) => {
                    self.active = [Some(active_tab), opener]
                        .into_iter()
                        .flatten()
                        .find(|context| self.nodes.contains_key(context))
                        .or_else(|| {
                            self.tabs()
                                .min_by_key(|(_, tab)| tab.id)
                                .map(|(context, _)| context.to_string())
                        })
                        .unwrap_or_default();
                }
                (PinState::Bound(bound), _) if !bound_removed && self.nodes.contains_key(bound) => {
                    self.active = bound.clone();
                }
                (PinState::Bound(_), Some((bound, url))) => {
                    self.pin = PinState::Gone {
                        context: bound,
                        last_url: tab_binding::sanitize_url(&url),
                    };
                    self.active.clear();
                }
                (PinState::Bound(_), None)
                | (PinState::Unbound, _)
                | (PinState::Gone { .. }, _) => {
                    self.active.clear();
                }
            }
        }
        let active_tab_changed =
            active_changed && previous_tab.is_some() && self.active_tab_id() != previous_tab;
        Removed {
            contexts: gone,
            active_changed,
            active_tab_changed,
        }
    }

    /// `context` followed by its parent chain up to its tab, at most one step per recorded node so
    /// a malformed graph ends the walk.
    fn ancestors<'a>(&'a self, context: &'a str) -> impl Iterator<Item = &'a str> {
        std::iter::successors(Some(context), |context| match self.nodes.get(*context)? {
            Node::Frame { parent } => Some(parent.as_str()),
            Node::Tab(_) => None,
        })
        .take(self.nodes.len() + 1)
    }

    /// The context commands act on, or empty while a pinned tab is gone.
    pub fn active(&self) -> &str {
        &self.active
    }

    /// The tab that holds the active context.
    pub fn active_tab(&self) -> &str {
        self.tab_of(&self.active).unwrap_or(&self.active)
    }

    /// Numeric `t<N>` id of the active tab, or `None` when no tab is active.
    pub fn active_tab_id(&self) -> Option<u32> {
        self.tab(self.active_tab()).map(|tab| tab.id)
    }

    /// Whether a tab with numeric `t<N>` id is currently open.
    pub fn has_tab_id(&self, tab_id: u32) -> bool {
        self.tabs().any(|(_, tab)| tab.id == tab_id)
    }

    /// Makes `context` the one commands act on. While pinned, explicitly rebinds the pin to
    /// `context`'s tab and clears any `tab_gone` state.
    pub fn activate(&mut self, context: &str) {
        self.active = context.to_string();
        if let Some(tab) = self.tab(context) {
            let tab_id = tab.id;
            self.opened_in_background.retain(|&id| id != tab_id);
        }
        if !matches!(self.pin, PinState::Off) {
            if let Some(tab) = self.tab_of(context).map(str::to_string) {
                self.pin = PinState::Bound(tab);
            }
        }
    }

    /// Makes the tab holding the active frame the context commands act on.
    pub fn leave_frame(&mut self) {
        self.active = self.active_tab().to_string();
    }

    /// The tab `context` belongs to: itself for a tab, the top of its parent chain for a frame.
    pub fn tab_of<'a>(&'a self, context: &'a str) -> Option<&'a str> {
        self.ancestors(context)
            .find(|id| matches!(self.nodes.get(*id), Some(Node::Tab(_))))
    }

    /// The record of the tab `context` belongs to.
    pub fn tab(&self, context: &str) -> Option<&Tab> {
        match self.nodes.get(self.tab_of(context)?)? {
            Node::Tab(tab) => Some(tab),
            Node::Frame { .. } => None,
        }
    }

    /// Whether `context` is recorded as a frame inside the tab `tab`.
    pub fn is_frame_of(&self, context: &str, tab: &str) -> bool {
        matches!(self.nodes.get(context), Some(Node::Frame { .. }))
            && self.tab_of(context) == Some(tab)
    }

    /// Whether the browser reported `context` as a frame directly inside `parent`.
    pub fn is_child_of(&self, context: &str, parent: &str) -> bool {
        matches!(self.nodes.get(context), Some(Node::Frame { parent: recorded }) if recorded == parent)
    }

    /// Returns `tab` followed by every known frame context belonging to it.
    pub fn in_tab(&self, tab: &str) -> Vec<String> {
        let mut frames: Vec<&str> = self
            .nodes
            .keys()
            .filter(|context| self.is_frame_of(context, tab))
            .map(String::as_str)
            .collect();
        frames.sort_unstable();
        std::iter::once(tab.to_string())
            .chain(frames.into_iter().map(str::to_string))
            .collect()
    }

    /// Every tab with its context id.
    pub fn tabs(&self) -> impl Iterator<Item = (&str, &Tab)> {
        self.nodes.iter().filter_map(|(context, node)| match node {
            Node::Tab(tab) => Some((context.as_str(), tab)),
            Node::Frame { .. } => None,
        })
    }

    /// Labels the tab `context` belongs to.
    pub fn set_label(&mut self, context: &str, label: &str) {
        let Some(tab) = self.tab_of(context).map(str::to_string) else {
            return;
        };
        if let Some(Node::Tab(tab)) = self.nodes.get_mut(&tab) {
            tab.label = Some(label.to_string());
        }
    }

    /// The user context of the tab `context` belongs to, when it is not Firefox's default one.
    pub fn user_context(&self, context: &str) -> Option<&str> {
        self.tab(context)
            .map(|tab| tab.user_context.as_str())
            .filter(|user_context| *user_context != DEFAULT_USER_CONTEXT)
    }

    /// The user context, Firefox's cookie jar, of the tab `context` belongs to.
    pub fn jar(&self, context: &str) -> &str {
        self.tab(context)
            .map_or(DEFAULT_USER_CONTEXT, |tab| tab.user_context.as_str())
    }

    /// The tab whose cookie jar and origin storage commands must use, or `None` while a pinned
    /// tab is gone or no live tab is active.
    pub fn storage_tab(&self) -> Option<&str> {
        match &self.pin {
            PinState::Gone { .. } => None,
            PinState::Off | PinState::Unbound | PinState::Bound(_) => self.tab_of(&self.active),
        }
    }

    /// Whether a `getTree` entry uses the same cookie jar as `tab`.
    pub fn in_jar_of(&self, tab: &str, info: &Value) -> bool {
        let Some(tab) = self.tab(tab) else {
            return false;
        };
        info["userContext"].as_str().unwrap_or(DEFAULT_USER_CONTEXT) == tab.user_context.as_str()
    }

    /// The BiDi storage partition of the tab `context` belongs to. The default user context is
    /// named too, so a storage command reads and writes only that tab's cookie jar.
    pub fn partition(&self, context: &str) -> Value {
        let user_context = self
            .tab(context)
            .map_or(DEFAULT_USER_CONTEXT, |tab| tab.user_context.as_str());
        json!({"type": "storageKey", "userContext": user_context})
    }

    /// Notes a user context this session created, so it is removed once no tab uses it.
    pub fn own_user_context(&mut self, user_context: &str) {
        self.owned_user_contexts.insert(user_context.to_string());
    }

    /// Hands over the user contexts this session created that no tab uses any more.
    pub fn take_unused_user_contexts(&mut self) -> Vec<String> {
        let used: HashSet<&str> = self
            .tabs()
            .map(|(_, tab)| tab.user_context.as_str())
            .collect();
        let unused: Vec<String> = self
            .owned_user_contexts
            .iter()
            .filter(|user_context| !used.contains(user_context.as_str()))
            .cloned()
            .collect();
        self.owned_user_contexts
            .retain(|user_context| !unused.contains(user_context));
        unused
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Value {
        json!({"contexts": [
            {"context": "tab-a", "userContext": "default", "children": [
                {"context": "frame-a", "children": [{"context": "frame-a-inner", "children": []}]},
            ]},
            {"context": "tab-b", "userContext": "jar", "children": []},
        ]})
    }

    #[test]
    fn frames_and_popups_use_the_tab_and_jar_firefox_reports() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        assert_eq!(contexts.tab_of("frame-a-inner"), Some("tab-a"));
        assert_eq!(
            contexts.partition("frame-a-inner"),
            json!({"type": "storageKey", "userContext": "default"})
        );
        contexts.record(&json!({
            "context": "popup", "parent": null, "userContext": "jar", "originalOpener": "tab-b",
        }));
        contexts.record(&json!({"context": "popup-frame", "parent": "popup"}));
        assert_eq!(contexts.tab("popup").unwrap().id, 3);
        assert_eq!(
            contexts.partition("popup-frame"),
            json!({"type": "storageKey", "userContext": "jar"})
        );
    }

    #[test]
    fn removing_a_context_drops_what_it_holds_and_moves_the_active_one() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        contexts.activate("frame-a-inner");
        let removed = contexts.remove("frame-a");
        assert!(removed.active_changed);
        assert_eq!(
            removed.contexts,
            HashSet::from(["frame-a".to_string(), "frame-a-inner".to_string()])
        );
        assert_eq!(contexts.active(), "tab-a");
        assert!(contexts.remove("tab-a").active_changed);
        assert_eq!(contexts.active(), "tab-b");
        assert!(!contexts.remove("unknown").active_changed);
        assert!(contexts.remove("tab-b").active_changed);
        assert!(contexts.record(&json!({"context": "tab-d", "parent": null})));
        assert!(!contexts.record(&json!({"context": "tab-e", "parent": null})));
        assert_eq!(contexts.active(), "tab-d");
    }

    #[test]
    fn sync_keeps_tab_ids_and_drops_contexts_missing_from_the_tree() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        contexts.set_label("tab-b", "docs");
        let removed = contexts.sync(&json!({"contexts": [
            {"context": "tab-b", "userContext": "jar", "children": []},
            {"context": "tab-c", "userContext": "default", "children": []},
        ]}));
        assert!(removed.active_changed);
        assert_eq!(removed.contexts.len(), 3);
        assert_eq!(contexts.active(), "tab-b");
        let tab = contexts.tab("tab-b").unwrap();
        assert_eq!((tab.id, tab.label.as_deref()), (2, Some("docs")));
        assert_eq!(contexts.tab("tab-c").unwrap().id, 3);
    }

    #[test]
    fn a_popup_takes_over_from_the_tab_that_opened_it_and_hands_back_on_close() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        contexts.activate("frame-a");
        let timer_popup =
            json!({"context": "timer", "parent": null, "originalOpener": "frame-a-inner"});
        assert!(!contexts.record(&timer_popup));
        assert_eq!(contexts.active(), "frame-a");
        assert_eq!(contexts.take_background_tabs(), [3]);

        contexts.set_follow_opened_tabs(true);
        let popup = json!({"context": "popup", "parent": null, "originalOpener": "frame-a-inner"});
        assert!(contexts.record(&popup));
        assert_eq!(contexts.active(), "popup");
        assert!(contexts.take_background_tabs().is_empty());
        assert!(!contexts.record(&popup));
        assert!(contexts.remove("popup").active_changed);
        assert_eq!(contexts.active(), "tab-a");
        let background = json!({"context": "other", "parent": null, "originalOpener": "tab-b"});
        assert!(!contexts.record(&background));
        assert_eq!(contexts.active(), "tab-a");
        assert_eq!(contexts.take_background_tabs(), [5]);
    }

    #[test]
    fn background_popups_clear_when_they_close_and_track_tab_changes_separately() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        let background = json!({"context": "bg", "parent": null, "originalOpener": "tab-b"});
        assert!(!contexts.record(&background));
        let bg_removed = contexts.remove("bg");
        assert!(!bg_removed.active_changed);
        assert!(!bg_removed.active_tab_changed);
        assert!(contexts.take_background_tabs().is_empty());

        contexts.activate("frame-a");
        let removed = contexts.remove("frame-a");
        assert!(removed.active_changed);
        assert!(!removed.active_tab_changed);
        assert_eq!(contexts.active_tab(), "tab-a");

        contexts.set_follow_opened_tabs(true);
        let popup = json!({"context": "popup", "parent": null, "originalOpener": "tab-a"});
        let opened = contexts
            .apply(&json!({"method":"browsingContext.contextCreated", "params": popup.clone()}));
        assert!(opened.active_changed);
        assert!(opened.active_tab_changed);
        assert_eq!(contexts.active(), "popup");
        let closed = contexts.apply(&json!({"method":"browsingContext.contextDestroyed", "params":{"context":"popup", "parent":null}}));
        assert!(closed.active_changed);
        assert!(closed.active_tab_changed);
        assert_eq!(contexts.active(), "tab-a");
    }

    #[test]
    fn owned_user_contexts_are_released_once_their_last_tab_is_gone() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        contexts.own_user_context("jar");
        assert!(contexts.take_unused_user_contexts().is_empty());
        contexts.remove("tab-b");
        assert_eq!(contexts.take_unused_user_contexts(), ["jar"]);
        assert!(contexts.take_unused_user_contexts().is_empty());
    }

    #[test]
    fn a_tab_recorded_under_itself_stays_the_active_tab() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        contexts.record(&json!({"context": "tab-a", "parent": "tab-a"}));
        assert_eq!(contexts.tab("tab-a").unwrap().id, 1);
        assert_eq!(contexts.tab_of("tab-a"), Some("tab-a"));
        assert_eq!(contexts.active_tab(), "tab-a");
    }

    #[test]
    fn a_cycle_is_refused_and_every_context_keeps_its_real_tab() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        contexts.record(&json!({"context": "A", "parent": "tab-a"}));
        contexts.record(&json!({"context": "B", "parent": "A"}));
        contexts.record(&json!({"context": "A", "parent": "B"}));
        contexts.record(&json!({"context": "tab-a", "parent": "A"}));
        assert_eq!(contexts.tab_of("A"), Some("tab-a"));
        assert_eq!(contexts.tab_of("B"), Some("tab-a"));
        assert_eq!(contexts.tab_of("tab-a"), Some("tab-a"));
        assert!(contexts.tab("A").is_some());
    }

    #[test]
    fn is_frame_of_accepts_only_frames_inside_that_tab() {
        let contexts = Contexts::from_tree(&tree()).unwrap();
        assert!(contexts.is_frame_of("frame-a", "tab-a"));
        assert!(contexts.is_frame_of("frame-a-inner", "tab-a"));
        assert!(!contexts.is_frame_of("tab-a", "tab-a"));
        assert!(!contexts.is_frame_of("frame-a", "tab-b"));
        assert!(!contexts.is_frame_of("unknown", "tab-a"));
        assert!(contexts.is_child_of("frame-a-inner", "frame-a"));
        assert!(!contexts.is_child_of("frame-a-inner", "tab-a"));
        assert!(!contexts.is_child_of("tab-a", "tab-a"));
    }

    #[test]
    fn in_tab_lists_the_tab_first_then_its_frames_only() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        assert_eq!(
            contexts.in_tab("tab-a"),
            ["tab-a", "frame-a", "frame-a-inner"]
        );
        assert_eq!(contexts.in_tab("tab-b"), ["tab-b"]);
        assert_eq!(
            contexts.in_tab("unknown"),
            ["unknown"],
            "the requested context always leads the list"
        );
        contexts.record(&json!({"context": "popup", "parent": null, "originalOpener": "tab-a"}));
        contexts.record(&json!({"context": "popup-frame", "parent": "popup"}));
        assert_eq!(
            contexts.in_tab("popup"),
            ["popup", "popup-frame"],
            "a popup frame never joins another tab"
        );
    }

    #[test]
    fn pinned_session_does_not_adopt_popups_and_marks_closed_bound_tab_gone() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        contexts.set_url("tab-a", "https://user:secret@app.test/account?token=1#frag");
        contexts.activate("frame-a");
        contexts.set_pin(true);
        contexts.set_follow_opened_tabs(true);
        assert!(contexts.pinned());

        let popup = json!({"context": "popup", "parent": null, "originalOpener": "frame-a-inner"});
        assert!(!contexts.record(&popup));
        assert_eq!(contexts.active(), "frame-a");
        assert!(contexts.tab("popup").is_some());

        assert!(contexts.remove("frame-a").active_changed);
        assert_eq!(contexts.active(), "tab-a");
        assert!(contexts.pinned_gone().is_none());

        assert!(contexts.remove("tab-a").active_changed);
        assert_eq!(contexts.active(), "");
        assert_eq!(
            contexts.pinned_gone(),
            Some(("tab-a", "https://app.test/account"))
        );

        assert!(!contexts.record(&json!({"context": "tab-c", "parent": null})));
        assert_eq!(contexts.active(), "");
        assert!(contexts.pinned_gone().is_some());

        contexts.set_pin(true);
        assert!(contexts.pinned_gone().is_some());

        contexts.activate("tab-b");
        assert_eq!(contexts.active(), "tab-b");
        assert!(contexts.pinned_gone().is_none());
    }

    #[test]
    fn a_restored_bound_pin_follows_its_context_only_as_a_top_level_tab() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        contexts.set_pin(true);
        contexts.set_url("tab-a", "https://u:p@app.test/a?secret=1");
        let snapshot = contexts.pin_snapshot().unwrap();
        assert_eq!(
            snapshot,
            PinSnapshot::Bound {
                context: "tab-a".into(),
                last_url: "https://app.test/a".into(),
            }
        );

        // The rebuilt tree still reports the pinned tab, so commands act on it.
        let mut reattached = Contexts::from_tree(&tree()).unwrap();
        reattached.restore_pin(snapshot.clone());
        assert_eq!(reattached.pinned_context(), Some("tab-a"));
        assert_eq!(reattached.active(), "tab-a");

        // The id now names a frame: binding it would send commands into a frame of whichever
        // tab holds it, so the pin reports the tab gone instead.
        let mut reused_as_frame = Contexts::from_tree(&json!({ "contexts": [
            { "context": "tab-b", "userContext": "default", "children": [
                { "context": "tab-a", "children": [] },
            ] },
        ] }))
        .unwrap();
        reused_as_frame.restore_pin(snapshot.clone());
        assert_eq!(reused_as_frame.pinned_context(), None);
        assert_eq!(
            reused_as_frame.pinned_gone(),
            Some(("tab-a", "https://app.test/a"))
        );
        assert_eq!(reused_as_frame.active(), "");

        // The browser no longer has the tab at all.
        let mut lost =
            Contexts::from_tree(&json!({ "contexts": [{ "context": "tab-b" }] })).unwrap();
        lost.restore_pin(snapshot);
        assert_eq!(lost.pinned_gone(), Some(("tab-a", "https://app.test/a")));
        assert_eq!(lost.active(), "");
    }

    #[test]
    fn a_restored_gone_pin_stays_gone_even_when_the_id_comes_back() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        contexts.set_pin(true);
        contexts.set_url("tab-a", "https://app.test/a?secret=1");
        contexts.remove("tab-a");
        let snapshot = contexts.pin_snapshot().unwrap();
        assert_eq!(
            snapshot,
            PinSnapshot::Gone {
                context: "tab-a".into(),
                last_url: "https://app.test/a".into(),
            }
        );

        // Firefox handed the same context id to a new tab, which is not the tab the session
        // reported gone, so the session must not resume on it.
        let mut reattached = Contexts::from_tree(&json!({ "contexts": [
            { "context": "tab-b" },
            { "context": "tab-a" },
        ] }))
        .unwrap();
        reattached.restore_pin(snapshot);
        assert_eq!(reattached.pinned_context(), None);
        assert_eq!(
            reattached.pinned_gone(),
            Some(("tab-a", "https://app.test/a"))
        );
        assert_eq!(reattached.active(), "");
    }

    #[test]
    fn disabling_pin_clears_tab_gone_and_recovers_a_live_tab() {
        let mut contexts = Contexts::from_tree(&tree()).unwrap();
        contexts.set_url("tab-a", "data:text/html,secret");
        contexts.set_pin(true);
        contexts.remove("tab-a");
        assert_eq!(contexts.pinned_gone(), Some(("tab-a", "")));
        assert_eq!(contexts.active(), "");

        contexts.set_pin(false);
        assert!(!contexts.pinned());
        assert!(contexts.pinned_gone().is_none());
        assert_eq!(contexts.active(), "tab-b");
    }
}
