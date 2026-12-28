use std::collections::HashSet;
use std::time::Duration;

use futures_util::future::join_all;
use serde_json::{json, Value};

use super::client::{remote_to_json, BidiClient};
use super::contexts::Contexts;
use super::daemon::{reset_page, session};
use super::emulation;
use super::navigation::{self, Load, Wait};
use super::session::BidiSession;
use crate::native::actions::DaemonState;
use crate::native::browser::{format_tab_id, is_valid_label, TabRef};

const TREE_TIMEOUT: Duration = Duration::from_secs(1);

/// Opens a tab and makes it active. Must return what Chrome's `handle_tab_new` returns,
/// honouring `url` and `label`.
pub async fn tab_new(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let url = cmd.get("url").and_then(Value::as_str);
    let label = cmd.get("label").and_then(Value::as_str);
    if let Some(label) = label {
        validate_tab_label(session(state)?, label)?;
    }
    if let Some(url) = url {
        state.ensure_navigation_allowed(url).await?;
    }

    let background = state.settings.background();
    let ff = session(state)?;
    let user_context = ff
        .contexts
        .user_context(ff.contexts.active())
        .map(str::to_string);
    let (context, tab_id) = create_tab(ff, "tab", user_context.as_deref(), background).await?;
    if background {
        enter_tab(state, &context).await?;
    } else {
        activate(state, &context).await?;
    }
    if let Some(label) = label {
        session(state)?.contexts.set_label(&context, label);
    }

    let landing = match url {
        Some(url) => {
            navigation::load(
                state,
                Load::Url {
                    url,
                    wait: Wait::Complete,
                },
            )
            .await?
        }
        None => navigation::Landing {
            context: context.clone(),
            url: "about:blank".to_string(),
            prompt: false,
        },
    };
    let total = tab_count(session(state)?).await?;

    let mut result = json!({
        "tabId": format_tab_id(tab_id),
        "targetId": context,
        "label": label,
        "url": landing.url,
        "total": total,
    });
    if landing.prompt {
        result["dialogOpened"] = json!(true);
    }
    Ok(result)
}

/// Creates a tab or window in `user_context` and records it, returning its context and tab id.
async fn create_tab(
    ff: &mut BidiSession,
    kind: &str,
    user_context: Option<&str>,
    background: bool,
) -> Result<(String, u32), String> {
    let mut info = json!({"type": kind});
    if let Some(user_context) = user_context {
        info["userContext"] = json!(user_context);
    }
    if background {
        info["background"] = json!(true);
    }
    let created = ff.bidi.send("browsingContext.create", info.clone()).await?;
    info["context"] = created["context"].clone();
    ff.contexts.record(&info);
    let context = info["context"].as_str().unwrap_or_default();
    let tab = ff
        .contexts
        .tab(context)
        .ok_or("Firefox did not return a context id for the new tab")?;
    Ok((context.to_string(), tab.id))
}

/// Fails when `label` is malformed, uses tab-id syntax, or another tab already holds it.
fn validate_tab_label(ff: &BidiSession, label: &str) -> Result<(), String> {
    if !is_valid_label(label) {
        return Err(format!(
            "Invalid tab label `{label}`; labels must start with a letter and contain only \
             letters, digits, `-`, and `_`"
        ));
    }
    if !matches!(TabRef::parse(label), Ok(TabRef::Label(_))) {
        return Err(format!(
            "Tab label `{label}` uses syntax reserved for tab IDs"
        ));
    }
    if ff
        .contexts
        .tabs()
        .any(|(_, tab)| tab.label.as_deref() == Some(label))
    {
        return Err(format!(
            "Label `{label}` is already used by another tab; labels must be unique within a \
             session"
        ));
    }
    Ok(())
}

/// Makes `context` the active tab, drops the page state that belonged to the old one, and replays
/// the stored emulation, so every switch reaches it through this one path.
async fn activate(state: &mut DaemonState, context: &str) -> Result<(), String> {
    session(state)?
        .bidi
        .send("browsingContext.activate", json!({"context": context}))
        .await?;
    enter_tab(state, context).await
}

/// Makes `context` the session's active tab without asking Firefox to focus it.
async fn enter_tab(state: &mut DaemonState, context: &str) -> Result<(), String> {
    session(state)?.contexts.activate(context);
    reset_page(state);
    emulation::apply_to_context(session(state)?, context).await
}

/// The title of `context`, or null when the tab cannot answer before the deadline.
async fn tab_title(bidi: &BidiClient, context: &str) -> Value {
    bidi.send_timeout(
        "script.callFunction",
        json!({
            "functionDeclaration": "() => document.title",
            "target": {"context": context},
            "arguments": [],
            "awaitPromise": true,
            "resultOwnership": "root",
        }),
        Duration::from_millis(250),
    )
    .await
    .map(|result| remote_to_json(&result["result"]))
    .unwrap_or(Value::Null)
}

/// Lists top-level tabs as `{tabs: [{tabId, targetId, label, title, url, type, active}]}`.
pub async fn tab_list(state: &mut DaemonState) -> Result<Value, String> {
    let mut reset_page_needed = false;
    let tabs = {
        let (firefox, dialog) = (&mut state.bidi, &mut state.pending_dialog);
        let ff = firefox.as_mut().ok_or("Browser not launched")?;
        let tree = ff
            .bidi
            .send_timeout(
                "browsingContext.getTree",
                json!({"maxDepth": 0}),
                TREE_TIMEOUT,
            )
            .await?;
        if let Some(live) = tree["contexts"].as_array() {
            for info in live {
                ff.contexts.record(info);
            }
            let live_ids: HashSet<&str> = live
                .iter()
                .filter_map(|info| info["context"].as_str())
                .collect();
            let missing: Vec<String> = ff
                .contexts
                .tabs()
                .filter(|&(context, _)| !live_ids.contains(context))
                .map(|(context, _)| context.to_string())
                .collect();
            if !missing.is_empty() {
                let mut active_changed = false;
                for context in missing {
                    if ff.forget_context(&context, dialog) {
                        active_changed = true;
                    }
                }
                if active_changed {
                    reset_page_needed = true;
                }
            }
        }
        let contexts = tree["contexts"].as_array().cloned().unwrap_or_default();
        let titles =
            join_all(contexts.iter().map(|context| {
                tab_title(&ff.bidi, context["context"].as_str().unwrap_or_default())
            }))
            .await;
        let active = ff.contexts.active_tab();
        build_tab_list(&contexts, &titles, &ff.contexts, active)
    };
    if reset_page_needed {
        reset_page(state);
    }
    Ok(json!({ "tabs": tabs }))
}

