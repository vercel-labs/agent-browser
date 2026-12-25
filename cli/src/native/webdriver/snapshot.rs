//! Accessibility snapshots for WebDriver sessions, built by walking each frame's DOM in the page.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use super::backend::{ElementHandle, WebDriverSession, MAX_RETAINED_ELEMENTS};
use super::client::ELEMENT_KEY;
use crate::native::dom_walk::{self, WalkedNode, DOM_ACCESS_JS};
use crate::native::element::RefMap;
use crate::native::policy::ActionPolicy;
use crate::native::snapshot::{
    snapshot_from_ax_nodes_scoped, SnapshotOptions, SnapshotOutput, SnapshotRefContext,
    CONTENT_ROLES, HINT_FUNCTION, INTERACTIVE_ROLES, MAX_IFRAME_SNAPSHOT_DEPTH, TABLE_CELL_ROLES,
};

impl WebDriverSession {
    /// Renders the page as a Chrome-format snapshot, starting from the caller's frame chain and
    /// descending into iframes and open shadow roots, and records the refs it hands out in `ref_map`.
    pub async fn snapshot(
        &mut self,
        options: &SnapshotOptions,
        ref_map: &mut RefMap,
    ) -> Result<(SnapshotOutput, String), String> {
        self.snapshot_with_policy(options, ref_map, None).await
    }

    /// Renders a snapshot while skipping child frames the origin policy denies.
    pub async fn snapshot_with_policy(
        &mut self,
        options: &SnapshotOptions,
        ref_map: &mut RefMap,
        policy_gate: Option<(&ActionPolicy, &HashSet<String>)>,
    ) -> Result<(SnapshotOutput, String), String> {
        self.restore_active_frames().await?;
        let start_frames = self.active_frames.clone();
        let modal_scope = options.selector.is_none();
        let (mut walked, document, scoped) = self
            .walk_frame(
                &start_frames,
                options.selector.as_deref(),
                options,
                modal_scope,
            )
            .await?;
        let mut frames = 0;
        let result = self
            .walk_child_frames(
                &mut walked,
                0,
                0,
                &mut frames,
                options,
                modal_scope,
                policy_gate,
            )
            .await;
        if frames > 0 {
            let _ = self.restore_active_frames().await;
        }
        result?;
        dom_walk::validate_walked_graph(&walked)?;
        self.generation += 1;
        if self.document.as_deref() != Some(document.as_str()) {
            self.reset_elements();
            self.document = Some(document.clone());
        }

        let session = self.session_key()?;
        let mut urls = HashMap::new();
        let mut cursor_elements = HashMap::new();
        let mut node_contexts = HashMap::new();
        let mut ids = Vec::with_capacity(walked.len());
        for node in &walked {
            let id = node.element.as_ref().map(|handle| self.durable_id(handle));
            if let (Some(id), Some(handle)) = (id, &node.element) {
                if !handle.frames.is_empty() {
                    node_contexts.insert(id, handle.frames.join("/"));
                }
                if let Some(cursor) = &node.cursor {
                    cursor_elements.insert(id, cursor.clone());
                }
                if let Some(href) = &node.href {
                    urls.insert(id, href.clone());
                }
            }
            ids.push(id);
        }
        let nodes = dom_walk::build_ax_nodes(&walked, &ids);
        let scope_ids: Option<Vec<String>> =
            scoped.map(|indices| indices.into_iter().map(|index| index.to_string()).collect());
        let known = ref_map.observe_document(&session, None, Some(&document));
        let handles = &self.handles;
        let client = &self.client;
        let tree = snapshot_from_ax_nodes_scoped(
            &nodes,
            &urls,
            &cursor_elements,
            options,
            ref_map,
            SnapshotRefContext {
                node_contexts: &node_contexts,
                session_id: &session,
                frame_id: None,
                document_is_known: known,
            },
            scope_ids.as_deref(),
            |targets| async move {
                let mut by_frame: HashMap<&[String], Vec<(usize, &str)>> = HashMap::new();
                for (idx, id) in targets {
                    if let Some(retained) = handles.get(&id) {
                        let handle = &retained.handle;
                        by_frame
                            .entry(handle.frames.as_slice())
                            .or_default()
                            .push((idx, handle.id.as_str()));
                    }
                }
                let script = format!(
                    "return arguments[0].map((e) => ({}).call(e));",
                    HINT_FUNCTION
                );
                let mut hints = Vec::new();
                for (frames, targets) in by_frame {
                    let args = targets
                        .iter()
                        .map(|(_, id)| json!({ ELEMENT_KEY: id }))
                        .collect();
                    if WebDriverSession::enter(client, frames).await.is_ok() {
                        if let Ok(Value::Array(values)) = client
                            .execute_script(&script, vec![Value::Array(args)])
                            .await
                        {
                            for ((idx, _), hint) in targets.iter().zip(values) {
                                if hint.is_object() {
                                    hints.push((*idx, hint));
                                }
                            }
                        }
                    }
                    if !frames.is_empty() {
                        let _ = client.switch_to_frame(None).await;
                    }
                }
                hints
            },
        )
        .await;
        if !start_frames.is_empty() {
            self.restore_active_frames().await?;
        }
        let root = self
            .client
            .execute_script(
                &format!(
                    "{DOM_ACCESS_JS}return {{ doc: get(document, 'documentElement'), url: location.href }};"
                ),
                vec![],
            )
            .await?;
        if root["doc"][ELEMENT_KEY].as_str() != Some(document.as_str()) {
            return Err("The page changed during the snapshot. Run snapshot again.".to_string());
        }
        self.prune_elements(ref_map, &session, MAX_RETAINED_ELEMENTS);
        Ok((tree, root["url"].as_str().unwrap_or_default().to_string()))
    }

