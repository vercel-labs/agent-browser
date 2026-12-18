//! Firefox permission grants: the names the session granted and the origins that hold them.

use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use serde_json::{json, Value};

use super::client::BidiClient;
use super::daemon::session;
use crate::native::actions::DaemonState;

const UNREACHABLE_ORIGIN: &str = "https://agent-browser.invalid";

/// Permissions the session granted and the origins that hold them.
#[derive(Debug, Default)]
pub struct Grants {
    names: BTreeSet<String>,
    held: HashSet<(String, String)>,
}

impl Grants {
    /// Records the permission names Firefox accepts and grants them for every origin in `urls`.
    pub async fn grant(
        &mut self,
        bidi: &BidiClient,
        names: &[String],
        urls: &[String],
    ) -> Result<(), String> {
        let mut fresh = BTreeSet::new();
        for name in names {
            if self.names.contains(name) || !fresh.insert(name.clone()) {
                continue;
            }
            bidi.send(
                "permissions.setPermission",
                set_permission(name, "prompt", UNREACHABLE_ORIGIN),
            )
            .await?;
        }
        self.names.extend(fresh);
        for url in urls {
            self.cover(bidi, url).await?;
        }
        Ok(())
    }

    /// Grants every recorded permission to the origin of `url` unless that origin already holds it.
    pub async fn cover(&mut self, bidi: &BidiClient, url: &str) -> Result<(), String> {
        let Some(origin) = grantable_origin(url) else {
            return Ok(());
        };
        let names: Vec<String> = self.names.iter().cloned().collect();
        for name in names {
            let pair = (origin.clone(), name);
            if self.held.contains(&pair) {
                continue;
            }
            bidi.send(
                "permissions.setPermission",
                set_permission(&pair.1, "granted", &origin),
            )
            .await?;
            self.held.insert(pair);
        }
        Ok(())
    }

    /// Takes back every grant and forgets the granted names, so a browser the session does not
    /// own keeps none of them. Flushes top-level contexts so cross-origin child frames observe
    /// the revoked permissions.
    pub async fn revoke(&mut self, bidi: &BidiClient, top_contexts: &[String], timeout: Duration) {
        let had_grants = !self.held.is_empty();
        for (origin, name) in self.held.drain() {
            if bidi.is_closed() {
                break;
            }
            let _ = bidi
                .send_timeout(
                    "permissions.setPermission",
                    set_permission(&name, "prompt", &origin),
                    timeout,
                )
                .await;
        }
        self.names.clear();
        if had_grants {
            for id in top_contexts {
                if bidi.is_closed() {
                    break;
                }
                let _ = bidi
                    .send_timeout(
                        "script.getRealms",
                        json!({ "context": id, "type": "window" }),
                        timeout,
                    )
                    .await;
            }
        }
    }
}

fn collect_context_urls(urls: &mut Vec<String>, contexts: &[Value]) {
    for context in contexts {
        if let Some(url) = context["url"].as_str() {
            urls.push(url.to_string());
        }
        if let Some(children) = context["children"].as_array() {
            collect_context_urls(urls, children);
        }
    }
}

/// True when the context's document or one of its descendant frames can hold a permission grant.
fn context_has_grantable_origin(context: &Value) -> bool {
    if context["url"].as_str().and_then(grantable_origin).is_some() {
        return true;
    }
    context["children"]
        .as_array()
        .is_some_and(|children| children.iter().any(context_has_grantable_origin))
}

/// Flushes Firefox's Fission permission delegation through the parent process so cross-origin child
/// frames see the updated permissions. Returns a warning for any refresh failure.
async fn sync_delegated_permissions(bidi: &BidiClient, top_contexts: &[Value]) -> Option<String> {
    let mut errors: Vec<String> = Vec::new();
    for context in top_contexts {
        let Some(id) = context["context"].as_str() else {
            continue;
        };
        if !context_has_grantable_origin(context) {
            continue;
        }
        if let Err(err) = bidi
            .send_raw(
                "script.getRealms",
                json!({ "context": id, "type": "window" }),
            )
            .await
        {
            if err.code.as_deref() == Some("no such frame") {
                continue;
            }
            let error = err.to_string();
            if !errors.contains(&error) {
                errors.push(error);
            }
            if bidi.is_closed() {
                break;
            }
        }
    }
    if errors.is_empty() {
        return None;
    }
    Some(format!(
        "Permissions were granted, but refreshing delegated permissions in open tabs failed: {}. Cross-origin iframes may not see the updated permissions immediately.",
        errors.join("; ")
    ))
}