/// Builds the dashboard tab list from Firefox, or `None` when it does not answer in time.
pub(crate) async fn stream_tabs(
    bidi: &BidiClient,
    index: &Contexts,
    active: &str,
) -> Option<Vec<Value>> {
    let tree = bidi
        .send_timeout(
            "browsingContext.getTree",
            json!({"maxDepth": 0}),
            TREE_TIMEOUT,
        )
        .await
        .ok()?;
    let contexts = tree["contexts"].as_array()?.clone();
    let titles = join_all(
        contexts
            .iter()
            .map(|context| tab_title(bidi, context["context"].as_str().unwrap_or_default())),
    )
    .await;
    let titles: Vec<Value> = titles
        .iter()
        .map(|title| Value::String(title.as_str().unwrap_or_default().to_string()))
        .collect();
    Some(build_tab_list(&contexts, &titles, index, active))
}

/// Maps a BiDi tree and titles to the shared CLI and stream tab shape.
fn build_tab_list(
    contexts: &[Value],
    titles: &[Value],
    index: &Contexts,
    active: &str,
) -> Vec<Value> {
    contexts
        .iter()
        .zip(titles)
        .filter_map(|(c, title)| {
            let context = c["context"].as_str().unwrap_or_default();
            let tab = index.tab(context)?;
            Some(json!({
                "tabId": format_tab_id(tab.id),
                "targetId": context,
                "label": tab.label,
                "title": title,
                "url": c["url"],
                "type": "page",
                "active": context == active,
            }))
        })
        .collect()
}

/// Brings the active tab's window to the front, matching Chrome's `bringtofront`.
pub async fn bring_to_front(state: &mut DaemonState) -> Result<Value, String> {
    let context = session(state)?.contexts.active().to_string();
    session(state)?
        .bidi
        .send("browsingContext.activate", json!({"context": context}))
        .await?;
    Ok(json!({ "broughtToFront": true }))
}

/// Switches the active tab by `t<N>` id, label, or context UUID. Must return what Chrome's
/// `handle_tab_switch` returns and drop refs and frame scope along with the switch.
pub async fn tab_switch(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let requested = cmd
        .get("tabId")
        .and_then(Value::as_str)
        .ok_or("Missing 'tabId' parameter (expected `t<N>`, a label, or a tab context id)")?;
    let tabs = tab_list(state).await?;
    let list = tabs["tabs"].as_array().cloned().unwrap_or_default();
    let context = resolve_tab_ref(&list, requested)?;
    let tab = list
        .iter()
        .find(|t| t["targetId"].as_str() == Some(context.as_str()))
        .cloned()
        .unwrap_or(Value::Null);

    if state.settings.background() {
        enter_tab(state, &context).await?;
    } else {
        activate(state, &context).await?;
    }

    Ok(json!({
        "tabId": tab["tabId"],
        "targetId": tab["targetId"],
        "label": tab["label"],
        "url": tab["url"],
        "title": tab["title"],
    }))
}

/// Closes a tab (the active one without `tabId`). Must return what Chrome's `handle_tab_close`
/// returns and refuse to close the last tab.
pub async fn tab_close(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let requested = cmd.get("tabId").and_then(Value::as_str);
    let tabs = tab_list(state).await?;
    let list = tabs["tabs"].as_array().cloned().unwrap_or_default();
    if list.len() <= 1 {
        return Err("Cannot close the last tab".to_string());
    }
    let context = match requested {
        Some(input) => resolve_tab_ref(&list, input)?,
        None => session(state)?.contexts.active_tab().to_string(),
    };
    let index = list
        .iter()
        .position(|t| t["targetId"].as_str() == Some(context.as_str()))
        .ok_or_else(|| {
            format!("No tab with context id `{context}`; run `agent-browser tab` to list open tabs")
        })?;
    let closed = list[index].clone();
    let successor = successor_tab(&list, index);

    session(state)?
        .bidi
        .send("browsingContext.close", json!({"context": context}))
        .await?;
    let was_active = {
        let ff = state.bidi.as_mut().ok_or("Browser not launched")?;
        ff.forget_context(&context, &mut state.pending_dialog)
    };
    session(state)?.release_unused_user_contexts().await;
    let pinned_gone = session(state)?.contexts.pinned_gone().is_some();
    if was_active && !pinned_gone {
        match successor {
            Some(successor) => {
                let _ = if state.settings.background() {
                    enter_tab(state, &successor).await
                } else {
                    activate(state, &successor).await
                };
            }
            None => reset_page(state),
        }
    } else if was_active {
        reset_page(state);
    }

    Ok(json!({
        "tabId": closed["tabId"],
        "targetId": closed["targetId"],
        "label": closed["label"],
        "closed": true,
    }))
}

