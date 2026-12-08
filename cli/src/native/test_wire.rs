use futures_util::{stream::FuturesUnordered, SinkExt, StreamExt};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_tungstenite::{accept_async, tungstenite::Message};

#[derive(Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Value,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

pub enum HttpReply {
    Response(&'static str, String, Option<String>),
    CloseDelimited(String),
    Hang,
}

impl HttpReply {
    pub fn status(status: &'static str, body: impl Into<String>) -> Self {
        Self::Response(status, body.into(), None)
    }

    pub fn json(body: impl Into<String>) -> Self {
        Self::status("200 OK", body)
    }

    pub fn empty() -> Self {
        Self::json("")
    }

    pub fn redirect(location: impl Into<String>) -> Self {
        Self::Response("302 Found", String::new(), Some(location.into()))
    }
}

pub type WsReply = Option<Value>;
pub type WsHandler = Box<dyn Fn(Value) -> WsReply + Send + Sync>;
type Records<T> = Arc<Mutex<Vec<T>>>;

pub struct MockServer {
    pub port: u16,
    requests: Records<RecordedRequest>,
    messages: Records<Value>,
    task: JoinHandle<()>,
}

impl MockServer {
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn messages(&self) -> Vec<Value> {
        self.messages.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn spawn_http(
    http: impl Fn(RecordedRequest) -> HttpReply + Send + Sync + 'static,
) -> MockServer {
    spawn_http_ws(http, |_| None).await
}

pub async fn spawn_scripted_http(replies: impl IntoIterator<Item = HttpReply>) -> MockServer {
    let replies = Mutex::new(replies.into_iter().collect::<VecDeque<_>>());
    spawn_http(move |_| {
        replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| HttpReply::status("500 Unexpected Request", ""))
    })
    .await
}

pub async fn spawn_ws(ws: impl Fn(Value) -> WsReply + Send + Sync + 'static) -> MockServer {
    let ws = Arc::new(ws);
    spawn_http_ws(
        |_| HttpReply::status("404 Not Found", ""),
        move |_| {
            let ws = ws.clone();
            Some(Box::new(move |message| ws(message)))
        },
    )
    .await
}

pub async fn spawn_http_ws(
    http: impl Fn(RecordedRequest) -> HttpReply + Send + Sync + 'static,
    upgrade: impl Fn(&RecordedRequest) -> Option<WsHandler> + Send + Sync + 'static,
) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (requests, messages) = (Records::default(), Records::default());
    let saved = (requests.clone(), messages.clone());
    let task = tokio::spawn(async move {
        let mut connections = FuturesUnordered::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    connections.push(serve(stream, &http, &upgrade, &saved.0, &saved.1));
                }
                _ = connections.next(), if !connections.is_empty() => {}
            }
        }
    });
    MockServer {
        port,
        requests,
        messages,
        task,
    }
}

async fn serve(
    mut stream: TcpStream,
    http: &(impl Fn(RecordedRequest) -> HttpReply + Sync),
    upgrade: &(impl Fn(&RecordedRequest) -> Option<WsHandler> + Sync),
    requests: &Records<RecordedRequest>,
    messages: &Records<Value>,
) -> std::io::Result<()> {
    let mut buf = vec![0; 8192];
    let end = loop {
        let n = stream.peek(&mut buf).await?;
        if let Some(end) = buf[..n].windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break end + 4;
        }
        if n == 0 || n == buf.len() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    let head = String::from_utf8_lossy(&buf[..end]);
    let mut lines = head.trim_end_matches("\r\n").lines();
    let mut request_line = lines.next().unwrap_or_default().split_whitespace();
    let mut request = RecordedRequest {
        method: request_line.next().unwrap_or_default().to_string(),
        path: request_line.next().unwrap_or_default().to_string(),
        headers: lines
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.to_ascii_lowercase(), value.trim().to_string()))
            })
            .collect(),
        body: Value::Null,
    };
    if request
        .header("upgrade")
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
    {
        if let Some(ws) = upgrade(&request) {
            requests.lock().unwrap().push(request);
            serve_ws(stream, ws, messages).await;
            return Ok(());
        }
    }
    stream.read_exact(&mut buf[..end]).await?;
    let length = request
        .header("content-length")
        .and_then(|length| length.parse::<u64>().ok())
        .unwrap_or(0);
    buf.clear();
    (&mut stream).take(length).read_to_end(&mut buf).await?;
    request.body = serde_json::from_slice(&buf).unwrap_or(Value::Null);
    requests.lock().unwrap().push(request.clone());
    let (status, body, length, location) = match http(request) {
        HttpReply::Response(status, body, location) => {
            let length = format!("Content-Length: {}\r\n", body.len());
            let location = location.map(|url| format!("Location: {url}\r\n"));
            (status, body, length, location.unwrap_or_default())
        }
        HttpReply::CloseDelimited(body) => ("200 OK", body, String::new(), String::new()),
        HttpReply::Hang => return std::future::pending().await,
    };
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\n{length}{location}\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await
}

async fn serve_ws(stream: TcpStream, handler: WsHandler, messages: &Records<Value>) {
    let Ok(mut websocket) = accept_async(stream).await else {
        return;
    };
    while let Some(Ok(message)) = websocket.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        messages.lock().unwrap().push(value.clone());
        if let Some(reply) = handler(value) {
            if websocket
                .send(Message::Text(reply.to_string()))
                .await
                .is_err()
            {
                break;
            }
        }
    }
}