/// Grants the requested permissions to the open tabs and to every origin a tab loads later.
/// Requests are intercepted from here on, so a document request waits until its origin holds them.
pub async fn grant(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let names: Vec<String> = cmd
        .get("permissions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    if names.is_empty() {
        return Ok(json!({ "granted": names }));
    }
    let ff = session(state)?;

    super::network::ensure_intercept(ff).await?;
    let bidi = ff.bidi.clone();

    let contexts = {
        let mut grants = ff.permissions.lock().await;
        let tree = bidi.send("browsingContext.getTree", json!({})).await?;
        let contexts: Vec<Value> = tree["contexts"].as_array().cloned().unwrap_or_default();
        let mut urls = Vec::new();
        collect_context_urls(&mut urls, &contexts);
        grants.grant(&bidi, &names, &urls).await?;
        contexts
    };

    if let Some(warning) = sync_delegated_permissions(&bidi, &contexts).await {
        state.push_action_warning(&warning);
    }
    Ok(json!({ "granted": names }))
}

/// The origin that can hold a grant for `url`, or `None` when no page of it can hold one.
fn grantable_origin(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    match parsed.scheme() {
        "http" | "https" => Some(parsed.origin().ascii_serialization()),
        "file" => Some("file://".to_string()),
        _ => None,
    }
}

/// The URL of the page or frame document a `network.beforeRequestSent` event announces, when it
/// is one. A frame of another origin holds its own grants, so it is covered like a page.
pub(crate) fn document_request_url(event: &Value) -> Option<&str> {
    if event["method"] != "network.beforeRequestSent" {
        return None;
    }
    let request = &event["params"]["request"];
    if !matches!(
        request["destination"].as_str(),
        Some("document" | "iframe" | "frame")
    ) {
        return None;
    }
    request["url"].as_str()
}