/// Opens a new window. Must return what Chrome's `handle_window_new` returns.
pub async fn window_new(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let user_context = session(state)?
        .bidi
        .send("browser.createUserContext", json!({}))
        .await?
        .get("userContext")
        .and_then(Value::as_str)
        .ok_or("Firefox did not return a user context for the new window")?
        .to_string();
    let background = state.settings.background();
    let ff = session(state)?;
    ff.contexts.own_user_context(&user_context);
    let created = create_tab(ff, "window", Some(&user_context), background).await;
    if created.is_err() {
        ff.release_unused_user_contexts().await;
    }
    let (context, tab_id) = created?;
    if background {
        enter_tab(state, &context).await?;
    } else {
        activate(state, &context).await?;
    }
    if let Some(viewport) = cmd.get("viewport") {
        super::emulation::set_context_viewport(viewport, state, &context).await?;
    }
    let total = tab_count(session(state)?).await?;

    Ok(json!({
        "tabId": format_tab_id(tab_id),
        "total": total,
    }))
}

/// Number of top-level browsing contexts (tabs and windows).
pub(crate) async fn tab_count(ff: &BidiSession) -> Result<usize, String> {
    let tree = ff
        .bidi
        .send("browsingContext.getTree", json!({"maxDepth": 0}))
        .await?;
    tree["contexts"]
        .as_array()
        .map(Vec::len)
        .ok_or_else(|| "Firefox did not return browsing contexts".to_string())
}

/// A context id has the shape of a UUID, which `TabRef`'s hex target-id heuristic does not accept.
fn looks_like_context_id(s: &str) -> bool {
    s.len() >= 32 && s.contains('-') && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn tab_context(tab: &Value) -> Result<String, String> {
    tab["targetId"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "Firefox reported a tab without a context id".to_string())
}

/// Resolves a `t<N>` stable id, a label, or a BiDi context id against `tab_list` output.
/// Labels win over context ids, matching Chrome's label-first handling of hex-shaped strings.
fn resolve_tab_ref(tabs: &[Value], input: &str) -> Result<String, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err(
            "Empty tab reference; expected `t<N>`, a label, or a tab context id".to_string(),
        );
    }
    if let Ok(TabRef::Label(label)) = TabRef::parse(input) {
        if let Some(tab) = tabs
            .iter()
            .find(|t| t["label"].as_str() == Some(label.as_str()))
        {
            return tab_context(tab);
        }
    }
    let exact = tabs.iter().find(|t| {
        t["tabId"]
            .as_str()
            .is_some_and(|id| id.eq_ignore_ascii_case(input))
            || t["targetId"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(input))
    });
    if let Some(tab) = exact {
        return tab_context(tab);
    }
    if looks_like_context_id(input) {
        return Err(format!(
            "No tab with context id `{input}`; run `agent-browser tab` to list open tabs"
        ));
    }
    match TabRef::parse(input)? {
        TabRef::Id(id) => match tabs.iter().find(|t| {
            t["tabId"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(&format_tab_id(id)))
        }) {
            Some(tab) => tab_context(tab),
            None => Err(format!(
                "Tab t{id} not found; run `agent-browser tab` to list open tabs"
            )),
        },
        TabRef::Label(label) => Err(format!(
            "No tab with label `{label}`; run `agent-browser tab` to list open tabs"
        )),
        TabRef::Target(id) => Err(format!(
            "No tab with id `{id}`; run `agent-browser tab` to list open tabs"
        )),
    }
}

