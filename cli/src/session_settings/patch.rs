//! A patch: the settings one invocation set explicitly.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde_json::{Map, Value};

use crate::flags::Flags;

use super::spec::{redacted, spec, spec_by_name, Effect, Key, Persist, RESTORE_UNIT, SPECS};
use super::SettingsError;

/// A requested value that does not fit its setting.
#[derive(Debug, PartialEq)]
pub struct PatchInvalid {
    /// The `--json` error type to report it under.
    pub error_type: &'static str,
    pub message: String,
}

/// What an invocation asks for one setting.
#[derive(Clone, Debug, PartialEq)]
pub enum Requested {
    Set(Value),
    /// An explicit reset to the default (for example a cleared proxy bypass).
    Default,
}

/// Only what this invocation set. An absent key defers to the running value.
#[derive(Clone, Default, PartialEq)]
pub struct Patch {
    entries: BTreeMap<Key, Requested>,
    /// Relaunch the browser even when no setting changed (`--relaunch`).
    relaunch: bool,
    /// Keys whose requested value equals the running one but whose content
    /// differs (a CA file edited in place). Daemon-side only: never sent.
    changed_in_place: BTreeSet<Key>,
    /// Connection entries that came from the environment or config rather
    /// than the command line. They are session defaults: the plan applies them
    /// only to a session that has no connection target yet.
    ambient: BTreeSet<Key>,
}

/// Wire name of the forced-relaunch marker. It is not a setting, so it has no
/// row in the table.
const RELAUNCH_FIELD: &str = "relaunch";

/// Wire name of the list of ambient connection entries. Absent means every
/// entry is explicit, which is what a CLI without the field sends.
const AMBIENT_FIELD: &str = "ambient";

/// The settings an environment or config value can make ambient.
pub(super) const AMBIENT_KEYS: [Key; 4] =
    [Key::Cdp, Key::AutoConnect, Key::Provider, Key::CdpHeaders];

/// The mutually exclusive connection targets. A patch that names more than one
/// is resolved by order, so a launch envelope that names one drops the rest.
const TARGET_KEYS: [Key; 3] = [Key::Cdp, Key::AutoConnect, Key::Provider];

/// The connection targets of one invocation after the environment and config
/// defaults are resolved against the command line.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Targets {
    pub cdp: Option<String>,
    pub provider: Option<String>,
    pub auto_connect: bool,
}

/// Which targets an invocation names. A target on the command line wins and
/// drops the environment and config ones. Without one, a blank default names
/// nothing and a single default is kept, picked by precedence: cdp, then
/// auto-connect, then provider. A blank `-p ""` is kept: it resets the session.
pub fn effective_targets(flags: &Flags) -> Targets {
    let blank = |v: &String| v.trim().is_empty();
    let mut cdp = flags.cdp.clone();
    let mut provider = flags.provider.clone();
    let mut auto_connect = flags.auto_connect;
    if !flags.cli_cdp && cdp.as_ref().is_some_and(blank) {
        cdp = None;
    }
    if !flags.cli_provider && provider.as_ref().is_some_and(blank) {
        provider = None;
    }
    let explicit = flags.cli_cdp && cdp.is_some()
        || flags.cli_provider && provider.as_ref().is_some_and(|v| !blank(v))
        || flags.cli_auto_connect && auto_connect;
    if explicit {
        if !flags.cli_cdp {
            cdp = None;
        }
        if !flags.cli_provider {
            provider = None;
        }
        auto_connect &= flags.cli_auto_connect;
    } else if cdp.is_some() {
        auto_connect = false;
        if !flags.cli_provider {
            provider = None;
        }
    } else if auto_connect && !flags.cli_provider {
        provider = None;
    }
    Targets {
        cdp,
        provider,
        auto_connect,
    }
}

impl fmt::Debug for Patch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for (key, requested) in &self.entries {
            match requested {
                Requested::Set(v) => map.entry(&spec(*key).name, &redacted(*key, v)),
                Requested::Default => map.entry(&spec(*key).name, &"<default>"),
            };
        }
        if self.relaunch {
            map.entry(&RELAUNCH_FIELD, &true);
        }
        if !self.ambient.is_empty() {
            let names: Vec<&str> = self.ambient.iter().map(|k| spec(*k).name).collect();
            map.entry(&AMBIENT_FIELD, &names);
        }
        map.finish()
    }
}

