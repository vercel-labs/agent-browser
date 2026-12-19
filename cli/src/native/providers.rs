//! Browser provider connections for remote sessions.
//!
//! Supports AgentCore, Browserbase, Browserless, Browser Use, and Kernel providers,
//! plus `browser.provider` plugins. Each returns an endpoint that speaks CDP,
//! WebDriver BiDi, or WebDriver.

use crate::session_settings::Running;
use serde_json::{json, Value};
use std::env;
use std::time::Duration;

const BROWSER_USE_API_BASE: &str = "https://api.browser-use.com/api/v4";
const BROWSER_USE_CREATE_DEADLINE: Duration = Duration::from_secs(10);
const BROWSER_USE_STOP_DEADLINE: Duration = Duration::from_secs(4);

/// Whether a provider name is one of the built-in CDP providers, which take
/// precedence over a plugin with the same name.
pub fn is_builtin_provider(provider_name: &str) -> bool {
    matches!(
        provider_name.to_lowercase().as_str(),
        "browserbase" | "browserless" | "browser-use" | "browseruse" | "kernel" | "agentcore"
    )
}

/// Provider session info for cleanup on failure.
#[derive(Debug, Clone)]
pub struct ProviderSession {
    pub provider: String,
    pub session_id: String,
}

#[derive(Debug)]
pub struct ProviderConnection {
    pub ws_url: String,
    pub session: Option<ProviderSession>,
    /// If true, the WebSocket IS the page session (no Target.* commands).
    pub direct_page: bool,
    /// Connect headers the provider needs on its endpoint.
    pub headers: Option<Vec<(String, String)>>,
    /// Protocol capabilities the provider negotiated for its endpoint.
    pub capabilities: Option<Value>,
    pub metadata: Option<Value>,
}

fn provider_http_client(trust: &crate::tls::TrustOptions) -> Result<reqwest::Client, String> {
    crate::tls::apply_to_reqwest(reqwest::Client::builder(), trust)?
        .build()
        .map_err(|e| format!("Failed to initialize provider HTTP client: {}", e))
}

/// Connects to the specified browser provider and returns a CDP WebSocket URL
/// along with session info for cleanup on failure.
pub async fn connect_provider(provider_name: &str) -> Result<ProviderConnection, String> {
    let plugins = crate::plugins::plugins_from_env();
    connect_provider_with_plugins(provider_name, &plugins, &Running::from_env()).await
}

/// Connects to a built-in provider or a plugin provider from the supplied
/// registry. Callers that already loaded config must use this helper so policy
/// checks and provider execution consult the same plugin list.
pub async fn connect_provider_with_plugins(
    provider_name: &str,
    plugins: &[crate::plugins::PluginConfig],
    settings: &Running,
) -> Result<ProviderConnection, String> {
    connect_provider_with_plugins_and_trust(
        provider_name,
        plugins,
        settings,
        &crate::tls::process_options(),
    )
    .await
}

/// Connects to a built-in provider or plugin provider using explicit TLS trust options.
pub async fn connect_provider_with_plugins_and_trust(
    provider_name: &str,
    plugins: &[crate::plugins::PluginConfig],
    settings: &Running,
    trust: &crate::tls::TrustOptions,
) -> Result<ProviderConnection, String> {
    connect_provider_with_plugins_options_and_trust(provider_name, plugins, settings, None, trust)
        .await
}

/// Connects to a built-in provider or plugin provider with launch options
/// supplied by the command that requested the provider. Built-in providers keep
/// their existing environment-based behavior; plugin providers receive these
/// options in the stdio protocol request.
pub async fn connect_provider_with_plugins_and_options(
    provider_name: &str,
    plugins: &[crate::plugins::PluginConfig],
    settings: &Running,
    launch_options: Option<Value>,
) -> Result<ProviderConnection, String> {
    connect_provider_with_plugins_options_and_trust(
        provider_name,
        plugins,
        settings,
        launch_options,
        &crate::tls::process_options(),
    )
    .await
}

async fn connect_provider_with_plugins_options_and_trust(
    provider_name: &str,
    plugins: &[crate::plugins::PluginConfig],
    settings: &Running,
    launch_options: Option<Value>,
    trust: &crate::tls::TrustOptions,
) -> Result<ProviderConnection, String> {
    match provider_name.to_lowercase().as_str() {
        "browserbase" => {
            let (url, session) = connect_browserbase(trust).await?;
            Ok(ProviderConnection {
                ws_url: url,
                session,
                direct_page: false,
                headers: None,
                capabilities: None,
                metadata: None,
            })
        }
        "browserless" => {
            let (url, session) = connect_browserless(trust).await?;
            Ok(ProviderConnection {
                ws_url: url,
                session,
                direct_page: false,
                headers: None,
                capabilities: None,
                metadata: None,
            })
        }
        "browser-use" | "browseruse" => {
            let (url, session) = connect_browser_use(trust).await?;
            Ok(ProviderConnection {
                ws_url: url,
                session,
                direct_page: false,
                headers: None,
                capabilities: None,
                metadata: None,
            })
        }
        "kernel" => {
            let (url, session) = connect_kernel(trust).await?;
            Ok(ProviderConnection {
                ws_url: url,
                session,
                direct_page: false,
                headers: None,
                capabilities: None,
                metadata: None,
            })
        }
        "agentcore" => {
            let (url, session) = connect_agentcore(trust).await?;
            Ok(ProviderConnection {
                ws_url: url,
                session,
                direct_page: false,
                headers: None,
                capabilities: None,
                metadata: None,
            })
        }
        _ => {
            connect_plugin_provider_with_plugins_and_options(
                provider_name,
                plugins,
                settings,
                launch_options,
            )
            .await
        }
    }
}

/// Close a provider session with the plugin registry that created it.
pub async fn close_provider_session_with_plugins(
    session: &ProviderSession,
    plugins: &[crate::plugins::PluginConfig],
) -> Result<(), String> {
    close_provider_session_with_plugins_and_trust(session, plugins, &crate::tls::process_options())
        .await
}