fn set_permission(name: &str, state: &str, origin: &str) -> Value {
    json!({
        "descriptor": { "name": name },
        "state": state,
        "origin": origin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::bidi::network::{spawn_dispatcher, subscribe_dispatcher};
    use crate::native::bidi::session::tests::{fake_session, fake_session_with_replies, FakeReply};
    use std::time::Duration;

    fn set_permission_calls(messages: &[Value]) -> Vec<&Value> {
        messages
            .iter()
            .filter(|m| m["method"] == "permissions.setPermission")
            .collect()
    }

    fn state_with(ff: crate::native::bidi::session::BidiSession) -> DaemonState {
        let mut state = DaemonState::new();
        state.bidi = Some(ff);
        state
    }

    #[tokio::test]
    async fn a_blank_tab_records_the_grant_without_granting_an_origin() {
        let (ff, _, calls) = fake_session_with_replies(|v: &Value| {
            if v["method"] == "browsingContext.getTree" {
                return FakeReply::Result(
                    json!({"contexts": [{"context": "ctx-active", "url": "about:blank"}]}),
                );
            }
            if v["params"]["state"] == "granted" {
                return FakeReply::Error {
                    error: "invalid argument",
                    message: "about:blank holds no origin",
                };
            }
            FakeReply::Result(json!({}))
        })
        .await;
        let mut state = state_with(ff);

        let result = grant(&json!({"permissions": ["geolocation"]}), &mut state)
            .await
            .unwrap();

        assert_eq!(result, json!({"granted": ["geolocation"]}));
        assert_eq!(
            calls.lock().unwrap().clone(),
            vec![
                "network.addIntercept",
                "browsingContext.getTree",
                "permissions.setPermission"
            ]
        );
    }

    #[tokio::test]
    async fn nested_iframe_origins_are_granted_recursively() {
        let sent: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        let log = sent.clone();
        let (ff, _, calls) = fake_session_with_replies(move |v: &Value| {
            log.lock().unwrap().push(v.clone());
            if v["method"] == "browsingContext.getTree" {
                assert_eq!(v["params"], json!({}));
                return FakeReply::Result(json!({"contexts": [{
                    "context": "ctx-top",
                    "url": "https://top.example/page",
                    "children": [{
                        "context": "ctx-frame",
                        "url": "about:blank",
                        "children": [{"context":"ctx-nested", "url":"https://nested.example/inner"}]
                    }]
                }, {"context":"ctx-second", "url":"https://nested.example:443/duplicate"}]}));
            }
            FakeReply::Result(json!({}))
        })
        .await;
        let mut state = state_with(ff);

        grant(&json!({"permissions": ["geolocation"]}), &mut state)
            .await
            .unwrap();

        let methods = calls.lock().unwrap().clone();
        assert_eq!(methods[0], "network.addIntercept");
        assert_eq!(methods[1], "browsingContext.getTree");
        assert_eq!(
            methods
                .iter()
                .filter(|m| *m == "permissions.setPermission")
                .count(),
            3
        );

        let messages = sent.lock().unwrap().clone();
        let granted: Vec<&Value> = set_permission_calls(&messages)
            .into_iter()
            .filter(|m| m["params"]["state"] == "granted")
            .collect();
        let origins: Vec<_> = granted
            .iter()
            .map(|m| m["params"]["origin"].as_str().unwrap())
            .collect();
        assert_eq!(origins, ["https://top.example", "https://nested.example"]);
    }

    #[tokio::test]
    async fn the_open_tab_origin_receives_every_granted_name() {
        let sent: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        let log = sent.clone();
        let (ff, _, _) = fake_session_with_replies(move |v: &Value| {
            log.lock().unwrap().push(v.clone());
            if v["method"] == "browsingContext.getTree" {
                return FakeReply::Result(json!({"contexts": [{"context": "ctx-active", "url": "https://example.com/", "userContext": "default"}]}));
            }
            FakeReply::Result(json!({}))
        })
        .await;
        let mut state = state_with(ff);

        grant(
            &json!({"permissions": ["geolocation", "notifications"]}),
            &mut state,
        )
        .await
        .unwrap();

        let messages = sent.lock().unwrap().clone();
        let granted: Vec<&Value> = set_permission_calls(&messages)
            .into_iter()
            .filter(|m| m["params"]["state"] == "granted")
            .collect();
        assert_eq!(granted.len(), 2);
        for (message, name) in granted.iter().zip(["geolocation", "notifications"]) {
            assert_eq!(message["params"]["descriptor"]["name"], name);
            assert_eq!(message["params"]["origin"], "https://example.com");
        }
    }

    #[tokio::test]
    async fn a_name_firefox_rejects_leaves_the_session_without_grants() {
        let sent: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        let log = sent.clone();
        let (ff, _, calls) = fake_session_with_replies(move |v: &Value| {
            log.lock().unwrap().push(v.clone());
            if v["method"] != "permissions.setPermission" {
                return FakeReply::Result(json!({}));
            }
            if v["params"]["descriptor"]["name"] == "geolocation" {
                FakeReply::Result(json!({}))
            } else {
                FakeReply::Error {
                    error: "invalid argument",
                    message: "Unsupported permission",
                }
            }
        })
        .await;
        let mut state = state_with(ff);

        let error = grant(
            &json!({"permissions": ["geolocation", "clipboard-read"]}),
            &mut state,
        )
        .await
        .unwrap_err();
        assert!(error.contains("Unsupported permission"), "{error}");

        let before = calls.lock().unwrap().len();
        let bidi = state.bidi.as_ref().unwrap().bidi.clone();
        let mut grants = state.bidi.as_ref().unwrap().permissions.lock().await;
        grants
            .cover(&bidi, "https://new.example/doc")
            .await
            .unwrap();
        assert_eq!(calls.lock().unwrap().len(), before);

        let sent = sent.lock().unwrap();
        assert_eq!(set_permission_calls(&sent).len(), 2);
        assert!(set_permission_calls(&sent)
            .iter()
            .all(|message| message["params"]["state"] == "prompt"));
    }

    fn document_event(id: &str, url: &str, destination: &str) -> Value {
        json!({
            "type": "event",
            "method": "network.beforeRequestSent",
            "params": {
                "isBlocked": true,
                "context": "ctx-active",
                "request": {
                    "request": id,
                    "url": url,
                    "method": "GET",
                    "headers": [],
                    "destination": destination,
                },
            },
        })
    }

    #[tokio::test]
    async fn the_dispatcher_grants_an_origin_before_it_releases_the_document_request() {
        let (ff, tx, calls) = fake_session().await;
        let bidi = ff.bidi.clone();
        let mut state = state_with(ff);
        grant(&json!({"permissions": ["geolocation"]}), &mut state)
            .await
            .unwrap();

        let ff = state.bidi.as_ref().unwrap();
        let _dispatcher = spawn_dispatcher(
            bidi.clone(),
            crate::native::bidi::network::NetContext::default(),
            subscribe_dispatcher(&bidi),
            ff.emulation.clone(),
            ff.permissions.clone(),
        );
        calls.lock().unwrap().clear();

        tx.send(document_event("d1", "https://new.example/page", "document"))
            .unwrap();
        tx.send(document_event("d2", "https://new.example/frame", "iframe"))
            .unwrap();
        tx.send(document_event(
            "d3",
            "https://new.example/asset.js",
            "script",
        ))
        .unwrap();
        tx.send(document_event(
            "d4",
            "https://new.example/again",
            "document",
        ))
        .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        let seen = calls.lock().unwrap().clone();
        assert_eq!(seen[0], "permissions.setPermission", "{seen:?}");
        assert_eq!(
            seen.iter()
                .filter(|method| *method == "permissions.setPermission")
                .count(),
            1,
            "{seen:?}"
        );
        assert_eq!(
            seen.iter()
                .filter(|method| *method == "network.continueRequest")
                .count(),
            4,
            "{seen:?}"
        );
    }

    #[test]
    fn grantable_origin_covers_web_and_file_pages_only() {
        assert_eq!(
            grantable_origin("https://example.com/page").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            grantable_origin("http://example.com:8080/deep/path?q=1").as_deref(),
            Some("http://example.com:8080")
        );
        assert_eq!(
            grantable_origin("file:///tmp/a.html").as_deref(),
            Some("file://")
        );
        assert_eq!(grantable_origin("about:blank"), None);
        assert_eq!(grantable_origin("data:text/html,x"), None);
        assert_eq!(grantable_origin("not a url"), None);
    }

    #[tokio::test]
    async fn grant_flushes_grantable_contexts_and_ignores_closed_tabs() {
        let sent: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        let log = sent.clone();
        let (ff, _, _) = fake_session_with_replies(move |v: &Value| {
            log.lock().unwrap().push(v.clone());
            if v["method"] == "browsingContext.getTree" {
                return FakeReply::Result(json!({"contexts": [
                    {
                        "context": "ctx-top",
                        "url": "https://top.example/page",
                        "children": [{"context": "ctx-child", "url": "https://child.example/frame"}]
                    },
                    {
                        "context": "ctx-blank-parent",
                        "url": "about:blank",
                        "children": [{"context": "ctx-frame", "url": "https://frame.example/frame"}]
                    },
                    {
                        "context": "ctx-gone",
                        "url": "https://gone.example/page"
                    },
                    {
                        "context": "ctx-blank",
                        "url": "about:blank"
                    },
                    {
                        "url": "https://no-id.example/page"
                    }
                ]}));
            }
            if v["method"] == "script.getRealms" && v["params"]["context"] == "ctx-gone" {
                return FakeReply::Error {
                    error: "no such frame",
                    message: "BrowsingContext does no longer exist",
                };
            }
            FakeReply::Result(json!({"realms": []}))
        })
        .await;
        let mut state = state_with(ff);

        let result = grant(&json!({"permissions": ["geolocation"]}), &mut state)
            .await
            .unwrap();

        assert_eq!(result, json!({"granted": ["geolocation"]}));
        assert!(state.pending_action_warning().is_none());

        let messages = sent.lock().unwrap().clone();
        let last_set = messages
            .iter()
            .rposition(|m| m["method"] == "permissions.setPermission")
            .expect("grant must send permissions.setPermission");
        let realms: Vec<(usize, &Value)> = messages
            .iter()
            .enumerate()
            .filter(|(_, m)| m["method"] == "script.getRealms")
            .collect();
        assert_eq!(
            realms
                .iter()
                .map(|(_, m)| m["params"].clone())
                .collect::<Vec<_>>(),
            vec![
                json!({"context": "ctx-top", "type": "window"}),
                json!({"context": "ctx-blank-parent", "type": "window"}),
                json!({"context": "ctx-gone", "type": "window"}),
            ]
        );
        assert!(
            realms.iter().all(|(idx, _)| *idx > last_set),
            "{messages:?}"
        );
    }

    #[tokio::test]
    async fn grant_warns_when_a_flush_fails_and_still_flushes_other_tabs() {
        let sent: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        let log = sent.clone();
        let (ff, _, _) = fake_session_with_replies(move |v: &Value| {
            log.lock().unwrap().push(v.clone());
            if v["method"] == "browsingContext.getTree" {
                return FakeReply::Result(json!({"contexts": [
                    {"context": "ctx-healthy", "url": "https://healthy.example/page"},
                    {"context": "ctx-broken", "url": "https://broken.example/page"},
                    {"context": "ctx-broken-two", "url": "https://broken-two.example/page"},
                    {"context": "ctx-later", "url": "https://later.example/page"}
                ]}));
            }
            if v["method"] == "script.getRealms"
                && matches!(
                    v["params"]["context"].as_str(),
                    Some("ctx-broken" | "ctx-broken-two")
                )
            {
                return FakeReply::Error {
                    error: "unknown error",
                    message: "realm query failed",
                };
            }
            FakeReply::Result(json!({"realms": []}))
        })
        .await;
        let mut state = state_with(ff);

        let result = grant(&json!({"permissions": ["geolocation"]}), &mut state)
            .await
            .unwrap();

        assert_eq!(result, json!({"granted": ["geolocation"]}));

        let messages = sent.lock().unwrap().clone();
        let flushed: Vec<&str> = messages
            .iter()
            .filter(|m| m["method"] == "script.getRealms")
            .filter_map(|m| m["params"]["context"].as_str())
            .collect();
        assert_eq!(
            flushed,
            vec!["ctx-healthy", "ctx-broken", "ctx-broken-two", "ctx-later"]
        );

        let warning = state
            .pending_action_warning()
            .expect("a broken flush must queue a warning");
        assert!(warning.contains("Permissions were granted"), "{warning}");
        assert!(
            warning.contains("refreshing delegated permissions"),
            "{warning}"
        );
        assert!(
            warning.contains("unknown error: realm query failed"),
            "{warning}"
        );
        assert_eq!(
            warning.matches("realm query failed").count(),
            1,
            "{warning}"
        );
        assert!(
            warning
                .contains("Cross-origin iframes may not see the updated permissions immediately"),
            "{warning}"
        );

        let grants = state.bidi.as_ref().unwrap().permissions.lock().await;
        assert!(grants.names.contains("geolocation"));
        assert!(grants.held.contains(&(
            "https://healthy.example".to_string(),
            "geolocation".to_string()
        )));
        assert!(grants.held.contains(&(
            "https://broken.example".to_string(),
            "geolocation".to_string()
        )));
    }
}
