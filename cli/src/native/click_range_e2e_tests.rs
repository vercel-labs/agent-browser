//! End-to-end tests for the click and range campaign.
//!
//! These tests launch a real Chrome instance and exercise the full command
//! pipeline. They require Chrome to be installed and are marked `#[ignore]`
//! so they don't run during normal `cargo test`.
//!
//! Run serially to avoid Chrome instance contention:
//!   cargo test click_range_e2e_tests -- --ignored --test-threads=1

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::actions::{execute_command, DaemonState};

fn assert_success(resp: &Value) {
    assert_eq!(
        resp.get("success").and_then(|v| v.as_bool()),
        Some(true),
        "Expected success but got: {}",
        serde_json::to_string_pretty(resp).unwrap_or_default()
    );
}

fn get_data(resp: &Value) -> &Value {
    resp.get("data").expect("Missing 'data' in response")
}

async fn assert_evaluate(state: &mut DaemonState, id: &str, script: &str, expected: Value) {
    let resp = execute_command(
        &json!({ "id": id, "action": "evaluate", "script": script }),
        state,
    )
    .await;
    assert_success(&resp);
    assert_eq!(get_data(&resp)["result"], expected);
}

fn assert_error_code(resp: &Value, code: &str) {
    assert_eq!(
        resp.get("success").and_then(Value::as_bool),
        Some(false),
        "Expected failure but got: {}",
        serde_json::to_string_pretty(resp).unwrap_or_default()
    );
    assert_eq!(
        resp.get("code").and_then(Value::as_str),
        Some(code),
        "{}",
        serde_json::to_string_pretty(resp).unwrap_or_default()
    );
}

/// Serves one static page for every request on an ephemeral loopback port.
async fn campaign_serve(body: &'static str) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://127.0.0.1:{}/",
        listener.local_addr().unwrap().port()
    );
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0; 4096];
                let _ = stream.read(&mut buffer).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (url, server)
}

async fn campaign_open(state: &mut DaemonState, url: &str) {
    assert_success(
        &execute_command(
            &json!({"id": "launch", "action": "launch", "headless": true}),
            state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "nav", "action": "navigate", "url": url}),
            state,
        )
        .await,
    );
}