/// Close a provider session with the plugin registry and TLS trust options that created it.
pub async fn close_provider_session_with_plugins_and_trust(
    session: &ProviderSession,
    plugins: &[crate::plugins::PluginConfig],
    trust: &crate::tls::TrustOptions,
) -> Result<(), String> {
    if let Some(plugin_name) = session.provider.strip_prefix("plugin:") {
        if let Ok(cleanup) = serde_json::from_str::<Value>(&session.session_id) {
            let _ =
                crate::plugins::close_browser_provider_with_plugins(plugin_name, plugins, cleanup)
                    .await;
        }
        return Ok(());
    }

    if session.provider == "browser-use" {
        return stop_browser_use_session_at_with_tls(
            BROWSER_USE_API_BASE,
            &session.session_id,
            BROWSER_USE_STOP_DEADLINE,
            trust,
        )
        .await;
    }

    if session.provider == "agentcore" {
        let _ = close_agentcore_session(&session.session_id, trust).await;
        return Ok(());
    }

    match session.provider.as_str() {
        "browserbase" => {
            if let (Ok(api_key), Ok(client)) =
                (env::var("BROWSERBASE_API_KEY"), provider_http_client(trust))
            {
                let _ = client
                    .post(format!(
                        "https://api.browserbase.com/v1/sessions/{}",
                        session.session_id
                    ))
                    .header("Content-Type", "application/json")
                    .header("X-BB-API-Key", &api_key)
                    .json(&serde_json::json!({ "status": "REQUEST_RELEASE" }))
                    .send()
                    .await;
            }
        }
        "browserless" => {
            // session_id holds the stop URL for browserless
            if let Ok(client) = provider_http_client(trust) {
                let _ = client.delete(&session.session_id).send().await;
            }
        }
        "kernel" => {
            if let Ok(api_key) = env::var("KERNEL_API_KEY") {
                let client = provider_http_client(trust)?;
                let endpoint = env::var("KERNEL_ENDPOINT")
                    .unwrap_or_else(|_| "https://api.onkernel.com".to_string());
                client
                    .delete(format!(
                        "{}/browsers/{}",
                        endpoint.trim_end_matches('/'),
                        session.session_id
                    ))
                    .header("Authorization", format!("Bearer {}", api_key))
                    .send()
                    .await
                    .map_err(|e| format!("Kernel cleanup request failed: {}", e))?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub async fn connect_plugin_provider_with_plugins_and_options(
    provider_name: &str,
    plugins: &[crate::plugins::PluginConfig],
    settings: &Running,
    launch_options: Option<Value>,
) -> Result<ProviderConnection, String> {
    if crate::plugins::find_plugin(plugins, provider_name).is_none() {
        return Err(format!(
            "unknown_provider: Unknown provider '{}'. Supported: browserbase, browserless, browser-use, kernel, agentcore, or a configured plugin with browser.provider",
            provider_name
        ));
    }

    let mut plugin_launch_options = serde_json::Map::new();
    plugin_launch_options.insert(
        "headed".to_string(),
        json!(settings.plugin_provider_headed()),
    );
    plugin_launch_options.insert(
        "engine".to_string(),
        json!(settings.engine().unwrap_or_else(|| "chrome".to_string())),
    );
    plugin_launch_options.insert("userAgent".to_string(), json!(settings.user_agent()));
    plugin_launch_options.insert("colorScheme".to_string(), json!(settings.color_scheme()));

    if let Some(Value::Object(command_options)) = launch_options {
        for (key, value) in command_options {
            plugin_launch_options.insert(key, value);
        }
    }

    let request = json!({
        "provider": provider_name,
        "session": env::var("AGENT_BROWSER_SESSION").unwrap_or_else(|_| "default".to_string()),
        "launchOptions": Value::Object(plugin_launch_options),
    });
    let browser =
        crate::plugins::connect_browser_provider_with_plugins(provider_name, plugins, request)
            .await?;
    let session = browser.cleanup.as_ref().map(|cleanup| ProviderSession {
        provider: format!("plugin:{}", provider_name),
        session_id: serde_json::to_string(cleanup).unwrap_or_else(|_| "{}".to_string()),
    });
    let headers: Option<Vec<(String, String)>> =
        browser.headers.map(|headers| headers.into_iter().collect());
    Ok(ProviderConnection {
        ws_url: browser.endpoint,
        session,
        direct_page: browser.direct_page,
        headers,
        capabilities: browser.capabilities,
        metadata: browser.metadata,
    })
}

async fn connect_browserbase(
    trust: &crate::tls::TrustOptions,
) -> Result<(String, Option<ProviderSession>), String> {
    let api_key = env::var("BROWSERBASE_API_KEY")
        .map_err(|_| "BROWSERBASE_API_KEY environment variable is not set")?;

    let client = provider_http_client(trust)?;
    let response = client
        .post("https://api.browserbase.com/v1/sessions")
        .header("content-type", "application/json")
        .header("x-bb-api-key", &api_key)
        .body("{}")
        .send()
        .await
        .map_err(|e| format!("Browserbase request failed: {}", e))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("Failed to read Browserbase response: {}", e))?;

    if !status.is_success() {
        return Err(format!(
            "Browserbase API error ({}): {}",
            status.as_u16(),
            body
        ));
    }

    let json: Value =
        serde_json::from_str(&body).map_err(|e| format!("Invalid Browserbase response: {}", e))?;

    let session_id = json
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let ws_url = json
        .get("connectUrl")
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| "Browserbase response missing connectUrl".to_string())?;

    Ok((
        ws_url,
        Some(ProviderSession {
            provider: "browserbase".to_string(),
            session_id,
        }),
    ))
}

async fn connect_browserless(
    trust: &crate::tls::TrustOptions,
) -> Result<(String, Option<ProviderSession>), String> {
    let api_key = env::var("BROWSERLESS_API_KEY")
        .map_err(|_| "BROWSERLESS_API_KEY environment variable is not set")?;

    let api_url = env::var("BROWSERLESS_API_URL")
        .unwrap_or_else(|_| "https://production-sfo.browserless.io".to_string());
    let browser_type =
        env::var("BROWSERLESS_BROWSER_TYPE").unwrap_or_else(|_| "chromium".to_string());

    let supported = ["chromium", "chrome"];
    if !supported.contains(&browser_type.as_str()) {
        return Err(format!(
            "BROWSERLESS_BROWSER_TYPE \"{}\" is not supported. Only {} are allowed.",
            browser_type,
            supported.join(", ")
        ));
    }

    let ttl: u64 = env::var("BROWSERLESS_TTL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300000);
    let stealth = env::var("BROWSERLESS_STEALTH")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(true);

    let url = format!("{}/session", api_url.trim_end_matches('/'));

    let client = provider_http_client(trust)?;
    let response = client
        .post(&url)
        .query(&[("token", &api_key)])
        .header("Content-Type", "application/json")
        .json(&json!({
            "ttl": ttl,
            "stealth": stealth,
            "browser": browser_type,
        }))
        .send()
        .await
        .map_err(|e| format!("Browserless request failed: {}", e))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("Failed to read Browserless response: {}", e))?;

    if !status.is_success() {
        return Err(format!(
            "Browserless API error ({}): {}",
            status.as_u16(),
            body
        ));
    }

    let json: Value =
        serde_json::from_str(&body).map_err(|e| format!("Invalid Browserless response: {}", e))?;

    let connect_url = json
        .get("connect")
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| "Browserless response missing 'connect' URL".to_string())?;

    let stop_url = json
        .get("stop")
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| "Browserless response missing 'stop' URL".to_string())?;

    Ok((
        connect_url,
        Some(ProviderSession {
            provider: "browserless".to_string(),
            // Store the stop URL as the session_id for cleanup
            session_id: stop_url,
        }),
    ))
}

async fn connect_browser_use(
    trust: &crate::tls::TrustOptions,
) -> Result<(String, Option<ProviderSession>), String> {
    connect_browser_use_at_with_tls(BROWSER_USE_API_BASE, BROWSER_USE_CREATE_DEADLINE, trust).await
}

fn client_without_redirects(
    provider: &str,
    trust: &crate::tls::TrustOptions,
) -> Result<reqwest::Client, String> {
    crate::tls::apply_to_reqwest(
        reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()),
        trust,
    )?
    .build()
    .map_err(|_| format!("{provider} HTTP client could not be initialized"))
}

async fn browser_use_response(request: reqwest::RequestBuilder) -> Result<Value, String> {
    fn safe_error(error: reqwest::Error) -> String {
        if error.is_timeout() {
            "request timed out"
        } else if error.is_decode() {
            "invalid response"
        } else {
            "request failed"
        }
        .to_string()
    }
    let response = request.send().await.map_err(safe_error)?;
    if !response.status().is_success() {
        return Err(format!("API error (status {})", response.status().as_u16()));
    }
    response.json().await.map_err(safe_error)
}

#[cfg(test)]
async fn connect_browser_use_at(
    base: &str,
    deadline: Duration,
) -> Result<(String, Option<ProviderSession>), String> {
    connect_browser_use_at_with_tls(base, deadline, &crate::tls::TrustOptions::default()).await
}

async fn connect_browser_use_at_with_tls(
    base: &str,
    deadline: Duration,
    trust: &crate::tls::TrustOptions,
) -> Result<(String, Option<ProviderSession>), String> {
    let key = env::var("BROWSER_USE_API_KEY")
        .map_err(|_| "BROWSER_USE_API_KEY environment variable is not set")?;
    let unknown = |error| {
        format!("Browser Use create {error}; the browser may still have been created; inspect Browser Use Cloud before retrying")
    };
    let response = browser_use_response(
        client_without_redirects("Browser Use", trust)?
            .post(format!("{base}/browsers"))
            .header("X-Browser-Use-API-Key", &key)
            .timeout(deadline)
            .json(&browser_use_create_body_from_lookup(|name| {
                env::var(name).ok()
            })),
    )
    .await
    .map_err(unknown)?;
    let id = response["id"]
        .as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .filter(|id| Some(*id) != uuid::Uuid::parse_str(&key).ok())
        .ok_or_else(|| unknown("response did not contain a valid browser id".to_string()))?;
    Ok((
        response["cdpUrl"].as_str().unwrap_or_default().to_string(),
        Some(ProviderSession {
            provider: "browser-use".to_string(),
            session_id: id.to_string(),
        }),
    ))
}

