//! `--observe` / `AGENT_BROWSER_OBSERVE=1`: attach a delta snapshot of the page
//! to the reply of the command that changed it.
//!
//! The observation is a normal `snapshot --delta` run against the same session
//! baseline, so it continues the revision series an explicit `snapshot` uses and
//! costs one full tree per page change. It is bounded by a timeout, obeys the
//! active policy for `snapshot`, and never parks a confirmation of its own.

use std::future::Future;
use std::pin::Pin;

use serde_json::{json, Map, Value};

use super::actions::DaemonState;

/// Actions whose successful reply can carry a page observation.
pub(crate) const OBSERVED_ACTIONS: &[&str] = &[
    "click",
    "dblclick",
    "tap",
    "swipe",
    "drag",
    "hover",
    "fill",
    "type",
    "press",
    "keyboard",
    "inserttext",
    "clear",
    "selectall",
    "setvalue",
    "select",
    "multiselect",
    "check",
    "uncheck",
    "upload",
    "dispatch",
    "wheel",
    "scroll",
    "scrollintoview",
    "navigate",
    "back",
    "forward",
    "reload",
    "wait",
    "waitforfunction",
    "waitforurl",
    "waitforloadstate",
];

/// Commands that dispatch a `find` subaction on their match.
const FIND_SUBACTION_COMMANDS: &[&str] = &[
    "getbyrole",
    "getbytext",
    "getbylabel",
    "getbyplaceholder",
    "getbyalttext",
    "getbytitle",
    "getbytestid",
    "nth",
];

/// `find` subactions that change the page. `text` and the rest only read it.
const OBSERVED_FIND_SUBACTIONS: &[&str] = &["click", "fill", "check", "hover"];

/// Whether a command changes the page, so an observation is worth attaching.
pub(crate) fn is_observable_command(cmd: &Value) -> bool {
    let Some(action) = cmd.get("action").and_then(Value::as_str) else {
        return false;
    };
    if OBSERVED_ACTIONS.contains(&action) {
        return true;
    }
    if FIND_SUBACTION_COMMANDS.contains(&action) {
        let subaction = cmd
            .get("subaction")
            .and_then(Value::as_str)
            .unwrap_or("click");
        return OBSERVED_FIND_SUBACTIONS.contains(&subaction);
    }
    false
}

/// How long the observation may add to a command before the reply gives up on it.
pub(crate) const OBSERVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

const OBSERVATION_TIMED_OUT: &str = "observation timed out";

type SnapshotRunner =
    for<'a> fn(
        &'a Value,
        &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

/// Adds `data.observation` to `resp` when the command asked for one. Every early
/// exit leaves `resp` untouched, and the observation never changes the primary
/// reply's `success`, `warning`, or `code`.
pub(crate) async fn attach(cmd: &Value, state: &mut DaemonState, resp: &mut Value) {
    attach_with(cmd, state, resp, OBSERVE_TIMEOUT, snapshot_future).await;
}