/// The tab that becomes active after closing `closed_index`: the next tab to the right,
/// or the last remaining tab when the closed one was last, as Chrome does.
fn successor_tab(tabs: &[Value], closed_index: usize) -> Option<String> {
    let next = if closed_index + 1 < tabs.len() {
        closed_index + 1
    } else {
        closed_index.checked_sub(1)?
    };
    tabs.get(next)?["targetId"].as_str().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::actions::execute_command;
    use crate::native::bidi::session::tests::{
        fake_session, fake_session_with, fake_session_with_replies, FakeReply,
    };
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn stream_and_cli_lists_share_ids_labels_titles_and_active_context() {
        let (mut ff, _events, _) = fake_session_with(|request| match request["method"].as_str() {
            Some("browsingContext.getTree") => json!({"contexts": [
                {"context": "ctx-active", "url": "https://one.test/"},
                {"context": "ctx-other", "url": "https://two.test/"}
            ]}),
            Some("script.callFunction") => json!({"type": "success", "result": {
                "type": "string", "value": request["params"]["target"]["context"]
            }}),
            _ => json!({}),
        })
        .await;
        ff.contexts.record(&json!({"context": "ctx-other"}));
        ff.contexts.set_label("ctx-other", "docs");
        let mut state = DaemonState::new();
        state.bidi = Some(ff);

        let cli = tab_list(&mut state).await.unwrap();
        let ff = state.bidi.as_mut().unwrap();
        let stream = stream_tabs(&ff.bidi, &ff.contexts, ff.contexts.active_tab())
            .await
            .unwrap();
        assert_eq!(cli["tabs"], json!(stream));
        assert_eq!(
            stream,
            vec![
                json!({"tabId":"t1", "targetId":"ctx-active", "label":null, "title":"ctx-active", "url":"https://one.test/", "type":"page", "active":true}),
                json!({"tabId":"t2", "targetId":"ctx-other", "label":"docs", "title":"ctx-other", "url":"https://two.test/", "type":"page", "active":false}),
            ]
        );

        ff.contexts.activate("ctx-other");
        let remaining = build_tab_list(
            &[json!({"context":"ctx-other", "url":"about:blank"})],
            &[json!("Other")],
            &ff.contexts,
            ff.contexts.active_tab(),
        );
        assert_eq!(remaining[0]["tabId"], "t2");
        assert_eq!(remaining[0]["active"], true);
        assert!(build_tab_list(&[], &[], &ff.contexts, ff.contexts.active_tab()).is_empty());
    }

    #[tokio::test]
    async fn stream_title_fallback_is_a_string_without_changing_cli_output() {
        let (ff, _events, _) = fake_session_with(|request| match request["method"].as_str() {
            Some("browsingContext.getTree") => {
                json!({"contexts": [{"context":"ctx-active", "url":"about:blank"}]})
            }
            _ => json!({}),
        })
        .await;
        let mut state = DaemonState::new();
        state.bidi = Some(ff);
        let cli = tab_list(&mut state).await.unwrap();
        assert!(cli["tabs"][0]["title"].is_null());
        let ff = state.bidi.as_mut().unwrap();
        let tabs = stream_tabs(&ff.bidi, &ff.contexts, ff.contexts.active_tab())
            .await
            .unwrap();
        assert_eq!(tabs[0]["title"], "");
    }

    #[tokio::test]
    async fn stream_tracks_commands_and_external_context_changes() {
        use crate::native::stream::{IdleActivity, StreamServer};
        use futures_util::StreamExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        let fail_first_tree = AtomicBool::new(true);
        let tree = Arc::new(Mutex::new(vec![
            json!({"context":"ctx-active", "url":"about:blank"}),
        ]));
        let browser_tree = tree.clone();
        let (ff, events, _calls) =
            fake_session_with(move |request| match request["method"].as_str() {
                Some("browsingContext.getTree") => {
                    if fail_first_tree.swap(false, Ordering::Relaxed) {
                        json!({})
                    } else {
                        json!({"contexts": *browser_tree.lock().unwrap()})
                    }
                }
                Some("browsingContext.create") => {
                    browser_tree
                        .lock()
                        .unwrap()
                        .push(json!({"context":"ctx-new", "url":"about:blank"}));
                    json!({"context":"ctx-new"})
                }
                Some("browsingContext.close") => {
                    browser_tree
                        .lock()
                        .unwrap()
                        .retain(|c| c["context"] != request["params"]["context"]);
                    json!({})
                }
                Some("script.callFunction") => json!({"type":"success", "result":{
                    "type":"string", "value": request["params"]["target"]["context"]
                }}),
                _ => json!({}),
            })
            .await;
        let mut seen_events = ff.bidi.subscribe_buffered();
        let activity = Arc::new(IdleActivity::new());
        let (server, slot) =
            StreamServer::start_without_client(0, "firefox-test".into(), true, activity.clone())
                .await
                .unwrap();
        let server = Arc::new(server);
        let mut state = DaemonState::new_with_stream(
            crate::session_settings::Running::defaults(),
            Arc::new(crate::session_settings::MemStore::default()),
            Some(slot),
            Some(server.clone()),
            activity,
        );
        state.engine = "firefox".into();
        state.bidi = Some(ff);

        async fn next_tabs(
            ws: &mut tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
            until: impl Fn(&Value) -> bool,
        ) -> Value {
            loop {
                let message = tokio::time::timeout(Duration::from_secs(5), ws.next())
                    .await
                    .expect("timed out waiting for the dashboard tab list")
                    .expect("stream ended")
                    .expect("ws error");
                let Ok(text) = message.to_text() else {
                    continue;
                };
                let payload: Value = serde_json::from_str(text).unwrap();
                if payload["type"] == "tabs" && until(&payload["tabs"]) {
                    return payload["tabs"].clone();
                }
            }
        }

        state.update_stream_client().await;
        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}", server.port()))
                .await
                .unwrap();
        let initial = next_tabs(&mut ws, |tabs| tabs[0]["tabId"] == "t1").await;
        assert_eq!(initial[0]["active"], true);

        let run = |action: &str, id: &str| json!({"id":id, "action":action});
        let created = crate::native::actions::execute_command(
            &json!({"id":"1", "action":"tab_new", "label":"docs"}),
            &mut state,
        )
        .await;
        assert_eq!(created["success"], true, "{created}");
        assert_eq!(created["data"]["tabId"], "t2");
        let tabs = next_tabs(&mut ws, |tabs| tabs[1]["label"] == "docs").await;
        assert_eq!(tabs[1]["active"], true);
        let listed =
            crate::native::actions::execute_command(&run("tab_list", "2"), &mut state).await;
        assert_eq!(listed["data"]["tabs"], tabs);
        let switched = crate::native::actions::execute_command(
            &json!({"id":"3", "action":"tab_switch", "tabId":"t1"}),
            &mut state,
        )
        .await;
        assert_eq!(switched["success"], true, "{switched}");
        let tabs = next_tabs(&mut ws, |tabs| tabs[0]["active"] == true).await;
        assert_eq!(tabs[0]["active"], true);
        assert_eq!(
            server.firefox_live_context().await.as_deref(),
            Some("ctx-active")
        );
        let closed = crate::native::actions::execute_command(
            &json!({"id":"4", "action":"tab_close", "tabId":"docs"}),
            &mut state,
        )
        .await;
        assert_eq!(closed["success"], true, "{closed}");
        let tabs = next_tabs(&mut ws, |tabs| tabs.as_array().unwrap().len() == 1).await;
        assert_eq!(tabs.as_array().unwrap().len(), 1);

        tree.lock()
            .unwrap()
            .push(json!({"context":"ctx-external", "url":"https://external.test/"}));
        events.send(json!({"type":"event", "method":"browsingContext.contextCreated", "params":{"context":"ctx-external", "parent":null}})).unwrap();
        seen_events.recv().await.unwrap();
        state.drain_cdp_events_background().await.unwrap();
        let tabs = next_tabs(&mut ws, |tabs| tabs[1]["url"] == "https://external.test/").await;
        assert_eq!(tabs[1]["tabId"], "t3");

        tree.lock()
            .unwrap()
            .retain(|c| c["context"] != "ctx-active");
        events.send(json!({"type":"event", "method":"browsingContext.contextDestroyed", "params":{"context":"ctx-active", "parent":null}})).unwrap();
        seen_events.recv().await.unwrap();
        state.drain_cdp_events_background().await.unwrap();
        let tabs = next_tabs(&mut ws, |tabs| tabs[0]["tabId"] == "t3").await;
        assert_eq!(tabs.as_array().unwrap().len(), 1);
        assert_eq!(tabs[0]["active"], true);
        assert_eq!(
            server.firefox_live_context().await.as_deref(),
            Some("ctx-external")
        );

        tree.lock().unwrap().clear();
        events.send(json!({"type":"event", "method":"browsingContext.contextDestroyed", "params":{"context":"ctx-external", "parent":null}})).unwrap();
        seen_events.recv().await.unwrap();
        state.drain_cdp_events_background().await.unwrap();
        assert_eq!(next_tabs(&mut ws, Value::is_array).await, json!([]));
        server.shutdown().await;
    }

    #[tokio::test]
    async fn bring_to_front_activates_the_active_tab() {
        let (ff, _events, calls) = super::super::session::tests::fake_session().await;
        let mut state = DaemonState::new();
        state.bidi = Some(ff);
        tab_list(&mut state).await.unwrap();
        calls.lock().unwrap().clear();

        let result = bring_to_front(&mut state).await.unwrap();
        assert_eq!(result["broughtToFront"], true);
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|method| method == "browsingContext.activate"),
            "{:?}",
            calls.lock().unwrap()
        );
    }

    /// Background mode creates Firefox tabs with `background: true` and never asks
    /// Firefox to activate them, on a new tab or a switch.
    #[tokio::test]
    async fn background_mode_creates_and_switches_tabs_without_activating() {
        use crate::native::bidi::session::tests::FakeReply;
        use std::sync::{Arc, Mutex};

        let tree = json!({"contexts": [
            {"context": "ctx-active", "url": "about:blank"},
            {"context": "ctx-new", "url": "https://example.com/"}
        ]});
        let created = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = Arc::clone(&created);
        let (ff, _events, calls) =
            super::super::session::tests::fake_session_with_replies(move |v| {
                match v["method"].as_str() {
                    Some("browsingContext.create") => {
                        seen.lock().unwrap().push(v["params"].clone());
                        FakeReply::Result(json!({"context": "ctx-new"}))
                    }
                    Some("browsingContext.getTree") => FakeReply::Result(tree.clone()),
                    _ => FakeReply::Result(json!({})),
                }
            })
            .await;
        let mut state = DaemonState::new();
        state
            .settings
            .set(crate::session_settings::Key::Background, json!(true));
        state.bidi = Some(ff);

        tab_new(&json!({"url": "https://example.com/"}), &mut state)
            .await
            .unwrap();
        assert_eq!(created.lock().unwrap()[0]["background"], true);
        let methods = calls.lock().unwrap().clone();
        assert!(
            !methods.iter().any(|m| m == "browsingContext.activate"),
            "{methods:?}"
        );

        calls.lock().unwrap().clear();
        tab_switch(&json!({"tabId": "t1"}), &mut state)
            .await
            .unwrap();
        let methods = calls.lock().unwrap().clone();
        assert!(
            !methods.iter().any(|m| m == "browsingContext.activate"),
            "{methods:?}"
        );
        assert_eq!(state.bidi.as_ref().unwrap().contexts.active(), "ctx-active");
    }

    #[tokio::test]
    async fn a_blocked_tab_new_creates_no_tab() {
        let (ff, _events, calls) = fake_session().await;
        let mut state = DaemonState::new();
        state.bidi = Some(ff);
        *state.domain_filter.write().await =
            Some(crate::native::network::DomainFilter::new("example.com"));
        let error = tab_new(&json!({ "url": "https://evil.example/" }), &mut state)
            .await
            .unwrap_err();
        assert_eq!(
            error,
            "Domain 'evil.example' is not in the allowed domains list"
        );
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn tab_new_returns_with_a_pending_navigation_prompt() {
        let url = "https://example.com/confirm";
        let tree = json!({"contexts": [
            {"context": "ctx-new", "url": url},
            {"context": "ctx-active", "url": "about:blank"}
        ]});
        let (ff, events, _) = fake_session_with_replies(move |v| match v["method"].as_str() {
            Some("browsingContext.navigate") => FakeReply::Silent,
            Some("browsingContext.create") => FakeReply::Result(json!({"context": "ctx-new"})),
            Some("browsingContext.getTree") => FakeReply::Result(tree.clone()),
            _ => FakeReply::Result(json!({})),
        })
        .await;
        let mut state = DaemonState::new();
        state.bidi = Some(ff);
        state.active_frame_id = Some("old-frame".into());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            events
                .send(
                    json!({"type":"event", "method":"browsingContext.userPromptOpened", "params":{
                        "context":"ctx-new", "type":"confirm", "message":"sure?", "handler":"ignore"
                    }}),
                )
                .unwrap();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            tab_new(&json!({"url": url, "label": "new"}), &mut state),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result["targetId"], "ctx-new");
        assert_eq!(result["dialogOpened"], true);
        assert_eq!(result["total"], 2);
        let contexts = &state.bidi.as_ref().unwrap().contexts;
        assert_eq!(contexts.active(), "ctx-new");
        assert_eq!(
            contexts.tab("ctx-new").unwrap().label.as_deref(),
            Some("new")
        );
        assert!(state.active_frame_id.is_none());
    }

    fn tab(tab_id: u32, context: &str, label: Option<&str>) -> Value {
        json!({
            "tabId": format_tab_id(tab_id),
            "targetId": context,
            "label": label,
            "title": context,
            "url": "https://example.com/",
            "type": "page",
            "active": false,
        })
    }

    const UUID_A: &str = "8f1c2e5a-4b7d-4e2f-9a3c-1d2e3f4a5b6c";
    const UUID_B: &str = "b2d4f6a8-1c3e-4a5b-8d7f-9e0a1b2c3d4e";

    #[test]
    fn tab_refs_resolve_by_stable_id_label_and_context_id() {
        let tabs = vec![tab(1, "ctx-active", Some("docs")), tab(2, UUID_A, None)];
        assert_eq!(resolve_tab_ref(&tabs, "t1").unwrap(), "ctx-active");
        assert_eq!(resolve_tab_ref(&tabs, "T2").unwrap(), UUID_A);
        assert_eq!(resolve_tab_ref(&tabs, "docs").unwrap(), "ctx-active");
        assert_eq!(resolve_tab_ref(&tabs, UUID_A).unwrap(), UUID_A);
        assert_eq!(
            resolve_tab_ref(&tabs, &UUID_A.to_uppercase()).unwrap(),
            UUID_A
        );
    }

    #[tokio::test]
    async fn tab_labels_reject_stable_id_syntax_and_reuse() {
        let (ff, _events, _) = super::super::session::tests::fake_session().await;
        assert!(validate_tab_label(&ff, "docs").is_ok());
        for label in ["t1", "T1"] {
            assert_eq!(
                validate_tab_label(&ff, label).unwrap_err(),
                format!("Tab label `{label}` uses syntax reserved for tab IDs")
            );
        }
        let mut ff = ff;
        ff.contexts.set_label("ctx-active", "docs");
        assert!(validate_tab_label(&ff, "docs")
            .unwrap_err()
            .contains("already used by another tab"));
        assert!(validate_tab_label(&ff, "9docs")
            .unwrap_err()
            .contains("Invalid tab label"));
    }

    #[tokio::test]
    async fn busy_tab_title_lookup_is_bounded() {
        use futures_util::StreamExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let bidi = BidiClient::connect(&url).await.unwrap();
        let title = tokio::time::timeout(Duration::from_millis(500), tab_title(&bidi, "ctx"))
            .await
            .unwrap();
        assert_eq!(title, Value::Null);
        drop(bidi);
        server.abort();
    }

    #[test]
    fn stable_ids_do_not_shift_after_an_earlier_tab_closes() {
        let tabs = vec![tab(2, UUID_A, None), tab(3, "ctx-c", None)];
        assert_eq!(resolve_tab_ref(&tabs, "t2").unwrap(), UUID_A);
        assert_eq!(resolve_tab_ref(&tabs, "t3").unwrap(), "ctx-c");
        assert!(resolve_tab_ref(&tabs, "t1")
            .unwrap_err()
            .contains("Tab t1 not found"));
    }

    #[test]
    fn unknown_tab_refs_teach_without_a_browser() {
        let tabs = vec![tab(1, "ctx-a", Some("docs")), tab(2, UUID_A, None)];
        assert!(resolve_tab_ref(&tabs, "t9")
            .unwrap_err()
            .contains("Tab t9 not found"));
        assert!(resolve_tab_ref(&tabs, "other")
            .unwrap_err()
            .contains("No tab with label"));
        assert!(resolve_tab_ref(&tabs, UUID_B)
            .unwrap_err()
            .contains("No tab with context id"));
        assert!(resolve_tab_ref(&tabs, "3")
            .unwrap_err()
            .contains("positional integers are not accepted"));
        assert!(resolve_tab_ref(&tabs, "")
            .unwrap_err()
            .contains("Empty tab reference"));
    }

    #[test]
    fn closing_the_active_tab_selects_the_neighbor_chrome_would() {
        let tabs = vec![tab(1, "a", None), tab(2, "b", None), tab(3, "c", None)];
        assert_eq!(successor_tab(&tabs, 0).as_deref(), Some("b"));
        assert_eq!(successor_tab(&tabs, 1).as_deref(), Some("c"));
        assert_eq!(successor_tab(&tabs, 2).as_deref(), Some("b"));
        assert_eq!(successor_tab(&tabs[..1], 0), None);
    }

    #[tokio::test]
    async fn closing_the_pinned_tab_leaves_tab_gone_without_activating_a_neighbor() {
        let tree = json!({"contexts": [
            {"context": "ctx-active", "url": "https://a.test/page?secret=1"},
            {"context": "ctx-b", "url": "https://b.test/"}
        ]});
        let (mut ff, _events, calls) =
            super::super::session::tests::fake_session_with_trees(vec![tree.clone(), tree]).await;
        ff.set_pin(true);
        let mut state = DaemonState::new();
        state.bidi = Some(ff);
        state.active_frame_id = Some("old-frame".into());

        let result = tab_close(&json!({}), &mut state).await.unwrap();
        assert_eq!(result["closed"], true);
        assert_eq!(result["targetId"], "ctx-active");
        assert!(state.active_frame_id.is_none());
        let contexts = &state.bidi.as_ref().unwrap().contexts;
        assert_eq!(contexts.active(), "");
        assert_eq!(
            contexts.pinned_gone(),
            Some(("ctx-active", "https://a.test/page"))
        );
        assert!(
            !calls
                .lock()
                .unwrap()
                .iter()
                .any(|method| method == "browsingContext.activate"),
            "must not activate a neighbor after closing a pinned tab"
        );
    }
    fn tree_handle(contexts: Vec<Value>) -> Arc<Mutex<Vec<Value>>> {
        Arc::new(Mutex::new(contexts))
    }

    fn tree_reply(tree: &Arc<Mutex<Vec<Value>>>) -> Value {
        json!({"contexts": tree.lock().unwrap().clone()})
    }

    #[tokio::test]
    async fn background_popup_warning_keeps_refs_valid() {
        let tree = tree_handle(vec![
            json!({"context":"ctx-active", "url":"https://one.test/"}),
        ]);
        let (ff, events, _calls) = fake_session_with_replies({
            let tree = tree.clone();
            move |request| match request["method"].as_str() {
                Some("browsingContext.getTree") => FakeReply::Result(tree_reply(&tree)),
                Some("script.callFunction" | "script.evaluate") => {
                    FakeReply::Result(json!({"type":"success", "result": {
                        "type":"string", "value": "https://one.test/"
                    }}))
                }
                _ => FakeReply::Result(json!({})),
            }
        })
        .await;
        let mut seen_events = ff.bidi.subscribe_buffered();
        let mut state = DaemonState::new();
        state.engine = "firefox".into();
        state.bidi = Some(ff);
        state
            .ref_map
            .add("r1".to_string(), None, "button", "submit", None);
        state
            .bidi
            .as_mut()
            .unwrap()
            .refs
            .insert(("ctx-active".into(), "s1".into(), "d1".into()), 7);

        tree.lock()
            .unwrap()
            .push(json!({"context":"ctx-popup", "url":"about:blank"}));
        events
            .send(
                json!({"type":"event", "method":"browsingContext.contextCreated", "params":{
                    "context":"ctx-popup", "parent":null, "originalOpener":"ctx-active"
                }}),
            )
            .unwrap();
        seen_events.recv().await.unwrap();

        let resp = execute_command(&json!({"id":"1", "action":"url"}), &mut state).await;
        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(
            resp["warning"].as_str(),
            Some("New tab t2 opened in the background. Switch to it with `tab t2`.")
        );
        assert_eq!(
            state.bidi.as_ref().unwrap().contexts.active_tab(),
            "ctx-active"
        );
        assert_eq!(state.ref_map.ref_ids().len(), 1);
        assert!(state.ref_map.ref_ids().contains("r1"));
        assert_eq!(state.bidi.as_ref().unwrap().refs.len(), 1);
    }

    #[tokio::test]
    async fn evaluate_follows_the_popup_and_clears_refs() {
        let tree = tree_handle(vec![
            json!({"context":"ctx-active", "url":"https://one.test/"}),
        ]);
        let (ff, _events, _calls) = fake_session_with_replies({
            let tree = tree.clone();
            move |request| match request["method"].as_str() {
                Some("browsingContext.getTree") => FakeReply::Result(tree_reply(&tree)),
                Some("script.callFunction" | "script.evaluate") => {
                    tree.lock()
                        .unwrap()
                        .push(json!({"context":"ctx-popup", "url":"about:blank"}));
                    FakeReply::EventsThenResult {
                        events: vec![json!({
                            "type":"event",
                            "method":"browsingContext.contextCreated",
                            "params":{
                                "context":"ctx-popup",
                                "parent":null,
                                "originalOpener":"ctx-active"
                            }
                        })],
                        result: json!({"type":"success", "result": {"type":"number", "value": 1}}),
                    }
                }
                _ => FakeReply::Result(json!({})),
            }
        })
        .await;
        let mut state = DaemonState::new();
        state.engine = "firefox".into();
        state.bidi = Some(ff);
        state
            .ref_map
            .add("r1".to_string(), None, "button", "submit", None);
        state
            .bidi
            .as_mut()
            .unwrap()
            .refs
            .insert(("ctx-active".into(), "s1".into(), "d1".into()), 7);

        let resp = execute_command(
            &json!({"id":"2", "action":"evaluate", "script":"window.open('/popup')"}),
            &mut state,
        )
        .await;
        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(
            resp["warning"].as_str(),
            Some("Active tab is now t2. Refs from the previous tab were cleared; run `snapshot`.")
        );
        assert_eq!(
            state.bidi.as_ref().unwrap().contexts.active_tab(),
            "ctx-popup"
        );
        assert!(state.ref_map.ref_ids().is_empty());
        assert!(state.bidi.as_ref().unwrap().refs.is_empty());
    }

    #[tokio::test]
    async fn popup_opened_and_closed_between_commands_emits_no_warning() {
        let tree = tree_handle(vec![
            json!({"context":"ctx-active", "url":"https://one.test/"}),
        ]);
        let (ff, events, _calls) = fake_session_with_replies({
            let tree = tree.clone();
            move |request| match request["method"].as_str() {
                Some("browsingContext.getTree") => FakeReply::Result(tree_reply(&tree)),
                Some("script.callFunction") => {
                    FakeReply::Result(json!({"type":"success", "result": {
                        "type":"string", "value": request["params"]["target"]["context"]
                    }}))
                }
                _ => FakeReply::Result(json!({})),
            }
        })
        .await;
        let mut seen_events = ff.bidi.subscribe_buffered();
        let mut state = DaemonState::new();
        state.engine = "firefox".into();
        state.bidi = Some(ff);

        events
            .send(
                json!({"type":"event", "method":"browsingContext.contextCreated", "params":{
                    "context":"ctx-popup", "parent":null, "originalOpener":"ctx-active"
                }}),
            )
            .unwrap();
        seen_events.recv().await.unwrap();
        state.drain_cdp_events_background().await.unwrap();

        events
            .send(
                json!({"type":"event", "method":"browsingContext.contextDestroyed", "params":{
                    "context":"ctx-popup", "parent":null
                }}),
            )
            .unwrap();
        seen_events.recv().await.unwrap();
        state.drain_cdp_events_background().await.unwrap();

        let resp = execute_command(&json!({"id":"3", "action":"tab_list"}), &mut state).await;
        assert_eq!(resp["success"], true, "{resp}");
        assert!(resp.get("warning").is_none(), "{resp}");
        assert_eq!(resp["data"]["tabs"].as_array().unwrap().len(), 1);
        assert_eq!(resp["data"]["tabs"][0]["tabId"], "t1");
    }

    #[tokio::test]
    async fn popup_followed_then_closed_in_one_drain_restores_the_opener() {
        let tree = tree_handle(vec![
            json!({"context":"ctx-active", "url":"https://one.test/"}),
        ]);
        let (ff, events, _calls) = fake_session_with_replies({
            let tree = tree.clone();
            move |request| match request["method"].as_str() {
                Some("browsingContext.getTree") => FakeReply::Result(tree_reply(&tree)),
                Some("script.callFunction") => {
                    FakeReply::Result(json!({"type":"success", "result": {
                        "type":"string", "value": request["params"]["target"]["context"]
                    }}))
                }
                _ => FakeReply::Result(json!({})),
            }
        })
        .await;
        let mut seen_events = ff.bidi.subscribe_buffered();
        let mut state = DaemonState::new();
        state.engine = "firefox".into();
        state.bidi = Some(ff);
        state
            .ref_map
            .add("r1".to_string(), None, "button", "submit", None);
        state
            .bidi
            .as_mut()
            .unwrap()
            .refs
            .insert(("ctx-active".into(), "s1".into(), "d1".into()), 7);
        state
            .bidi
            .as_mut()
            .unwrap()
            .contexts
            .set_follow_opened_tabs(true);

        events
            .send(
                json!({"type":"event", "method":"browsingContext.contextCreated", "params":{
                    "context":"ctx-popup", "parent":null, "originalOpener":"ctx-active"
                }}),
            )
            .unwrap();
        events
            .send(
                json!({"type":"event", "method":"browsingContext.contextDestroyed", "params":{
                    "context":"ctx-popup", "parent":null
                }}),
            )
            .unwrap();
        seen_events.recv().await.unwrap();
        seen_events.recv().await.unwrap();
        state.drain_cdp_events_background().await.unwrap();

        assert!(state.ref_map.ref_ids().is_empty());
        assert!(state.bidi.as_ref().unwrap().refs.is_empty());
        let resp = execute_command(&json!({"id":"4", "action":"tab_list"}), &mut state).await;
        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(
            resp["warning"].as_str(),
            Some("Active tab is now t1. Refs from the previous tab were cleared; run `snapshot`.")
        );
    }

    #[tokio::test]
    async fn child_frame_destruction_does_not_emit_an_active_tab_warning() {
        let tree = tree_handle(vec![json!({
            "context":"ctx-active",
            "url":"https://one.test/"
        })]);
        let (ff, events, _calls) = fake_session_with_replies({
            let tree = tree.clone();
            move |request| match request["method"].as_str() {
                Some("browsingContext.getTree") => FakeReply::Result(tree_reply(&tree)),
                Some("script.callFunction") => {
                    FakeReply::Result(json!({"type":"success", "result": {
                        "type":"string", "value": request["params"]["target"]["context"]
                    }}))
                }
                _ => FakeReply::Result(json!({})),
            }
        })
        .await;
        let mut seen_events = ff.bidi.subscribe_buffered();
        let mut state = DaemonState::new();
        state.engine = "firefox".into();
        state.bidi = Some(ff);
        state.bidi.as_mut().unwrap().contexts.record(&json!({
            "context": "frame-a",
            "parent": "ctx-active",
            "children": [{"context": "frame-a-inner", "children": []}]
        }));
        state
            .bidi
            .as_mut()
            .unwrap()
            .contexts
            .activate("frame-a-inner");

        events
            .send(
                json!({"type":"event", "method":"browsingContext.contextDestroyed", "params":{
                    "context":"frame-a", "parent":"ctx-active"
                }}),
            )
            .unwrap();
        seen_events.recv().await.unwrap();
        state.drain_cdp_events_background().await.unwrap();

        assert_eq!(state.bidi.as_ref().unwrap().contexts.active(), "ctx-active");
        let resp = execute_command(&json!({"id":"5", "action":"tab_list"}), &mut state).await;
        assert_eq!(resp["success"], true, "{resp}");
        assert!(resp.get("warning").is_none(), "{resp}");
    }

    #[tokio::test]
    async fn explicit_tab_commands_emit_no_background_or_active_warnings() {
        let tree = tree_handle(vec![
            json!({"context":"ctx-active", "url":"https://one.test/"}),
        ]);
        let (ff, _events, _calls) = fake_session_with_replies({
            let tree = tree.clone();
            move |request| match request["method"].as_str() {
                Some("browsingContext.getTree") => FakeReply::Result(tree_reply(&tree)),
                Some("browsingContext.create") => {
                    tree.lock()
                        .unwrap()
                        .push(json!({"context":"ctx-new", "url":"about:blank"}));
                    FakeReply::Result(json!({"context":"ctx-new"}))
                }
                Some("browsingContext.activate") => FakeReply::Result(json!({})),
                Some("browsingContext.close") => {
                    let context = request["params"]["context"].as_str().unwrap_or("");
                    tree.lock()
                        .unwrap()
                        .retain(|entry| entry["context"] != context);
                    FakeReply::Result(json!({}))
                }
                Some("script.callFunction") => {
                    FakeReply::Result(json!({"type":"success", "result": {
                        "type":"string", "value": request["params"]["target"]["context"]
                    }}))
                }
                _ => FakeReply::Result(json!({})),
            }
        })
        .await;
        let mut state = DaemonState::new();
        state.engine = "firefox".into();
        state.bidi = Some(ff);

        let created = execute_command(&json!({"id":"6", "action":"tab_new"}), &mut state).await;
        assert_eq!(created["success"], true, "{created}");
        assert!(created.get("warning").is_none(), "{created}");

        let switched = execute_command(
            &json!({"id":"7", "action":"tab_switch", "tabId":"t1"}),
            &mut state,
        )
        .await;
        assert_eq!(switched["success"], true, "{switched}");
        assert!(switched.get("warning").is_none(), "{switched}");

        let closed = execute_command(
            &json!({"id":"8", "action":"tab_close", "tabId":"t1"}),
            &mut state,
        )
        .await;
        assert_eq!(closed["success"], true, "{closed}");
        assert!(closed.get("warning").is_none(), "{closed}");
    }
}
