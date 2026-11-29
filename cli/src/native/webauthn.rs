//! Passkeys through Chrome's WebAuthn virtual authenticator (the CDP `WebAuthn`
//! domain).
//!
//! A virtual authenticator belongs to one CDP target session, so the daemon
//! keeps two things. [`PasskeyState`] holds the authenticator options and the
//! credentials the user imported, which are re-applied to every tab the daemon
//! opens or switches to. It also maps each tab's CDP session id to the
//! authenticator id created on that tab.
//!
//! Credentials a site registers in one tab stay in that tab's authenticator.
//! `passkey export` is how they are kept.
//!
//! Private key material moves in three places only. `passkey import` carries it
//! from the CLI to the daemon inside the `passkey_import` command. `passkey
//! export` makes the daemon write a 0600 file itself, so the reply holds only a
//! path and a count. The one exception is `passkey export -` from the direct
//! CLI, which sets `exportToStdout` and gets the keys back to print. Responses
//! for every other action, broadcasts, flow recordings and errors never contain
//! it.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use serde_json::{json, Map, Value};

use super::actions::{BackendType, DaemonState};
use super::cdp::client::{is_session_detached_error, CdpClient};

/// Error for backends that cannot host a Chrome WebAuthn virtual authenticator.
pub const NOT_CHROMIUM: &str = "passkey commands need a Chromium browser (WebAuthn virtual authenticators are a Chrome DevTools feature)";

/// Values `--protocol` accepts, matching the CDP `protocol` field.
pub const PROTOCOLS: &[&str] = &["ctap2", "u2f"];

/// Values `--transport` accepts. `hybrid` is sent to CDP as `cable`.
pub const TRANSPORTS: &[&str] = &["internal", "usb", "nfc", "ble", "hybrid"];

/// Error for `passkey export -` outside the direct CLI, which is the only caller
/// allowed to receive private keys back.
pub const STDOUT_EXPORT_REFUSED: &str =
    "passkey export - is only available as a direct command; give a file path";

const NO_AUTHENTICATOR: &str =
    "No passkey authenticator on this tab. Run `passkey enable` or `passkey import` first.";

const UNRECOGNIZED_INPUT: &str = "unrecognized passkey input: expected a Bitwarden item (login.fido2Credentials), a Bitwarden fido2 credential (keyValue), or a CDP-shaped credential (privateKey)";

/// True for the `passkey` command group's daemon actions.
pub fn is_passkey_action(action: &str) -> bool {
    action.starts_with("passkey_")
}

/// The data a broadcast may show for a passkey action. An export reply carries
/// private keys, so only a marker goes out.
pub fn broadcast_data(action: &str, data: Value) -> Value {
    if action == "passkey_export" {
        json!({ "redacted": true })
    } else {
        data
    }
}

/// Authenticator options. The defaults are synced-passkey semantics, which is
/// what Bitwarden, iCloud and Google passkeys report.
#[derive(Debug, Clone, PartialEq)]
pub struct PasskeyOptions {
    /// `ctap2` or `u2f`.
    pub protocol: String,
    /// `internal`, `usb`, `nfc`, `ble` or `hybrid`, as the CLI names them.
    pub transport: String,
    pub has_resident_key: bool,
    pub has_user_verification: bool,
    pub is_user_verified: bool,
    pub automatic_presence_simulation: bool,
    pub default_backup_eligibility: bool,
    pub default_backup_state: bool,
}

impl Default for PasskeyOptions {
    fn default() -> Self {
        Self {
            protocol: "ctap2".to_string(),
            transport: "internal".to_string(),
            has_resident_key: true,
            has_user_verification: true,
            is_user_verified: true,
            automatic_presence_simulation: true,
            default_backup_eligibility: true,
            default_backup_state: true,
        }
    }
}

impl PasskeyOptions {
    /// Reads the options the CLI sends. Missing keys keep their defaults.
    pub fn from_wire(value: Option<&Value>) -> Result<Self, String> {
        let mut options = Self::default();
        let Some(value) = value.filter(|v| !v.is_null()) else {
            return Ok(options);
        };
        let obj = value
            .as_object()
            .ok_or("passkey options must be an object")?;
        if let Some(protocol) = opt_str(obj, "protocol")? {
            check_one_of(&protocol, PROTOCOLS, "protocol")?;
            options.protocol = protocol;
        }
        if let Some(transport) = opt_str(obj, "transport")? {
            check_one_of(&transport, TRANSPORTS, "transport")?;
            options.transport = transport;
        }
        options.has_resident_key = bool_field(obj, "hasResidentKey", options.has_resident_key)?;
        options.has_user_verification =
            bool_field(obj, "hasUserVerification", options.has_user_verification)?;
        options.is_user_verified = bool_field(obj, "isUserVerified", options.is_user_verified)?;
        options.automatic_presence_simulation = bool_field(
            obj,
            "automaticPresenceSimulation",
            options.automatic_presence_simulation,
        )?;
        options.default_backup_eligibility = bool_field(
            obj,
            "defaultBackupEligibility",
            options.default_backup_eligibility,
        )?;
        options.default_backup_state =
            bool_field(obj, "defaultBackupState", options.default_backup_state)?;
        Ok(options)
    }

    /// The `WebAuthn.addVirtualAuthenticator` options.
    pub fn to_cdp(&self) -> Value {
        let transport = if self.transport == "hybrid" {
            "cable"
        } else {
            self.transport.as_str()
        };
        json!({
            "protocol": self.protocol,
            "transport": transport,
            "hasResidentKey": self.has_resident_key,
            "hasUserVerification": self.has_user_verification,
            "isUserVerified": self.is_user_verified,
            "automaticPresenceSimulation": self.automatic_presence_simulation,
            "defaultBackupEligibility": self.default_backup_eligibility,
            "defaultBackupState": self.default_backup_state,
        })
    }
}

/// One passkey, with its private key. Debug output hides the key.
#[derive(Clone, PartialEq)]
pub struct PasskeyCredential {
    /// Raw credential id bytes.
    pub credential_id: Vec<u8>,
    pub rp_id: String,
    /// PKCS#8 encoded P-256 private key.
    pub private_key: Vec<u8>,
    pub user_handle: Option<Vec<u8>>,
    pub sign_count: u32,
    pub is_resident: bool,
    pub backup_eligibility: bool,
    pub backup_state: bool,
    pub user_name: Option<String>,
    pub user_display_name: Option<String>,
}