    /// Walks the current frame, returning its nodes, document element ID, and selector matches.
    /// A frame walked without a selector is reduced to its open modal dialog when it has one.
    async fn walk_frame(
        &self,
        frames: &[String],
        selector: Option<&str>,
        options: &SnapshotOptions,
        modal_scope: bool,
    ) -> Result<(Vec<WalkedNode<ElementHandle>>, String, Option<Vec<usize>>), String> {
        let result = self
            .client
            .execute_script(
                dom_walk::classic_script(),
                vec![
                    json!(selector),
                    json!(options.urls),
                    json!([INTERACTIVE_ROLES, TABLE_CELL_ROLES].concat()),
                    json!(CONTENT_ROLES),
                    Value::Null,
                    json!(false),
                    Value::Null,
                    json!(false),
                    json!(modal_scope),
                ],
            )
            .await?;
        if result.is_null() {
            return Err(format!(
                "Selector '{}' did not match any element",
                selector.unwrap_or_default()
            ));
        }
        let mut frame = dom_walk::decode_walked_frame(
            &result,
            |value| {
                value
                    .get(ELEMENT_KEY)
                    .and_then(Value::as_str)
                    .map(|id| ElementHandle {
                        frames: frames.to_vec(),
                        id: id.to_string(),
                    })
            },
            |_| None,
        )?;
        if modal_scope {
            if let Some(root) = frame.modal {
                dom_walk::retain_modal_subtree(&mut frame.nodes, root);
            }
        }
        let document = frame
            .document_id
            .ok_or("The snapshot returned no document")?;
        let scoped = selector.map(|_| frame.scoped.unwrap_or_default());
        Ok((frame.nodes, document, scoped))
    }