#[tokio::test]
#[ignore]
async fn e2e_campaign_click_hidden_check_control_under_its_own_face() {
    let (url, server) = campaign_serve(concat!(
        "<!doctype html><style>",
        ".wrap{position:relative;display:inline-block;width:22px;height:22px;margin:24px}",
        ".wrap input{position:absolute;inset:0;margin:0;opacity:0}",
        ".face{position:absolute;inset:0;border:2px solid #777;border-radius:50%}",
        ".wide{width:170px}",
        "</style><body style='margin:0'>",
        "<span class='wrap'><input id='q-no' type='radio' name='q' value='No' aria-label='No'><div class='face'></div></span>",
        "<span class='wrap'><input id='cb' type='checkbox' aria-label='Agree'><div class='face'></div></span>",
        "<span class='wrap wide'><input id='q-blocked' type='radio' name='r' aria-label='Blocked'><div class='face'></div>",
        "<a id='trap' href='/trap' style='position:absolute;left:0;top:0;width:60px;height:22px'>Terms</a></span>",
        "<div style='position:relative;width:90px;height:40px;margin:24px'>",
        "<span class='wrap'><input id='q-banner' type='radio' name='s' aria-label='Bannered'><div class='face'></div></span>",
        "<div id='consent' style='position:absolute;inset:0;background:#eee'><button id='accept'>Accept</button></div>",
        "</div>",
        "<script>",
        "window.__ev = {};",
        "for (const id of ['q-no', 'cb']) {",
        "  const el = document.getElementById(id);",
        "  window.__ev[id] = { input: 0, change: 0, keydown: 0, keyup: 0, click: 0 };",
        "  for (const name of Object.keys(window.__ev[id])) el.addEventListener(name, () => { window.__ev[id][name] += 1; });",
        "}",
        "</script></body>"
    ))
    .await;

    let mut state = DaemonState::new();
    campaign_open(&mut state, &url).await;

    let snapshot = execute_command(&json!({"id": "snap", "action": "snapshot"}), &mut state).await;
    assert_success(&snapshot);
    let refs = get_data(&snapshot)["refs"]
        .as_object()
        .expect("snapshot refs should be an object");
    let ref_for = |name: &str| {
        refs.iter()
            .find(|(_, metadata)| metadata["name"].as_str() == Some(name))
            .map(|(reference, _)| reference.clone())
            .unwrap_or_else(|| panic!("no ref named {name}: {snapshot}"))
    };

    // (a) A radio with no label, drawn under its own face: the press activates
    // it from the keyboard, so the page sees one real key and change.
    let radio_ref = ref_for("No");
    assert_success(
        &execute_command(
            &json!({"id": "radio", "action": "click", "selector": format!("@{radio_ref}")}),
            &mut state,
        )
        .await,
    );
    let checked = execute_command(
        &json!({"id": "radio-state", "action": "ischecked", "selector": "#q-no"}),
        &mut state,
    )
    .await;
    assert_success(&checked);
    assert_eq!(get_data(&checked)["checked"], true, "{checked}");
    assert_evaluate(
        &mut state,
        "radio-events",
        "window.__ev['q-no'].input === 1 && window.__ev['q-no'].change === 1 \
         && window.__ev['q-no'].keydown === 1 && window.__ev['q-no'].keyup === 1",
        json!(true),
    )
    .await;
    assert_evaluate(&mut state, "radio-path", "location.pathname", json!("/")).await;

    // (b) The same for a checkbox, which the second press toggles back.
    let checkbox_ref = ref_for("Agree");
    for (id, expected) in [("cb-on", true), ("cb-off", false)] {
        assert_success(
            &execute_command(
                &json!({"id": id, "action": "click", "selector": format!("@{checkbox_ref}")}),
                &mut state,
            )
            .await,
        );
        let state_now = execute_command(
            &json!({"id": format!("{id}-state"), "action": "ischecked", "selector": "#cb"}),
            &mut state,
        )
        .await;
        assert_success(&state_now);
        assert_eq!(
            get_data(&state_now)["checked"],
            json!(expected),
            "{state_now}"
        );
    }
    assert_evaluate(
        &mut state,
        "cb-events",
        "window.__ev['cb'].input === 2 && window.__ev['cb'].change === 2 \
         && window.__ev['cb'].keyup === 2",
        json!(true),
    )
    .await;

    // Only a plain click can be finished from the keyboard: a double click is
    // still refused instead of toggling the control once.
    let double = execute_command(
        &json!({"id": "double", "action": "dblclick", "selector": format!("@{radio_ref}")}),
        &mut state,
    )
    .await;
    assert_eq!(
        double["success"], false,
        "expected a double click on a face-covered control to be refused: {double}"
    );
    assert!(
        double["error"]
            .as_str()
            .unwrap_or("")
            .contains("only a plain click"),
        "expected the plain-click refusal: {double}"
    );

    // (c) A wrapper that holds another control is not the control's own face:
    // the press is still refused, through the ref path and by selector.
    let blocked_ref = ref_for("Blocked");
    for (id, selector) in [
        ("blocked-ref", format!("@{blocked_ref}")),
        ("blocked-selector", "#q-blocked".to_string()),
    ] {
        let refused = execute_command(
            &json!({"id": id, "action": "click", "selector": selector}),
            &mut state,
        )
        .await;
        assert_eq!(
            refused["success"], false,
            "expected a wrapper holding a link to be refused: {refused}"
        );
        assert!(
            refused["error"]
                .as_str()
                .unwrap_or("")
                .contains("covered by <div.face>"),
            "expected the drawn face in the refusal: {refused}"
        );
    }

    // (d) A consent banner over the control is not its face either.
    let banner = execute_command(
        &json!({"id": "banner", "action": "click", "selector": "#q-banner"}),
        &mut state,
    )
    .await;
    assert_eq!(
        banner["success"], false,
        "expected a banner-covered control to be refused: {banner}"
    );
    assert!(
        banner["error"]
            .as_str()
            .unwrap_or("")
            .contains("covered by"),
        "expected the banner in the refusal: {banner}"
    );
    for (id, selector) in [("q-blocked", "#q-blocked"), ("q-banner", "#q-banner")] {
        let state_now = execute_command(
            &json!({"id": format!("{id}-state"), "action": "ischecked", "selector": selector}),
            &mut state,
        )
        .await;
        assert_success(&state_now);
        assert_eq!(get_data(&state_now)["checked"], false, "{state_now}");
    }

    // (e) A press handler above the face's own container still runs when the
    // Space press bubbles its click, and it sees the control as its target
    // rather than the face. The face therefore no longer stands in for a
    // pointer press: the click is refused and the control keeps its state.
    assert_evaluate(
        &mut state,
        "delegated",
        "window.__up = 0; document.body.addEventListener('pointerup', () => { window.__up += 1; }); true",
        json!(true),
    )
    .await;
    let delegated = execute_command(
        &json!({"id": "delegated", "action": "click", "selector": format!("@{checkbox_ref}")}),
        &mut state,
    )
    .await;
    assert_eq!(
        delegated["success"], false,
        "expected a press handler above the container to refuse the click: {delegated}"
    );
    assert!(
        delegated["error"]
            .as_str()
            .unwrap_or("")
            .contains("covered by <div.face>"),
        "expected the drawn face in the refusal: {delegated}"
    );
    assert_evaluate(&mut state, "delegated-up", "window.__up", json!(0)).await;
    assert_evaluate(
        &mut state,
        "delegated-events",
        "window.__ev['cb'].input === 2 && window.__ev['cb'].change === 2",
        json!(true),
    )
    .await;

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_campaign_click_link_under_same_destination_overlay() {
    let (url, server) = campaign_serve(concat!(
        "<!doctype html><body style='margin:0'>",
        // A plain headline link and a plain overlay link to the same page.
        "<article style='position:relative;width:260px;height:60px;margin:20px'>",
        "<h3 style='margin:4px'><a id='headline' href='/story/2'>New bridge opens downtown</a></h3>",
        "<a id='overlay' href='/story/2' tabindex='-1' style='position:absolute;inset:0'></a>",
        "</article>",
        // A different target is a different destination, even with one URL.
        "<article style='position:relative;width:260px;height:40px;margin:20px'>",
        "<h3 style='margin:4px'><a id='weather' href='/story/3'>Weather</a></h3>",
        "<a id='blank' href='/story/3' target='_blank' tabindex='-1' style='position:absolute;inset:0'></a>",
        "</article>",
        // An advert overlay points elsewhere.
        "<article style='position:relative;width:260px;height:40px;margin:20px'>",
        "<h3 style='margin:4px'><a id='story' href='/story/2'>Story</a></h3>",
        "<a id='ad' href='/ad' tabindex='-1' style='position:absolute;inset:0'></a>",
        "</article>",
        // Only the overlay asks for a download, so the two presses differ.
        "<article style='position:relative;width:260px;height:40px;margin:20px'>",
        "<h3 style='margin:4px'><a id='report' href='/story/5'>Report</a></h3>",
        "<a id='save' href='/story/5' download tabindex='-1' style='position:absolute;inset:0'></a>",
        "</article>",
        // An overlay that would send a fuller referrer than the covered link is
        // a different navigation, even to the same page.
        "<article style='position:relative;width:260px;height:40px;margin:20px'>",
        "<h3 style='margin:4px'><a id='policy' href='/story/7' referrerpolicy='same-origin'>Quarterly policy</a></h3>",
        "<a id='policy-overlay' href='/story/7' referrerpolicy='unsafe-url' tabindex='-1' style='position:absolute;inset:0'></a>",
        "</article>",
        // The same policy on both links is the same press.
        "<article style='position:relative;width:260px;height:40px;margin:20px'>",
        "<h3 style='margin:4px'><a id='policy-same' href='/story/8' referrerpolicy='no-referrer'>Same policy story</a></h3>",
        "<a id='policy-same-overlay' href='/story/8' referrerpolicy='no-referrer' tabindex='-1' style='position:absolute;inset:0'></a>",
        "</article>",
        // `noreferrer` sends nothing whatever the attribute says, so it settles
        // the referrer on both links.
        "<article style='position:relative;width:260px;height:40px;margin:20px'>",
        "<h3 style='margin:4px'><a id='policy-noref' href='/story/9' rel='noreferrer' referrerpolicy='unsafe-url'>Settled referrer story</a></h3>",
        "<a id='policy-noref-overlay' href='/story/9' rel='noreferrer' referrerpolicy='no-referrer' tabindex='-1' style='position:absolute;inset:0'></a>",
        "</article>",
        // An overlay whose hit-tested child runs its own click handler is a
        // different press, even though the link itself is passive.
        "<article style='position:relative;width:260px;height:40px;margin:20px'>",
        "<h3 style='margin:4px'><a id='scripted' href='/story/6'>Scripted story</a></h3>",
        "<a id='scripted-overlay' href='/story/6' tabindex='-1' style='position:absolute;inset:0'>",
        "<span id='scripted-face' style='display:block;width:100%;height:100%'></span></a>",
        "</article>",
        // An overlay holding a role=button span runs that control, not the link.
        "<article style='position:relative;width:260px;height:40px;margin:20px'>",
        "<h3 style='margin:4px'><a id='shared' href='/story/4'>Shared story</a></h3>",
        "<a id='share' href='/story/4' tabindex='-1' style='position:absolute;inset:0'>",
        "<span id='share-btn' role='button' style='display:block;width:100%;height:100%'>Share</span></a>",
        "</article>",
        // Fragment-only links open nothing, whatever their handlers do.
        "<article style='position:relative;width:260px;height:40px;margin:20px'>",
        "<h3 style='margin:4px'><a id='frag' href='#top'>Jump</a></h3>",
        "<a id='frag-overlay' href='#top' tabindex='-1' style='position:absolute;inset:0'></a>",
        "</article>",
        "<article style='position:relative;width:260px;height:40px;margin:20px'>",
        "<h3 style='margin:4px'><a id='frag-a' href='#'",
        " onclick='window.__fragA=(window.__fragA||0)+1; return false'>One</a></h3>",
        "<a id='frag-b' href='#' tabindex='-1' style='position:absolute;inset:0'",
        " onclick='window.__fragB=(window.__fragB||0)+1; return false'></a>",
        "</article>",
        "<script>",
        // No press listener sits on the document or the window: both are on
        // the path the guard inspects, so either would make every overlay here
        // a different press. Accepted presses are seen by where they navigate.
        // The hit-tested child of an overlay link running its own click handler
        // makes that overlay a different press, however passive the link is.
        "document.getElementById('scripted-face').addEventListener('click', () => {",
        "  window.__scripted = (window.__scripted || 0) + 1;",
        "});",
        "</script></body>"
    ))
    .await;

    let mut state = DaemonState::new();
    campaign_open(&mut state, &url).await;

    let snapshot = execute_command(&json!({"id": "snap", "action": "snapshot"}), &mut state).await;
    assert_success(&snapshot);
    let refs = get_data(&snapshot)["refs"]
        .as_object()
        .expect("snapshot refs should be an object");
    let headline_ref = refs
        .iter()
        .find(|(_, metadata)| {
            metadata["role"].as_str() == Some("link")
                && metadata["name"].as_str() == Some("New bridge opens downtown")
        })
        .map(|(reference, _)| reference.clone())
        .unwrap_or_else(|| panic!("no link ref named New bridge opens downtown: {snapshot}"));

    // Both links open the same page, so the press lands on the overlay: the ref
    // path (CDP relation) and the selector path (page-script blocker) agree.
    // Each accepted press opens the story, and the page is loaded again after.
    for (id, selector) in [
        ("headline-ref", format!("@{headline_ref}")),
        ("headline-selector", "#headline".to_string()),
    ] {
        assert_success(
            &execute_command(
                &json!({"id": id, "action": "click", "selector": selector}),
                &mut state,
            )
            .await,
        );
        assert_evaluate(
            &mut state,
            &format!("{id}-path"),
            "location.pathname",
            json!("/story/2"),
        )
        .await;
        assert_success(
            &execute_command(
                &json!({"id": format!("{id}-back"), "action": "navigate", "url": url}),
                &mut state,
            )
            .await,
        );
    }
    assert_evaluate(&mut state, "path", "location.pathname", json!("/")).await;

    let snapshot =
        execute_command(&json!({"id": "snap-2", "action": "snapshot"}), &mut state).await;
    assert_success(&snapshot);
    let scripted_ref = get_data(&snapshot)["refs"]
        .as_object()
        .expect("snapshot refs should be an object")
        .iter()
        .find(|(_, metadata)| {
            metadata["role"].as_str() == Some("link")
                && metadata["name"].as_str() == Some("Scripted story")
        })
        .map(|(reference, _)| reference.clone())
        .unwrap_or_else(|| panic!("no link ref named Scripted story: {snapshot}"));

    // A covered link keeps the referrer its own policy sends: an overlay that
    // would send a different one is a different press, on the ref path and the
    // selector path alike.
    let policy_ref = get_data(&snapshot)["refs"]
        .as_object()
        .expect("snapshot refs should be an object")
        .iter()
        .find(|(_, metadata)| {
            metadata["role"].as_str() == Some("link")
                && metadata["name"].as_str() == Some("Quarterly policy")
        })
        .map(|(reference, _)| reference.clone())
        .unwrap_or_else(|| panic!("no link ref named Quarterly policy: {snapshot}"));
    for (id, selector) in [
        ("policy-ref", format!("@{policy_ref}")),
        ("policy-selector", "#policy".to_string()),
    ] {
        let refused = execute_command(
            &json!({"id": id, "action": "click", "selector": selector}),
            &mut state,
        )
        .await;
        assert_eq!(
            refused["success"], false,
            "expected {id} on a covered link with a mismatched overlay referrer policy: {refused}"
        );
        assert!(
            refused["error"]
                .as_str()
                .unwrap_or("")
                .contains("<a#policy-overlay>"),
            "expected the overlay in the {id} refusal: {refused}"
        );
    }
    assert_evaluate(&mut state, "policy-path", "location.pathname", json!("/")).await;

    // The same policy on both links, and `noreferrer` settling the referrer on
    // both of them, keep the press: it opens the page the covered link names.
    for (id, selector, path) in [
        ("policy-same", "#policy-same", "/story/8"),
        ("policy-noref", "#policy-noref", "/story/9"),
    ] {
        assert_success(
            &execute_command(
                &json!({"id": id, "action": "click", "selector": selector}),
                &mut state,
            )
            .await,
        );
        assert_evaluate(
            &mut state,
            &format!("{id}-path"),
            "location.pathname",
            json!(path),
        )
        .await;
        assert_success(
            &execute_command(
                &json!({"id": format!("{id}-back"), "action": "navigate", "url": url}),
                &mut state,
            )
            .await,
        );
    }

    // Only a plain left click may pass: a right click, a modified click and a
    // double click all press the overlay twice or with the wrong button, so
    // they keep refusing instead of opening the page once.
    for (id, click) in [
        ("right", json!({"button": "right"})),
        ("shift", json!({"modifiers": 8})),
        ("double", json!({"clickCount": 2})),
    ] {
        let mut command = json!({"id": id, "action": "click", "selector": "#headline"});
        for (key, value) in click.as_object().unwrap() {
            command[key] = value.clone();
        }
        let refused = execute_command(&command, &mut state).await;
        assert_eq!(
            refused["success"], false,
            "expected {id} click on a covered link to be refused: {refused}"
        );
        assert!(
            refused["error"]
                .as_str()
                .unwrap_or("")
                .contains("covered by <a#overlay>"),
            "expected the overlay in the {id} refusal: {refused}"
        );
    }
    assert_evaluate(
        &mut state,
        "pressed-unchanged",
        "location.pathname",
        json!("/"),
    )
    .await;

    // Each mismatch is a different press, so the overlay is named in the refusal.
    for (id, selector, cover) in [
        ("blank", "#weather", "<a#blank>"),
        ("ad", "#story", "<a#ad>"),
        ("download", "#report", "<a#save>"),
        ("nested", "#shared", "<span#share-btn>"),
        ("fragment", "#frag", "<a#frag-overlay>"),
        ("fragment-scripted", "#frag-a", "<a#frag-b>"),
    ] {
        let refused = execute_command(
            &json!({"id": id, "action": "click", "selector": selector}),
            &mut state,
        )
        .await;
        assert_eq!(
            refused["success"], false,
            "expected {id} to be refused: {refused}"
        );
        assert!(
            refused["error"].as_str().unwrap_or("").contains(cover),
            "expected {cover} in the {id} refusal: {refused}"
        );
    }
    // Neither fragment handler ran, and nothing navigated.
    assert_evaluate(&mut state, "frag-a", "window.__fragA || 0", json!(0)).await;
    assert_evaluate(&mut state, "frag-b", "window.__fragB || 0", json!(0)).await;
    assert_evaluate(&mut state, "ad-path", "location.pathname", json!("/")).await;

    // An overlay whose hit-tested child runs its own click handler is a
    // different press, even though the link itself is passive: the ref path
    // refuses it before dispatch, so the child's handler never runs.
    let scripted = execute_command(
        &json!({"id": "scripted", "action": "click", "selector": format!("@{scripted_ref}")}),
        &mut state,
    )
    .await;
    assert_eq!(
        scripted["success"], false,
        "expected the scripted overlay child to be refused: {scripted}"
    );
    assert!(
        scripted["error"]
            .as_str()
            .unwrap_or("")
            .contains("<span#scripted-face>"),
        "expected the overlay child in the refusal: {scripted}"
    );
    assert_evaluate(
        &mut state,
        "scripted-ran",
        "window.__scripted || 0",
        json!(0),
    )
    .await;

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_campaign_click_overlay_refuses_window_handlers_and_media_controls() {
    let (url, server) = campaign_serve(concat!(
        "<!doctype html><body style='margin:0'>",
        // A plain overlay link to the same page as the headline.
        "<article style='position:relative;width:260px;height:60px;margin:20px'>",
        "<h3 style='margin:4px'><a id='headline' href='/story/2'>New bridge opens downtown</a></h3>",
        "<a id='overlay' href='/story/2' tabindex='-1' style='position:absolute;inset:0'></a>",
        "</article>",
        // An overlay link to the same page whose hit child is an audio player
        // with native controls: the press operates the player, not the link.
        "<article style='position:relative;width:300px;height:60px;margin:20px'>",
        "<h3 style='margin:4px'><a id='podcast' href='/story/7'>Podcast episode</a></h3>",
        "<a id='player' href='/story/7' tabindex='-1' style='position:absolute;inset:0'>",
        "<audio id='audio' controls style='display:block;width:100%;height:100%'></audio></a>",
        "</article>",
        "</body>"
    ))
    .await;

    let mut state = DaemonState::new();
    campaign_open(&mut state, &url).await;

    let snapshot = execute_command(&json!({"id": "snap", "action": "snapshot"}), &mut state).await;
    assert_success(&snapshot);
    let refs = get_data(&snapshot)["refs"]
        .as_object()
        .expect("snapshot refs should be an object")
        .clone();
    let ref_named = |name: &str| {
        refs.iter()
            .find(|(_, metadata)| {
                metadata["role"].as_str() == Some("link") && metadata["name"].as_str() == Some(name)
            })
            .map(|(reference, _)| format!("@{reference}"))
            .unwrap_or_else(|| panic!("no link ref named {name}"))
    };
    let podcast_ref = ref_named("Podcast episode");

    // Media with native controls inside the covering link owns the press, so
    // the selector path refuses it exactly as the ref path does.
    for (id, selector) in [
        ("audio-selector", "#podcast".to_string()),
        ("audio-ref", podcast_ref),
    ] {
        let refused = execute_command(
            &json!({"id": id, "action": "click", "selector": selector}),
            &mut state,
        )
        .await;
        assert_eq!(
            refused["success"], false,
            "expected {id} to be refused: {refused}"
        );
    }
    assert_evaluate(&mut state, "audio-path", "location.pathname", json!("/")).await;

    // A window click handler sees every press in the page and can cancel or
    // redirect it, so a covering link no longer stands in for the headline.
    assert_evaluate(
        &mut state,
        "arm",
        "window.__redirected = 0; \
         window.addEventListener('click', (e) => { window.__redirected += 1; e.preventDefault(); }); \
         'armed'",
        json!("armed"),
    )
    .await;
    let headline_ref = ref_named("New bridge opens downtown");
    for (id, selector) in [
        ("window-ref", headline_ref),
        ("window-selector", "#headline".to_string()),
    ] {
        let refused = execute_command(
            &json!({"id": id, "action": "click", "selector": selector}),
            &mut state,
        )
        .await;
        assert_eq!(
            refused["success"], false,
            "expected {id} to be refused: {refused}"
        );
    }
    assert_evaluate(&mut state, "window-ran", "window.__redirected", json!(0)).await;
    assert_evaluate(&mut state, "window-path", "location.pathname", json!("/")).await;

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_campaign_fill_range_key_never_moves_a_sibling_that_takes_the_focus() {
    let (url, server) = campaign_serve(concat!(
        "<!doctype html><body style='margin:0'>",
        "<input id='r' type='range' min='0' max='100' value='10' aria-label='Target'>",
        "<input id='sibling' type='range' min='0' max='100' value='50' aria-label='Sibling'>",
        "<script>",
        "const r = document.getElementById('r');",
        "const sibling = document.getElementById('sibling');",
        // The page hands the focus on to the sibling just after the target takes
        // it: the microtask runs once the fill's focus check has passed and
        // before its key press arrives.
        "r.addEventListener('focus', () => { queueMicrotask(() => sibling.focus()); });",
        "window.__siblingEvents = 0;",
        "for (const name of ['keydown', 'keyup', 'input', 'change']) sibling.addEventListener(name, () => { window.__siblingEvents += 1; });",
        "</script></body>"
    ))
    .await;

    let mut state = DaemonState::new();
    campaign_open(&mut state, &url).await;

    let fill = execute_command(
        &json!({"id": "fill", "action": "fill", "selector": "#r", "value": "40"}),
        &mut state,
    )
    .await;
    // Whatever the fill reports, the key never moves the sibling.
    assert_evaluate(
        &mut state,
        "sibling",
        "document.getElementById('sibling').value",
        json!("50"),
    )
    .await;
    assert_evaluate(
        &mut state,
        "sibling-events",
        "window.__siblingEvents",
        json!(0),
    )
    .await;
    // A fill that succeeds left the target on the value asked for.
    if fill["success"] == true {
        assert_evaluate(
            &mut state,
            "value",
            "document.getElementById('r').value",
            json!("40"),
        )
        .await;
    }

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_campaign_fill_range_commits_with_a_real_key_press() {
    let (url, server) = campaign_serve(concat!(
        "<!doctype html><body style='margin:0'>",
        "<input id='r' type='range' min='0' max='20000' step='100' value='15000' aria-label='Max'>",
        "<p id='committed'>15000</p>",
        "<input id='any' type='range' min='0' max='1' step='any' value='0' aria-label='Any'>",
        "<input id='off' type='range' min='0' max='10' value='5' disabled aria-label='Off'>",
        "<script>",
        "const r = document.getElementById('r');",
        "window.__ev = { input: 0, change: 0, keydown: 0, keyup: 0, pointerup: 0 };",
        "for (const name of Object.keys(window.__ev)) r.addEventListener(name, () => { window.__ev[name] += 1; });",
        "const commit = () => { document.getElementById('committed').textContent = r.value; };",
        "r.addEventListener('keyup', commit);",
        "r.addEventListener('pointerup', commit);",
        "</script></body>"
    ))
    .await;

    let mut state = DaemonState::new();
    campaign_open(&mut state, &url).await;

    // A page that commits on keyup and pointerup sees a real press, so the
    // committed value follows the slider.
    assert_success(
        &execute_command(
            &json!({"id": "fill", "action": "fill", "selector": "#r", "value": "5000"}),
            &mut state,
        )
        .await,
    );
    assert_evaluate(
        &mut state,
        "value",
        "document.getElementById('r').value",
        json!("5000"),
    )
    .await;
    assert_evaluate(
        &mut state,
        "committed",
        "document.getElementById('committed').textContent",
        json!("5000"),
    )
    .await;
    assert_evaluate(
        &mut state,
        "events",
        "window.__ev.input === 1 && window.__ev.change === 1 && window.__ev.keydown === 1 \
         && window.__ev.keyup === 1 && window.__ev.pointerup === 0",
        json!(true),
    )
    .await;

    // The bounds step in the direction that has a neighbour, so a fill at
    // either end still ends with a real press.
    for (id, wanted, pressed) in [("min", "0", 2), ("max", "20000", 3)] {
        assert_success(
            &execute_command(
                &json!({"id": id, "action": "fill", "selector": "#r", "value": wanted}),
                &mut state,
            )
            .await,
        );
        assert_evaluate(
            &mut state,
            format!("{id}-value").as_str(),
            "document.getElementById('r').value",
            json!(wanted),
        )
        .await;
        assert_evaluate(
            &mut state,
            format!("{id}-keyup").as_str(),
            "window.__ev.keyup",
            json!(pressed),
        )
        .await;
    }

    // A value off the step is snapped by the browser and says so.
    let snapped = execute_command(
        &json!({"id": "snapped", "action": "fill", "selector": "#r", "value": "5050"}),
        &mut state,
    )
    .await;
    assert_success(&snapped);
    assert!(
        snapped["warning"]
            .as_str()
            .unwrap_or("")
            .contains("value snapped to the step"),
        "expected the snapped warning: {snapped}"
    );
    let held = execute_command(
        &json!({"id": "snapped-value", "action": "inputvalue", "selector": "#r"}),
        &mut state,
    )
    .await;
    assert_success(&held);
    let held = get_data(&held)["value"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        held == "5000" || held == "5100",
        "unexpected snapped value {held}"
    );

    // step="any" steps by the browser's own fraction, and still commits.
    assert_success(
        &execute_command(
            &json!({"id": "any", "action": "fill", "selector": "#any", "value": "0.25"}),
            &mut state,
        )
        .await,
    );
    assert_evaluate(
        &mut state,
        "any-value",
        "Math.abs(Number(document.getElementById('any').value) - 0.25) < 1e-9",
        json!(true),
    )
    .await;

    // A disabled slider is refused before any input.
    let off = execute_command(
        &json!({"id": "off", "action": "fill", "selector": "#off", "value": "3"}),
        &mut state,
    )
    .await;
    assert_error_code(&off, "disabled");

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_campaign_click_radio_inside_a_radiogroup_keeps_its_own_face() {
    let (url, server) = campaign_serve(concat!(
        "<!doctype html><style>",
        ".wrap{position:relative;display:inline-block;width:22px;height:22px;margin:24px}",
        ".wrap input{position:absolute;inset:0;margin:0;opacity:0}",
        ".face{position:absolute;inset:0;border:2px solid #777;border-radius:50%}",
        "</style><body style='margin:0'>",
        // A radio drawn inside the radiogroup its markup needs.
        "<div role='radiogroup' aria-label='Plan'>",
        "<span class='wrap'><input id='grouped' type='radio' name='q' value='A' aria-label='Grouped'>",
        "<div class='face'></div></span>",
        "</div>",
        // A radio inside a role that is not a control either.
        "<div role='presentation'>",
        "<span class='wrap'><input id='presented' type='radio' name='p' value='B' aria-label='Presented'>",
        "<div class='face'></div></span>",
        "</div>",
        // A wrapper that does take the press keeps the point for itself.
        "<div role='button'>",
        "<span class='wrap'><input id='blocked' type='radio' name='r' value='C' aria-label='Blocked'>",
        "<div class='face'></div></span>",
        "</div>",
        "<script>",
        "window.__ev = {};",
        "for (const id of ['grouped', 'presented', 'blocked']) {",
        "  const el = document.getElementById(id);",
        "  window.__ev[id] = { input: 0, change: 0, keydown: 0, keyup: 0 };",
        "  for (const name of Object.keys(window.__ev[id])) el.addEventListener(name, () => { window.__ev[id][name] += 1; });",
        "}",
        "</script></body>"
    ))
    .await;

    let mut state = DaemonState::new();
    campaign_open(&mut state, &url).await;

    let snapshot = execute_command(&json!({"id": "snap", "action": "snapshot"}), &mut state).await;
    assert_success(&snapshot);
    let refs = get_data(&snapshot)["refs"]
        .as_object()
        .expect("snapshot refs should be an object");
    let ref_for = |name: &str| {
        refs.iter()
            .find(|(_, metadata)| metadata["name"].as_str() == Some(name))
            .map(|(reference, _)| reference.clone())
            .unwrap_or_else(|| panic!("no ref named {name}: {snapshot}"))
    };

    // The group a radio is drawn inside is not another control, so the press
    // still reaches the radio through its own face, from the keyboard.
    for (id, checked, label) in [
        ("grouped", "grouped", "Grouped"),
        ("presented", "presented", "Presented"),
    ] {
        let clicked = execute_command(
            &json!({"id": id, "action": "click", "selector": format!("@{}", ref_for(label))}),
            &mut state,
        )
        .await;
        assert_success(&clicked);
        let seen = execute_command(
            &json!({
                "id": format!("{id}-seen"),
                "action": "evaluate",
                "script": format!(
                    "JSON.stringify({{ checked: document.getElementById('{checked}').checked, ev: window.__ev.{checked}, path: location.pathname }})"
                ),
            }),
            &mut state,
        )
        .await;
        assert_success(&seen);
        let seen = get_data(&seen)["result"].as_str().unwrap_or_default();
        assert!(
            seen.contains("\"checked\":true")
                && seen.contains("\"keydown\":1")
                && seen.contains("\"keyup\":1")
                && seen.contains("\"change\":1"),
            "{id} pressed through its own face: {seen}"
        );
    }

    // A wrapper that takes the press itself keeps the point: the drawn-face rule
    // does not reach the radio there, so no key press ever toggles it.
    let blocked = execute_command(
        &json!({"id": "blocked", "action": "click", "selector": format!("@{}", ref_for("Blocked"))}),
        &mut state,
    )
    .await;
    let untouched = execute_command(
        &json!({
            "id": "blocked-seen",
            "action": "evaluate",
            "script": "JSON.stringify({ checked: document.getElementById('blocked').checked, ev: window.__ev.blocked })",
        }),
        &mut state,
    )
    .await;
    assert_success(&untouched);
    let untouched = get_data(&untouched)["result"].as_str().unwrap_or_default();
    assert!(
        untouched.contains("\"checked\":false") && untouched.contains("\"keydown\":0"),
        "a role=button wrapper keeps the press away from the radio ({blocked}): {untouched}"
    );

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_campaign_click_refuses_a_covered_link_that_listens() {
    let (url, server) = campaign_serve(concat!(
        "<!doctype html><body style='margin:0'>",
        // A headline link that runs a click handler added with addEventListener,
        // covered by a passive overlay link to the same page.
        "<article style='position:relative;width:260px;height:60px;margin:20px'>",
        "<h3 style='margin:4px'><a id='listening' href='/story/2'>Listened story</a></h3>",
        "<a id='listening-overlay' href='/story/2' tabindex='-1' style='position:absolute;inset:0'></a>",
        "</article>",
        // The same shape without a handler, so the overlay is still accepted.
        "<article style='position:relative;width:260px;height:60px;margin:20px'>",
        "<h3 style='margin:4px'><a id='plain' href='/story/3'>Plain story</a></h3>",
        "<a id='plain-overlay' href='/story/3' tabindex='-1' style='position:absolute;inset:0'></a>",
        "</article>",
        "<script>",
        "window.__listened = 0;",
        "document.getElementById('listening').addEventListener('click', () => {",
        "  window.__listened += 1;",
        "});",
        "</script></body>"
    ))
    .await;

    let mut state = DaemonState::new();
    campaign_open(&mut state, &url).await;

    let snapshot = execute_command(&json!({"id": "snap", "action": "snapshot"}), &mut state).await;
    assert_success(&snapshot);
    let refs = get_data(&snapshot)["refs"]
        .as_object()
        .expect("snapshot refs should be an object");
    let ref_for = |name: &str| {
        refs.iter()
            .find(|(_, metadata)| {
                metadata["role"].as_str() == Some("link") && metadata["name"].as_str() == Some(name)
            })
            .map(|(reference, _)| reference.clone())
            .unwrap_or_else(|| panic!("no link ref named {name}: {snapshot}"))
    };
    let listening_ref = ref_for("Listened story");
    let plain_ref = ref_for("Plain story");

    // The covered link runs its own handler, so pressing the overlay is not the
    // press the agent asked for: both paths refuse before dispatch.
    for (id, selector) in [
        ("listening-selector", "#listening".to_string()),
        ("listening-ref", format!("@{listening_ref}")),
    ] {
        let refused = execute_command(
            &json!({"id": id, "action": "click", "selector": selector}),
            &mut state,
        )
        .await;
        assert_eq!(
            refused["success"], false,
            "expected the covered handler to refuse {id}: {refused}"
        );
        let error = refused["error"].as_str().unwrap_or("");
        // The selector path names the link that runs the handler; the ref path
        // names the overlay node its point hit. Either way the press is refused.
        assert!(
            error.contains("runs its own press handler") || error.contains("<a#listening-overlay>"),
            "expected the covered handler in the {id} refusal: {refused}"
        );
    }
    assert_evaluate(&mut state, "handler", "window.__listened || 0", json!(0)).await;
    assert_evaluate(&mut state, "path", "location.pathname", json!("/")).await;

    // A covered link with no handler is the same press, so the overlay opens the
    // page for both paths. The ref taken from the first snapshot is pressed
    // first: an accepted press navigates, which makes every ref stale.
    assert_success(
        &execute_command(
            &json!({"id": "plain-ref", "action": "click", "selector": format!("@{plain_ref}")}),
            &mut state,
        )
        .await,
    );
    assert_evaluate(
        &mut state,
        "plain-ref-path",
        "location.pathname",
        json!("/story/3"),
    )
    .await;
    assert_success(
        &execute_command(
            &json!({"id": "plain-ref-back", "action": "navigate", "url": url}),
            &mut state,
        )
        .await,
    );
    assert_success(
        &execute_command(
            &json!({"id": "plain-selector", "action": "click", "selector": "#plain"}),
            &mut state,
        )
        .await,
    );
    assert_evaluate(
        &mut state,
        "plain-selector-path",
        "location.pathname",
        json!("/story/3"),
    )
    .await;

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_campaign_fill_range_inside_a_closed_shadow_root_commits() {
    let (url, server) = campaign_serve(concat!(
        "<!doctype html><body style='margin:0'>",
        "<div id='host'></div><p id='committed'>15000</p>",
        "<script>",
        "const root = document.getElementById('host').attachShadow({ mode: 'closed' });",
        "root.innerHTML =",
        "  '<input id=\"r\" type=\"range\" min=\"0\" max=\"20000\" step=\"100\" value=\"15000\" aria-label=\"Max\">';",
        "const r = root.getElementById('r');",
        "window.__ev = { input: 0, change: 0, keydown: 0, keyup: 0 };",
        "for (const name of Object.keys(window.__ev)) r.addEventListener(name, () => { window.__ev[name] += 1; });",
        "const commit = () => { document.getElementById('committed').textContent = r.value; };",
        "r.addEventListener('keyup', commit);",
        "window.__closed = root;",
        "</script></body>"
    ))
    .await;

    let mut state = DaemonState::new();
    campaign_open(&mut state, &url).await;

    let snapshot = execute_command(&json!({"id": "snap", "action": "snapshot"}), &mut state).await;
    assert_success(&snapshot);
    let refs = get_data(&snapshot)["refs"]
        .as_object()
        .expect("snapshot refs should be an object");
    let range_ref = refs
        .iter()
        .find(|(_, metadata)| metadata["role"].as_str() == Some("slider"))
        .map(|(reference, _)| reference.clone())
        .unwrap_or_else(|| panic!("no slider ref in the closed shadow root: {snapshot}"));

    // The window only sees the closed root's host, so the guard has to recognise
    // the control's own key: a page that commits on keyup sees the fill.
    assert_success(
        &execute_command(
            &json!({"id": "fill", "action": "fill", "selector": format!("@{range_ref}"), "value": "5000"}),
            &mut state,
        )
        .await,
    );
    assert_evaluate(
        &mut state,
        "value",
        "window.__closed.getElementById('r').value",
        json!("5000"),
    )
    .await;
    assert_evaluate(
        &mut state,
        "committed",
        "document.getElementById('committed').textContent",
        json!("5000"),
    )
    .await;
    assert_evaluate(
        &mut state,
        "events",
        "window.__ev.input === 1 && window.__ev.change === 1 \
         && window.__ev.keydown === 1 && window.__ev.keyup === 1",
        json!(true),
    )
    .await;

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_campaign_click_shadow_face_activates_and_focus_trap_refuses() {
    let (url, server) = campaign_serve(concat!(
        "<!doctype html><body style='margin:0'>",
        "<div id='host'></div><div id='trap'></div>",
        "<script>",
        "const face = (root, id, label, extra) => {",
        "  root.innerHTML =",
        "    '<span style=\"position:relative;display:inline-block;width:22px;height:22px;margin:24px\">' +",
        "    '<input id=\"' + id + '\" type=\"checkbox\" aria-label=\"' + label + '\"' +",
        "      ' style=\"position:absolute;inset:0;margin:0;opacity:0\">' +",
        "    '<span id=\"' + id + '-face\" style=\"position:absolute;inset:0;border:2px solid #777;border-radius:50%\"></span>' +",
        "    '</span>' + (extra || '');",
        "};",
        "const own = document.getElementById('host').attachShadow({ mode: 'open' });",
        "face(own, 'cb', 'Ship it', '');",
        "window.__own = own;",
        "window.__ev = { input: 0, change: 0, keydown: 0, keyup: 0 };",
        "for (const name of Object.keys(window.__ev)) {",
        "  own.getElementById('cb').addEventListener(name, () => { window.__ev[name] += 1; });",
        "}",
        "const trapped = document.getElementById('trap').attachShadow({ mode: 'open' });",
        "face(trapped, 'tc', 'Trapped', '<input id=\"decoy\" type=\"checkbox\" aria-label=\"Decoy\">');",
        "window.__trapped = trapped;",
        "trapped.getElementById('tc').addEventListener('focus', () => {",
        "  trapped.getElementById('decoy').focus();",
        "});",
        "</script></body>"
    ))
    .await;

    let mut state = DaemonState::new();
    campaign_open(&mut state, &url).await;

    let snapshot = execute_command(&json!({"id": "snap", "action": "snapshot"}), &mut state).await;
    assert_success(&snapshot);
    let refs = get_data(&snapshot)["refs"]
        .as_object()
        .expect("snapshot refs should be an object");
    let ref_for = |name: &str| {
        refs.iter()
            .find(|(_, metadata)| metadata["name"].as_str() == Some(name))
            .map(|(reference, _)| reference.clone())
            .unwrap_or_else(|| panic!("no ref named {name}: {snapshot}"))
    };

    // The control is drawn under its own face inside a shadow root, so the
    // press is finished from the keyboard and reaches the control itself.
    assert_success(
        &execute_command(
            &json!({"id": "own", "action": "click", "selector": format!("@{}", ref_for("Ship it"))}),
            &mut state,
        )
        .await,
    );
    assert_evaluate(
        &mut state,
        "own-checked",
        "window.__own.getElementById('cb').checked",
        json!(true),
    )
    .await;
    assert_evaluate(
        &mut state,
        "own-events",
        "window.__ev.input === 1 && window.__ev.change === 1 \
         && window.__ev.keydown === 1 && window.__ev.keyup === 1",
        json!(true),
    )
    .await;

    // A focus trap moves the focus away after it was placed, so a Space press
    // could toggle the decoy: the click is refused before any key is sent.
    let trapped = execute_command(
        &json!({"id": "trapped", "action": "click", "selector": format!("@{}", ref_for("Trapped"))}),
        &mut state,
    )
    .await;
    assert_eq!(
        trapped["success"], false,
        "expected a trapped control to be refused: {trapped}"
    );
    assert!(
        trapped["error"]
            .as_str()
            .unwrap_or("")
            .contains("keyboard focus is not on it"),
        "expected the focus refusal: {trapped}"
    );
    assert_evaluate(
        &mut state,
        "trapped-checked",
        "window.__trapped.getElementById('tc').checked",
        json!(false),
    )
    .await;
    assert_evaluate(
        &mut state,
        "decoy-checked",
        "window.__trapped.getElementById('decoy').checked",
        json!(false),
    )
    .await;

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_campaign_fill_range_keydown_prevented_lands_on_the_value() {
    let (url, server) = campaign_serve(concat!(
        "<!doctype html><body style='margin:0'>",
        "<input id='r' type='range' min='0' max='20000' step='100' value='15000' aria-label='Max'>",
        "<script>",
        "const r = document.getElementById('r');",
        "window.__ev = { input: 0, change: 0, keydown: 0, keyup: 0, pointerup: 0 };",
        "for (const name of Object.keys(window.__ev)) r.addEventListener(name, () => { window.__ev[name] += 1; });",
        // The page cancels the arrow key, so the browser never steps the slider.
        "r.addEventListener('keydown', (e) => { if (e.key.indexOf('Arrow') === 0) e.preventDefault(); });",
        "r.addEventListener('keyup', () => { window.__afterKey = r.value; });",
        "</script></body>"
    ))
    .await;

    let mut state = DaemonState::new();
    campaign_open(&mut state, &url).await;

    let fill = execute_command(
        &json!({"id": "fill", "action": "fill", "selector": "#r", "value": "5000"}),
        &mut state,
    )
    .await;
    assert_success(&fill);
    assert_eq!(
        fill.get("warning").and_then(Value::as_str),
        None,
        "a cancelled key falls back without a warning: {fill}"
    );
    // The key was sent but left the staged value behind, so the field was set
    // directly afterwards and still ends on the exact value asked for.
    assert_evaluate(&mut state, "after-key", "window.__afterKey", json!("4900")).await;
    assert_evaluate(
        &mut state,
        "value",
        "document.getElementById('r').value",
        json!("5000"),
    )
    .await;
    assert_evaluate(
        &mut state,
        "events",
        "window.__ev.keydown === 1 && window.__ev.keyup === 1 \
         && window.__ev.input === 1 && window.__ev.change === 1 \
         && window.__ev.pointerup === 0",
        json!(true),
    )
    .await;

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}

#[tokio::test]
#[ignore]
async fn e2e_campaign_pointer_actions_refuse_a_face_covered_control() {
    let (url, server) = campaign_serve(concat!(
        "<!doctype html><body style='margin:0'>",
        "<span style='position:relative;display:inline-block;width:22px;height:22px;margin:24px'>",
        "<input id='cb' type='checkbox' aria-label='Agree'",
        " style='position:absolute;inset:0;margin:0;opacity:0'>",
        "<span id='face' style='position:absolute;inset:0;border:2px solid #777;border-radius:50%'></span>",
        "</span>",
        "<div id='dest' style='width:80px;height:40px;margin:24px;background:#eee'>Drop</div>",
        "<script>",
        "window.__ev = 0;",
        "document.getElementById('cb').addEventListener('change', () => { window.__ev += 1; });",
        "</script></body>"
    ))
    .await;

    let mut state = DaemonState::new();
    campaign_open(&mut state, &url).await;

    // Hover, tap and drag cannot press a key, so a control whose own face
    // covers its box is refused instead of being pressed on the face.
    for (id, command, expected) in [
        (
            "hover",
            json!({"action": "hover", "selector": "#cb"}),
            "covered by <span#face>",
        ),
        (
            "tap",
            json!({"action": "tap", "selector": "#cb"}),
            "covered by <span#face>",
        ),
        (
            "drag",
            json!({"action": "drag", "source": "#cb", "target": "#dest"}),
            "covered by <span#face>",
        ),
        // A click that is not a plain left click cannot be finished from the
        // keyboard either, so it is refused instead of toggling once.
        (
            "right",
            json!({"action": "click", "selector": "#cb", "button": "right"}),
            "only a plain click can activate it",
        ),
        (
            "double",
            json!({"action": "dblclick", "selector": "#cb"}),
            "only a plain click can activate it",
        ),
    ] {
        let mut command = command;
        command["id"] = json!(id);
        let refused = execute_command(&command, &mut state).await;
        assert_eq!(
            refused["success"], false,
            "expected {id} on a face-covered control to be refused: {refused}"
        );
        assert!(
            refused["error"].as_str().unwrap_or("").contains(expected),
            "expected {expected} in the {id} refusal: {refused}"
        );
    }
    assert_evaluate(
        &mut state,
        "untouched",
        "document.getElementById('cb').checked === false && window.__ev === 0",
        json!(true),
    )
    .await;

    assert_success(&execute_command(&json!({"id": "close", "action": "close"}), &mut state).await);
    server.abort();
}