impl fmt::Debug for PasskeyCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PasskeyCredential")
            .field("rp_id", &self.rp_id)
            .field(
                "credential_id",
                &URL_SAFE_NO_PAD.encode(&self.credential_id),
            )
            .field("private_key", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl PasskeyCredential {
    /// Converts one Bitwarden `fido2Credentials` entry, as `bw get item` prints
    /// it. Only ECDSA P-256 keys are accepted. Backup flags are set unless
    /// `no_backup` is true.
    pub fn from_bitwarden(value: &Value, no_backup: bool) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or("Bitwarden fido2 credential must be an object")?;
        let algorithm = opt_str(obj, "keyAlgorithm")?;
        let curve = opt_str(obj, "keyCurve")?;
        if algorithm
            .as_deref()
            .is_some_and(|a| !a.eq_ignore_ascii_case("ECDSA"))
            || curve.as_deref().is_some_and(|c| c != "P-256")
        {
            return Err(
                "unsupported passkey key type: only ECDSA P-256 keys can be imported".to_string(),
            );
        }
        let credential_id = bitwarden_credential_id(str_field(obj, "credentialId")?)?;
        let private_key = decode_b64url(str_field(obj, "keyValue")?, "keyValue")?;
        let user_handle = match opt_str(obj, "userHandle")? {
            Some(handle) if !handle.is_empty() => Some(decode_b64url(&handle, "userHandle")?),
            _ => None,
        };
        let backup = !no_backup;
        Ok(Self {
            credential_id,
            rp_id: str_field(obj, "rpId")?.to_string(),
            private_key,
            user_handle,
            sign_count: counter_field(obj, "counter")?,
            is_resident: bool_field(obj, "discoverable", true)?,
            backup_eligibility: backup,
            backup_state: backup,
            user_name: opt_str(obj, "userName")?,
            user_display_name: opt_str(obj, "userDisplayName")?,
        })
    }

    /// Reads a CDP-shaped credential, the shape `passkey export` writes. Base64
    /// may use either alphabet. A backup state of true implies eligibility.
    pub fn from_wire(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or("passkey credential must be an object")?;
        let backup_state = bool_field(obj, "backupState", true)?;
        let backup_eligibility = bool_field(obj, "backupEligibility", true)? || backup_state;
        let user_handle = match opt_str(obj, "userHandle")? {
            Some(handle) if !handle.is_empty() => Some(decode_any(&handle, "userHandle")?),
            _ => None,
        };
        // Chrome reports an empty string for a user name it was never given.
        let non_empty = |key: &str| opt_str(obj, key).map(|v| v.filter(|s| !s.is_empty()));
        Ok(Self {
            credential_id: decode_any(str_field(obj, "credentialId")?, "credentialId")?,
            rp_id: str_field(obj, "rpId")?.to_string(),
            private_key: decode_any(str_field(obj, "privateKey")?, "privateKey")?,
            user_handle,
            sign_count: counter_field(obj, "signCount")?,
            is_resident: bool_field(obj, "isResidentCredential", true)?,
            backup_eligibility,
            backup_state,
            user_name: non_empty("userName")?,
            user_display_name: non_empty("userDisplayName")?,
        })
    }

    /// The `WebAuthn.addCredential` form, with standard base64 as CDP expects.
    pub fn to_cdp(&self) -> Value {
        let mut value = json!({
            "credentialId": STANDARD.encode(&self.credential_id),
            "rpId": self.rp_id,
            "privateKey": STANDARD.encode(&self.private_key),
            "signCount": self.sign_count,
            "isResidentCredential": self.is_resident,
            "backupEligibility": self.backup_eligibility,
            "backupState": self.backup_state,
        });
        if let Some(handle) = &self.user_handle {
            value["userHandle"] = json!(STANDARD.encode(handle));
        }
        value
    }

    /// The CDP-shaped form the CLI sends and `passkey export` writes. It adds
    /// the user name fields, which CDP does not store.
    pub fn to_wire(&self) -> Value {
        let mut value = self.to_cdp();
        if let Some(name) = &self.user_name {
            value["userName"] = json!(name);
        }
        if let Some(name) = &self.user_display_name {
            value["userDisplayName"] = json!(name);
        }
        value
    }
}

/// Maps a Bitwarden `credentialId` to the raw id bytes. A UUID gives its 16
/// bytes, a `b64.` prefix means base64url of the raw id, and anything else is
/// base64url.
pub fn bitwarden_credential_id(id: &str) -> Result<Vec<u8>, String> {
    if let Some(rest) = id.strip_prefix("b64.") {
        return decode_b64url(rest, "credentialId");
    }
    if let Some(bytes) = uuid_bytes(id) {
        return Ok(bytes);
    }
    decode_b64url(id, "credentialId")
}

/// Reads a credential id typed by the user: a UUID, base64url or standard base64.
pub fn parse_credential_id(input: &str) -> Result<Vec<u8>, String> {
    let input = input.trim();
    bitwarden_credential_id(input).or_else(|_| decode_any(input, "credentialId"))
}

fn uuid_bytes(id: &str) -> Option<Vec<u8>> {
    let bytes = id.as_bytes();
    if bytes.len() != 36 || [8, 13, 18, 23].iter().any(|&i| bytes[i] != b'-') {
        return None;
    }
    let hex: String = id.chars().filter(|c| *c != '-').collect();
    hex::decode(hex).ok().filter(|raw| raw.len() == 16)
}

/// Reads passkeys from `passkey import` input. The input may be a Bitwarden
/// item, a Bitwarden fido2 credential, a CDP-shaped credential, or an array of
/// any of these. `rp_id` keeps only credentials for that relying party.
pub fn parse_import(
    text: &str,
    rp_id: Option<&str>,
    no_backup: bool,
) -> Result<Vec<PasskeyCredential>, String> {
    let value: Value = serde_json::from_str(text.trim())
        .map_err(|_| "passkey import input is not valid JSON".to_string())?;
    let mut credentials = match &value {
        Value::Array(items) => {
            let mut all = Vec::new();
            for item in items {
                all.extend(collect_entry(item, no_backup)?);
            }
            all
        }
        other => collect_entry(other, no_backup)?,
    };
    if credentials.is_empty() {
        return Err("no passkeys found in the import input".to_string());
    }
    if let Some(rp) = rp_id {
        credentials.retain(|c| c.rp_id == rp);
        if credentials.is_empty() {
            return Err(format!("no passkeys for rpId `{rp}` in the import input"));
        }
    }
    Ok(credentials)
}

fn collect_entry(value: &Value, no_backup: bool) -> Result<Vec<PasskeyCredential>, String> {
    let obj = value.as_object().ok_or(UNRECOGNIZED_INPUT)?;
    if let Some(login) = obj.get("login") {
        // A vault item without passkeys contributes nothing rather than failing an
        // import of many items.
        let Some(list) = login.get("fido2Credentials").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        return list
            .iter()
            .map(|c| PasskeyCredential::from_bitwarden(c, no_backup))
            .collect();
    }
    if obj.contains_key("keyValue") {
        return Ok(vec![PasskeyCredential::from_bitwarden(value, no_backup)?]);
    }
    if obj.contains_key("privateKey") {
        return Ok(vec![PasskeyCredential::from_wire(value)?]);
    }
    Err(UNRECOGNIZED_INPUT.to_string())
}

/// Passkey setup the daemon holds for the session.
#[derive(Default)]
pub struct PasskeyState {
    /// Options used for every authenticator the daemon creates.
    pub options: PasskeyOptions,
    /// Imported credentials, re-applied to each new tab. Private keys live here
    /// in daemon memory only.
    pub credentials: Vec<PasskeyCredential>,
    /// CDP target session id to the authenticator id on that tab.
    pub authenticators: HashMap<String, String>,
}

struct Tab {
    client: Arc<CdpClient>,
    session: String,
}

async fn cdp(tab: &Tab, method: &str, params: Value) -> Result<Value, String> {
    tab.client
        .send_command(method, Some(params), Some(&tab.session))
        .await
}

fn unsupported_backend(state: &DaemonState) -> bool {
    state.firefox.is_some() || !matches!(state.backend_type, BackendType::Cdp)
}