    /// Walks every iframe found from `start` on, at most `MAX_IFRAME_SNAPSHOT_DEPTH` levels down,
    /// and appends each frame's nodes under its Iframe node. The session ends in a child frame
    /// when `frames` was incremented, so the caller switches back to its own frame chain.
    #[allow(clippy::too_many_arguments)]
    async fn walk_child_frames(
        &self,
        walked: &mut Vec<WalkedNode<ElementHandle>>,
        start: usize,
        depth: usize,
        frames: &mut usize,
        options: &SnapshotOptions,
        modal_scope: bool,
        policy_gate: Option<(&ActionPolicy, &HashSet<String>)>,
    ) -> Result<(), String> {
        if depth >= MAX_IFRAME_SNAPSHOT_DEPTH {
            return Ok(());
        }
        let end = walked.len();
        for idx in start..end {
            let Some(frame) = walked[idx]
                .element
                .clone()
                .filter(|_| walked[idx].role == "Iframe")
            else {
                continue;
            };
            *frames += 1;
            if self.client.switch_to_frame(Some(&frame.id)).await.is_err() {
                continue;
            }
            if let Some((policy, confirmed)) = policy_gate {
                if !crate::native::origin_policy::classic_current_frame_allowed(
                    self, policy, confirmed, "snapshot",
                )
                .await
                {
                    self.client.switch_to_parent_frame().await?;
                    continue;
                }
            }
            let mut path = frame.frames.clone();
            path.push(frame.id.clone());
            if let Ok((child, _, _)) = self.walk_frame(&path, None, options, modal_scope).await {
                if walked.len() + child.len() <= dom_walk::MAX_WALKED_NODES {
                    let offset = walked.len();
                    walked.extend(child.into_iter().map(|mut node| {
                        node.parent = if node.parent < 0 {
                            idx as i64
                        } else {
                            node.parent + offset as i64
                        };
                        node
                    }));
                    Box::pin(self.walk_child_frames(
                        walked,
                        offset,
                        depth + 1,
                        frames,
                        options,
                        modal_scope,
                        policy_gate,
                    ))
                    .await?;
                }
            }
            self.client.switch_to_parent_frame().await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::client::WebDriverClient;
    use super::*;

    const KEY: &str = "element-6066-11e4-a52e-4f735466cecf";

    fn element(id: &str) -> Value {
        json!({ KEY: id })
    }

    /// Serves one HTTP response per request and records the request line and JSON body.
    async fn mock_webdriver(responses: Vec<Value>) -> (u16, tokio::task::JoinHandle<Vec<Value>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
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
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if buf.len() >= hdr_end + 4 + content_len {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&buf).to_string();
                let (headers, body) = text.split_once("\r\n\r\n").unwrap();
                let request_line = headers.lines().next().unwrap().to_string();
                let payload: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                requests.push(json!({ "line": request_line, "body": payload }));
                let reply_body = response.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_body}",
                    reply_body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
            requests
        });
        (port, handle)
    }

    /// Node arrays as the walker returns them: document order, parent index first.
    fn walk_response(scoped: Value) -> Value {
        json!({"value": {
            "nodes": [
                [-1, "RootWebArea", "Fixture", element("doc")],
                [0, "generic", "", Value::Null],
                [1, "button", "Keep", element("el-keep")],
                [1, "button", "Other", element("el-other")],
            ],
            "scoped": scoped,
            "doc": element("doc"),
        }})
    }

    /// `snapshot` must send the selector to the walker and render only the nodes the walker
    /// scoped, while the refs of the nodes outside the scope keep resolving.
    #[tokio::test]
    async fn snapshot_with_selector_renders_the_scoped_subtree_only() {
        for (selector, scoped) in [
            ("body", json!([0])),
            ("html", json!([0])),
            ("*", json!([0])),
            ("#keep", json!([2])),
        ] {
            let (port, server) = mock_webdriver(vec![
                json!({"value": Value::Null}),
                walk_response(scoped),
                json!({"value": {
                    "doc": element("doc"),
                    "url": "https://example.test/",
                }}),
            ])
            .await;
            let mut backend =
                WebDriverSession::new(WebDriverClient::new_stub_with_session(port, "s1".into()));
            let options = SnapshotOptions {
                selector: Some(selector.to_string()),
                ..SnapshotOptions::default()
            };
            let mut ref_map = RefMap::new();
            let (output, url) = backend.snapshot(&options, &mut ref_map).await.unwrap();
            assert_eq!(url, "https://example.test/");

            let requests = server.await.unwrap();
            assert_eq!(requests.len(), 3, "{selector}: {requests:?}");
            assert!(requests[0]["line"].as_str().unwrap().contains("/frame"));
            let walker = &requests[1]["body"];
            assert_eq!(
                walker["args"][0],
                json!(selector),
                "the walker must receive the selector"
            );
            assert!(walker["script"]
                .as_str()
                .unwrap()
                .contains("scoped.push(root)"));

            let entries = ref_map.entries_sorted();
            let ref_of = |name: &str| {
                entries
                    .iter()
                    .find(|(_, entry)| entry.name == name)
                    .map(|(ref_id, _)| ref_id.clone())
                    .unwrap_or_else(|| panic!("no {name} ref: {entries:?}"))
            };
            let keep = ref_of("Keep");
            let other = ref_of("Other");
            if selector == "#keep" {
                assert_eq!(
                    output.refs,
                    vec![keep.clone()],
                    "{selector}: {}",
                    output.tree
                );
                assert!(
                    output.tree.contains("Keep") && !output.tree.contains("Other"),
                    "{selector}: {}",
                    output.tree
                );
                assert!(!output.refs.contains(&other));
            } else {
                assert!(
                    output.tree.contains("Keep") && output.tree.contains("Other"),
                    "{selector}: {}",
                    output.tree
                );
                assert_eq!(output.refs.len(), 2, "{selector}: {:?}", output.refs);
            }
            assert!(
                ref_map.resolve_entry("s1", &other).is_ok(),
                "{selector}: an out-of-scope ref must keep resolving"
            );
        }
    }

    /// A snapshot taken inside a frame the caller selected must still hand the selector to the
    /// walker running in that frame, and must leave the session in that same frame chain.
    #[tokio::test]
    async fn snapshot_in_active_frame_scopes_by_selector_and_restores_frames() {
        let (port, server) = mock_webdriver(vec![
            json!({"value": Value::Null}),
            json!({"value": Value::Null}),
            walk_response(json!([2])),
            json!({"value": Value::Null}),
            json!({"value": Value::Null}),
            json!({"value": {
                "doc": element("doc"),
                "url": "https://example.test/frame",
            }}),
        ])
        .await;
        let mut backend =
            WebDriverSession::new(WebDriverClient::new_stub_with_session(port, "s1".into()));
        backend.active_frames = vec!["frame-1".to_string()];
        let options = SnapshotOptions {
            selector: Some("#keep".to_string()),
            ..SnapshotOptions::default()
        };
        let mut ref_map = RefMap::new();
        let (output, url) = backend.snapshot(&options, &mut ref_map).await.unwrap();
        assert_eq!(url, "https://example.test/frame");
        assert!(
            output.tree.contains("Keep") && !output.tree.contains("Other"),
            "{}",
            output.tree
        );

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 6, "{requests:?}");
        assert_eq!(
            requests[2]["body"]["args"][0],
            json!("#keep"),
            "the root frame walk must receive the selector"
        );
        assert!(
            requests[3]["line"]
                .as_str()
                .unwrap_or_default()
                .contains("/frame")
                && requests[4]["line"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("/frame")
                && requests[3]["body"]["id"].is_null()
                && requests[4]["body"]["id"] == json!({ KEY: "frame-1" }),
            "the snapshot must re-enter the caller's frame chain: {requests:?}"
        );
    }
}