impl Patch {
    /// Reads the resolved flags once per invocation. Pure.
    pub fn from_flags(flags: &Flags) -> Patch {
        let mut entries: BTreeMap<Key, Requested> = SPECS
            .iter()
            .filter_map(|s| (s.read)(flags).map(|requested| (s.key, requested)))
            .collect();
        let targets = effective_targets(flags);
        let mut ambient = BTreeSet::new();
        for key in AMBIENT_KEYS {
            let (kept, explicit) = match key {
                Key::Cdp => (targets.cdp.is_some(), flags.cli_cdp),
                Key::Provider => (targets.provider.is_some(), flags.cli_provider),
                // Headers belong to an endpoint: the plan decides whether
                // this invocation sends one.
                Key::CdpHeaders => (
                    flags.cli_cdp_headers
                        || flags.cdp_headers.as_deref().is_some_and(|v| {
                            // Defaults belong to the endpoint they name: not
                            // to a different one given with `--cdp`.
                            !v.trim().is_empty()
                                && (!flags.cli_cdp
                                    || targets
                                        .cdp
                                        .as_deref()
                                        .is_none_or(|cdp| flags.default_headers_fit(cdp)))
                        }),
                    flags.cli_cdp_headers,
                ),
                _ => (
                    targets.auto_connect || flags.no_auto_connect || flags.cli_auto_connect,
                    flags.cli_auto_connect || flags.no_auto_connect,
                ),
            };
            if !kept {
                entries.remove(&key);
            } else if !explicit && entries.contains_key(&key) {
                ambient.insert(key);
            }
        }
        Patch {
            entries,
            relaunch: flags.relaunch,
            changed_in_place: BTreeSet::new(),
            ambient,
        }
    }

    /// Whether the entry for `key` came from the environment or config.
    pub fn is_ambient(&self, key: Key) -> bool {
        self.ambient.contains(&key)
    }

    /// What a command that names its own endpoint sends: the targets from the
    /// environment or config are dropped, and the headers from there go with
    /// the endpoint it names.
    pub fn without_ambient_connection(&self) -> Patch {
        let mut patch = self.clone();
        for key in std::mem::take(&mut patch.ambient) {
            if key != Key::CdpHeaders {
                patch.entries.remove(&key);
            }
        }
        patch
    }

    /// This patch with a launch envelope layered over it. The envelope is what
    /// the command itself asked for, so it wins on a key both name, and a
    /// connection target it names displaces the other targets and the headers
    /// that belonged to them.
    pub fn with_envelope(&self, envelope: &Patch) -> Patch {
        let mut patch = self.clone();
        for key in envelope.entries.keys() {
            patch.ambient.remove(key);
        }
        patch.entries.extend(
            envelope
                .entries
                .iter()
                .map(|(key, value)| (*key, value.clone())),
        );
        patch.ambient.extend(envelope.ambient.iter().copied());
        patch.relaunch |= envelope.relaunch;
        if let Some(target) = TARGET_KEYS
            .iter()
            .copied()
            .find(|key| envelope.value(*key).is_some())
        {
            for key in TARGET_KEYS.iter().copied().filter(|key| *key != target) {
                patch.remove(key);
            }
            if target != Key::Cdp && envelope.get(Key::CdpHeaders).is_none() {
                patch.remove(Key::CdpHeaders);
            }
        }
        patch
    }

    fn retain_ambient(&mut self) {
        let entries = &self.entries;
        self.ambient.retain(|key| entries.contains_key(key));
    }

    pub fn is_noop(&self) -> bool {
        self.entries.is_empty() && !self.relaunch
    }