#[cfg(test)]
async fn stop_browser_use_session_at(
    base: &str,
    session_id: &str,
    deadline: Duration,
) -> Result<(), String> {
    stop_browser_use_session_at_with_tls(
        base,
        session_id,
        deadline,
        &crate::tls::TrustOptions::default(),
    )
    .await
}

async fn stop_browser_use_session_at_with_tls(
    base: &str,
    session_id: &str,
    deadline: Duration,
    trust: &crate::tls::TrustOptions,
) -> Result<(), String> {
    let id = uuid::Uuid::parse_str(session_id)
        .map_err(|_| "Browser Use session id is not a valid UUID")?;
    let key = env::var("BROWSER_USE_API_KEY").map_err(|_| {
        format!("BROWSER_USE_API_KEY is not set; Browser Use browser {id} was not stopped")
    })?;
    if uuid::Uuid::parse_str(&key).ok() == Some(id) {
        return Err("Browser Use session identity matches a credential".to_string());
    }
    let response = browser_use_response(
        client_without_redirects("Browser Use", trust)?
            .patch(format!("{base}/browsers/{id}"))
            .header("X-Browser-Use-API-Key", key)
            .timeout(deadline)
            .json(&json!({ "action": "stop" })),
    )
    .await
    .map_err(|error| format!("Browser Use stop {error} for browser {id}"))?;
    if response["id"]
        .as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        != Some(id)
        || response["status"] != "stopped"
    {
        return Err(format!(
            "Browser Use did not acknowledge browser {id} as stopped"
        ));
    }
    Ok(())
}

fn browser_use_create_body_from_lookup<F>(mut lookup: F) -> Value
where
    F: FnMut(&str) -> Option<String>,
{
    let mut body = serde_json::Map::new();

    if let Some(profile_id) = lookup("BROWSER_USE_PROFILE_ID").filter(|value| !value.is_empty()) {
        body.insert("profileId".to_string(), json!(profile_id));
    }

    if let Some(proxy_country) =
        lookup("BROWSER_USE_PROXY_COUNTRY").filter(|value| !value.is_empty())
    {
        let proxy_country = proxy_country.to_ascii_lowercase();
        body.insert(
            "proxyCountryCode".to_string(),
            if matches!(proxy_country.as_str(), "none" | "direct") {
                Value::Null
            } else {
                json!(proxy_country)
            },
        );
    }

    if let Some(recording) = lookup("BROWSER_USE_ENABLE_RECORDING") {
        body.insert(
            "enableRecording".to_string(),
            json!(!matches!(
                recording.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | ""
            )),
        );
    }

    Value::Object(body)
}

/// Kernel expects `profile` as an object (`{"name": ..., "save_changes": ...}`), not a string.
fn kernel_profile_from_env() -> Option<Value> {
    let name = env::var("KERNEL_PROFILE_NAME")
        .ok()
        .filter(|v| !v.is_empty())?;
    let save_changes = env::var("KERNEL_PROFILE_SAVE_CHANGES")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    Some(json!({ "name": name, "save_changes": save_changes }))
}

fn kernel_browser_name() -> Result<Option<String>, String> {
    let name = match env::var("KERNEL_BROWSER_NAME") {
        Ok(name) if !name.is_empty() => name,
        Ok(_) | Err(env::VarError::NotPresent) => return Ok(None),
        Err(_) => return Err("KERNEL_BROWSER_NAME must be ASCII".into()),
    };
    // The name must stay a single path segment after URL normalization.
    if name.len() > 255
        || matches!(name.as_str(), "." | "..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(
            "Invalid KERNEL_BROWSER_NAME. Use up to 255 ASCII letters, digits, dots, \
                    underscores, or hyphens. The names '.' and '..' are reserved."
                .into(),
        );
    }
    Ok(Some(name))
}

