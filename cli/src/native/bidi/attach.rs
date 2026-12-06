use std::time::Duration;

use tokio_tungstenite::connect_async;
use url::Url;

/// A Firefox BiDi target.
#[derive(Debug, Clone, PartialEq)]
pub struct AttachTarget {
    pub bidi_url: String,
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

fn endpoint_url(target: &str) -> Result<Url, url::ParseError> {
    match target.parse::<u16>() {
        Ok(port) => Url::parse(&format!("http://127.0.0.1:{port}")),
        Err(_) => Url::parse(target),
    }
}

fn target_from_url(mut url: Url) -> Result<AttachTarget, String> {
    let bidi_scheme = if matches!(url.scheme(), "https" | "wss") {
        "wss"
    } else {
        "ws"
    };
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(url.query_pairs())
        .finish();
    url.set_scheme(bidi_scheme)
        .map_err(|_| "Firefox endpoint has an invalid WebSocket scheme".to_string())?;
    url.set_path("/session");
    url.set_query((!query.is_empty()).then_some(query.as_str()));
    Ok(AttachTarget {
        bidi_url: url.to_string(),
    })
}

pub fn target_label(target: &str) -> String {
    match endpoint_url(target).map(|url| url.origin()) {
        Ok(url::Origin::Tuple(scheme, host, port)) => format!("{scheme}://{host}:{port}"),
        _ => "Firefox endpoint".into(),
    }
}

/// Parses a `ws://` or `wss://` URL whose path is `/session` into a target without network access.
pub fn parse_attach_url(target: &str) -> Result<Option<AttachTarget>, String> {
    let Ok(url) = Url::parse(target) else {
        return Ok(None);
    };
    if !matches!(url.scheme(), "ws" | "wss") || url.path() != "/session" {
        return Ok(None);
    }
    target_from_url(url).map(Some)
}

fn probe_target_url(target: &str) -> Result<Url, String> {
    let url = endpoint_url(target).map_err(|e| format!("invalid Firefox endpoint: {e}"))?;
    if matches!(url.scheme(), "http" | "https")
        || (matches!(url.scheme(), "ws" | "wss") && matches!(url.path(), "/" | "/session"))
    {
        Ok(url)
    } else {
        Err("expected an http(s)://host:port URL, a port, or a ws(s):// WebSocket root".into())
    }
}

/// Whether a target has a shape that can be probed for Firefox's WebDriver BiDi WebSocket.
pub fn can_probe_attach_target(target: &str) -> bool {
    probe_target_url(target).is_ok()
}

/// Probes a port, HTTP URL, or WebSocket root for Firefox's WebDriver BiDi WebSocket.
pub async fn probe_attach_target(target: &str) -> Result<AttachTarget, String> {
    let url = probe_target_url(target)?;
    let bidi = target_from_url(url)?;
    let connect = tokio::time::timeout(PROBE_TIMEOUT, connect_async(&bidi.bidi_url)).await;
    match connect {
        Ok(Ok((mut socket, _))) => {
            let _ = socket.close(None).await;
            Ok(bidi)
        }
        Ok(Err(error)) => Err(format!("WebSocket handshake failed: {error}")),
        Err(_) => Err("WebSocket handshake timed out after 2 seconds".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        can_probe_attach_target, parse_attach_url, probe_attach_target, target_from_url,
        AttachTarget,
    };
    use url::Url;

    fn target(url: &str, expected_url: &str) {
        assert_eq!(
            parse_attach_url(url).unwrap(),
            Some(AttachTarget {
                bidi_url: expected_url.into(),
            })
        );
    }

    #[test]
    fn parses_webdriver_bidi_attach_urls() {
        target("ws://127.0.0.1:9333/session", "ws://127.0.0.1:9333/session");
        target(
            "ws://127.0.0.1:9333/session?token=a",
            "ws://127.0.0.1:9333/session?token=a",
        );
        target(
            "wss://127.0.0.1:9333/session?token=a&marker=1",
            "wss://127.0.0.1:9333/session?token=a&marker=1",
        );
        assert_eq!(parse_attach_url("ws://127.0.0.1:9333/other"), Ok(None));
    }

    #[test]
    fn bare_firefox_websocket_roots_are_probed_not_preclassified() {
        assert_eq!(parse_attach_url("ws://127.0.0.1:9333"), Ok(None));
        assert_eq!(
            parse_attach_url("wss://127.0.0.1:9333?token=a&marker=1"),
            Ok(None)
        );
        assert!(can_probe_attach_target("ws://127.0.0.1:9333"));
        assert!(can_probe_attach_target(
            "wss://127.0.0.1:9333?token=a&marker=1"
        ));
        assert!(!can_probe_attach_target(
            "ws://127.0.0.1:9333/devtools/browser/x"
        ));
    }

    #[tokio::test]
    async fn probes_a_bare_websocket_root_as_a_bidi_session() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = tokio_tungstenite::accept_async(stream).await;
        });

        let target = probe_attach_target(&format!("ws://{address}"))
            .await
            .unwrap();

        assert_eq!(target.bidi_url, format!("ws://{address}/session"));
        server.await.unwrap();
    }

    #[test]
    fn http_targets_keep_their_transport_security_when_probed() {
        for (url, expected) in [
            (
                "https://127.0.0.1?token=a",
                "wss://127.0.0.1/session?token=a",
            ),
            ("http://localhost", "ws://localhost/session"),
            ("https://localhost", "wss://localhost/session"),
            (
                "ws://[::1]:9555/session?token=secret",
                "ws://[::1]:9555/session?token=secret",
            ),
            ("wss://example.com/session", "wss://example.com/session"),
        ] {
            let target = target_from_url(Url::parse(url).unwrap()).unwrap();
            assert_eq!(target.bidi_url, expected);
        }
    }
}