    /// Whether the patch resets the session's connection targets and names no
    /// other one, which is how a caller switches a session back to a local
    /// browser on purpose: `--no-auto-connect`, `--cdp ""`, `-p ""`, or the
    /// same value cleared through a command's settings. A patch that names no
    /// target at all is not a reset: it is what a command that follows a
    /// daemon restart looks like.
    pub fn clears_connection_targets(&self) -> bool {
        let mut clears = false;
        for key in TARGET_KEYS {
            if self.is_ambient(key) {
                continue;
            }
            match self.entries.get(&key) {
                Some(Requested::Default) => clears = true,
                Some(Requested::Set(value)) => {
                    let blank = match key {
                        Key::AutoConnect => value.as_bool() != Some(true),
                        _ => value.as_str().is_none_or(|target| target.trim().is_empty()),
                    };
                    if !blank {
                        return false;
                    }
                    clears = true;
                }
                None => {}
            }
        }
        clears
    }

    /// Whether the invocation asked for a relaunch regardless of changes.
    pub fn forces_relaunch(&self) -> bool {
        self.relaunch
    }

    /// Marks a key as changed even if its value equals the running one.
    pub fn mark_changed_in_place(&mut self, key: Key) {
        self.changed_in_place.insert(key);
    }

    pub fn is_changed_in_place(&self, key: Key) -> bool {
        self.changed_in_place.contains(&key)
    }

    /// Splits the restore unit (key, save policy, checks) from the rest. The
    /// unit applies once, past the policy gates; the rest keeps the patch's
    /// relaunch and ambient state.
    pub fn split_restore_unit(&self) -> (Patch, Patch) {
        let mut rest = self.clone();
        let mut unit = Patch::default();
        for key in RESTORE_UNIT {
            if let Some(requested) = rest.entries.remove(&key) {
                unit.entries.insert(key, requested);
            }
            if rest.changed_in_place.remove(&key) {
                unit.changed_in_place.insert(key);
            }
        }
        rest.retain_ambient();
        (rest, unit)
    }

    /// The patch without its launch settings and without a forced relaunch:
    /// what a command that never launches a browser can apply. The restore
    /// unit's save policy and checks are dropped too, because the caller does
    /// not know which restore key is running; see `without_launch_settings_for`.
    pub fn without_launch_settings(&self) -> Patch {
        self.without_launch_settings_inner(None)
    }

    /// Like `without_launch_settings`, for a caller that knows the running
    /// restore key. The save policy and checks stay when the patch names no
    /// restore key or the running one; a different key would put them on the
    /// wrong key, so they are dropped with it.
    pub fn without_launch_settings_for(&self, running_key: Option<&str>) -> Patch {
        self.without_launch_settings_inner(Some(running_key))
    }

    fn without_launch_settings_inner(&self, running_key: Option<Option<&str>>) -> Patch {
        let mut live = self.clone();
        live.relaunch = false;
        live.entries
            .retain(|key, _| spec(*key).effect == Effect::Live);
        let patch_key = self.value(Key::RestoreKey).and_then(Value::as_str);
        let applies_to_running_key = match (patch_key, running_key) {
            (None, Some(_)) => true,
            (Some(k), Some(running)) => running == Some(k),
            (_, None) => false,
        };
        if !applies_to_running_key {
            for key in RESTORE_UNIT {
                live.entries.remove(&key);
            }
        }
        live.retain_ambient();
        live
    }

    /// The patch without the security settings that apply at once (action
    /// policy, confirm actions): what a confirmation replay may apply, so it
    /// cannot put back a policy that changed after the command was parked.
    /// Allowed domains stay: they apply only at the launch the replay runs.
    pub fn without_live_security_settings(&self) -> Patch {
        let mut patch = self.clone();
        patch.entries.retain(|key, _| {
            let spec = spec(*key);
            !(spec.persist == Persist::Secured && spec.effect == Effect::Live)
        });
        patch
    }

    /// Drops the forced relaunch, for a command that follows one that carried it.
    pub fn clear_relaunch(&mut self) {
        self.relaunch = false;
    }

    /// Drops a key the patch would otherwise carry.
    pub fn remove(&mut self, key: Key) {
        self.entries.remove(&key);
        self.ambient.remove(&key);
    }

    pub fn get(&self, key: Key) -> Option<&Requested> {
        self.entries.get(&key)
    }