fn kernel_create_body(name: Option<&str>) -> Value {
    let headless = env::var("KERNEL_HEADLESS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(true);
    let stealth = env::var("KERNEL_STEALTH")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let timeout_seconds = env::var("KERNEL_TIMEOUT_SECONDS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(300);

    let mut body = json!({
        "headless": headless,
        "stealth": stealth,
        "timeout_seconds": timeout_seconds,
    });

    if let Some(profile) = kernel_profile_from_env() {
        body["profile"] = profile;
    }
    if let Some(name) = name {
        body["name"] = json!(name);
    }
    body
}

/// Named Kernel browsers survive idle shutdown and close so Kernel can put them in standby.
async fn connect_kernel(
    trust: &crate::tls::TrustOptions,
) -> Result<(String, Option<ProviderSession>), String> {
    let name = kernel_browser_name()?;
    let api_key = env::var("KERNEL_API_KEY").ok();
    let endpoint =
        env::var("KERNEL_ENDPOINT").unwrap_or_else(|_| "https://api.onkernel.com".to_string());
    let url = format!("{}/browsers", endpoint.trim_end_matches('/'));
    let client = if name.is_some() {
        // Only a 404 from the lookup itself permits creation. Never replay a POST.
        client_without_redirects("Kernel", trust)?
    } else {
        provider_http_client(trust)?
    };
    let send = async |mut request: reqwest::RequestBuilder| {
        if let Some(key) = &api_key {
            request = request.bearer_auth(key);
        }
        request
            .send()
            .await
            .map_err(|e| format!("Kernel request failed: {}", e.without_url()))
    };

    let existing = if let Some(name) = &name {
        let response = send(client.get(format!("{url}/{name}"))).await?;
        (response.status() != reqwest::StatusCode::NOT_FOUND).then_some(response)
    } else {
        None
    };
    let response = match existing {
        Some(response) => response,
        None => send(client.post(&url).json(&kernel_create_body(name.as_deref()))).await?,
    };

    let status = response.status();
    if name.is_some() && !status.is_success() {
        return Err(format!("Kernel API error ({status})"));
    }
    let resp_body = response
        .text()
        .await
        .map_err(|e| format!("Failed to read Kernel response: {}", e))?;

    if !status.is_success() {
        return Err(format!(
            "Kernel API error ({}): {}",
            status.as_u16(),
            resp_body
        ));
    }

    let json: Value =
        serde_json::from_str(&resp_body).map_err(|e| format!("Invalid Kernel response: {}", e))?;

    let ws_url = json
        .get("cdp_ws_url")
        .or_else(|| json.get("connectUrl"))
        .or_else(|| json.get("connect_url"))
        .or_else(|| json.get("cdpUrl"))
        .or_else(|| json.get("cdp_url"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            "Kernel response missing cdp_ws_url, connectUrl, connect_url, cdpUrl, or cdp_url"
                .to_string()
        })?;

    if let Some(name) = name {
        // Kernel also accepts a session ID here. Never attach to a different browser.
        if json["name"].as_str() != Some(&name) {
            return Err("Kernel returned a browser with a different name".to_string());
        }
        // A bare port would direct the CDP client to a local browser.
        let invalid = "Kernel returned an invalid CDP URL";
        if !ws_url.contains("://") {
            return Err(invalid.into());
        }
        let endpoint = super::connect::Endpoint::parse(ws_url, Vec::new(), trust.clone())
            .map_err(|_| invalid)?;
        return Ok((endpoint.url().to_string(), None));
    }

    let session_id = json
        .get("session_id")
        .or_else(|| json.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Ok((
        ws_url.to_string(),
        Some(ProviderSession {
            provider: "kernel".to_string(),
            session_id,
        }),
    ))
}

// ============================================================================
// AgentCore Provider (AWS Bedrock AgentCore Browser)
// ============================================================================

mod agentcore {
    use super::*;

    /// AgentCore-specific session info for Live View URL
    pub struct AgentCoreSessionInfo {
        pub session_id: String,
        pub browser_identifier: String,
        pub region: String,
        pub live_view_url: String,
    }

    thread_local! {
        static AGENTCORE_INFO: std::cell::RefCell<Option<AgentCoreSessionInfo>> = const { std::cell::RefCell::new(None) };
        static AGENTCORE_WS_HEADERS: std::cell::RefCell<Option<Vec<(String, String)>>> = const { std::cell::RefCell::new(None) };
    }

    pub fn set_agentcore_info(info: AgentCoreSessionInfo) {
        AGENTCORE_INFO.with(|cell| *cell.borrow_mut() = Some(info));
    }

    pub fn get_agentcore_info() -> Option<AgentCoreSessionInfo> {
        AGENTCORE_INFO.with(|cell| {
            cell.borrow().as_ref().map(|i| AgentCoreSessionInfo {
                session_id: i.session_id.clone(),
                browser_identifier: i.browser_identifier.clone(),
                region: i.region.clone(),
                live_view_url: i.live_view_url.clone(),
            })
        })
    }

    pub fn set_agentcore_ws_headers(headers: Vec<(String, String)>) {
        AGENTCORE_WS_HEADERS.with(|cell| *cell.borrow_mut() = Some(headers));
    }

    pub fn take_agentcore_ws_headers() -> Option<Vec<(String, String)>> {
        AGENTCORE_WS_HEADERS.with(|cell| cell.borrow_mut().take())
    }

    pub async fn connect(
        trust: &crate::tls::TrustOptions,
    ) -> Result<(String, Option<ProviderSession>), String> {
        let region = env::var("AGENTCORE_REGION")
            .or_else(|_| env::var("AWS_REGION"))
            .or_else(|_| env::var("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|_| "us-east-1".to_string());
        let browser_id =
            env::var("AGENTCORE_BROWSER_ID").unwrap_or_else(|_| "aws.browser.v1".to_string());
        let timeout_secs: u64 = env::var("AGENTCORE_SESSION_TIMEOUT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3600);

        let host = format!("bedrock-agentcore.{}.amazonaws.com", region);
        let path = format!(
            "/browsers/{}/sessions/start",
            urlencoding::encode(&browser_id)
        );
        let url = format!("https://{}{}", host, path);

        // Generate a unique session name
        let session_name = format!("agent-browser-{}", &uuid::Uuid::new_v4().to_string()[..8]);

        let mut body_json = json!({
            "name": session_name,
            "sessionTimeoutSeconds": timeout_secs
        });
        if let Ok(profile_id) = env::var("AGENTCORE_PROFILE_ID") {
            if !profile_id.is_empty() {
                body_json.as_object_mut().unwrap().insert(
                    "profileConfiguration".to_string(),
                    json!({ "profileIdentifier": profile_id }),
                );
            }
        }
        let body = serde_json::to_string(&body_json)
            .map_err(|e| format!("Failed to serialize request body: {}", e))?;

        let signed_headers = sign_request("PUT", &url, &region, Some(&body)).await?;

        let client = super::provider_http_client(trust)?;
        let mut req = client.put(&url).body(body.clone());
        for (key, value) in &signed_headers {
            req = req.header(key.as_str(), value.as_str());
        }

        let response = req
            .send()
            .await
            .map_err(|e| format!("AgentCore request failed: {}", e))?;

        let status = response.status();
        let resp_body = response
            .text()
            .await
            .map_err(|e| format!("Failed to read AgentCore response: {}", e))?;

        if !status.is_success() {
            return Err(format!(
                "AgentCore API error ({}): {}",
                status.as_u16(),
                resp_body
            ));
        }

        let json: Value = serde_json::from_str(&resp_body)
            .map_err(|e| format!("Invalid AgentCore response: {}", e))?;

        let session_id = json
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "AgentCore response missing sessionId".to_string())?
            .to_string();

        let browser_identifier = json
            .get("browserIdentifier")
            .and_then(|v| v.as_str())
            .unwrap_or(&browser_id)
            .to_string();

        let live_view_url = format!(
            "https://{}.console.aws.amazon.com/bedrock-agentcore/browser/{}/session/{}#",
            region, browser_identifier, session_id
        );

        set_agentcore_info(AgentCoreSessionInfo {
            session_id: session_id.clone(),
            browser_identifier: browser_identifier.clone(),
            region: region.clone(),
            live_view_url: live_view_url.clone(),
        });

        eprintln!("Session: {}", session_id);
        eprintln!("Live View: {}", live_view_url);

        let ws_path = format!(
            "/browser-streams/{}/sessions/{}/automation",
            browser_identifier, session_id
        );
        let ws_url = format!("wss://{}{}", host, ws_path);

        let ws_headers = sign_request(
            "GET",
            &format!("https://{}{}", host, ws_path),
            &region,
            None,
        )
        .await?;
        set_agentcore_ws_headers(ws_headers);

        Ok((
            ws_url,
            Some(ProviderSession {
                provider: "agentcore".to_string(),
                session_id,
            }),
        ))
    }

    /// Get AWS credentials from environment variables or AWS CLI
    fn get_aws_credentials() -> Result<(String, String, Option<String>), String> {
        // First try environment variables
        if let (Ok(access_key), Ok(secret_key)) = (
            env::var("AWS_ACCESS_KEY_ID"),
            env::var("AWS_SECRET_ACCESS_KEY"),
        ) {
            return Ok((access_key, secret_key, env::var("AWS_SESSION_TOKEN").ok()));
        }

        // Fall back to AWS CLI
        let mut cmd = std::process::Command::new("aws");
        cmd.args(["configure", "export-credentials", "--format", "env"]);

        // Honor AWS_PROFILE
        if let Ok(profile) = env::var("AWS_PROFILE") {
            cmd.args(["--profile", &profile]);
        }

        let output = cmd.output()
            .map_err(|e| format!("Failed to run aws CLI: {}. Install AWS CLI or set AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "AWS CLI failed: {}. Run 'aws sso login' or set credentials",
                stderr.trim()
            ));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut access_key = None;
        let mut secret_key = None;
        let mut session_token = None;

        for line in stdout.lines() {
            if let Some(val) = line.strip_prefix("export AWS_ACCESS_KEY_ID=") {
                access_key = Some(val.to_string());
            } else if let Some(val) = line.strip_prefix("export AWS_SECRET_ACCESS_KEY=") {
                secret_key = Some(val.to_string());
            } else if let Some(val) = line.strip_prefix("export AWS_SESSION_TOKEN=") {
                session_token = Some(val.to_string());
            }
        }

        match (access_key, secret_key) {
            (Some(ak), Some(sk)) => Ok((ak, sk, session_token)),
            _ => Err("Failed to parse credentials from AWS CLI output".to_string()),
        }
    }

    async fn sign_request(
        method: &str,
        url: &str,
        region: &str,
        body: Option<&str>,
    ) -> Result<Vec<(String, String)>, String> {
        use hmac::{Hmac, Mac};
        use sha2::{Digest, Sha256};

        // Get credentials from environment or AWS CLI
        let (access_key, secret_key, session_token) = get_aws_credentials()?;

        let parsed_url = url::Url::parse(url).map_err(|e| format!("Invalid URL: {}", e))?;
        let host = parsed_url.host_str().unwrap_or("");

        // Get current time
        let now = chrono::Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();

        // Create canonical request
        let payload_hash = if let Some(b) = body {
            let mut hasher = Sha256::new();
            hasher.update(b.as_bytes());
            hex::encode(hasher.finalize())
        } else {
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string()
            // empty string hash
        };

        let canonical_uri = parsed_url.path();
        let canonical_querystring = parsed_url.query().unwrap_or("");

        let mut signed_headers = "content-type;host;x-amz-date".to_string();
        let mut canonical_headers = format!(
            "content-type:application/json\nhost:{}\nx-amz-date:{}\n",
            host, amz_date
        );

        if let Some(ref token) = session_token {
            signed_headers = "content-type;host;x-amz-date;x-amz-security-token".to_string();
            canonical_headers = format!(
                "content-type:application/json\nhost:{}\nx-amz-date:{}\nx-amz-security-token:{}\n",
                host, amz_date, token
            );
        }

        let canonical_request = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            method,
            canonical_uri,
            canonical_querystring,
            canonical_headers,
            signed_headers,
            payload_hash
        );

        // Create string to sign
        let algorithm = "AWS4-HMAC-SHA256";
        let credential_scope = format!("{}/{}/bedrock-agentcore/aws4_request", date_stamp, region);

        let mut hasher = Sha256::new();
        hasher.update(canonical_request.as_bytes());
        let canonical_request_hash = hex::encode(hasher.finalize());

        let string_to_sign = format!(
            "{}\n{}\n{}\n{}",
            algorithm, amz_date, credential_scope, canonical_request_hash
        );

        // Calculate signature
        type HmacSha256 = Hmac<Sha256>;

        let k_date = HmacSha256::new_from_slice(format!("AWS4{}", secret_key).as_bytes())
            .unwrap()
            .chain_update(date_stamp.as_bytes())
            .finalize()
            .into_bytes();

        let k_region = HmacSha256::new_from_slice(&k_date)
            .unwrap()
            .chain_update(region.as_bytes())
            .finalize()
            .into_bytes();

        let k_service = HmacSha256::new_from_slice(&k_region)
            .unwrap()
            .chain_update(b"bedrock-agentcore")
            .finalize()
            .into_bytes();

        let k_signing = HmacSha256::new_from_slice(&k_service)
            .unwrap()
            .chain_update(b"aws4_request")
            .finalize()
            .into_bytes();

        let signature = hex::encode(
            HmacSha256::new_from_slice(&k_signing)
                .unwrap()
                .chain_update(string_to_sign.as_bytes())
                .finalize()
                .into_bytes(),
        );

        // Build authorization header
        let authorization = format!(
            "{} Credential={}/{}, SignedHeaders={}, Signature={}",
            algorithm, access_key, credential_scope, signed_headers, signature
        );

        let mut headers = vec![
            ("host".to_string(), host.to_string()),
            ("content-type".to_string(), "application/json".to_string()),
            ("x-amz-date".to_string(), amz_date),
            ("authorization".to_string(), authorization),
        ];

        if let Some(token) = session_token {
            headers.push(("x-amz-security-token".to_string(), token));
        }

        Ok(headers)
    }

    pub async fn close_session(
        session_id: &str,
        trust: &crate::tls::TrustOptions,
    ) -> Result<(), String> {
        let info = get_agentcore_info();
        let (region, browser_id) = match &info {
            Some(i) => (i.region.clone(), i.browser_identifier.clone()),
            None => {
                let region = env::var("AGENTCORE_REGION")
                    .or_else(|_| env::var("AWS_REGION"))
                    .or_else(|_| env::var("AWS_DEFAULT_REGION"))
                    .unwrap_or_else(|_| "us-east-1".to_string());
                let browser_id = env::var("AGENTCORE_BROWSER_ID")
                    .unwrap_or_else(|_| "aws.browser.v1".to_string());
                (region, browser_id)
            }
        };

        let host = format!("bedrock-agentcore.{}.amazonaws.com", region);
        let path = format!(
            "/browsers/{}/sessions/stop",
            urlencoding::encode(&browser_id)
        );
        let url = format!("https://{}{}", host, path);

        let body = serde_json::to_string(&json!({ "sessionId": session_id }))
            .map_err(|e| format!("Failed to serialize close request: {}", e))?;

        let signed_headers = sign_request("PUT", &url, &region, Some(&body)).await?;

        let client = super::provider_http_client(trust)?;
        let mut req = client.put(&url).body(body);
        for (key, value) in &signed_headers {
            req = req.header(key.as_str(), value.as_str());
        }

        let _ = req.send().await;
        Ok(())
    }
}

pub use agentcore::{get_agentcore_info, take_agentcore_ws_headers};

async fn connect_agentcore(
    trust: &crate::tls::TrustOptions,
) -> Result<(String, Option<ProviderSession>), String> {
    agentcore::connect(trust).await
}

async fn close_agentcore_session(
    session_id: &str,
    trust: &crate::tls::TrustOptions,
) -> Result<(), String> {
    agentcore::close_session(session_id, trust).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::test_wire::{spawn_scripted_http, HttpReply};
    use crate::test_utils::EnvGuard;
    use std::io::{Read, Write};

    const TEST_BROWSER_ID: &str = "0e6ae5d0-93cf-4b9c-8c62-2c9c07b6c0f7";

    fn browser_use_env() -> EnvGuard<'static> {
        let vars = [
            "BROWSER_USE_API_KEY",
            "BROWSER_USE_PROFILE_ID",
            "BROWSER_USE_PROXY_COUNTRY",
            "BROWSER_USE_ENABLE_RECORDING",
        ];
        let guard = EnvGuard::new(&vars);
        for name in vars {
            guard.remove(name);
        }
        guard.set("BROWSER_USE_API_KEY", "test-key-do-not-echo");
        guard
    }

    fn browser_use_server(
        status: u16,
        body: &str,
        stall: bool,
    ) -> (String, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let body = body.to_string();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = String::new();
            let mut reader = std::io::BufReader::new(&stream);
            loop {
                let mut line = String::new();
                if std::io::BufRead::read_line(&mut reader, &mut line).is_err() {
                    return request;
                }
                request.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let length = request
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            let mut bytes = vec![0; length];
            if reader.read_exact(&mut bytes).is_err() {
                return request;
            }
            request.push_str(std::str::from_utf8(&bytes).unwrap());
            let response = format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", if stall { body.len() + 10 } else { body.len() });
            let _ = stream.write_all(response.as_bytes());
            if stall {
                std::thread::sleep(Duration::from_millis(500));
            }
            request
        });
        (base, server)
    }

    #[tokio::test]
    async fn test_browser_use_v4_protocol() {
        let guard = browser_use_env();
        guard.set("BROWSER_USE_PROFILE_ID", "profile-123");
        guard.set("BROWSER_USE_PROXY_COUNTRY", "DE");
        guard.set("BROWSER_USE_ENABLE_RECORDING", "true");
        for endpoint in [
            "wss://example.com/cdp",
            "https://example.com",
            "ws://127.0.0.1:1",
            "http://127.0.0.1:1",
            "",
        ] {
            let body = json!({"id":TEST_BROWSER_ID,"cdpUrl":endpoint});
            let (base, server) = browser_use_server(201, &body.to_string(), false);
            let (url, session) = connect_browser_use_at(&base, Duration::from_secs(2))
                .await
                .unwrap();
            assert_eq!(url, endpoint);
            assert_eq!(session.unwrap().session_id, TEST_BROWSER_ID);
            let request = server.join().unwrap();
            assert!(request.starts_with("POST /browsers HTTP/1.1"));
            assert!(request
                .to_lowercase()
                .contains("x-browser-use-api-key: test-key-do-not-echo"));
            let body: Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(
                body,
                json!({"profileId":"profile-123","proxyCountryCode":"de","enableRecording":true})
            );
        }
        for (input, expected) in [
            (None, json!({})),
            (Some("direct"), json!({"proxyCountryCode":null})),
            (Some("none"), json!({"proxyCountryCode":null})),
        ] {
            assert_eq!(
                browser_use_create_body_from_lookup(|name| (name == "BROWSER_USE_PROXY_COUNTRY")
                    .then(|| input.map(str::to_string))
                    .flatten()),
                expected
            );
        }
        for (status, body, success) in [
            (
                200,
                json!({"id":TEST_BROWSER_ID,"status":"stopped"}).to_string(),
                true,
            ),
            (
                200,
                json!({"id":TEST_BROWSER_ID,"status":"active"}).to_string(),
                false,
            ),
            (
                200,
                json!({"id":uuid::Uuid::nil().to_string(),"status":"stopped"}).to_string(),
                false,
            ),
            (200, "not json".to_string(), false),
            (404, "hostile-secret-body".to_string(), false),
            (500, "hostile-secret-body".to_string(), false),
        ] {
            let (base, server) = browser_use_server(status, &body, false);
            let result =
                stop_browser_use_session_at(&base, TEST_BROWSER_ID, Duration::from_secs(2)).await;
            assert_eq!(result.is_ok(), success, "{result:?}");
            if let Err(error) = result {
                assert!(error.contains(TEST_BROWSER_ID));
                assert!(
                    !error.contains("hostile-secret-body")
                        && !error.contains("test-key-do-not-echo")
                );
            }
            let request = server.join().unwrap();
            assert!(request.starts_with(&format!("PATCH /browsers/{TEST_BROWSER_ID} HTTP/1.1")));
            assert!(request.ends_with(r#"{"action":"stop"}"#));
        }
    }

    #[tokio::test]
    async fn test_browser_use_rejects_invalid_identity_without_exposing_secrets() {
        let guard = browser_use_env();
        for (status, body) in [
            (500, "secret-response"),
            (200, "not-json"),
            (200, r#"{"cdpUrl":"ws://secret"}"#),
            (200, r#"{"id":"../secret"}"#),
        ] {
            let (base, server) = browser_use_server(status, body, false);
            let error = connect_browser_use_at(&base, Duration::from_secs(2))
                .await
                .unwrap_err();
            assert!(error.contains("inspect Browser Use Cloud"));
            assert!(!error.contains("secret") && !error.contains("test-key-do-not-echo"));
            server.join().unwrap();
        }
        guard.set("BROWSER_USE_API_KEY", TEST_BROWSER_ID);
        let (base, server) = browser_use_server(
            201,
            &json!({"id":TEST_BROWSER_ID.to_uppercase()}).to_string(),
            false,
        );
        let error = connect_browser_use_at(&base, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(!error.to_lowercase().contains(TEST_BROWSER_ID));
        server.join().unwrap();
        guard.remove("BROWSER_USE_API_KEY");
        for id in ["../secret", TEST_BROWSER_ID] {
            let error =
                stop_browser_use_session_at("http://127.0.0.1:1", id, Duration::from_secs(1))
                    .await
                    .unwrap_err();
            assert!(!error.contains("secret"));
        }
    }

    #[tokio::test]
    async fn test_browser_use_create_and_stop_body_deadlines() {
        let _guard = browser_use_env();
        for create in [true, false] {
            let (base, server) = browser_use_server(200, "{", true);
            let deadline = Duration::from_millis(50);
            let started = std::time::Instant::now();
            let result = if create {
                connect_browser_use_at(&base, deadline).await.map(|_| ())
            } else {
                stop_browser_use_session_at(&base, TEST_BROWSER_ID, deadline).await
            };
            assert!(result.unwrap_err().contains("timed out"));
            assert!(started.elapsed() < Duration::from_millis(400));
            server.join().unwrap();
        }
    }

    #[test]
    fn test_connect_provider_unknown() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_PLUGINS"]);
        guard.remove("AGENT_BROWSER_PLUGINS");

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(connect_provider("unknown-provider"));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Unknown provider"));
    }

    fn kernel_env() -> EnvGuard<'static> {
        let vars = [
            "KERNEL_API_KEY",
            "KERNEL_ENDPOINT",
            "KERNEL_BROWSER_NAME",
            "KERNEL_PROFILE_NAME",
            "KERNEL_PROFILE_SAVE_CHANGES",
        ];
        let guard = EnvGuard::new(&vars);
        for name in vars {
            guard.remove(name);
        }
        guard
    }

    #[test]
    fn test_kernel_profile_from_env() {
        let guard = kernel_env();
        assert_eq!(kernel_profile_from_env(), None);

        guard.set("KERNEL_PROFILE_NAME", "");
        assert_eq!(kernel_profile_from_env(), None);

        guard.set("KERNEL_PROFILE_NAME", "my-profile");
        assert_eq!(
            kernel_profile_from_env(),
            Some(json!({ "name": "my-profile", "save_changes": false }))
        );

        guard.set("KERNEL_PROFILE_SAVE_CHANGES", "true");
        assert_eq!(
            kernel_profile_from_env(),
            Some(json!({ "name": "my-profile", "save_changes": true }))
        );
    }

    #[tokio::test]
    async fn test_kernel_name_rejects_invalid_segments() {
        let guard = kernel_env();
        let server = spawn_scripted_http([]).await;
        guard.set(
            "KERNEL_ENDPOINT",
            &format!("http://127.0.0.1:{}", server.port),
        );
        for name in [".", "..", "a/b", " ", "a?b", &"a".repeat(256)] {
            guard.set("KERNEL_BROWSER_NAME", name);
            let error = connect_kernel(&crate::tls::TrustOptions::default())
                .await
                .unwrap_err();
            assert!(error.contains("KERNEL_BROWSER_NAME"), "{error}");
        }
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn test_kernel_lookup_errors_do_not_create() {
        let guard = kernel_env();
        guard.set("KERNEL_BROWSER_NAME", "review");
        for replies in [
            vec![HttpReply::status("401 Unauthorized", "secret")],
            vec![HttpReply::status("500 Internal Server Error", "secret")],
            vec![HttpReply::json(
                r#"{"name":"other","cdp_ws_url":"wss://example.com/secret"}"#,
            )],
            vec![HttpReply::json(r#"{"name":"review"}"#)],
            vec![HttpReply::json(r#"{"name":"review","cdp_ws_url":"9222"}"#)],
            vec![HttpReply::json(
                r#"{"name":"review","cdp_ws_url":"invalid://example.com/?token=secret"}"#,
            )],
            vec![
                HttpReply::status("404 Not Found", r#"{"code":"not_found"}"#),
                HttpReply::status("409 Conflict", "secret"),
            ],
        ] {
            let expected = replies.len();
            let server = spawn_scripted_http(replies).await;
            guard.set(
                "KERNEL_ENDPOINT",
                &format!("http://127.0.0.1:{}", server.port),
            );
            let error = connect_kernel(&crate::tls::TrustOptions::default())
                .await
                .unwrap_err();
            assert!(!error.contains("secret"));
            let requests = server.requests();
            assert_eq!(requests[0].method, "GET");
            assert_eq!(requests.len(), expected);
            if expected == 2 {
                assert_eq!(requests[1].method, "POST");
                assert!(error.contains("409"), "{error}");
            }
        }
    }

    #[tokio::test]
    async fn test_named_kernel_does_not_follow_redirects() {
        let guard = kernel_env();
        let server = spawn_scripted_http([
            HttpReply::redirect("/login"),
            HttpReply::status("404 Not Found", r#"{"code":"not_found"}"#),
            HttpReply::Response(
                "307 Temporary Redirect",
                String::new(),
                Some("/retry".into()),
            ),
        ])
        .await;
        guard.set(
            "KERNEL_ENDPOINT",
            &format!("http://127.0.0.1:{}", server.port),
        );
        guard.set("KERNEL_BROWSER_NAME", "review");
        for status in ["302", "307"] {
            let error = connect_kernel(&crate::tls::TrustOptions::default())
                .await
                .unwrap_err();
            assert!(error.contains(status), "{error}");
        }
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn test_kernel_named_lookup_supports_injected_auth() {
        let guard = kernel_env();
        let server = spawn_scripted_http([HttpReply::json(
            r#"{"name":"ab.test-1_2","session_id":"s1","cdp_ws_url":"WSS://example.com/cdp"}"#,
        )])
        .await;
        guard.set(
            "KERNEL_ENDPOINT",
            &format!("http://127.0.0.1:{}/v1/", server.port),
        );
        guard.set("KERNEL_BROWSER_NAME", "ab.test-1_2");
        let (url, session) = connect_kernel(&crate::tls::TrustOptions::default())
            .await
            .unwrap();
        assert_eq!(url, "wss://example.com/cdp");
        assert!(session.is_none());
        let requests = server.requests();
        assert_eq!(requests[0].path, "/v1/browsers/ab.test-1_2");
        assert!(requests[0].header("authorization").is_none());
    }

    #[tokio::test]
    async fn test_kernel_sends_profile_as_object() {
        let guard = kernel_env();
        guard.set("KERNEL_BROWSER_NAME", "");
        guard.set("KERNEL_PROFILE_NAME", "my-profile");
        let (base, server) = browser_use_server(
            200,
            r#"{"session_id":"s1","cdp_ws_url":"wss://example.com/cdp"}"#,
            false,
        );
        guard.set("KERNEL_ENDPOINT", &base);

        let (ws_url, session) = connect_kernel(&crate::tls::TrustOptions::default())
            .await
            .unwrap();
        assert_eq!(ws_url, "wss://example.com/cdp");
        assert_eq!(session.unwrap().session_id, "s1");

        let request = server.join().unwrap();
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        let body: Value = serde_json::from_str(body).unwrap();
        assert!(body.get("name").is_none());
        assert_eq!(
            body["profile"],
            json!({ "name": "my-profile", "save_changes": false })
        );
    }

    #[test]
    fn test_connect_provider_with_supplied_registry_does_not_fallback_to_env_plugins() {
        let guard = EnvGuard::new(&["AGENT_BROWSER_PLUGINS"]);
        guard.set(
            "AGENT_BROWSER_PLUGINS",
            r#"[{"name":"env-cloud","command":"should-not-run","capabilities":["browser.provider"]}]"#,
        );

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(connect_provider_with_plugins(
            "env-cloud",
            &[],
            &Running::from_env(),
        ));

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Unknown provider"));
    }

    #[test]
    fn test_agentcore_env_defaults() {
        // Test that default values are used when env vars not set
        std::env::remove_var("AGENTCORE_REGION");
        std::env::remove_var("AGENTCORE_BROWSER_ID");
        std::env::remove_var("AGENTCORE_SESSION_TIMEOUT");

        // These would be used in connect() - just verify they don't panic
        let region = std::env::var("AGENTCORE_REGION")
            .or_else(|_| std::env::var("AWS_REGION"))
            .unwrap_or_else(|_| "us-east-1".to_string());
        assert_eq!(region, "us-east-1");

        let browser_id =
            std::env::var("AGENTCORE_BROWSER_ID").unwrap_or_else(|_| "aws.browser.v1".to_string());
        assert_eq!(browser_id, "aws.browser.v1");
    }

    #[test]
    fn test_agentcore_session_info_storage() {
        let info = agentcore::AgentCoreSessionInfo {
            session_id: "test-session".to_string(),
            browser_identifier: "aws.browser.v1".to_string(),
            region: "us-east-1".to_string(),
            live_view_url: "https://example.com".to_string(),
        };

        agentcore::set_agentcore_info(info);
        let retrieved = get_agentcore_info();
        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.session_id, "test-session");
        assert_eq!(retrieved.region, "us-east-1");
    }

    #[test]
    fn test_agentcore_ws_headers_storage() {
        let headers = vec![
            (
                "Authorization".to_string(),
                "AWS4-HMAC-SHA256...".to_string(),
            ),
            ("X-Amz-Date".to_string(), "20260304T180000Z".to_string()),
        ];

        agentcore::set_agentcore_ws_headers(headers);
        let taken = take_agentcore_ws_headers();
        assert!(taken.is_some());
        assert_eq!(taken.unwrap().len(), 2);

        // Should be None after take
        let taken_again = take_agentcore_ws_headers();
        assert!(taken_again.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn test_plugin_provider_cleanup_uses_supplied_registry() {
        use std::os::unix::fs::PermissionsExt;

        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let marker_path = dir.path().join("cleanup-request.json");
        let plugin_path = dir.path().join("mock-cleanup-plugin");
        std::fs::write(
            &plugin_path,
            r#"#!/bin/sh
cat > "$1"
printf '%s' '{"protocol":"agent-browser.plugin.v1","success":true,"data":{}}'
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&plugin_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&plugin_path, perms).unwrap();

        let session = ProviderSession {
            provider: "plugin:cloud-browser".to_string(),
            session_id: r#"{"sessionId":"s1"}"#.to_string(),
        };
        let plugins = vec![crate::plugins::PluginConfig {
            name: "cloud-browser".to_string(),
            command: plugin_path.to_string_lossy().to_string(),
            args: vec![marker_path.to_string_lossy().to_string()],
            capabilities: vec![crate::plugins::CAPABILITY_BROWSER_PROVIDER.to_string()],
            ..crate::plugins::PluginConfig::default()
        }];

        rt.block_on(close_provider_session_with_plugins(&session, &plugins))
            .unwrap();

        let request = std::fs::read_to_string(marker_path).unwrap();
        assert!(request.contains(r#""type":"browser.close""#));
        assert!(request.contains(r#""sessionId":"s1""#));
    }

    #[cfg(unix)]
    #[test]
    fn test_plugin_provider_falsey_headed_env_is_false() {
        use std::os::unix::fs::PermissionsExt;

        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_HEADED",
            "AGENT_BROWSER_ENGINE",
            "AGENT_BROWSER_SESSION",
        ]);
        guard.set("AGENT_BROWSER_HEADED", "false");
        guard.set("AGENT_BROWSER_ENGINE", "chrome");
        guard.set("AGENT_BROWSER_SESSION", "provider-test");

        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let request_path = dir.path().join("browser-launch-request.json");
        let plugin_path = dir.path().join("mock-provider-plugin");
        std::fs::write(
            &plugin_path,
            r#"#!/bin/sh
cat > "$1"
printf '%s' '{"protocol":"agent-browser.plugin.v1","success":true,"browser":{"cdpUrl":"ws://127.0.0.1:9222/devtools/browser/test"}}'
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&plugin_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&plugin_path, perms).unwrap();

        let plugins = vec![crate::plugins::PluginConfig {
            name: "cloud-browser".to_string(),
            command: plugin_path.to_string_lossy().to_string(),
            args: vec![request_path.to_string_lossy().to_string()],
            capabilities: vec![crate::plugins::CAPABILITY_BROWSER_PROVIDER.to_string()],
            ..crate::plugins::PluginConfig::default()
        }];

        rt.block_on(connect_provider_with_plugins(
            "cloud-browser",
            &plugins,
            &Running::from_env(),
        ))
        .unwrap();

        let request: Value =
            serde_json::from_str(&std::fs::read_to_string(request_path).unwrap()).unwrap();
        assert_eq!(request["request"]["launchOptions"]["headed"], false);
    }

    #[cfg(unix)]
    #[test]
    fn test_plugin_provider_loose_truthy_headed_env_is_true() {
        use std::os::unix::fs::PermissionsExt;

        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_HEADED",
            "AGENT_BROWSER_ENGINE",
            "AGENT_BROWSER_SESSION",
        ]);
        guard.set("AGENT_BROWSER_HEADED", "yes");
        guard.set("AGENT_BROWSER_ENGINE", "chrome");
        guard.set("AGENT_BROWSER_SESSION", "provider-test");

        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let request_path = dir.path().join("browser-launch-request.json");
        let plugin_path = dir.path().join("mock-provider-plugin");
        std::fs::write(
            &plugin_path,
            r#"#!/bin/sh
cat > "$1"
printf '%s' '{"protocol":"agent-browser.plugin.v1","success":true,"browser":{"cdpUrl":"ws://127.0.0.1:9222/devtools/browser/test"}}'
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&plugin_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&plugin_path, perms).unwrap();

        let plugins = vec![crate::plugins::PluginConfig {
            name: "cloud-browser".to_string(),
            command: plugin_path.to_string_lossy().to_string(),
            args: vec![request_path.to_string_lossy().to_string()],
            capabilities: vec![crate::plugins::CAPABILITY_BROWSER_PROVIDER.to_string()],
            ..crate::plugins::PluginConfig::default()
        }];

        rt.block_on(connect_provider_with_plugins(
            "cloud-browser",
            &plugins,
            &Running::from_env(),
        ))
        .unwrap();

        let request: Value =
            serde_json::from_str(&std::fs::read_to_string(request_path).unwrap()).unwrap();
        assert_eq!(request["request"]["launchOptions"]["headed"], true);
    }

    #[cfg(unix)]
    #[test]
    fn test_plugin_provider_receives_command_launch_options() {
        use std::os::unix::fs::PermissionsExt;

        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_COLOR_SCHEME",
            "AGENT_BROWSER_ENGINE",
            "AGENT_BROWSER_HEADED",
            "AGENT_BROWSER_SESSION",
            "AGENT_BROWSER_USER_AGENT",
        ]);
        guard.set("AGENT_BROWSER_COLOR_SCHEME", "light");
        guard.set("AGENT_BROWSER_ENGINE", "chrome");
        guard.set("AGENT_BROWSER_HEADED", "false");
        guard.set("AGENT_BROWSER_SESSION", "provider-test");
        guard.set("AGENT_BROWSER_USER_AGENT", "env-agent");

        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let request_path = dir.path().join("browser-launch-request.json");
        let plugin_path = dir.path().join("mock-provider-plugin");
        std::fs::write(
            &plugin_path,
            r#"#!/bin/sh
cat > "$1"
printf '%s' '{"protocol":"agent-browser.plugin.v1","success":true,"browser":{"cdpUrl":"ws://127.0.0.1:9222/devtools/browser/test"}}'
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&plugin_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&plugin_path, perms).unwrap();

        let plugins = vec![crate::plugins::PluginConfig {
            name: "cloud-browser".to_string(),
            command: plugin_path.to_string_lossy().to_string(),
            args: vec![request_path.to_string_lossy().to_string()],
            capabilities: vec![crate::plugins::CAPABILITY_BROWSER_PROVIDER.to_string()],
            ..crate::plugins::PluginConfig::default()
        }];

        rt.block_on(connect_provider_with_plugins_and_options(
            "cloud-browser",
            &plugins,
            &Running::from_env(),
            Some(json!({
                "colorScheme": "dark",
                "engine": "lightpanda",
                "headed": true,
                "userAgent": "cli-agent"
            })),
        ))
        .unwrap();

        let request: Value =
            serde_json::from_str(&std::fs::read_to_string(request_path).unwrap()).unwrap();
        assert_eq!(request["request"]["launchOptions"]["colorScheme"], "dark");
        assert_eq!(request["request"]["launchOptions"]["engine"], "lightpanda");
        assert_eq!(request["request"]["launchOptions"]["headed"], true);
        assert_eq!(
            request["request"]["launchOptions"]["userAgent"],
            "cli-agent"
        );
    }

    fn spawn_https_kernel_server(
        cert_b64: &str,
        key_b64: &str,
        connections: usize,
    ) -> (
        u16,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let config = crate::tls::test_support::server_config(cert_b64, key_b64);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let delete_count = Arc::new(AtomicUsize::new(0));
        let delete_count_server = delete_count.clone();

        let handle = std::thread::spawn(move || {
            for _ in 0..connections {
                let Ok((stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let conn = rustls::ServerConnection::new(config.clone()).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, stream);
                let mut buf = [0u8; 4096];
                let Ok(n) = tls.read(&mut buf) else {
                    continue;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("POST /browsers ") {
                    let body = json!({
                        "session_id": "k-123",
                        "cdp_ws_url": "wss://127.0.0.1:9999/devtools/browser/k-123"
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = tls.write_all(resp.as_bytes());
                } else if req.starts_with("DELETE /browsers/k-123 ") {
                    delete_count_server.fetch_add(1, Ordering::SeqCst);
                    let resp =
                        "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = tls.write_all(resp.as_bytes());
                }
                let _ = tls.flush();
            }
        });

        (port, delete_count, handle)
    }

    #[tokio::test]
    async fn test_kernel_connect_and_cleanup_honor_custom_ca_and_reject_untrusted() {
        use std::sync::atomic::Ordering;

        let dir = tempfile::tempdir().unwrap();
        let ca_path = crate::tls::test_support::write_pem(
            dir.path(),
            "ca.pem",
            crate::tls::test_support::LOCALHOST_CERT_DER,
        );
        let (port, delete_count, server) = spawn_https_kernel_server(
            crate::tls::test_support::LOCALHOST_CERT_DER,
            crate::tls::test_support::LOCALHOST_KEY_DER,
            4,
        );

        let guard = kernel_env();
        guard.set("KERNEL_ENDPOINT", &format!("https://127.0.0.1:{port}"));
        guard.set("KERNEL_API_KEY", "test-key");

        let untrusted = crate::tls::TrustOptions::default();
        let trusted = crate::tls::TrustOptions {
            ca_cert: Some(ca_path.to_string_lossy().into_owned()),
            ..crate::tls::TrustOptions::default()
        };

        let untrusted_err = connect_provider_with_plugins_and_trust(
            "kernel",
            &[],
            &Running::defaults(),
            &untrusted,
        )
        .await
        .unwrap_err();
        assert!(
            untrusted_err.contains("Kernel request failed"),
            "unexpected error: {untrusted_err}"
        );

        let conn =
            connect_provider_with_plugins_and_trust("kernel", &[], &Running::defaults(), &trusted)
                .await
                .expect("connect_kernel should succeed with custom CA");
        let session = conn.session.expect("kernel session");
        assert_eq!(session.session_id, "k-123");

        let cleanup_err = close_provider_session_with_plugins_and_trust(&session, &[], &untrusted)
            .await
            .unwrap_err();
        assert!(
            cleanup_err.contains("Kernel cleanup request failed"),
            "unexpected cleanup error: {cleanup_err}"
        );
        assert_eq!(delete_count.load(Ordering::SeqCst), 0);

        close_provider_session_with_plugins_and_trust(&session, &[], &trusted)
            .await
            .expect("kernel cleanup should succeed with custom CA");
        assert_eq!(delete_count.load(Ordering::SeqCst), 1);

        let _ = server.join();
    }

    #[tokio::test]
    async fn test_kernel_connect_rejects_hostname_mismatch_even_with_trusted_ca() {
        let dir = tempfile::tempdir().unwrap();
        let ca_path = crate::tls::test_support::write_pem(
            dir.path(),
            "wrong-host-ca.pem",
            crate::tls::test_support::WRONG_HOST_CERT_DER,
        );
        let (port, _, server) = spawn_https_kernel_server(
            crate::tls::test_support::WRONG_HOST_CERT_DER,
            crate::tls::test_support::WRONG_HOST_KEY_DER,
            1,
        );

        let guard = kernel_env();
        guard.set("KERNEL_ENDPOINT", &format!("https://127.0.0.1:{port}"));
        guard.set("KERNEL_API_KEY", "test-key");

        let trusted_wrong_host = crate::tls::TrustOptions {
            ca_cert: Some(ca_path.to_string_lossy().into_owned()),
            ..crate::tls::TrustOptions::default()
        };

        let err = connect_provider_with_plugins_and_trust(
            "kernel",
            &[],
            &Running::defaults(),
            &trusted_wrong_host,
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("Kernel request failed"),
            "hostname mismatch must still fail: {err}"
        );

        let _ = server.join();
    }

    #[tokio::test]
    async fn test_best_effort_provider_cleanup_ignores_unreadable_ca_cert() {
        let missing_ca = crate::tls::TrustOptions {
            ca_cert: Some("/nonexistent/tri2-missing-ca.pem".to_string()),
            ..crate::tls::TrustOptions::default()
        };

        for provider in ["browserbase", "browserless", "agentcore"] {
            let session = ProviderSession {
                provider: provider.to_string(),
                session_id: "https://127.0.0.1:1/stop".to_string(),
            };
            close_provider_session_with_plugins_and_trust(&session, &[], &missing_ca)
                .await
                .unwrap_or_else(|e| panic!("{provider} cleanup should ignore unreadable CA: {e}"));
        }
    }
}
