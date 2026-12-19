//! Test-only helpers shared by the native modules' unit tests.

use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::cdp::client::CdpClient;

/// Serves one mock CDP connection, replies to every request from `handler`, and
/// records each request. `Err(message)` becomes a CDP protocol error.
pub(crate) async fn mock_cdp(
    handler: impl Fn(&Value) -> Result<Value, String> + Send + Sync + 'static,
) -> (CdpClient, Arc<Mutex<Vec<Value>>>) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            recorded.lock().unwrap().push(request.clone());
            let mut response = serde_json::json!({ "id": request["id"] });
            match handler(&request) {
                Ok(result) => response["result"] = result,
                Err(message) => {
                    response["error"] = serde_json::json!({ "code": -32000, "message": message });
                }
            }
            if ws.send(Message::Text(response.to_string())).await.is_err() {
                return;
            }
        }
    });
    let client = CdpClient::connect(&url).await.unwrap();
    (client, calls)
}