async fn attach_with(
    cmd: &Value,
    state: &mut DaemonState,
    resp: &mut Value,
    timeout: std::time::Duration,
    run: SnapshotRunner,
) {
    if cmd.get("observe").and_then(Value::as_bool) != Some(true)
        || !is_observable_command(cmd)
        || resp.get("success").and_then(Value::as_bool) != Some(true)
    {
        return;
    }
    // A reply whose data is a scalar (a bare title or URL) is not an action result.
    match resp.get("data") {
        None | Some(Value::Null) | Some(Value::Object(_)) => {}
        Some(_) => return,
    }
    if resp
        .get("data")
        .and_then(|data| data.get("confirmation_required"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return;
    }
    let dialog_open = resp
        .get("data")
        .and_then(|data| data.get("dialogOpened"))
        .and_then(Value::as_bool)
        == Some(true)
        || state.pending_dialog.is_some();
    if dialog_open {
        data_slot(resp).insert("observation".to_string(), json!({ "skipped": "dialog" }));
        return;
    }

    // A snapshot the policy denies, or one that would need its own confirmation,
    // is skipped rather than run or parked.
    if let Some(reason) = super::actions::observation_skip_reason(state) {
        data_slot(resp).insert("observation".to_string(), json!({ "skipped": reason }));
        return;
    }

    // Classic WebDriver sessions hold a stateful driver-side frame cursor that
    // cannot be rolled back atomically if an observation times out mid-walk.
    if state.webdriver.is_some() {
        data_slot(resp).insert(
            "observation".to_string(),
            json!({ "skipped": "unsupported_engine" }),
        );
        return;
    }

    // A frame-scoped observation renders another frame's tree, which must not
    // replace the tab's implicit `diff snapshot` baseline.
    let framed = state.active_frame_id.is_some();
    let snapshot = observation_command(state, framed);
    let checkpoint = state.checkpoint_observation();
    // The primary reply already carries its own warning and no staged failure
    // data, so anything the snapshot queues belongs to the observation.
    let queued = state.take_action_warning();
    let result = match tokio::time::timeout(timeout, run(&snapshot, state)).await {
        Ok(result) => result,
        Err(_) => Err(OBSERVATION_TIMED_OUT.to_string()),
    };
    if result.is_err() {
        // A snapshot that failed or ran out of time leaves no trace: refs and
        // the delta baseline must match what the successful action left behind.
        state.restore_observation(checkpoint);
    } else if framed {
        // The tab keeps the baseline its earlier full-tab snapshot set, so a
        // bare `diff snapshot` after `mainframe` still diffs against that tree.
        state.restore_snapshot_baseline(checkpoint);
    }
    let warning = state.take_action_warning();
    state.discard_error_data();
    if let Some(queued) = queued {
        state.push_action_warning(&queued);
    }

    match result {
        Ok(mut value) => {
            if let (Some(warning), Some(object)) = (warning, value.as_object_mut()) {
                object.insert("warning".to_string(), json!(warning));
            }
            data_slot(resp).insert("observation".to_string(), value);
        }
        Err(error) => {
            let friendly = super::browser::to_ai_friendly_error(&error);
            data_slot(resp).insert("observation".to_string(), json!({ "error": friendly }));
        }
    }
}

/// The snapshot call is the largest future involved; boxing it keeps it out of
/// the state machine of every command that carries an observation.
fn snapshot_future<'a>(
    cmd: &'a Value,
    state: &'a mut DaemonState,
) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
    if state.protocol() == Some(super::command_spec::Protocol::Bidi) {
        Box::pin(super::bidi::snapshot::snapshot(cmd, state))
    } else {
        Box::pin(super::actions::handle_snapshot(cmd, state))
    }
}

/// The snapshot command that continues the session's delta series.
fn observation_command(state: &DaemonState, framed: bool) -> Value {
    let baseline = active_session_key(state).and_then(|key| state.delta_baseline_options(&key));
    baseline_snapshot_command(baseline.as_deref(), framed)
}

/// The page session key `snapshot_response` records revisions under.
fn active_session_key(state: &DaemonState) -> Option<String> {
    #[cfg(test)]
    if let Some(key) = state.session_key_override.as_deref() {
        return Some(key.to_string());
    }
    if state.protocol() == Some(super::command_spec::Protocol::Bidi) {
        return state
            .bidi
            .as_ref()
            .map(|ff| ff.active_tab().to_string())
            .filter(|tab| !tab.is_empty());
    }
    if state.browser.is_none() {
        return state
            .webdriver
            .as_ref()
            .and_then(|webdriver| webdriver.session_key().ok());
    }
    state
        .browser
        .as_ref()
        .and_then(|manager| manager.active_session_id().ok())
        .map(str::to_string)
}