    /// The value set for `key`, if the patch sets one.
    pub fn value(&self, key: Key) -> Option<&Value> {
        match self.entries.get(&key) {
            Some(Requested::Set(v)) => Some(v),
            _ => None,
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (Key, &Requested)> {
        self.entries.iter().map(|(k, r)| (*k, r))
    }

    /// Whether every value fits its setting. The CLI calls this before it
    /// starts a daemon; the daemon applies the same rule to what it receives.
    pub fn validate(&self) -> Result<(), PatchInvalid> {
        for (key, requested) in &self.entries {
            if let Requested::Set(value) = requested {
                spec(*key)
                    .shape
                    .check(value)
                    .map_err(|(error_type, message)| PatchInvalid {
                        error_type,
                        message,
                    })?;
            }
        }
        Ok(())
    }

    /// The `settings` field of a command; `None` when there is nothing to say.
    pub fn to_wire(&self) -> Option<Value> {
        if self.is_noop() {
            return None;
        }
        let mut object: Map<String, Value> = self
            .entries
            .iter()
            .map(|(key, requested)| {
                let value = match requested {
                    Requested::Set(v) => v.clone(),
                    Requested::Default => Value::Null,
                };
                (spec(*key).name.to_string(), value)
            })
            .collect();
        if self.relaunch {
            object.insert(RELAUNCH_FIELD.to_string(), Value::Bool(true));
        }
        if !self.ambient.is_empty() {
            let names: Vec<Value> = self
                .ambient
                .iter()
                .map(|k| Value::from(spec(*k).name))
                .collect();
            object.insert(AMBIENT_FIELD.to_string(), Value::Array(names));
        }
        Some(Value::Object(object))
    }

    pub fn from_wire(wire: Option<&Value>) -> Result<Patch, SettingsError> {
        let Some(wire) = wire else {
            return Ok(Patch::default());
        };
        let object = wire.as_object().ok_or(SettingsError::NotAnObject)?;
        let mut entries = BTreeMap::new();
        let mut relaunch = false;
        let mut ambient = BTreeSet::new();
        for (name, value) in object {
            if name == AMBIENT_FIELD {
                let names = value.as_array().ok_or_else(|| {
                    SettingsError::UnknownKey(format!("{} (expected a list of names)", name))
                })?;
                for item in names {
                    let key = item
                        .as_str()
                        .and_then(spec_by_name)
                        .map(|s| s.key)
                        .filter(|key| AMBIENT_KEYS.contains(key))
                        .ok_or_else(|| SettingsError::UnknownKey(format!("{} {}", name, item)))?;
                    ambient.insert(key);
                }
                continue;
            }
            if name == RELAUNCH_FIELD {
                relaunch = value.as_bool().ok_or_else(|| {
                    SettingsError::UnknownKey(format!("{} (expected a boolean)", name))
                })?;
                continue;
            }
            let s = spec_by_name(name).ok_or_else(|| SettingsError::UnknownKey(name.clone()))?;
            let requested = if value.is_null() {
                if s.persist == Persist::Secured {
                    // Containment is never cleared by a bare null; a reset
                    // needs an explicit flag.
                    return Err(SettingsError::Invalid(
                        s.key,
                        "a security setting cannot be cleared this way".to_string(),
                    ));
                }
                Requested::Default
            } else {
                s.shape
                    .check(value)
                    .map_err(|(_, why)| SettingsError::Invalid(s.key, why))?;
                Requested::Set(value.clone())
            };
            entries.insert(s.key, requested);
        }
        let mut patch = Patch {
            entries,
            relaunch,
            changed_in_place: BTreeSet::new(),
            ambient,
        };
        patch.retain_ambient();
        Ok(patch)
    }

    /// A patch that sets the given keys. Used for tests and for translating
    /// a daemon-side launch command.
    pub fn from_entries(entries: impl IntoIterator<Item = (Key, Requested)>) -> Patch {
        Patch {
            entries: entries.into_iter().collect(),
            relaunch: false,
            changed_in_place: BTreeSet::new(),
            ambient: BTreeSet::new(),
        }
    }
}