fn active_tab(state: &DaemonState) -> Result<Tab, String> {
    if unsupported_backend(state) {
        return Err(NOT_CHROMIUM.to_string());
    }
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    Ok(Tab {
        client: mgr.client.clone(),
        session: mgr.active_session_id()?.to_string(),
    })
}

fn current_authenticator(state: &DaemonState, tab: &Tab) -> Option<String> {
    state
        .passkeys
        .as_ref()?
        .authenticators
        .get(&tab.session)
        .cloned()
}

/// Creates a virtual authenticator on `tab` and loads `credentials` into it.
/// A failed load removes the new authenticator, so no half-set tab is left.
async fn create_authenticator(
    tab: &Tab,
    options: &PasskeyOptions,
    credentials: &[Value],
) -> Result<String, String> {
    cdp(tab, "WebAuthn.enable", json!({ "enableUI": false })).await?;
    let created = cdp(
        tab,
        "WebAuthn.addVirtualAuthenticator",
        json!({ "options": options.to_cdp() }),
    )
    .await?;
    let id = created
        .get("authenticatorId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or("WebAuthn.addVirtualAuthenticator returned no authenticatorId")?;
    for credential in credentials {
        let added = cdp(
            tab,
            "WebAuthn.addCredential",
            json!({ "authenticatorId": id, "credential": credential }),
        )
        .await;
        if let Err(error) = added {
            let _ = cdp(
                tab,
                "WebAuthn.removeVirtualAuthenticator",
                json!({ "authenticatorId": id }),
            )
            .await;
            return Err(error);
        }
    }
    Ok(id)
}

async fn get_credentials(tab: &Tab, authenticator: &str) -> Result<Vec<PasskeyCredential>, String> {
    let listing = cdp(
        tab,
        "WebAuthn.getCredentials",
        json!({ "authenticatorId": authenticator }),
    )
    .await?;
    listing
        .get("credentials")
        .and_then(Value::as_array)
        .ok_or("WebAuthn.getCredentials returned no credentials list")?
        .iter()
        .map(PasskeyCredential::from_wire)
        .collect()
}

/// Takes the highest counter each stored credential has reached on any tab that
/// holds it, so a credential used on one tab does not replay a stale count on
/// another. A tab that does not answer in time is skipped.
async fn refresh_sign_counts(
    client: &Arc<CdpClient>,
    tracked: &[(String, String)],
    credentials: &mut [PasskeyCredential],
) {
    for (session, authenticator) in tracked {
        let tab = Tab {
            client: client.clone(),
            session: session.clone(),
        };
        let Ok(Ok(live)) =
            tokio::time::timeout(Duration::from_secs(3), get_credentials(&tab, authenticator))
                .await
        else {
            continue;
        };
        for entry in live {
            if let Some(stored) = credentials
                .iter_mut()
                .find(|c| c.credential_id == entry.credential_id)
            {
                stored.sign_count = stored.sign_count.max(entry.sign_count);
            }
        }
    }
}

/// Puts the passkey setup on a tab the daemon just created, adopted or switched
/// to. A tab that already has an authenticator is left alone. A failure becomes
/// a warning on the command, because the tab itself is still usable.
pub async fn apply_to_session(state: &mut DaemonState, session: &str) {
    let Some(client) = state.browser.as_ref().map(|mgr| mgr.client.clone()) else {
        return;
    };
    if let Some(warning) = apply_to_tab(&mut state.passkeys, &client, session).await {
        state.push_action_warning(&warning);
    }
}

/// [`apply_to_session`] for a tab reached without the daemon state in hand, such
/// as a popup the page opened, which must be set up before it resumes. Returns
/// the warning to show on the command, if the tab could not be set up.
pub async fn apply_to_tab(
    passkeys: &mut Option<PasskeyState>,
    client: &Arc<CdpClient>,
    session: &str,
) -> Option<String> {
    let state = passkeys.as_ref()?;
    if state.authenticators.contains_key(session) {
        return None;
    }
    let tracked: Vec<(String, String)> = state
        .authenticators
        .iter()
        .map(|(s, a)| (s.clone(), a.clone()))
        .collect();
    let options = state.options.clone();
    let mut credentials = state.credentials.clone();
    refresh_sign_counts(client, &tracked, &mut credentials).await;
    let wire: Vec<Value> = credentials.iter().map(PasskeyCredential::to_cdp).collect();
    let tab = Tab {
        client: client.clone(),
        session: session.to_string(),
    };
    let outcome = create_authenticator(&tab, &options, &wire).await;
    let state = passkeys.as_mut()?;
    state.credentials = credentials;
    match outcome {
        Ok(id) => {
            state.authenticators.insert(session.to_string(), id);
            None
        }
        Err(error) => Some(format!("Passkeys were not applied to this tab: {error}")),
    }
}

/// Whether a CDP error means the tab's session no longer exists, so its
/// authenticator must be forgotten rather than retried.
fn session_gone(error: &str) -> bool {
    is_session_detached_error(error) || error.contains("No target with given id")
}

/// Forgets the authenticator entry for a tab whose session is gone.
fn prune_tab(state: &mut DaemonState, session: &str) {
    if let Some(passkeys) = state.passkeys.as_mut() {
        passkeys.authenticators.remove(session);
    }
}

/// Handles a change that failed on another tracked tab. A gone session is
/// forgotten. Any other failure becomes a warning on the command, since the
/// command itself succeeded on the active tab.
fn other_tab_failed(
    state: &mut DaemonState,
    session: &str,
    error: String,
    warnings: &mut Vec<String>,
) {
    if session_gone(&error) {
        prune_tab(state, session);
    } else {
        warnings.push(format!(
            "A passkey change did not reach another open tab: {error}"
        ));
    }
}

/// The tracked tabs other than `active`, as (session, authenticator) pairs.
fn other_tracked(state: &DaemonState, active: &str) -> Vec<(String, String)> {
    state
        .passkeys
        .as_ref()
        .map(|p| {
            p.authenticators
                .iter()
                .filter(|(session, _)| session.as_str() != active)
                .map(|(s, a)| (s.clone(), a.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Puts each credential on `authenticator`, replacing one with the same id.
async fn load_credentials(
    tab: &Tab,
    authenticator: &str,
    credentials: &[PasskeyCredential],
) -> Result<(), String> {
    for credential in credentials {
        // Importing the same id again replaces it rather than failing.
        let _ = cdp(
            tab,
            "WebAuthn.removeCredential",
            json!({
                "authenticatorId": authenticator,
                "credentialId": STANDARD.encode(&credential.credential_id),
            }),
        )
        .await;
        cdp(
            tab,
            "WebAuthn.addCredential",
            json!({ "authenticatorId": authenticator, "credential": credential.to_cdp() }),
        )
        .await?;
    }
    Ok(())
}

/// Returns the authenticator on `tab`, creating one with the stored options and
/// credentials when the tab has none yet.
async fn ensure_current(state: &mut DaemonState, tab: &Tab) -> Result<String, String> {
    if let Some(id) = current_authenticator(state, tab) {
        return Ok(id);
    }
    let (options, stored) = match state.passkeys.as_ref() {
        Some(p) => (p.options.clone(), p.credentials.clone()),
        None => (PasskeyOptions::default(), Vec::new()),
    };
    let wire: Vec<Value> = stored.iter().map(PasskeyCredential::to_cdp).collect();
    let id = create_authenticator(tab, &options, &wire).await?;
    state
        .passkeys
        .get_or_insert_with(PasskeyState::default)
        .authenticators
        .insert(tab.session.clone(), id.clone());
    Ok(id)
}

/// Engines that speak CDP but have no WebAuthn domain.
const ENGINES_WITHOUT_WEBAUTHN: &[&str] = &["lightpanda", "obscura"];

/// Runs one `passkey_*` action on the active tab.
pub async fn execute(action: &str, cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    if ENGINES_WITHOUT_WEBAUTHN.contains(&state.engine.as_str()) {
        return Err(no_webauthn_error(&state.engine));
    }
    let result = match action {
        "passkey_enable" => enable(cmd, state).await,
        "passkey_import" => import(cmd, state).await,
        "passkey_list" => list(state).await,
        "passkey_export" => export(cmd, state).await,
        "passkey_remove" => remove(cmd, state).await,
        "passkey_clear" => clear(state).await,
        "passkey_disable" => disable(state).await,
        other => Err(format!("Unknown passkey action: {other}")),
    };
    result.map_err(|error| {
        if lacks_webauthn(&error) {
            no_webauthn_error(&state.engine)
        } else {
            error
        }
    })
}

/// Whether a CDP error says the browser has no WebAuthn domain, as any other
/// CDP browser without it answers.
fn lacks_webauthn(error: &str) -> bool {
    error.contains("Unknown domain: WebAuthn")
        || (error.contains("WebAuthn.")
            && (error.contains("wasn't found") || error.contains("Method not found")))
}

fn no_webauthn_error(engine: &str) -> String {
    // An attached CDP endpoint reports as "chrome" whatever it really is.
    let name = if engine == "chrome" {
        "this browser"
    } else {
        engine
    };
    format!(
        "passkey commands need Chrome or another Chromium browser; {name} has no WebAuthn support"
    )
}

/// The import error for a discoverable credential that would give one relying
/// party a second passkey for the same user. Chrome refuses that on one
/// authenticator, so the check runs before any CDP call. A credential with the
/// same id as an existing one replaces it and is not a clash.
fn duplicate_discoverable_error(
    existing: &[PasskeyCredential],
    incoming: &[PasskeyCredential],
) -> Option<String> {
    let same_user = |a: &PasskeyCredential, b: &PasskeyCredential| {
        a.is_resident
            && b.is_resident
            && a.user_handle.is_some()
            && a.rp_id == b.rp_id
            && a.user_handle == b.user_handle
            && a.credential_id != b.credential_id
    };
    let kept: Vec<&PasskeyCredential> = existing
        .iter()
        .filter(|e| !incoming.iter().any(|c| c.credential_id == e.credential_id))
        .collect();
    for (index, credential) in incoming.iter().enumerate() {
        let user = || {
            credential.user_name.clone().unwrap_or_else(|| {
                URL_SAFE_NO_PAD.encode(credential.user_handle.as_deref().unwrap_or_default())
            })
        };
        if let Some(old) = kept.iter().find(|e| same_user(e, credential)) {
            return Some(format!(
                "rpId `{}` already has an imported discoverable passkey for user `{}`, and Chrome allows one per user on an authenticator. Remove it first with `passkey remove {}`, or keep it and skip this one.",
                credential.rp_id,
                user(),
                URL_SAFE_NO_PAD.encode(&old.credential_id)
            ));
        }
        if incoming[..index].iter().any(|e| same_user(e, credential)) {
            return Some(format!(
                "the input has two discoverable passkeys for user `{}` on rpId `{}`, and Chrome allows one per user on an authenticator. Import one of them, for example with `--rp-id {}` and a file holding a single item.",
                user(),
                credential.rp_id,
                credential.rp_id
            ));
        }
    }
    None
}

async fn enable(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let requested = PasskeyOptions::from_wire(cmd.get("options"))?;
    let tab = active_tab(state)?;
    let existing = current_authenticator(state, &tab);
    if let Some(id) = &existing {
        if state
            .passkeys
            .as_ref()
            .is_some_and(|p| p.options == requested)
        {
            return Ok(json!({ "authenticatorId": id, "enabled": true, "existing": true }));
        }
    }
    // Different options replace the authenticator on this tab. Credentials the
    // tab already holds, including ones a site registered, move to the new one.
    let mut all: Vec<PasskeyCredential> = state
        .passkeys
        .as_ref()
        .map(|p| p.credentials.clone())
        .unwrap_or_default();
    if let Some(old) = &existing {
        let carried = get_credentials(&tab, old).await.unwrap_or_default();
        let _ = cdp(
            &tab,
            "WebAuthn.removeVirtualAuthenticator",
            json!({ "authenticatorId": old }),
        )
        .await;
        if let Some(p) = state.passkeys.as_mut() {
            p.authenticators.remove(&tab.session);
        }
        for credential in carried {
            if !all
                .iter()
                .any(|c| c.credential_id == credential.credential_id)
            {
                all.push(credential);
            }
        }
    }
    let wire: Vec<Value> = all.iter().map(PasskeyCredential::to_cdp).collect();
    let id = create_authenticator(&tab, &requested, &wire).await?;
    let passkeys = state.passkeys.get_or_insert_with(PasskeyState::default);
    passkeys.options = requested;
    passkeys
        .authenticators
        .insert(tab.session.clone(), id.clone());
    Ok(json!({ "authenticatorId": id, "enabled": true, "existing": false }))
}

fn public_view(credential: &PasskeyCredential) -> Value {
    json!({
        "credentialId": URL_SAFE_NO_PAD.encode(&credential.credential_id),
        "rpId": credential.rp_id,
        "userHandle": credential.user_handle.as_ref().map(|h| URL_SAFE_NO_PAD.encode(h)),
        "userName": credential.user_name,
        "signCount": credential.sign_count,
        "isResidentCredential": credential.is_resident,
    })
}

async fn import(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let incoming = cmd
        .get("credentials")
        .and_then(Value::as_array)
        .ok_or("passkey import needs credentials")?
        .iter()
        .map(PasskeyCredential::from_wire)
        .collect::<Result<Vec<_>, _>>()?;
    if incoming.is_empty() {
        return Err("no passkeys to import".to_string());
    }
    let existing: &[PasskeyCredential] = state
        .passkeys
        .as_ref()
        .map(|p| p.credentials.as_slice())
        .unwrap_or(&[]);
    if let Some(error) = duplicate_discoverable_error(existing, &incoming) {
        return Err(error);
    }
    let tab = active_tab(state)?;
    let authenticator = ensure_current(state, &tab).await?;
    load_credentials(&tab, &authenticator, &incoming).await?;
    let imported: Vec<Value> = incoming.iter().map(public_view).collect();
    // Every other tracked tab gets the same passkeys, so a sign-in works whichever
    // tab the agent switches to.
    let mut warnings = Vec::new();
    for (session, other) in other_tracked(state, &tab.session) {
        let other_tab = Tab {
            client: tab.client.clone(),
            session: session.clone(),
        };
        if let Err(error) = load_credentials(&other_tab, &other, &incoming).await {
            other_tab_failed(state, &session, error, &mut warnings);
        }
    }
    for warning in &warnings {
        state.push_action_warning(warning);
    }
    let passkeys = state.passkeys.get_or_insert_with(PasskeyState::default);
    for credential in incoming {
        passkeys
            .credentials
            .retain(|c| c.credential_id != credential.credential_id);
        passkeys.credentials.push(credential);
    }
    Ok(json!({ "imported": imported, "authenticatorId": authenticator }))
}

/// The credentials on the active tab's authenticator, with user names taken
/// from the imported record when CDP does not have them.
async fn current_credentials(state: &DaemonState) -> Result<Vec<PasskeyCredential>, String> {
    let tab = active_tab(state)?;
    let authenticator = current_authenticator(state, &tab).ok_or(NO_AUTHENTICATOR)?;
    let mut credentials = get_credentials(&tab, &authenticator).await?;
    let stored: &[PasskeyCredential] = state
        .passkeys
        .as_ref()
        .map(|p| p.credentials.as_slice())
        .unwrap_or(&[]);
    for credential in &mut credentials {
        if let Some(known) = stored
            .iter()
            .find(|s| s.credential_id == credential.credential_id)
        {
            credential.user_name = credential.user_name.take().or(known.user_name.clone());
            credential.user_display_name = credential
                .user_display_name
                .take()
                .or(known.user_display_name.clone());
        }
    }
    Ok(credentials)
}

async fn list(state: &DaemonState) -> Result<Value, String> {
    let credentials = current_credentials(state).await?;
    let views: Vec<Value> = credentials.iter().map(public_view).collect();
    Ok(json!({ "count": views.len(), "credentials": views }))
}

/// Writes the tab's passkeys, private keys included, to the file at `path`. The
/// reply carries only the path and count. `-` returns the keys, and only for the
/// direct CLI, which sets `exportToStdout`. Broadcasts redact that reply.
async fn export(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
    let target = cmd
        .get("path")
        .and_then(Value::as_str)
        .ok_or("passkey export needs an output path")?;
    let to_stdout = cmd
        .get("exportToStdout")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    check_export_target(target, to_stdout)?;
    let credentials = current_credentials(state).await?;
    let wire: Vec<Value> = credentials.iter().map(PasskeyCredential::to_wire).collect();
    export_reply(target, &wire)
}

/// Refuses an export target before any key is read. `-` needs the direct CLI.
/// A file path must be absolute, because the CLI resolves it against its own
/// working directory and the daemon runs elsewhere.
fn check_export_target(target: &str, to_stdout: bool) -> Result<(), String> {
    if target == "-" {
        return if to_stdout {
            Ok(())
        } else {
            Err(STDOUT_EXPORT_REFUSED.to_string())
        };
    }
    if !std::path::Path::new(target).is_absolute() {
        return Err("passkey export needs an absolute file path".to_string());
    }
    Ok(())
}

/// The export reply. A file gets the keys written with mode 0600, and the reply
/// names only the path. `-` gets the keys back for the CLI to print.
fn export_reply(target: &str, wire: &[Value]) -> Result<Value, String> {
    if target == "-" {
        return Ok(json!({ "count": wire.len(), "credentials": wire }));
    }
    let text = serde_json::to_string_pretty(wire).map_err(|_| "could not encode passkeys")?;
    write_secret_file(target, &text)?;
    Ok(json!({ "path": target, "count": wire.len() }))
}

/// Marks a `passkey export -` command built by the direct CLI, so the daemon
/// returns the keys instead of refusing. Batch and MCP commands never call this.
pub fn mark_direct_export(cmd: &mut Value) {
    if is_stdout_export(cmd) {
        cmd["exportToStdout"] = json!(true);
    }
}

/// True for a `passkey export -` command, whatever path the command came by.
pub fn is_stdout_export(cmd: &Value) -> bool {
    cmd.get("action").and_then(Value::as_str) == Some("passkey_export")
        && cmd.get("path").and_then(Value::as_str) == Some("-")
}

/// The text the direct CLI prints for `passkey export -`, taken from the reply.
pub fn stdout_export_text(data: Option<&Value>) -> Result<String, String> {
    let credentials = data
        .and_then(|d| d.get("credentials"))
        .ok_or("passkey export returned no credentials")?;
    serde_json::to_string_pretty(credentials).map_err(|_| "could not encode passkeys".to_string())
}

async fn remove(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let input = cmd
        .get("credentialId")
        .and_then(Value::as_str)
        .ok_or("passkey remove needs a credential id")?;
    let bytes = parse_credential_id(input)?;
    let tab = active_tab(state)?;
    let authenticator = current_authenticator(state, &tab).ok_or(NO_AUTHENTICATOR)?;
    let present = get_credentials(&tab, &authenticator)
        .await?
        .iter()
        .any(|c| c.credential_id == bytes);
    if !present {
        return Err("No passkey with that credential id on this tab".to_string());
    }
    cdp(
        &tab,
        "WebAuthn.removeCredential",
        json!({
            "authenticatorId": authenticator,
            "credentialId": STANDARD.encode(&bytes),
        }),
    )
    .await?;
    for (session, other) in other_tracked(state, &tab.session) {
        let other_tab = Tab {
            client: tab.client.clone(),
            session: session.clone(),
        };
        // A tab that never held this id answers with an error, which is fine. Only
        // a tab that has gone away is forgotten.
        let removed = cdp(
            &other_tab,
            "WebAuthn.removeCredential",
            json!({
                "authenticatorId": other,
                "credentialId": STANDARD.encode(&bytes),
            }),
        )
        .await;
        if let Err(error) = removed {
            if session_gone(&error) {
                prune_tab(state, &session);
            }
        }
    }
    if let Some(p) = state.passkeys.as_mut() {
        p.credentials.retain(|c| c.credential_id != bytes);
    }
    Ok(json!({ "removed": true, "credentialId": URL_SAFE_NO_PAD.encode(&bytes) }))
}

async fn clear(state: &mut DaemonState) -> Result<Value, String> {
    let tab = active_tab(state)?;
    if let Some(authenticator) = current_authenticator(state, &tab) {
        cdp(
            &tab,
            "WebAuthn.clearCredentials",
            json!({ "authenticatorId": authenticator }),
        )
        .await?;
    }
    let mut warnings = Vec::new();
    for (session, other) in other_tracked(state, &tab.session) {
        let other_tab = Tab {
            client: tab.client.clone(),
            session: session.clone(),
        };
        if let Err(error) = cdp(
            &other_tab,
            "WebAuthn.clearCredentials",
            json!({ "authenticatorId": other }),
        )
        .await
        {
            other_tab_failed(state, &session, error, &mut warnings);
        }
    }
    for warning in &warnings {
        state.push_action_warning(warning);
    }
    if let Some(p) = state.passkeys.as_mut() {
        p.credentials.clear();
    }
    Ok(json!({ "cleared": true }))
}

/// Turns passkeys off for the whole session: every tracked tab loses its
/// authenticator and the imported credentials are forgotten.
async fn disable(state: &mut DaemonState) -> Result<Value, String> {
    let Some(passkeys) = state.passkeys.take() else {
        return Ok(json!({ "disabled": true }));
    };
    if let Some(client) = state.browser.as_ref().map(|mgr| mgr.client.clone()) {
        for (session, authenticator) in passkeys.authenticators {
            let tab = Tab {
                client: client.clone(),
                session,
            };
            let _ = cdp(
                &tab,
                "WebAuthn.removeVirtualAuthenticator",
                json!({ "authenticatorId": authenticator }),
            )
            .await;
            let _ = cdp(&tab, "WebAuthn.disable", json!({})).await;
        }
    }
    Ok(json!({ "disabled": true }))
}

/// Writes `text` to `path` with mode 0600. A symlink at `path` is refused rather
/// than followed, so the keys cannot land at a target the caller did not name.
fn write_secret_file(path: &str, text: &str) -> Result<(), String> {
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("Refusing to write {path}: it is a symbolic link"));
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("Could not open {path}: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("Could not restrict {path}: {e}"))?;
    }
    file.write_all(text.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .map_err(|e| format!("Could not write {path}: {e}"))
}

/// Rejects an option value outside `allowed`, naming the accepted values.
pub fn check_one_of(value: &str, allowed: &[&str], name: &str) -> Result<(), String> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(format!(
            "passkey {name} must be one of: {}",
            allowed.join(", ")
        ))
    }
}

fn opt_str(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("passkey {key} must be a string")),
    }
}

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("passkey is missing {key}"))
}