/// Rebuilds the snapshot command from the stored option set. A different set
/// would force a full snapshot instead of a delta against the same baseline.
/// A frame-scoped observation always asks for a full tree because the baseline
/// key does not record frames.
fn baseline_snapshot_command(baseline: Option<&str>, framed: bool) -> Value {
    let mut cmd = Map::new();
    let stored = baseline
        .and_then(|options| serde_json::from_str::<Value>(options).ok())
        .filter(Value::is_object);
    match stored {
        Some(stored) => {
            // A tab-level CSS selector belongs to the parent document and must
            // not be replayed inside a selected child frame.
            if !framed {
                if let Some(selector) = stored.get("selector").and_then(Value::as_str) {
                    cmd.insert("selector".to_string(), json!(selector));
                }
            }
            for flag in ["interactive", "compact", "cursor", "urls"] {
                if stored.get(flag).and_then(Value::as_bool) == Some(true) {
                    cmd.insert(flag.to_string(), json!(true));
                }
            }
            if let Some(depth) = stored.get("depth").and_then(Value::as_u64) {
                cmd.insert("maxDepth".to_string(), json!(depth));
            }
        }
        // A page the agent has not seen yet is most useful as interactive entries.
        None => {
            cmd.insert("interactive".to_string(), json!(true));
        }
    }
    cmd.insert("action".to_string(), json!("snapshot"));
    // A frame tree must not replace the tab's revision baseline, whose key
    // ignores frames (O8b), so a frame-scoped observation is one plain full
    // snapshot that moves no revision.
    cmd.insert("delta".to_string(), json!(!framed));
    Value::Object(cmd)
}

