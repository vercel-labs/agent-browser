use serde_json::Value;

use super::session::dialog_blocks_tab;
use super::{
    capture, diff, emulation, forms, interact, network, page, permissions, query, snapshot,
    storage, tabs,
};
use crate::native::actions::{self as chrome, DaemonState};
use crate::native::command_spec;

const SAFE_DURING_DIALOG: &[&str] = &[
    "dialog",
    "screenshot",
    "url",
    "title",
    "tab_list",
    "tab_new",
    "tab_switch",
    "tab_close",
    "close",
    "deny",
];

/// Fails when a dialog on the active tab would block `action`; a dialog on a background tab does not.
fn dialog_guard(action: &str, state: &DaemonState) -> Result<(), String> {
    let (Some(dialog), Some(ff)) = (&state.pending_dialog, &state.bidi) else {
        return Ok(());
    };
    if dialog_blocks_tab(dialog.owner_context.as_deref(), ff.contexts.active_tab())
        && !SAFE_DURING_DIALOG.contains(&action)
    {
        return Err(format!(
            "A JavaScript {} dialog is blocking the page: \"{}\". Resolve it with `dialog accept` or `dialog dismiss`, then retry `{}`.",
            dialog.dialog_type, dialog.message, action
        ));
    }
    Ok(())
}

/// The `tab_gone` error for a page command once the pinned tab is gone, or `None` when the action
/// may run. Recovery actions mirror Chrome so the caller can list tabs or rebind explicitly.
fn pin_gone_error(action: &str, cmd: &Value, state: &DaemonState) -> Option<String> {
    let (context, last_url) = state.bidi.as_ref()?.contexts.pinned_gone()?;
    let recovery = matches!(
        action,
        "tab_list" | "tab_new" | "tab_switch" | "window_new" | "close" | "deny"
    ) || (action == "tab_close" && cmd.get("tabId").is_some())
        || (action == "dialog" && cmd.get("response").and_then(Value::as_str) == Some("status"));
    (!recovery).then(|| super::super::browser::tab_gone_error(context, last_url))
}

macro_rules! firefox_actions {
    ($action:ident, $cmd:ident, $state:ident; $($($name:literal)|+ => $handler:expr),+ $(,)?) => {
        /// True when Firefox handles the action.
        pub fn handles(action: &str) -> bool {
            command_spec::shared(action).is_some() || matches!(action, $($($name)|+)|+)
        }

        /// The reason Firefox cannot run the action, when it cannot. Also asked before a launch.
        pub fn unsupported_error(action: &str) -> Option<String> {
            command_spec::unsupported_error(action, command_spec::Protocol::Bidi)
                .or_else(|| (!handles(action)).then(|| format!("action_unsupported: `{action}` is not supported on BiDi")))
        }

        /// Runs a Firefox command after capability, pin, and dialog checks.
        ///
        /// Boxed here, inside the callee, and per-arm so callers and the
        /// dispatch function itself never reserve stack space for all ~70
        /// Firefox action futures in `dev` builds.
        #[inline(never)]
        pub fn execute<'a>(
            $action: &'a str,
            $cmd: &'a Value,
            $state: &'a mut DaemonState,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>>
        {
            if let Some(error) = unsupported_error($action) {
                return Box::pin(std::future::ready(Err(error)));
            }
            if let Some(error) = pin_gone_error($action, $cmd, $state) {
                return Box::pin(std::future::ready(Err(error)));
            }
            if let Err(error) = dialog_guard($action, $state) {
                return Box::pin(std::future::ready(Err(error)));
            }
            if let Some(command) = command_spec::shared($action) {
                return box_firefox_action(|| crate::native::page_commands::run(command, $cmd, $state));
            }
            match $action {
                $($($name)|+ => box_firefox_action(|| async move { $handler }),)+
                _ => Box::pin(std::future::ready(Err(format!(
                    "`{}` is not supported on BiDi",
                    $action
                )))),
            }
        }
    };
}

#[inline(never)]
fn box_firefox_action<'a, F, Fut>(
    f: F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>> + Send + 'a,
{
    Box::pin(f())
}