fn bool_field(obj: &Map<String, Value>, key: &str, default: bool) -> Result<bool, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::String(s)) if s == "true" => Ok(true),
        Some(Value::String(s)) if s == "false" => Ok(false),
        Some(_) => Err(format!("passkey {key} must be true or false")),
    }
}

fn counter_field(obj: &Map<String, Value>, key: &str) -> Result<u32, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| format!("passkey {key} is out of range")),
        Some(Value::String(s)) => s
            .parse::<u32>()
            .map_err(|_| format!("passkey {key} is not a number")),
        Some(_) => Err(format!("passkey {key} is not a number")),
    }
}

fn decode_b64url(value: &str, field: &str) -> Result<Vec<u8>, String> {
    URL_SAFE_NO_PAD
        .decode(value.trim_end_matches('='))
        .map_err(|_| format!("passkey {field} is not valid base64url"))
}

/// Accepts standard or URL-safe base64, padded or not.
fn decode_any(value: &str, field: &str) -> Result<Vec<u8>, String> {
    let trimmed = value.trim_end_matches('=');
    for engine in [&STANDARD_NO_PAD, &URL_SAFE_NO_PAD] {
        if let Ok(bytes) = engine.decode(trimmed) {
            return Ok(bytes);
        }
    }
    Err(format!("passkey {field} is not valid base64"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway P-256 PKCS#8 key, base64url without padding.
    const KEY_B64URL: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg92O8vr9tzvzXE0ulDW8MMxi_i9n6L95Hn2PQ5oxsTmKhRANCAASl6pZROMFXi-5S97ALzcCyOMGuuIm1KbEIqbzz8qznXYBFDhbdVx_-mmuP-jjxhrT-BSdbXhFcN3pRFvhcSbWc";
    const UUID: &str = "6f1d4c2a-9b3e-4f5a-8c7d-1e2f3a4b5c6d";
    const UUID_HEX: &str = "6f1d4c2a9b3e4f5a8c7d1e2f3a4b5c6d";

    fn bitwarden(overrides: Value) -> Value {
        let mut value = json!({
            "credentialId": UUID,
            "keyType": "public-key",
            "keyAlgorithm": "ECDSA",
            "keyCurve": "P-256",
            "keyValue": KEY_B64URL,
            "rpId": "example.test",
            "userHandle": "dGVzdC11c2VyLTE",
            "userName": "alice",
            "counter": "0",
            "discoverable": "true",
        });
        for (key, val) in overrides.as_object().unwrap() {
            value[key] = val.clone();
        }
        value
    }

    #[test]
    fn bitwarden_uuid_id_becomes_sixteen_raw_bytes() {
        let credential = PasskeyCredential::from_bitwarden(&bitwarden(json!({})), false).unwrap();
        assert_eq!(credential.credential_id, hex::decode(UUID_HEX).unwrap());
        assert_eq!(credential.credential_id.len(), 16);
    }

    #[test]
    fn bitwarden_b64_prefixed_id_is_base64url_of_raw_id() {
        let raw = [1u8, 2, 3, 250, 251, 252];
        let id = format!("b64.{}", URL_SAFE_NO_PAD.encode(raw));
        assert_eq!(bitwarden_credential_id(&id).unwrap(), raw.to_vec());
    }

    #[test]
    fn bitwarden_plain_id_that_is_not_a_uuid_is_base64url() {
        let raw = [9u8, 8, 7, 6, 5];
        let id = URL_SAFE_NO_PAD.encode(raw);
        assert_eq!(bitwarden_credential_id(&id).unwrap(), raw.to_vec());
    }

    #[test]
    fn bitwarden_key_and_user_handle_convert_to_standard_base64_for_cdp() {
        let credential = PasskeyCredential::from_bitwarden(&bitwarden(json!({})), false).unwrap();
        let cdp = credential.to_cdp();
        assert_eq!(
            cdp["privateKey"],
            json!(STANDARD.encode(URL_SAFE_NO_PAD.decode(KEY_B64URL).unwrap()))
        );
        assert_eq!(cdp["userHandle"], json!("dGVzdC11c2VyLTE="));
        assert_eq!(
            cdp["credentialId"],
            json!(STANDARD.encode(hex::decode(UUID_HEX).unwrap()))
        );
    }

    #[test]
    fn missing_or_empty_user_handle_is_none() {
        let missing = bitwarden(json!({}));
        let mut missing_obj = missing.as_object().unwrap().clone();
        missing_obj.remove("userHandle");
        let credential =
            PasskeyCredential::from_bitwarden(&Value::Object(missing_obj), false).unwrap();
        assert!(credential.user_handle.is_none());
        assert!(credential.to_cdp().get("userHandle").is_none());

        let empty =
            PasskeyCredential::from_bitwarden(&bitwarden(json!({ "userHandle": "" })), false)
                .unwrap();
        assert!(empty.user_handle.is_none());
    }

    #[test]
    fn counter_accepts_string_and_number_and_defaults_to_zero() {
        let from_string =
            PasskeyCredential::from_bitwarden(&bitwarden(json!({ "counter": "41" })), false)
                .unwrap();
        assert_eq!(from_string.sign_count, 41);
        let from_number =
            PasskeyCredential::from_bitwarden(&bitwarden(json!({ "counter": 9 })), false).unwrap();
        assert_eq!(from_number.sign_count, 9);
        let mut no_counter = bitwarden(json!({})).as_object().unwrap().clone();
        no_counter.remove("counter");
        let missing = PasskeyCredential::from_bitwarden(&Value::Object(no_counter), false).unwrap();
        assert_eq!(missing.sign_count, 0);
        assert!(
            PasskeyCredential::from_bitwarden(&bitwarden(json!({ "counter": "many" })), false)
                .is_err()
        );
    }

    #[test]
    fn discoverable_accepts_string_or_bool_and_defaults_to_resident() {
        for (value, expected) in [
            (json!("false"), false),
            (json!("true"), true),
            (json!(false), false),
            (json!(true), true),
        ] {
            let c = PasskeyCredential::from_bitwarden(
                &bitwarden(json!({ "discoverable": value })),
                false,
            )
            .unwrap();
            assert_eq!(c.is_resident, expected);
        }
        let mut no_flag = bitwarden(json!({})).as_object().unwrap().clone();
        no_flag.remove("discoverable");
        assert!(
            PasskeyCredential::from_bitwarden(&Value::Object(no_flag), false)
                .unwrap()
                .is_resident
        );
        assert!(PasskeyCredential::from_bitwarden(
            &bitwarden(json!({ "discoverable": "yes" })),
            false
        )
        .is_err());
    }

    #[test]
    fn unsupported_key_types_are_rejected() {
        let rsa =
            PasskeyCredential::from_bitwarden(&bitwarden(json!({ "keyAlgorithm": "RSA" })), false);
        assert!(rsa.unwrap_err().contains("ECDSA P-256"));
        let curve =
            PasskeyCredential::from_bitwarden(&bitwarden(json!({ "keyCurve": "P-384" })), false);
        assert!(curve.unwrap_err().contains("ECDSA P-256"));
    }

    #[test]
    fn backup_flags_default_on_and_no_backup_forces_off() {
        let on = PasskeyCredential::from_bitwarden(&bitwarden(json!({})), false).unwrap();
        assert!(on.backup_eligibility && on.backup_state);
        let off = PasskeyCredential::from_bitwarden(&bitwarden(json!({})), true).unwrap();
        assert!(!off.backup_eligibility && !off.backup_state);
    }

    #[test]
    fn cdp_shape_respects_explicit_backup_fields_and_defaults_them_on() {
        let explicit = PasskeyCredential::from_wire(&json!({
            "credentialId": STANDARD.encode([1u8; 16]),
            "rpId": "example.test",
            "privateKey": STANDARD.encode([2u8; 8]),
            "backupEligibility": false,
            "backupState": false,
        }))
        .unwrap();
        assert!(!explicit.backup_eligibility && !explicit.backup_state);
        let defaulted = PasskeyCredential::from_wire(&json!({
            "credentialId": STANDARD.encode([1u8; 16]),
            "rpId": "example.test",
            "privateKey": STANDARD.encode([2u8; 8]),
        }))
        .unwrap();
        assert!(defaulted.backup_eligibility && defaulted.backup_state);
        assert!(defaulted.is_resident);
    }

    #[test]
    fn wire_form_round_trips_without_loss() {
        let original = PasskeyCredential::from_bitwarden(&bitwarden(json!({})), false).unwrap();
        let back = PasskeyCredential::from_wire(&original.to_wire()).unwrap();
        assert_eq!(back, original);
    }

    #[test]
    fn an_empty_user_name_from_chrome_reads_as_no_name() {
        let listed = PasskeyCredential::from_wire(&json!({
            "credentialId": STANDARD.encode([1u8; 16]),
            "rpId": "example.test",
            "privateKey": STANDARD.encode([2u8; 8]),
            "userName": "",
            "userDisplayName": "",
        }))
        .unwrap();
        assert_eq!(listed.user_name, None);
        assert_eq!(listed.user_display_name, None);
    }

    #[test]
    fn debug_output_hides_the_private_key() {
        let credential = PasskeyCredential::from_bitwarden(&bitwarden(json!({})), false).unwrap();
        let text = format!("{credential:?}");
        assert!(text.contains("example.test"));
        assert!(!text.contains(KEY_B64URL));
        assert!(!text.contains(&STANDARD.encode(&credential.private_key)));
    }

    #[test]
    fn detects_a_bitwarden_item_and_a_single_fido2_credential() {
        let item = json!({
            "id": "vault-item",
            "name": "example",
            "login": { "fido2Credentials": [bitwarden(json!({})), bitwarden(json!({ "rpId": "other.test" }))] }
        });
        let all = parse_import(&item.to_string(), None, false).unwrap();
        assert_eq!(all.len(), 2);

        let single = bitwarden(json!({})).to_string();
        assert_eq!(parse_import(&single, None, false).unwrap().len(), 1);
    }

    #[test]
    fn detects_an_array_mixing_items_fido2_and_cdp_shapes() {
        let cdp = json!({
            "credentialId": STANDARD.encode([5u8; 16]),
            "rpId": "cdp.test",
            "privateKey": STANDARD.encode([6u8; 8]),
        });
        let input = json!([
            { "login": { "fido2Credentials": [bitwarden(json!({}))] } },
            bitwarden(json!({ "rpId": "single.test" })),
            cdp,
        ]);
        let all = parse_import(&input.to_string(), None, false).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[2].rp_id, "cdp.test");
    }

    #[test]
    fn rp_filter_keeps_matching_credentials_and_fails_when_none_match() {
        let input = json!([
            bitwarden(json!({})),
            bitwarden(json!({ "rpId": "other.test" }))
        ]);
        let kept = parse_import(&input.to_string(), Some("other.test"), false).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].rp_id, "other.test");
        let none = parse_import(&input.to_string(), Some("absent.test"), false).unwrap_err();
        assert!(none.contains("absent.test"));
    }

    #[test]
    fn import_errors_never_echo_key_material() {
        let bad = json!({ "keyValue": "!!!", "credentialId": UUID, "rpId": "x.test" });
        let err = parse_import(&bad.to_string(), None, false).unwrap_err();
        assert!(err.contains("keyValue"));
        assert!(!err.contains("!!!"));
        let unknown = parse_import(r#"{"privateKeyish": "secret-value-123"}"#, None, false);
        assert!(!unknown.unwrap_err().contains("secret-value-123"));
        let not_json = parse_import("secret-looking-text-not-json", None, false).unwrap_err();
        assert!(!not_json.contains("secret-looking-text"));
    }

    #[test]
    fn empty_input_has_no_passkeys() {
        assert!(parse_import("[]", None, false)
            .unwrap_err()
            .contains("no passkeys"));
        let no_login = json!({ "login": { "username": "x" } });
        assert!(parse_import(&no_login.to_string(), None, false)
            .unwrap_err()
            .contains("no passkeys"));
    }

    #[test]
    fn options_default_to_synced_passkey_semantics_and_map_hybrid_to_cable() {
        let options = PasskeyOptions::from_wire(None).unwrap();
        assert_eq!(options, PasskeyOptions::default());
        assert!(options.default_backup_state && options.default_backup_eligibility);
        let hybrid = PasskeyOptions {
            transport: "hybrid".to_string(),
            ..PasskeyOptions::default()
        };
        assert_eq!(hybrid.to_cdp()["transport"], json!("cable"));
        assert!(PasskeyOptions::from_wire(Some(&json!({ "protocol": "fido9" }))).is_err());
        assert!(PasskeyOptions::from_wire(Some(&json!({ "transport": "smoke" }))).is_err());
    }

    #[test]
    fn credential_id_input_accepts_uuid_base64url_and_standard_base64() {
        let raw = [4u8, 5, 6, 7, 8, 9, 10, 11];
        assert_eq!(
            parse_credential_id(UUID).unwrap(),
            hex::decode(UUID_HEX).unwrap()
        );
        assert_eq!(
            parse_credential_id(&URL_SAFE_NO_PAD.encode(raw)).unwrap(),
            raw.to_vec()
        );
        assert_eq!(
            parse_credential_id(&STANDARD.encode(raw)).unwrap(),
            raw.to_vec()
        );
    }

    #[test]
    fn broadcast_redacts_exports_and_marks_passkey_actions() {
        assert!(is_passkey_action("passkey_import"));
        assert!(!is_passkey_action("auth_save"));
        let exported = json!({ "count": 1, "credentials": [{ "privateKey": "x" }] });
        let shown = broadcast_data("passkey_export", exported);
        assert_eq!(shown, json!({ "redacted": true }));
        assert_eq!(
            broadcast_data("passkey_list", json!({"count": 0})),
            json!({"count": 0})
        );
    }

    fn one_wire_credential() -> Value {
        PasskeyCredential::from_bitwarden(&bitwarden(json!({})), false)
            .unwrap()
            .to_wire()
    }

    #[test]
    fn export_file_is_written_private_and_the_reply_names_only_path_and_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("passkeys.json");
        let path_text = path.to_string_lossy().into_owned();
        let reply = export_reply(&path_text, &[one_wire_credential()]).unwrap();
        assert_eq!(reply, json!({ "path": path_text, "count": 1 }));
        assert!(!reply.to_string().contains("privateKey"));
        assert!(fs::read_to_string(&path).unwrap().contains("privateKey"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn export_refuses_a_symlink_at_the_target_and_leaves_its_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        fs::write(&victim, "keep").unwrap();
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let err = export_reply(&link.to_string_lossy(), &[one_wire_credential()]).unwrap_err();
        assert!(err.contains("symbolic link"), "{err}");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
    }

    #[test]
    fn export_to_stdout_needs_the_direct_flag_and_a_file_needs_an_absolute_path() {
        assert_eq!(
            check_export_target("-", false).unwrap_err(),
            STDOUT_EXPORT_REFUSED
        );
        assert!(check_export_target("-", true).is_ok());
        assert!(check_export_target("keys.json", false)
            .unwrap_err()
            .contains("absolute"));
    }

    #[test]
    fn stdout_export_is_only_marked_for_the_direct_cli() {
        let mut stdout = json!({ "action": "passkey_export", "path": "-" });
        mark_direct_export(&mut stdout);
        assert_eq!(stdout["exportToStdout"], true);
        assert!(is_stdout_export(&stdout));

        let mut file = json!({ "action": "passkey_export", "path": "/tmp/keys.json" });
        mark_direct_export(&mut file);
        assert!(file.get("exportToStdout").is_none());
        assert!(!is_stdout_export(&file));

        let reply = json!({ "count": 1, "credentials": [one_wire_credential()] });
        let text = stdout_export_text(Some(&reply)).unwrap();
        assert!(text.contains("privateKey"));
        assert_eq!(
            stdout_export_text(None).unwrap_err(),
            "passkey export returned no credentials"
        );
    }

    fn passkey(id: u8, rp: &str, user: u8, resident: bool) -> PasskeyCredential {
        PasskeyCredential {
            credential_id: vec![id; 16],
            rp_id: rp.to_string(),
            private_key: vec![1, 2, 3],
            user_handle: Some(vec![user]),
            sign_count: 0,
            is_resident: resident,
            backup_eligibility: true,
            backup_state: true,
            user_name: Some(format!("user{user}")),
            user_display_name: None,
        }
    }

    #[test]
    fn a_second_discoverable_passkey_for_the_same_user_is_refused_by_name() {
        let existing = [passkey(1, "example.test", 7, true)];
        let incoming = [passkey(2, "example.test", 7, true)];
        let error = duplicate_discoverable_error(&existing, &incoming).unwrap();
        assert!(error.contains("`example.test`"), "{error}");
        assert!(error.contains("`user7`"), "{error}");
        assert!(
            error.contains(&format!(
                "passkey remove {}",
                URL_SAFE_NO_PAD.encode([1u8; 16])
            )),
            "{error}"
        );
    }

    #[test]
    fn a_clash_inside_one_import_is_refused() {
        let incoming = [
            passkey(1, "example.test", 7, true),
            passkey(2, "example.test", 7, true),
        ];
        let error = duplicate_discoverable_error(&[], &incoming).unwrap();
        assert!(error.contains("`example.test`"), "{error}");
        assert!(error.contains("`user7`"), "{error}");
        assert!(error.contains("--rp-id example.test"), "{error}");
    }

    #[test]
    fn an_existing_passkey_replaced_in_the_same_import_does_not_clash() {
        let existing = [passkey(1, "example.test", 7, true)];
        let incoming = [
            passkey(1, "example.test", 8, true),
            passkey(2, "example.test", 7, true),
        ];
        assert!(duplicate_discoverable_error(&existing, &incoming).is_none());
    }

    #[test]
    fn different_users_different_sites_or_non_resident_keys_do_not_clash() {
        let existing = [passkey(1, "example.test", 7, true)];
        assert!(
            duplicate_discoverable_error(&existing, &[passkey(2, "example.test", 8, true)])
                .is_none()
        );
        assert!(
            duplicate_discoverable_error(&existing, &[passkey(2, "other.test", 7, true)]).is_none()
        );
        assert!(
            duplicate_discoverable_error(&existing, &[passkey(2, "example.test", 7, false)])
                .is_none()
        );
        assert!(duplicate_discoverable_error(
            &[passkey(1, "example.test", 7, false)],
            &[passkey(2, "example.test", 7, true)]
        )
        .is_none());
    }

    #[test]
    fn reimporting_the_same_credential_replaces_it_and_is_not_a_clash() {
        let existing = [passkey(1, "example.test", 7, true)];
        assert!(
            duplicate_discoverable_error(&existing, &[passkey(1, "example.test", 7, true)])
                .is_none()
        );
    }

    #[test]
    fn engines_without_webauthn_get_one_clear_error_naming_the_engine() {
        assert_eq!(
            no_webauthn_error("lightpanda"),
            "passkey commands need Chrome or another Chromium browser; lightpanda has no WebAuthn support"
        );
        assert_eq!(
            no_webauthn_error("chrome"),
            "passkey commands need Chrome or another Chromium browser; this browser has no WebAuthn support"
        );
    }

    #[test]
    fn missing_webauthn_domain_errors_are_recognized_and_others_are_not() {
        // Lightpanda's and Obscura's answers.
        assert!(lacks_webauthn(
            "CDP error (WebAuthn.enable): 'WebAuthn.enable' wasn't found"
        ));
        assert!(lacks_webauthn(
            "CDP error (WebAuthn.enable): Unknown domain: WebAuthn"
        ));
        assert!(!lacks_webauthn(
            "CDP error (WebAuthn.addCredential): Could not find a virtual authenticator matching the ID"
        ));
        assert!(!lacks_webauthn("Browser not launched"));
    }

    #[tokio::test]
    async fn lightpanda_and_obscura_fail_every_passkey_command_before_cdp() {
        for engine in ["lightpanda", "obscura"] {
            let mut state = DaemonState::new();
            state.engine = engine.to_string();
            for action in [
                "passkey_enable",
                "passkey_import",
                "passkey_list",
                "passkey_export",
                "passkey_remove",
                "passkey_clear",
                "passkey_disable",
            ] {
                let error = execute(action, &json!({}), &mut state).await.unwrap_err();
                assert_eq!(error, no_webauthn_error(engine), "{engine} {action}");
            }
        }
    }
}