/// `resp["data"]` as an object, created when the reply carried none.
fn data_slot(resp: &mut Value) -> &mut Map<String, Value> {
    if !resp.get("data").is_some_and(Value::is_object) {
        resp["data"] = json!({});
    }
    resp["data"]
        .as_object_mut()
        .expect("data was just replaced with an object")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::actions::PendingDialog;

    fn commands(action: &str) -> Value {
        json!({ "id": "1", "action": action, "observe": true })
    }

    async fn unchanged(state: &mut DaemonState, cmd: &Value, resp: &mut Value) -> String {
        let before = serde_json::to_string(resp).unwrap();
        attach(cmd, state, resp).await;
        assert_eq!(serde_json::to_string(resp).unwrap(), before);
        before
    }

    #[test]
    fn every_observed_action_is_observable() {
        for action in OBSERVED_ACTIONS {
            assert!(
                is_observable_command(&json!({ "action": action })),
                "{action}"
            );
        }
    }

    #[test]
    fn find_commands_observe_only_page_changing_subactions() {
        for action in FIND_SUBACTION_COMMANDS {
            assert!(
                is_observable_command(&json!({ "action": action })),
                "{action}"
            );
            for subaction in ["click", "fill", "check", "hover"] {
                assert!(
                    is_observable_command(&json!({ "action": action, "subaction": subaction })),
                    "{action} {subaction}"
                );
            }
            for subaction in ["text", "press", "select"] {
                assert!(
                    !is_observable_command(&json!({ "action": action, "subaction": subaction })),
                    "{action} {subaction}"
                );
            }
        }
    }

    #[test]
    fn reads_and_session_commands_are_not_observable() {
        for action in [
            "snapshot",
            "gettext",
            "evaluate",
            "screenshot",
            "tab_new",
            "tab_switch",
            "dialog",
            "confirm",
            "deny",
            "launch",
            "close",
            "find",
        ] {
            assert!(
                !is_observable_command(&json!({ "action": action })),
                "{action}"
            );
        }
        assert!(!is_observable_command(&json!({})));
        assert!(!is_observable_command(&json!({ "action": 7 })));
        assert!(!is_observable_command(
            &json!({ "action": "waitfordownload" })
        ));
    }

    #[test]
    fn wait_commands_are_observable() {
        for action in ["wait", "waitforfunction", "waitforurl", "waitforloadstate"] {
            assert!(
                is_observable_command(&json!({ "action": action })),
                "{action}"
            );
        }
    }

    #[tokio::test]
    async fn missing_or_false_observe_leaves_the_reply_alone() {
        let mut state = DaemonState::new();
        let mut resp = json!({ "success": true, "data": { "clicked": "@e1" } });
        unchanged(&mut state, &json!({ "action": "click" }), &mut resp).await;
        unchanged(
            &mut state,
            &json!({ "action": "click", "observe": false }),
            &mut resp,
        )
        .await;
        unchanged(
            &mut state,
            &json!({ "action": "click", "observe": "yes" }),
            &mut resp,
        )
        .await;
    }

    #[tokio::test]
    async fn reads_are_skipped_even_with_observe() {
        let mut state = DaemonState::new();
        let mut resp = json!({ "success": true, "data": { "snapshot": "tree" } });
        unchanged(&mut state, &commands("snapshot"), &mut resp).await;
    }

    #[tokio::test]
    async fn failed_commands_get_no_observation() {
        let mut state = DaemonState::new();
        let mut resp = json!({ "success": false, "error": "no such ref" });
        unchanged(&mut state, &commands("click"), &mut resp).await;
    }

    #[tokio::test]
    async fn scalar_data_is_left_alone() {
        let mut state = DaemonState::new();
        let mut resp = json!({ "success": true, "data": "https://example.com" });
        unchanged(&mut state, &commands("navigate"), &mut resp).await;
        let mut null_data = json!({ "success": true, "data": null });
        let before = serde_json::to_string(&null_data).unwrap();
        attach(&commands("navigate"), &mut state, &mut null_data).await;
        assert_ne!(serde_json::to_string(&null_data).unwrap(), before);
        assert!(null_data["data"]["observation"].is_object());
    }

    #[tokio::test]
    async fn confirmation_required_is_left_alone() {
        let mut state = DaemonState::new();
        let mut resp = json!({
            "success": true,
            "data": { "confirmation_required": true, "action": "click" }
        });
        unchanged(&mut state, &commands("click"), &mut resp).await;
    }

    #[tokio::test]
    async fn dialog_opened_skips_the_snapshot() {
        let mut state = DaemonState::new();
        let mut resp = json!({
            "success": true,
            "data": { "clicked": "@e1", "dialogOpened": true }
        });
        attach(&commands("click"), &mut state, &mut resp).await;
        assert_eq!(resp["data"]["observation"]["skipped"], "dialog");
        assert!(resp["data"]["observation"].get("snapshot").is_none());
        assert_eq!(resp["success"], true);
        assert_eq!(resp["data"]["clicked"], "@e1");
    }

    #[tokio::test]
    async fn a_pending_dialog_skips_the_snapshot() {
        let mut state = DaemonState::new();
        state.pending_dialog = Some(PendingDialog {
            dialog_type: "confirm".to_string(),
            message: "leave?".to_string(),
            url: "https://example.com/".to_string(),
            default_prompt: None,
            session_id: None,
            owner_context: None,
        });
        let mut resp = json!({ "success": true, "data": null });
        attach(&commands("click"), &mut state, &mut resp).await;
        assert_eq!(resp["data"]["observation"]["skipped"], "dialog");
        assert!(resp["data"]["observation"].get("snapshot").is_none());
    }

    #[tokio::test]
    async fn a_browserless_snapshot_reports_only_the_observation() {
        let mut state = DaemonState::new();
        let mut resp = json!({ "success": true, "data": null, "warning": "STILL_SCROLLING" });
        attach(&commands("click"), &mut state, &mut resp).await;
        let observation = &resp["data"]["observation"];
        assert!(
            observation["error"].as_str().is_some_and(|e| !e.is_empty()),
            "{resp}"
        );
        assert_eq!(resp["success"], true);
        assert_eq!(resp["warning"], "STILL_SCROLLING");
        assert!(resp.get("code").is_none());
        assert!(state.pending_action_warning().is_none());
    }

    #[test]
    fn a_first_observation_asks_for_interactive_entries() {
        assert_eq!(
            baseline_snapshot_command(None, false),
            json!({ "action": "snapshot", "delta": true, "interactive": true })
        );
        assert_eq!(
            baseline_snapshot_command(Some("not json"), false),
            json!({ "action": "snapshot", "delta": true, "interactive": true })
        );
        assert_eq!(
            baseline_snapshot_command(Some("[1, 2]"), false),
            json!({ "action": "snapshot", "delta": true, "interactive": true })
        );
    }

    #[test]
    fn a_baseline_replays_its_own_option_set() {
        let stored = json!({
            "selector": "#main",
            "interactive": true,
            "compact": true,
            "depth": 4,
            "urls": true,
        })
        .to_string();
        assert_eq!(
            baseline_snapshot_command(Some(&stored), false),
            json!({
                "action": "snapshot",
                "delta": true,
                "selector": "#main",
                "interactive": true,
                "compact": true,
                "maxDepth": 4,
                "urls": true,
            })
        );
        let bare = json!({
            "selector": null,
            "interactive": false,
            "compact": false,
            "depth": null,
            "urls": false,
        })
        .to_string();
        assert_eq!(
            baseline_snapshot_command(Some(&bare), false),
            json!({ "action": "snapshot", "delta": true })
        );
    }

    #[test]
    fn a_frame_scoped_observation_asks_for_a_full_snapshot() {
        for baseline in [None, Some("not json")] {
            let cmd = baseline_snapshot_command(baseline, true);
            assert_eq!(cmd["delta"], false, "{cmd}");
            assert!(cmd.get("full").is_none(), "{cmd}");
        }
        assert_eq!(baseline_snapshot_command(None, false)["delta"], true);
    }

    #[test]
    fn a_frame_scoped_observation_drops_the_tab_baseline_selector() {
        let stored = json!({
            "selector": "#app",
            "interactive": true,
            "compact": true,
            "depth": 4,
            "urls": true,
        })
        .to_string();
        assert_eq!(
            baseline_snapshot_command(Some(&stored), true),
            json!({
                "action": "snapshot",
                "delta": false,
                "interactive": true,
                "compact": true,
                "maxDepth": 4,
                "urls": true,
            })
        );
        assert_eq!(
            baseline_snapshot_command(Some(&stored), false)["selector"],
            "#app"
        );
    }

    /// ctate's selector case: a tab baseline taken with `-s "#app"` continues on
    /// the main frame and must not be replayed inside a selected child frame.
    #[tokio::test]
    async fn a_frame_observation_does_not_replay_the_tab_baseline_selector() {
        use crate::native::actions::{snapshot_options, snapshot_response};
        use crate::native::snapshot::SnapshotOutput;

        let session = "tab-session".to_string();
        let mut state = DaemonState::new();
        let tab_command = json!({ "action": "snapshot", "delta": true, "selector": "#app" });
        snapshot_response(
            &tab_command,
            &mut state,
            session.clone(),
            &snapshot_options(&tab_command),
            Default::default(),
            SnapshotOutput {
                tree: "- main tab tree".to_string(),
                refs: Vec::new(),
            },
            "https://example.test/".to_string(),
        )
        .expect("tab snapshot");
        state.session_key_override = Some(session);

        let main = observation_command(&state, false);
        assert_eq!(main["selector"], "#app", "{main}");
        assert_eq!(main["delta"], true, "{main}");

        state.active_frame_id = Some("frame-1".to_string());
        let framed = observation_command(&state, true);
        assert!(framed.get("selector").is_none(), "{framed}");
        assert_eq!(framed["delta"], false, "{framed}");

        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            OBSERVE_TIMEOUT,
            selector_free_frame_runner,
        )
        .await;
        assert_eq!(
            resp["data"]["observation"]["snapshot"],
            json!("- frame tree"),
            "{resp}"
        );
    }

    fn selector_free_frame_runner<'a>(
        cmd: &'a Value,
        _state: &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        Box::pin(async move {
            assert!(cmd.get("selector").is_none(), "{cmd}");
            Ok(json!({ "snapshot": "- frame tree" }))
        })
    }

    fn frame_snapshot_runner<'a>(
        cmd: &'a Value,
        state: &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        Box::pin(async move {
            let options = crate::native::actions::snapshot_options(cmd);
            crate::native::actions::snapshot_response(
                cmd,
                state,
                "tab-session".to_string(),
                &options,
                Default::default(),
                crate::native::snapshot::SnapshotOutput {
                    tree: "- nested frame tree".to_string(),
                    refs: Vec::new(),
                },
                "https://example.test/".to_string(),
            )
        })
    }

    /// ctate's sequence: a full-tab snapshot, a frame-scoped observation, then a
    /// bare `diff snapshot` after returning to the main frame.
    #[tokio::test]
    async fn a_frame_scoped_observation_keeps_the_tab_diff_snapshot_baseline() {
        use crate::native::actions::{
            diff_snapshot_response, diff_snapshot_scope, snapshot_options, snapshot_response,
        };
        use crate::native::element::RefMap;
        use crate::native::snapshot::SnapshotOutput;

        let session = "tab-session".to_string();
        let mut state = DaemonState::new();

        // 1. A full-tab snapshot becomes the tab's implicit `diff snapshot` baseline.
        let tab_command = json!({ "action": "snapshot", "delta": true });
        let tab_options = snapshot_options(&tab_command);
        let tab_snapshot = snapshot_response(
            &tab_command,
            &mut state,
            session.clone(),
            &tab_options,
            Default::default(),
            SnapshotOutput {
                tree: "- main tab tree".to_string(),
                refs: Vec::new(),
            },
            "https://example.test/".to_string(),
        )
        .expect("tab snapshot");
        assert_eq!(tab_snapshot["snapshot"]["kind"], "full", "{tab_snapshot}");

        // 2. Entering a frame and observing there captures a full frame tree.
        state.active_frame_id = Some("frame-1".to_string());
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            OBSERVE_TIMEOUT,
            frame_snapshot_runner,
        )
        .await;
        assert_eq!(
            resp["data"]["observation"]["snapshot"],
            json!("- nested frame tree"),
            "{resp}"
        );

        // 3. Back on the main frame, a bare `diff snapshot` uses the tab baseline
        // instead of failing with `baseline_mismatch`.
        state.active_frame_id = None;
        let scope = diff_snapshot_scope(&json!({}), &state, &session).expect("tab baseline");
        assert_eq!(scope.options().interactive, tab_options.interactive);
        let diff = diff_snapshot_response(
            &json!({}),
            &mut state,
            session.clone(),
            scope,
            SnapshotOutput {
                tree: "- main tab tree".to_string(),
                refs: Vec::new(),
            },
            RefMap::new(),
        )
        .expect("bare diff snapshot");
        assert_eq!(diff["changed"], false, "{diff}");
        assert_eq!(diff["additions"], 0, "{diff}");
        assert_eq!(diff["removals"], 0, "{diff}");

        // 4. The baseline is state a request cannot name: an explicit `snapshot`
        // carrying `preserveBaseline` still becomes the tab's new baseline.
        snapshot_response(
            &json!({ "action": "snapshot", "delta": true, "preserveBaseline": true }),
            &mut state,
            session.clone(),
            &snapshot_options(&json!({})),
            Default::default(),
            SnapshotOutput {
                tree: "- tab after reload".to_string(),
                refs: Vec::new(),
            },
            "https://example.test/".to_string(),
        )
        .expect("explicit snapshot");
        let scope = diff_snapshot_scope(&json!({}), &state, &session).expect("explicit baseline");
        let moved = diff_snapshot_response(
            &json!({}),
            &mut state,
            session,
            scope,
            SnapshotOutput {
                tree: "- tab after reload".to_string(),
                refs: Vec::new(),
            },
            RefMap::new(),
        )
        .expect("diff after explicit snapshot");
        assert_eq!(moved["changed"], false, "{moved}");
    }

    fn policy(value: serde_json::Value) -> crate::native::policy::ActionPolicy {
        serde_json::from_value(value).expect("policy")
    }

    #[tokio::test]
    async fn a_denied_snapshot_policy_skips_the_observation() {
        let mut state = DaemonState::new();
        state.policy = Some(policy(json!({ "deny": ["snapshot"] })));
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach(&commands("click"), &mut state, &mut resp).await;
        assert_eq!(resp["data"]["observation"]["skipped"], "policy", "{resp}");
        assert!(
            resp["data"]["observation"].get("snapshot").is_none(),
            "{resp}"
        );
        assert_eq!(resp["data"]["clicked"], "#go");
        assert!(state.pending_confirmation.is_none());
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn a_confirmed_snapshot_policy_skips_the_observation() {
        let mut state = DaemonState::new();
        state.policy = Some(policy(json!({ "confirm": ["snapshot"] })));
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach(&commands("click"), &mut state, &mut resp).await;
        assert_eq!(
            resp["data"]["observation"]["skipped"], "confirmation_required",
            "{resp}"
        );
        assert!(
            resp["data"]["observation"].get("snapshot").is_none(),
            "{resp}"
        );
        assert!(
            state.pending_confirmation.is_none(),
            "an observation never parks a confirmation"
        );
    }

    #[tokio::test]
    async fn a_confirmation_category_for_snapshot_skips_the_observation() {
        let mut state = DaemonState::new();
        state.confirm_actions = crate::native::policy::ConfirmActions::parse("snapshot");
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach(&commands("click"), &mut state, &mut resp).await;
        assert_eq!(
            resp["data"]["observation"]["skipped"], "confirmation_required",
            "{resp}"
        );
        assert!(state.pending_confirmation.is_none());
    }

    #[tokio::test]
    async fn an_allowed_snapshot_policy_does_not_skip_the_observation() {
        let mut state = DaemonState::new();
        state.policy = Some(policy(json!({ "allow": ["click", "snapshot"] })));
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach(&commands("click"), &mut state, &mut resp).await;
        assert!(
            resp["data"]["observation"].get("skipped").is_none(),
            "{resp}"
        );
        assert!(resp["data"]["observation"]["error"].is_string(), "{resp}");
    }

    fn stalled_snapshot<'a>(
        _cmd: &'a Value,
        _state: &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        Box::pin(std::future::pending())
    }

    fn polluting_stalled_snapshot<'a>(
        _cmd: &'a Value,
        state: &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        state.pollute_observation_state();
        Box::pin(std::future::pending())
    }

    fn polluting_failed_snapshot<'a>(
        _cmd: &'a Value,
        state: &'a mut DaemonState,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        state.pollute_observation_state();
        Box::pin(async { Err("snapshot failed".to_string()) })
    }

    #[tokio::test]
    async fn a_timed_out_observation_rolls_back_the_page_state() {
        let mut state = DaemonState::new();
        let before = state.observation_state_fingerprint();
        // The polluting runner really moves the checkpointed state, so the
        // restore assertions below cannot pass vacuously.
        let mut probe = DaemonState::new();
        let probe_before = probe.observation_state_fingerprint();
        probe.pollute_observation_state();
        assert_ne!(probe.observation_state_fingerprint(), probe_before);
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            std::time::Duration::from_millis(5),
            polluting_stalled_snapshot,
        )
        .await;

        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(
            resp["data"]["observation"]["error"], OBSERVATION_TIMED_OUT,
            "{resp}"
        );
        assert_eq!(resp["data"]["clicked"], "#go", "{resp}");
        assert_eq!(
            state.observation_state_fingerprint(),
            before,
            "a timed-out observation must not move refs or baselines"
        );
    }

    #[tokio::test]
    async fn a_failed_observation_rolls_back_the_page_state() {
        let mut state = DaemonState::new();
        let before = state.observation_state_fingerprint();
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            OBSERVE_TIMEOUT,
            polluting_failed_snapshot,
        )
        .await;

        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(
            resp["data"]["observation"]["error"], "snapshot failed",
            "{resp}"
        );
        assert_eq!(
            state.observation_state_fingerprint(),
            before,
            "a failed observation must not move refs or baselines"
        );
    }

    #[tokio::test]
    async fn a_stalled_snapshot_times_out_without_failing_the_primary_reply() {
        let mut state = DaemonState::new();
        let mut resp =
            json!({ "success": true, "data": { "clicked": "#go" }, "warning": "STILL_SCROLLING" });
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            std::time::Duration::from_millis(5),
            stalled_snapshot,
        )
        .await;
        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(resp["warning"], "STILL_SCROLLING", "{resp}");
        assert_eq!(resp["data"]["clicked"], "#go", "{resp}");
        assert_eq!(
            resp["data"]["observation"]["error"], OBSERVATION_TIMED_OUT,
            "{resp}"
        );
        assert!(state.pending_action_warning().is_none());
    }

    #[tokio::test]
    async fn a_webdriver_session_skips_observation_without_touching_backend() {
        let mut state = DaemonState::new();
        state.webdriver = Some(super::super::webdriver::backend::WebDriverSession::new(
            super::super::webdriver::client::WebDriverClient::new_stub_with_session(
                9,
                "obs-wd".to_string(),
            ),
        ));
        let before = state.observation_state_fingerprint();
        let mut resp = json!({ "success": true, "data": { "clicked": "#go" } });
        attach_with(
            &commands("click"),
            &mut state,
            &mut resp,
            OBSERVE_TIMEOUT,
            polluting_stalled_snapshot,
        )
        .await;
        assert_eq!(resp["success"], true, "{resp}");
        assert_eq!(
            resp["data"]["observation"]["skipped"], "unsupported_engine",
            "{resp}"
        );
        assert_eq!(state.observation_state_fingerprint(), before);
    }
}