firefox_actions! { action, cmd, state;
    "navigate" => page::navigate(cmd, state).await,
    "back" => page::back(cmd, state).await,
    "forward" => page::forward(cmd, state).await,
    "reload" => page::reload(cmd, state).await,
    "content" => page::content(state).await,
    "evaluate" => page::evaluate(cmd, state).await,
    "tab_new" => tabs::tab_new(cmd, state).await,
    "tab_list" => tabs::tab_list(state).await,
    "tab_switch" => tabs::tab_switch(cmd, state).await,
    "tab_close" => tabs::tab_close(cmd, state).await,
    "window_new" => tabs::window_new(cmd, state).await,
    "cookies_get" => storage::cookies_get(cmd, state).await,
    "cookies_set" => storage::cookies_set(cmd, state).await,
    "cookies_clear" => storage::cookies_clear(cmd, state).await,
    "state_save" => storage::state_save(cmd, state).await,
    "state_load" => storage::state_load(cmd, state).await,
    "screenshot" => capture::screenshot(cmd, state).await,
    "pdf" => capture::pdf(cmd, state).await,
    "snapshot" => snapshot::snapshot(cmd, state).await,
    "diff_snapshot" => snapshot::diff_snapshot(cmd, state).await,
    "diff_url" => diff::diff_url(cmd, state).await,
    "diff_screenshot" => diff::diff_screenshot(cmd, state).await,
    "click" => interact::click(cmd, state).await,
    "dblclick" => interact::dblclick(cmd, state).await,
    "hover" => interact::hover(cmd, state).await,
    "tap" => interact::tap(cmd, state).await,
    "swipe" => interact::swipe(cmd, state).await,
    "drag" => interact::drag(cmd, state).await,
    "mouse" => interact::mouse(cmd, state).await,
    "mousemove" => interact::mousemove(cmd, state).await,
    "mousedown" => interact::mousedown(cmd, state).await,
    "mouseup" => interact::mouseup(cmd, state).await,
    "wheel" => interact::wheel(cmd, state).await,
    "input_mouse" => interact::input_mouse(cmd, state).await,
    "input_touch" => interact::input_touch(cmd, state).await,
    "scroll" => interact::scroll(cmd, state).await,
    "dialog" => interact::dialog(cmd, state).await,
    "fill" => forms::fill(cmd, state).await,
    "type" => forms::type_text(cmd, state).await,
    "press" => forms::press(cmd, state).await,
    "keydown" => forms::keydown(cmd, state).await,
    "keyup" => forms::keyup(cmd, state).await,
    "keyboard" => forms::keyboard(cmd, state).await,
    "input_keyboard" => forms::input_keyboard(cmd, state).await,
    "inserttext" => forms::inserttext(cmd, state).await,
    "select" => forms::select(cmd, state).await,
    "check" => forms::check(cmd, state).await,
    "uncheck" => forms::uncheck(cmd, state).await,
    "upload" => forms::upload(cmd, state).await,
    "find" => query::find(cmd, state).await,
    "frame" => query::frame(cmd, state).await,
    "mainframe" => query::mainframe(state).await,
    "getbyrole" => query::getbyrole(cmd, state).await,
    "getbytext" => query::getbytext(cmd, state).await,
    "getbylabel" => query::getbylabel(cmd, state).await,
    "getbyplaceholder" => query::getbyplaceholder(cmd, state).await,
    "getbyalttext" => query::getbyalttext(cmd, state).await,
    "getbytitle" => query::getbytitle(cmd, state).await,
    "getbytestid" => query::getbytestid(cmd, state).await,
    "nth" => query::nth(cmd, state).await,
    "evalhandle" => query::evalhandle(cmd, state).await,
    "route" => network::route(cmd, state).await,
    "unroute" => network::unroute(cmd, state).await,
    "headers" => network::headers(cmd, state).await,
    "credentials" => network::credentials(cmd, state).await,
    "requests" => network::requests(cmd, state).await,
    "request_detail" => network::request_detail(cmd, state).await,
    "responsebody" => network::responsebody(cmd, state).await,
    "har_start" => network::har_start(cmd, state).await,
    "har_stop" => chrome::handle_har_stop(cmd, state).await,
    "console" => network::console(cmd, state).await,
    "errors" => network::errors(cmd, state).await,
    "download" => network::download(cmd, state).await,
    "waitfordownload" => network::waitfordownload(cmd, state).await,
    "viewport" => emulation::set_viewport(cmd, state).await,
    "device" => Err("Firefox does not support `set device`; use `set viewport` plus the `--user-agent` launch flag (or `AGENT_BROWSER_USER_AGENT`) instead of `set device`".to_string()),
    "useragent" | "user_agent" => emulation::set_user_agent(cmd, state).await,
    "locale" => emulation::set_locale(cmd, state).await,
    "timezone" => emulation::set_timezone(cmd, state).await,
    "geolocation" => emulation::set_geolocation(cmd, state).await,
    "permissions" => permissions::grant(cmd, state).await,
    "offline" => emulation::set_offline(cmd, state).await,
    "set_media" | "emulatemedia" => emulation::set_media(cmd, state).await,
    "close" => chrome::handle_close(state).await,
    "deny" => chrome::handle_deny(cmd, state).await,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::actions::PendingDialog;
    use crate::native::bidi::session::tests::{
        fake_session, fake_session_with, fake_session_with_replies, FakeReply,
    };
    use crate::native::interaction::FOCUS_JS;
    use serde_json::json;

    fn dialog(context: &str, owner_context: Option<&str>) -> PendingDialog {
        PendingDialog {
            dialog_type: "confirm".into(),
            message: "sure?".into(),
            session_id: Some(context.into()),
            owner_context: owner_context.map(String::from),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn unsupported_and_unknown_actions_fail_without_touching_the_browser() {
        let mut state = DaemonState::new();
        for spec in command_spec::SPECS
            .iter()
            .filter(|spec| !spec.on.contains(command_spec::Protocol::Bidi))
        {
            let e = execute(spec.action, &json!({}), &mut state)
                .await
                .unwrap_err();
            assert!(
                e.contains(spec.action) && e.contains("not supported"),
                "{e}"
            );
        }
        let e = execute("vitals", &json!({}), &mut state).await.unwrap_err();
        assert_eq!(
            e,
            "action_unsupported: `vitals` requires Chrome (CDP) and is not supported on BiDi"
        );
        assert!(state.bidi.is_none());
    }

    #[tokio::test]
    async fn query_actions_are_routed_to_the_query_handlers() {
        let mut state = DaemonState::new();
        for action in [
            "gettext",
            "getattribute",
            "innertext",
            "innerhtml",
            "inputvalue",
            "count",
            "boundingbox",
            "styles",
            "isvisible",
            "isenabled",
            "ischecked",
        ] {
            assert!(handles(action), "{action}");
            assert_eq!(
                execute(action, &json!({}), &mut state).await.unwrap_err(),
                "Browser not launched",
                "{action} did not reach the shared page command"
            );
        }
        for action in [
            "find",
            "frame",
            "nth",
            "getbyrole",
            "getbytext",
            "getbylabel",
            "getbyplaceholder",
            "getbyalttext",
            "getbytitle",
            "getbytestid",
        ] {
            assert!(handles(action), "{action}");
            let error = execute(action, &json!({}), &mut state).await.unwrap_err();
            assert!(
                error.starts_with("Missing '"),
                "{action} did not reach its query handler: {error}"
            );
        }
        let error = execute("mainframe", &json!({}), &mut state)
            .await
            .unwrap_err();
        assert_eq!(error, "Browser not launched");
        let error = execute("evalhandle", &json!({}), &mut state)
            .await
            .unwrap_err();
        assert_eq!(error, "Missing 'script' parameter");
    }

    #[tokio::test]
    async fn wait_variants_are_routed_to_the_page_handlers() {
        for action in ["waitforurl", "waitforloadstate", "waitforfunction"] {
            assert!(handles(action), "{action}");
        }
        let mut state = DaemonState::new();
        let (ff, _tx, calls) = fake_session().await;
        state.bidi = Some(ff);
        let result = execute(
            "waitforloadstate",
            &json!({"state": "none", "timeout": 50}),
            &mut state,
        )
        .await
        .unwrap();
        assert_eq!(result, json!({ "state": "none" }));
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn bare_wait_sleeps_and_returns_the_timeout_shape() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session().await;
        state.bidi = Some(ff);
        let result = execute("wait", &json!({"timeout": 5}), &mut state)
            .await
            .unwrap();
        assert_eq!(result, json!({ "waited": "timeout", "ms": 5 }));
    }

    #[tokio::test]
    async fn title_uses_the_top_context_when_a_frame_is_active() {
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let (mut ff, _tx, _) = fake_session_with(move |request| {
            seen.lock().unwrap().push(request.clone());
            json!({"type": "success", "result": {"type": "string", "value": "Page title"}})
        })
        .await;
        ff.contexts
            .record(&json!({"context": "ctx-frame", "parent": "ctx-active"}));
        ff.contexts.activate("ctx-frame");
        let mut state = DaemonState::new();
        state.bidi = Some(ff);

        assert_eq!(
            execute("title", &json!({}), &mut state).await.unwrap(),
            json!({"title": "Page title"})
        );
        assert_eq!(
            requests.lock().unwrap()[0]["params"]["target"]["context"],
            "ctx-active"
        );
    }

    #[tokio::test]
    async fn wait_variants_poll_then_report_the_timeout() {
        let mut state = DaemonState::new();
        let (ff, _tx, calls) = fake_session().await;
        state.bidi = Some(ff);
        let error = execute(
            "wait",
            &json!({"text": "Missing", "timeout": 50}),
            &mut state,
        )
        .await
        .unwrap_err();
        assert_eq!(error, "Wait timed out after 50ms");
        let error = execute(
            "wait",
            &json!({"selector": "#missing", "state": "hidden", "timeout": 50}),
            &mut state,
        )
        .await
        .unwrap_err();
        assert_eq!(error, "Wait timed out after 50ms");
        let call_count = calls.lock().unwrap().len();
        let error = execute(
            "waitforfunction",
            &json!({"expression": "true", "timeout": 30}),
            &mut state,
        )
        .await
        .unwrap_err();
        assert_eq!(error, "Wait timed out after 30ms");
        assert!(calls.lock().unwrap()[call_count..]
            .iter()
            .any(|call| call == "script.evaluate"));
    }

    #[tokio::test]
    async fn load_state_none_returns_without_polling() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session().await;
        state.bidi = Some(ff);
        let result = execute(
            "wait",
            &json!({"loadState": "none", "timeout": 50}),
            &mut state,
        )
        .await
        .unwrap();
        assert_eq!(result, json!({ "waited": "load", "state": "none" }));
    }

    #[tokio::test]
    async fn waitforurl_resolves_when_the_current_url_already_matches() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session().await;
        state.bidi = Some(ff);
        let result = execute(
            "waitforurl",
            &json!({"url": "*", "timeout": 50}),
            &mut state,
        )
        .await
        .unwrap();
        assert_eq!(result, json!({ "url": "" }));
    }

    #[tokio::test]
    async fn waitforloadstate_reports_the_load_state_timeout() {
        let mut state = DaemonState::new();
        let (ff, _tx, _) = fake_session().await;
        state.bidi = Some(ff);
        let error = execute("waitforloadstate", &json!({"timeout": 30}), &mut state)
            .await
            .unwrap_err();
        assert_eq!(error, "Timed out after 30ms waiting for load state 'load'");
    }

    #[tokio::test]
    async fn focus_reports_dialog_opened_when_onfocus_opens_a_prompt() {
        let prompt = json!({
            "type": "event",
            "method": "browsingContext.userPromptOpened",
            "params": { "context": "ctx-active", "type": "alert", "message": "focus" },
        });
        let events: std::sync::Arc<
            std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<Value>>>,
        > = std::sync::Arc::new(std::sync::Mutex::new(None));
        let sender = events.clone();
        let (mut ff, tx, _) = fake_session_with_replies(move |request| {
            if request["method"] == "script.callFunction"
                && request["params"]["functionDeclaration"] == FOCUS_JS
            {
                if let Some(tx) = sender.lock().unwrap().as_ref() {
                    tx.send(prompt.clone()).unwrap();
                }
                return FakeReply::Silent;
            }
            if request["method"] == "script.callFunction"
                && request["params"]["functionDeclaration"] == "() => document"
            {
                return FakeReply::Result(
                    json!({ "type": "success", "result": { "type": "node", "sharedId": "doc" } }),
                );
            }
            FakeReply::Result(
                json!({ "type": "success", "result": { "type": "boolean", "value": true } }),
            )
        })
        .await;
        *events.lock().unwrap() = Some(tx);
        ff.auto_dialog
            .store(false, std::sync::atomic::Ordering::Release);
        ff.refs
            .insert(("ctx-active".into(), "sid-1".into(), "doc".into()), 7);
        let mut state = DaemonState::new();
        state.bidi = Some(ff);
        state
            .ref_map
            .add_with_frame("e1".into(), Some(7), "textbox", "Name", None, None);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            execute("focus", &json!({ "selector": "@e1" }), &mut state),
        )
        .await
        .expect("focus must not stall when onfocus opens a prompt")
        .unwrap();
        assert_eq!(result["focused"], "@e1");
        assert_eq!(result["dialogOpened"], true);
    }

    #[tokio::test]
    async fn dialog_blocks_only_the_active_tab() {
        let mut state = DaemonState::new();
        let (mut ff, _tx, calls) = fake_session().await;
        ff.contexts.record(&json!({"context": "ctx-background"}));
        state.bidi = Some(ff);
        state.pending_dialog = Some(dialog("ctx-active", Some("ctx-active")));
        let e = execute("navigate", &json!({}), &mut state)
            .await
            .unwrap_err();
        assert!(e.contains("confirm dialog is blocking the page"), "{e}");
        for spec in command_spec::SPECS
            .iter()
            .filter(|spec| spec.on == command_spec::Protocols::CDP)
        {
            assert_eq!(
                execute(spec.action, &json!({}), &mut state)
                    .await
                    .unwrap_err(),
                format!(
                    "action_unsupported: `{}` requires Chrome (CDP) and is not supported on BiDi",
                    spec.action
                )
            );
        }
        assert_eq!(
            execute("unknown_action", &json!({}), &mut state)
                .await
                .unwrap_err(),
            "action_unsupported: `unknown_action` is not supported on BiDi"
        );
        assert!(calls.lock().unwrap().is_empty());
        assert!(dialog_guard("tab_list", &state).is_ok());
        state.pending_dialog = Some(dialog("ctx-iframe", Some("ctx-background")));
        assert!(dialog_guard("navigate", &state).is_ok());
        state.pending_dialog = Some(dialog("ctx-iframe", Some("ctx-active")));
        assert!(dialog_guard("navigate", &state).is_err());
        state.pending_dialog = Some(dialog("ctx-iframe", None));
        assert!(dialog_guard("navigate", &state).is_err());
        state.pending_dialog = Some(dialog("ctx-background", Some("ctx-background")));
        assert!(dialog_guard("navigate", &state).is_ok());
    }

    #[tokio::test]
    async fn user_agent_aliases_dispatch_and_update_session() {
        let mut state = DaemonState::new();
        let (ff, _tx, calls) = fake_session().await;
        state.bidi = Some(ff);
        for action in ["useragent", "user_agent"] {
            let cmd = json!({"userAgent": action});
            assert_eq!(execute(action, &cmd, &mut state).await.unwrap(), cmd);
            assert_eq!(
                state
                    .bidi
                    .as_ref()
                    .unwrap()
                    .emulation
                    .settings
                    .read()
                    .unwrap()
                    .user_agent
                    .as_deref(),
                Some(action)
            );
        }
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "emulation.setUserAgentOverride",
                "emulation.setUserAgentOverride"
            ]
        );
    }

    #[tokio::test]
    async fn pin_gone_blocks_page_commands_and_allows_recovery_actions() {
        let mut state = DaemonState::new();
        let (mut ff, _tx, calls) = fake_session().await;
        ff.contexts
            .set_url("ctx-active", "https://example.com/timeout");
        ff.set_pin(true);
        ff.contexts.remove("ctx-active");
        state.bidi = Some(ff);

        for (action, cmd) in [
            ("url", json!({})),
            ("evaluate", json!({"script": "1"})),
            ("navigate", json!({"url": "https://example.com"})),
            ("tab_close", json!({})),
            ("dialog", json!({"response": "accept"})),
        ] {
            let err = execute(action, &cmd, &mut state).await.unwrap_err();
            assert!(
                err.starts_with(crate::native::browser::TAB_GONE_PREFIX),
                "{action}: {err}"
            );
        }
        assert!(calls.lock().unwrap().is_empty());

        for (action, cmd) in [
            ("tab_list", json!({})),
            ("tab_new", json!({})),
            ("tab_switch", json!({"tabId": "t1"})),
            ("tab_close", json!({"tabId": "t2"})),
            ("window_new", json!({})),
            ("close", json!({})),
            ("dialog", json!({"response": "status"})),
        ] {
            assert!(
                pin_gone_error(action, &cmd, &state).is_none(),
                "{action} should be allowed while tab_gone"
            );
        }
    }
}
