//! The recorder: what a `--capture flow` session keeps of the commands it runs.

use std::collections::HashMap;

use serde_json::{json, Value};

use super::{
    build_flow, carries_secret, classify_header, describe_command, dropped_name,
    may_become_candidate, save_start_url, write_flow, HeaderClass, HostPolicy, SaveInput,
};
use crate::native::actions::HarEntry;
use crate::native::element::RefMap;
use crate::native::interaction::{
    is_non_printable_control_key, key_modifier_bit, modified_key_info, parse_key_chord,
};

/// Values `--capture` accepts.
pub const CAPTURE_MODES: &[&str] = &["flow"];

/// Most writes a recording notes that it keeps no request for. Nothing on the
/// page bounds them: a page that posts to its own origin on a timer sends one
/// per tick with no user action, and every one of them is a write a flow
/// distils into its write list. The list stops at the same size as a passive
/// recording's requests, and the recording then counts as overflowing, so
/// nothing is saved from it.
const MAX_UNKEPT_WRITES: usize = 200;

/// Total URL bytes the noted writes keep. A single long URL (a page that posts
/// its whole state back as a query string) must not fill memory either.
const MAX_UNKEPT_WRITE_URL_BYTES: usize = 256 * 1024;

/// Check a `--capture` value list; only `flow` is supported.
pub fn parse_capture(values: &[String]) -> Result<(), String> {
    for v in values {
        if !CAPTURE_MODES.contains(&v.as_str()) {
            return Err(format!(
                "unknown --capture value '{}'. Supported: {}",
                v,
                CAPTURE_MODES.join(", ")
            ));
        }
    }
    Ok(())
}

/// What a save needs besides the recording.
pub struct SaveArgs<'a> {
    pub name: &'a str,
    pub from: Option<u64>,
    pub to: Option<u64>,
    pub description: Option<&'a str>,
    pub params: &'a [(String, String)],
    pub output: Option<&'a str>,
    pub entries: &'a [HarEntry],
    /// The page shows a password field at save time.
    pub login_wall: bool,
    /// See `SaveInput::local_names`.
    pub local_names: &'a [(String, super::net::Reach)],
}

/// What the recorder knows about a command besides its arguments.
#[derive(Clone, Default)]
pub struct StepMeta {
    pub(super) ok: bool,
    /// Page URL before the command ran.
    pub(super) from_url: Option<String>,
    /// Page URL after the command finished.
    pub(super) url: Option<String>,
}

/// Commands and request tags recorded while the session runs with
/// `--capture flow`.
#[derive(Default)]
pub struct FlowRecorder {
    capturing: bool,
    /// Recording passively: commands are kept for a flow distilled on `close`,
    /// but the session is not capturing in the `--capture flow` sense.
    passive: bool,
    suspended: bool,
    pub(super) commands: Vec<(u64, Value)>,
    pub(super) meta: HashMap<u64, StepMeta>,
    /// HAR request ids whose response carried a `Set-Cookie` header (observed
    /// via CDP `Network.responseReceivedExtraInfo`, which Chrome uses instead
    /// of putting `Set-Cookie` in `Network.responseReceived`). Only the id is
    /// recorded; cookie values are never kept.
    pub(crate) set_cookie_requests: std::collections::HashSet<String>,
    /// HAR request id to the sequence number of the command that was
    /// running when the request started.
    pub(super) request_tags: HashMap<String, u64>,
    /// When each command began (epoch seconds) and the step it recorded, or
    /// none for a command that is not recorded. A request belongs to the last
    /// window that began before it started.
    windows: Vec<(f64, Option<u64>)>,
    /// A paste whose value is read once the command has finished.
    pub(super) paste_pending: Option<u64>,
    /// Steps that put a value of unknown content into a secret field.
    pub(super) unknown_secret_seqs: Vec<u64>,
    /// Keys pressed so far in the secret field that has focus.
    key_buffer: String,
    /// The last entry of `secrets` is the current `key_buffer`.
    key_active: bool,
    /// Modifier bitmask held by the daemon from `keydown`.
    held_modifiers: i32,
    /// A typed step saved as a param before its field could be read.
    pub(super) needs_traits: Option<u64>,
    /// Sequence number the command being executed was recorded under.
    pub(super) begun: Option<u64>,
    /// Values typed into secret fields, kept in memory only, so save can
    /// drop any captured request that carries one.
    pub(super) secrets: Vec<String>,
    /// Whether a step a passive recording counts as a user action has run, so
    /// `open` and `snapshot` alone never produce a flow.
    pub(super) interactive: bool,
    /// The tab's URL when capture began, for flows that start on an open page.
    pub(super) page_url: Option<String>,
    /// Values typed into fields that are not secrets, as (param name, value, seq).
    pub(super) typed: Vec<(String, String, u64)>,
    /// Writes a passive recording keeps no request for, as (seq, method, url):
    /// a native form POST, a beacon, a request to another origin. A passive
    /// recording keeps only the first-party JSON calls a flow replays, so
    /// without these a flow distilled from the session would replay the step
    /// that sends the write without listing it, and no approval would cover it.
    pub(super) unkept_writes: Vec<(u64, String, String)>,
    /// Bytes of the URLs in `unkept_writes`, held to
    /// [`MAX_UNKEPT_WRITE_URL_BYTES`].
    unkept_write_bytes: usize,
    /// The step span `(first, last)` of writes [`MAX_UNKEPT_WRITES`] or the
    /// URL budget refused, so a save covering any dropped write knows the
    /// recording is incomplete.
    unkept_overflow: Option<(u64, u64)>,
    /// Peer addresses observed on responses during recording (including
    /// `Document` navigations not kept in `passive_entries`), as
    /// `(seq, host, port, addr)`, bounded by [`MAX_UNKEPT_WRITES`].
    peer_addrs: Vec<(u64, String, u16, std::net::SocketAddr)>,
    /// Sequence number of the last step covered by a save.
    pub(super) last_save_seq: u64,
    /// Flows saved during this session, as (origin, name).
    pub(super) saved: Vec<(String, String)>,
    next_seq: u64,
}

impl FlowRecorder {
    pub fn active(&self) -> bool {
        self.capturing
    }

    /// Whether commands are recorded for a flow distilled on `close`.
    pub fn passive(&self) -> bool {
        self.passive
    }

    /// Whether a passive step is begun later, once every gate of the command
    /// has passed, so a refused command is never recorded.
    pub fn defers_step(&self, action: &str) -> bool {
        self.passive && !self.capturing && !self.suspended && is_recordable(action)
    }

    /// Whether a passive recording has a user action to build a flow around.
    pub fn has_interactive_step(&self) -> bool {
        self.interactive
    }

    /// Whether the session typed or pasted into a field that keeps a password,
    /// so no flow may be distilled from it.
    pub fn touched_secret(&self) -> bool {
        !self.secrets.is_empty() || !self.unknown_secret_seqs.is_empty()
    }

    /// The commands recorded so far, which a distilled flow ranges over.
    pub fn commands(&self) -> &[(u64, Value)] {
        &self.commands
    }

    /// Whether the unkept write inventory dropped a write at or after `from`.
    pub(super) fn has_unkept_overflow(&self, from: u64) -> bool {
        self.unkept_overflow.is_some_and(|(_, last)| last >= from)
    }

    /// Note that a captured response carried a `Set-Cookie` header without
    /// storing its value. Bounded to match HAR entry retention so sustained
    /// traffic cannot grow this set without limit.
    pub fn note_set_cookie(&mut self, request_id: &str, max_entries: usize) {
        if (self.capturing || self.passive)
            && !request_id.is_empty()
            && self.set_cookie_requests.len() < max_entries
        {
            self.set_cookie_requests.insert(request_id.to_string());
        }
    }

    /// The step the command being executed was recorded under, if it began one.
    pub fn begun(&self) -> Option<u64> {
        self.begun
    }

    // The interface the daemon uses: begin, tag, end, steps, save.

    /// A command starts: take over from the command that is running, if any.
    pub fn enter(&mut self) -> Option<u64> {
        self.begun.take()
    }

    /// The command that just finished, and hand back to the outer one.
    pub fn exit(&mut self, outer: Option<u64>) -> Option<u64> {
        std::mem::replace(&mut self.begun, outer)
    }

    /// Whether a command would be recorded, so the caller reads the page
    /// only when the recorder will use it. Passive recording reads nothing up
    /// front: an unread field is checked once its step has run.
    pub fn wants_context(&self, action: &str) -> bool {
        self.capturing && !self.suspended && is_recordable(action)
    }

    /// Record a command and return its step number, or note that a command
    /// that is not recorded has started so its requests belong to no step.
    pub fn begin(
        &mut self,
        action: &str,
        cmd: &Value,
        refs: &RefMap,
        from_url: Option<String>,
        traits: Option<&FieldTraits>,
        held_modifiers: i32,
    ) -> Option<u64> {
        self.held_modifiers = held_modifiers;
        if self.records(action) {
            let stable = stable_command(action, cmd, refs);
            self.begin_command(action, &stable, from_url, traits)
        } else {
            if self.active() || self.passive {
                self.untag_current();
            }
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn key_buffer(&self) -> &str {
        &self.key_buffer
    }

    /// What the page must be asked after a command: the focused field's
    /// value (a paste) and its traits (a typed step whose field was unknown).
    pub fn after_reads(&self, seq: u64) -> (bool, bool) {
        (
            self.paste_pending == Some(seq),
            self.needs_traits == Some(seq),
        )
    }

    /// A command finished.
    pub fn end(
        &mut self,
        seq: u64,
        ok: bool,
        url: Option<String>,
        field_value: Option<String>,
        field_traits: Option<FieldTraits>,
    ) {
        if self.paste_pending == Some(seq) {
            self.resolve_paste(seq, field_value);
        }
        if self.needs_traits == Some(seq) {
            match field_traits {
                Some(traits) => self.redact_if_secret(seq, &traits),
                // A passive recording never read the field beforehand, so a
                // field it could not read after the step may have kept a
                // password. It fails closed: the step is unknown, and no flow
                // is distilled from the session.
                None if self.passive => {
                    self.needs_traits = None;
                    self.unknown_secret_seqs.push(seq);
                }
                None => {}
            }
        }
        self.finish_command(seq, ok, url);
    }

    /// The recorded steps, as `flow steps` shows them.
    pub fn steps(&self) -> Value {
        let steps: Vec<Value> = self
            .commands
            .iter()
            .map(|(seq, c)| {
                json!({
                    "seq": seq,
                    "command": super::describe_command(c),
                    "url": self.meta.get(seq).and_then(|m| m.url.clone()),
                    "requests": self.request_tags.values().filter(|s| *s == seq).count(),
                    "ok": self.is_ok(*seq),
                    "saved": *seq <= self.last_save_seq,
                })
            })
            .collect();
        json!({
            "steps": steps,
            "lastSave": self.last_save_seq,
            "unsaved": self.unsaved_steps(),
        })
    }

    /// Flows saved during this session, as (origin, name).
    pub fn saved(&self) -> &[(String, String)] {
        &self.saved
    }

    /// Save a range of the recording as a flow and write it. Capture goes on.
    pub fn save(&mut self, args: SaveArgs<'_>) -> Result<Value, String> {
        let (first, last) = self.resolve_range(args.from, args.to)?;
        // A step in this range sent a write the list had no room for, so the
        // flow would send a write it does not list: nothing is saved.
        if self
            .unkept_overflow
            .is_some_and(|(min_seq, max_seq)| min_seq <= last && max_seq >= first)
        {
            return Err(format!(
                "the recording sent more than {MAX_UNKEPT_WRITES} writes a flow can list, \
                 or a write with a URL longer than the record keeps, so it dropped some; \
                 nothing was saved. Save a shorter range"
            ));
        }
        let commands: Vec<(u64, Value)> = self
            .commands
            .iter()
            .filter(|(seq, _)| *seq >= first && *seq <= last)
            .cloned()
            .collect();
        let (flow, mut report) = build_flow(SaveInput {
            name: args.name,
            recorder: self,
            commands: &commands,
            description: args.description,
            entries: args.entries,
            params: args.params,
            output: args.output,
            created_at: chrono::Utc::now().to_rfc3339(),
            login_wall: args.login_wall,
            local_names: args.local_names,
        })?;
        let path = write_flow(&flow)?;
        self.mark_saved(last);
        self.saved
            .push((flow.origin.clone(), args.name.to_string()));
        report["path"] = json!(path.to_string_lossy());
        report["from"] = json!(first);
        report["to"] = json!(last);
        Ok(report)
    }

    pub fn begin_capture(&mut self, page_url: Option<String>) {
        *self = FlowRecorder {
            capturing: true,
            page_url,
            ..FlowRecorder::default()
        };
    }

    /// Start recording passively: the steps are kept for a flow distilled when
    /// the session closes, and nothing is reported as a capture.
    pub fn begin_passive(&mut self, page_url: Option<String>) {
        *self = FlowRecorder {
            passive: true,
            page_url,
            ..FlowRecorder::default()
        };
    }

    /// Stop recording and report the steps no save covers.
    pub fn end_capture(&mut self) -> usize {
        let unsaved = self.unsaved_steps();
        *self = FlowRecorder::default();
        unsaved
    }

    /// Stop recording passively, discarding what only a distilled flow used.
    pub fn end_passive(&mut self) {
        *self = FlowRecorder::default();
    }

    pub(super) fn unsaved_steps(&self) -> usize {
        self.commands
            .iter()
            .filter(|(seq, _)| *seq > self.last_save_seq)
            .count()
    }

    /// Commands run by a replay are not part of the recording.
    pub fn set_suspended(&mut self, suspended: bool) {
        if suspended && !self.suspended {
            self.windows.push((now(), None));
        }
        self.suspended = suspended;
    }

    /// Record a command and return its sequence number. The step counts as
    /// failed until `finish_command` says otherwise.
    pub fn records(&self, action: &str) -> bool {
        (self.active() || self.passive) && !self.suspended && is_recordable(action)
    }

    pub(super) fn begin_command(
        &mut self,
        action: &str,
        cmd: &Value,
        from_url: Option<String>,
        traits: Option<&FieldTraits>,
    ) -> Option<u64> {
        self.begin_command_at(now(), action, cmd, from_url, traits)
    }

    pub(super) fn begin_command_at(
        &mut self,
        at: f64,
        action: &str,
        cmd: &Value,
        from_url: Option<String>,
        traits: Option<&FieldTraits>,
    ) -> Option<u64> {
        if !(self.active() || self.passive) || self.suspended || !is_recordable(action) {
            return None;
        }
        self.next_seq += 1;
        let mut recorded = cmd.clone();
        if let Some(obj) = recorded.as_object_mut() {
            obj.remove("id");
            obj.retain(|k, _| !crate::native::actions::ENVELOPE_KEYS.contains(&k.as_str()));
        }
        let raw_key = is_raw_key_event(action, &recorded);
        let is_key = raw_key || matches!(action, "press" | "keydown" | "keyup");
        if !is_key {
            self.reset_keys();
        }
        self.secrets.extend(redact_headers(&mut recorded));
        if raw_key {
            self.record_raw_key(action, &mut recorded, traits);
        } else if let Some(secret) = redact_secret(&mut recorded, traits) {
            self.secrets.push(secret);
        } else if is_key {
            self.record_key(action, &mut recorded, traits);
        } else if action == "clipboard" {
            self.record_clipboard(&mut recorded, traits);
        } else if let Some(field) = typed_field(&recorded) {
            self.keep_typed_as_param(&mut recorded, field, traits);
        }
        // A passive recording reads no field before the step runs, so a step
        // that puts characters into whatever has focus cannot tell a password
        // from any other field. It fails closed instead of saving a flow that
        // would replay the keystrokes.
        if self.passive && traits.is_none() && writes_an_unread_field(action, &recorded) {
            self.unknown_secret_seqs.push(self.next_seq);
        }
        self.commands.push((self.next_seq, recorded));
        if is_interactive(action) {
            self.interactive = true;
        }
        self.meta.insert(
            self.next_seq,
            StepMeta {
                ok: false,
                from_url,
                url: None,
            },
        );
        self.windows.push((at, Some(self.next_seq)));
        self.begun = Some(self.next_seq);
        Some(self.next_seq)
    }

    /// A value typed into an ordinary field is saved as a param, so the flow
    /// file carries a placeholder in the step and the value only as the
    /// param's recorded example.
    fn keep_typed_as_param(&mut self, cmd: &mut Value, field: &str, traits: Option<&FieldTraits>) {
        let Some(value) = cmd[field]
            .as_str()
            .filter(|v| !v.is_empty())
            .map(String::from)
        else {
            return;
        };
        let name = match self.typed.iter().find(|(_, v, _)| *v == value) {
            Some((name, _, _)) => name.clone(),
            None => {
                let taken: Vec<String> = self.typed.iter().map(|(n, _, _)| n.clone()).collect();
                typed_param_name(traits, &taken)
            }
        };
        if traits.is_none() {
            self.needs_traits = Some(self.next_seq);
        }
        self.typed.push((name.clone(), value, self.next_seq));
        cmd[field] = json!(format!("{{{{{}}}}}", name));
    }

    /// A typed command whose field could not be read beforehand: once it has
    /// run, the focused element says whether it was a secret.
    pub(super) fn redact_if_secret(&mut self, seq: u64, traits: &FieldTraits) {
        if self.needs_traits != Some(seq) {
            return;
        }
        self.needs_traits = None;
        let Some(i) = self.commands.iter().position(|(s, _)| *s == seq) else {
            return;
        };
        let Some(field) = typed_field(&self.commands[i].1) else {
            return;
        };
        if !traits.looks_secret() {
            self.name_typed_param(seq, field, traits);
            return;
        }
        let Some(pos) = self.typed.iter().position(|(_, _, s)| *s == seq) else {
            return;
        };
        let (_, value, _) = self.typed.remove(pos);
        let cmd = &mut self.commands[i].1;
        cmd[field] = json!(REDACTED);
        cmd["redacted"] = json!(true);
        if !value.is_empty() {
            self.secrets.push(value);
        }
    }

    /// A field read only after its step ran still names the param it left, so a
    /// flow asks for `search` rather than the placeholder a nameless step gets.
    fn name_typed_param(&mut self, seq: u64, field: &str, traits: &FieldTraits) {
        let Some(pos) = self.typed.iter().position(|(_, _, s)| *s == seq) else {
            return;
        };
        let taken: Vec<String> = self
            .typed
            .iter()
            .enumerate()
            .filter(|(at, _)| *at != pos)
            .map(|(_, (name, _, _))| name.clone())
            .collect();
        let name = typed_param_name(Some(traits), &taken);
        let previous = std::mem::replace(&mut self.typed[pos].0, name.clone());
        if previous == name {
            return;
        }
        let Some(i) = self.commands.iter().position(|(s, _)| *s == seq) else {
            return;
        };
        let cmd = &mut self.commands[i].1;
        let placeholder = format!("{{{{{}}}}}", previous);
        if cmd[field].as_str() == Some(placeholder.as_str()) {
            cmd[field] = json!(format!("{{{{{}}}}}", name));
        }
    }

    pub(super) fn finish_command(&mut self, seq: u64, ok: bool, url: Option<String>) {
        if let Some(m) = self.meta.get_mut(&seq) {
            m.ok = ok;
            m.url = url;
        }
    }

    /// A request started at `started_at` (epoch seconds). It belongs to the
    /// command that was running then, not the one running when the event
    /// was read, so a response that lands late keeps its step. Returns whether
    /// a recorded step window matched `started_at`.
    pub fn tag(&mut self, request_id: &str, started_at: f64) -> bool {
        if let Some(seq) = self.window_seq(started_at) {
            self.request_tags.insert(request_id.to_string(), seq);
            true
        } else {
            false
        }
    }

    fn record_unkept_overflow(&mut self, seq: u64) {
        self.unkept_overflow = Some(match self.unkept_overflow {
            Some((first, last)) => (first.min(seq), last.max(seq)),
            None => (seq, seq),
        });
    }

    /// The step whose window was running at `started_at` (epoch seconds), or
    /// none for a request a command that is not recorded started.
    fn window_seq(&self, started_at: f64) -> Option<u64> {
        let started_at = if started_at > 0.0 { started_at } else { now() };
        self.windows
            .iter()
            .rev()
            .find(|(begin, _)| *begin <= started_at)
            .and_then(|(_, seq)| *seq)
    }

    /// Note a write a passive recording keeps no request for, under the step
    /// that sent it, so the flow built from the session lists it as a write.
    /// A form a click submits, a beacon, or a write to another origin leaves no
    /// entry of its own, and replaying the recorded command sends it again: the
    /// flow has to carry the write, or the step goes out unapproved.
    ///
    /// The list is bounded by [`MAX_UNKEPT_WRITES`] and
    /// [`MAX_UNKEPT_WRITE_URL_BYTES`], because a page can send writes without
    /// a user action. A write the bound refuses is not noted: the recording
    /// counts as overflowing instead, and the caller saves nothing from it.
    /// Returns whether the bound refused this write.
    pub fn note_unkept_write(&mut self, started_at: f64, method: &str, url: &str) -> bool {
        if !(self.active() || self.passive) || self.suspended {
            return false;
        }
        let Some(seq) = self.window_seq(started_at) else {
            if let Some((last_seq, _)) = self.commands.last() {
                self.record_unkept_overflow(*last_seq);
                return true;
            }
            return false;
        };
        if self.unkept_writes.len() >= MAX_UNKEPT_WRITES
            || self.unkept_write_bytes + url.len() > MAX_UNKEPT_WRITE_URL_BYTES
        {
            self.record_unkept_overflow(seq);
            return true;
        }
        self.unkept_write_bytes += url.len();
        self.unkept_writes
            .push((seq, method.to_string(), url.to_string()));
        false
    }

    /// The writes this recording keeps no request for, as (seq, method, url).
    pub fn unkept_writes(&self) -> &[(u64, String, String)] {
        &self.unkept_writes
    }

    #[cfg(test)]
    pub(super) fn tag_now(&mut self, request_id: &str) {
        self.tag(request_id, now());
    }

    /// Note the peer address Chrome connected to for `url` so passive
    /// recordings retain network-locality evidence even for `Document`
    /// responses that are not kept in `passive_entries`. Returns whether the
    /// bounded peer-address table overflowed.
    pub fn note_peer_addr(
        &mut self,
        request_id: Option<&str>,
        started_at: f64,
        url: &str,
        addr: std::net::SocketAddr,
    ) -> bool {
        if !(self.active() || self.passive) || self.suspended {
            return false;
        }
        let Ok(parsed) = url::Url::parse(url) else {
            return false;
        };
        let Some(url::Host::Domain(host)) = parsed.host() else {
            return false;
        };
        let Some(port) = parsed.port_or_known_default() else {
            return false;
        };
        let Some(seq) = request_id
            .and_then(|id| self.request_tags.get(id).copied())
            .or_else(|| self.window_seq(started_at))
            .or_else(|| self.commands.last().map(|(s, _)| *s))
        else {
            return false;
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if self
            .peer_addrs
            .iter()
            .any(|(s, h, p, a)| *s == seq && *p == port && *a == addr && h == &host)
        {
            return false;
        }
        if self.peer_addrs.len() >= MAX_UNKEPT_WRITES {
            return true;
        }
        self.peer_addrs.push((seq, host, port, addr));
        false
    }

    /// The start host of a save, when named by a domain, its port, and the
    /// addresses the browser reached it at in the steps the save covers.
    pub fn start_host_addresses(
        &self,
        from: Option<u64>,
        to: Option<u64>,
        entries: &[HarEntry],
    ) -> Option<(String, u16, Vec<std::net::SocketAddr>)> {
        let (first, last) = self.resolve_range(from, to).ok()?;
        let commands: Vec<(u64, Value)> = self
            .commands
            .iter()
            .filter(|(seq, _)| *seq >= first && *seq <= last)
            .cloned()
            .collect();
        let start = super::save_start_url(&commands, self)?;
        let start = url::Url::parse(&start).ok()?;
        let Some(url::Host::Domain(host)) = start.host() else {
            return None;
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let port = start.port_or_known_default()?;
        let mut addrs: Vec<std::net::SocketAddr> = entries
            .iter()
            .filter(|e| {
                self.request_tags
                    .get(&e.request_id)
                    .is_some_and(|seq| *seq >= first && *seq <= last)
            })
            .filter(|e| {
                url::Url::parse(&e.url).ok().is_some_and(|u| {
                    u.host_str()
                        .is_some_and(|h| h.trim_end_matches('.').eq_ignore_ascii_case(&host))
                        && u.port_or_known_default() == Some(port)
                })
            })
            .filter_map(|e| e.remote_addr)
            .collect();
        for (seq, h, p, addr) in &self.peer_addrs {
            if *seq >= first && *seq <= last && *p == port && h == &host && !addrs.contains(addr) {
                addrs.push(*addr);
            }
        }
        Some((host, port, addrs))
    }

    /// The first and last step a save covers. Without `from` the save
    /// starts at the last navigation after the previous save.
    pub(super) fn resolve_range(
        &self,
        from: Option<u64>,
        to: Option<u64>,
    ) -> Result<(u64, u64), String> {
        let last = self.next_seq;
        if last == 0 {
            return Err("nothing recorded yet; run commands first, then `flow save`".to_string());
        }
        let to = to.unwrap_or(last);
        if to == 0 || to > last {
            return Err(format!(
                "--to {} is outside the recorded steps (1-{})",
                to, last
            ));
        }
        let from = from.unwrap_or_else(|| {
            self.commands
                .iter()
                .rev()
                .filter(|(seq, c)| {
                    *seq <= to
                        && *seq > self.last_save_seq
                        && c.get("action").and_then(|a| a.as_str()) == Some("navigate")
                })
                .map(|(seq, _)| *seq)
                .next()
                .unwrap_or(self.last_save_seq + 1)
        });
        if from == 0 || from > to {
            return Err(format!(
                "no recorded steps from {} to {}; run `flow steps` to see them",
                from, to
            ));
        }
        Ok((from, to))
    }

    /// A gap for each request that could become a flow request, tagged to a
    /// step in the range, that has not finished loading, so its response body
    /// is not on the entry yet. Third-party, telemetry and streaming requests
    /// never count. The gap names the step that started the request and the
    /// request by method and path, with a secret hidden as a dropped request is.
    pub fn loading_gaps(
        &self,
        from: Option<u64>,
        to: Option<u64>,
        entries: &[HarEntry],
    ) -> Vec<Value> {
        self.gaps_of_loading(from, to, entries, None)
    }

    /// Whether a request of the range is still loading and worth waiting
    /// on: one the last step started that has no response yet, or one whose
    /// body is still arriving (not `stalled`).
    pub fn awaiting_response(
        &self,
        from: Option<u64>,
        to: Option<u64>,
        entries: &[HarEntry],
        stalled: &dyn Fn(&HarEntry) -> bool,
    ) -> bool {
        !self
            .gaps_of_loading(from, to, entries, Some(stalled))
            .is_empty()
    }

    fn gaps_of_loading(
        &self,
        from: Option<u64>,
        to: Option<u64>,
        entries: &[HarEntry],
        stalled: Option<&dyn Fn(&HarEntry) -> bool>,
    ) -> Vec<Value> {
        let Ok((first, last)) = self.resolve_range(from, to) else {
            return Vec::new();
        };
        let commands: Vec<(u64, Value)> = self
            .commands
            .iter()
            .filter(|(seq, _)| *seq >= first && *seq <= last)
            .cloned()
            .collect();
        let Some(start) = save_start_url(&commands, self) else {
            return Vec::new();
        };
        let policy = HostPolicy::from_start(&start);
        entries
            .iter()
            .filter(|e| e.loading_finished_timestamp.is_none() && may_become_candidate(e, &policy))
            .filter(|e| match stalled {
                None => true,
                // A request with no answer yet is waited on only if the last
                // step started it; one from an earlier step outlived the
                // steps after it, as a long poll does.
                Some(_) if e.status.is_none() => {
                    self.request_tags.get(&e.request_id) == Some(&last)
                }
                Some(s) => !s(e),
            })
            .filter_map(|e| {
                let seq = *self.request_tags.get(&e.request_id)?;
                let index = commands.iter().position(|(s, _)| *s == seq)?;
                let known = carries_secret(e, &self.secrets);
                let label = if known || self.unknown_secret_seqs.contains(&seq) {
                    dropped_name(e, &self.secrets, known)
                } else {
                    let path = url::Url::parse(&e.url)
                        .map(|u| u.path().to_string())
                        .unwrap_or_else(|_| e.url.clone());
                    format!("{} {}", e.method, path)
                };
                Some(json!({
                    "step": index + 1,
                    "command": describe_command(&commands[index].1),
                    "reason": format!("still loading at save: {label}"),
                }))
            })
            .collect()
    }

    /// A command that is not recorded starts: requests it sends belong to no
    /// step, so a later save does not keep them.
    pub(super) fn untag_current(&mut self) {
        self.windows.push((now(), None));
        self.reset_keys();
    }

    pub fn add_secret(&mut self, value: &str) {
        if !value.is_empty() && !self.secrets.iter().any(|s| s == value) {
            self.secrets.push(value.to_string());
        }
    }

    fn reset_keys(&mut self) {
        self.key_buffer.clear();
        self.key_active = false;
    }

    fn set_key_buffer(&mut self, buffer: String) {
        if self.key_active {
            self.secrets.pop();
        }
        self.key_buffer = buffer;
        self.key_active = !self.key_buffer.is_empty();
        if self.key_active {
            self.secrets.push(self.key_buffer.clone());
        }
    }

    /// A key sent to a secret field is part of a secret: it is redacted from
    /// the step and joined to the keys before it, so a request carrying the
    /// whole value is dropped at save.
    fn record_key(&mut self, action: &str, cmd: &mut Value, traits: Option<&FieldTraits>) {
        if action != "press" && cmd["key"].as_str().and_then(key_modifier_bit).is_some() {
            return;
        }
        if !traits.is_some_and(FieldTraits::looks_secret) {
            self.reset_keys();
            return;
        }
        let Some(key) = cmd["key"].as_str().map(String::from) else {
            return;
        };
        let (actual_key, chord_mods) = parse_key_chord(&key);
        let effective_mods = chord_mods.unwrap_or(0) | self.held_modifiers;
        let mods_opt = (effective_mods != 0).then_some(effective_mods);
        let (resolved_key, _, _, _, _) = modified_key_info(&actual_key, mods_opt);
        let plain = effective_mods & (1 | 2 | 4) == 0;
        let shift = effective_mods & 8 != 0;
        let paste = ((effective_mods & (2 | 4) != 0) && resolved_key.eq_ignore_ascii_case("v"))
            || (shift && resolved_key.eq_ignore_ascii_case("insert"));
        if plain && resolved_key.chars().count() == 1 {
            if action != "keyup" {
                let mut buffer = self.key_buffer.clone();
                buffer.push_str(&resolved_key);
                self.set_key_buffer(buffer);
            }
            cmd["key"] = json!(REDACTED);
            cmd["redacted"] = json!(true);
        } else if plain && resolved_key == "Backspace" {
            if action != "keyup" {
                let mut buffer = self.key_buffer.clone();
                buffer.pop();
                self.set_key_buffer(buffer);
            }
        } else if paste {
            // The pasted value is unknown, so the step is redacted and the
            // requests it tagged are not saved.
            if action != "keyup" {
                self.unknown_secret_seqs.push(self.next_seq);
                self.paste_pending = Some(self.next_seq);
                self.reset_keys();
            }
            cmd["key"] = json!(REDACTED);
            cmd["redacted"] = json!(true);
        } else if is_non_printable_control_key(&resolved_key)
            || key_modifier_bit(&actual_key).is_some()
        {
            if action != "keyup" {
                self.reset_keys();
            }
        } else {
            if action != "keyup" {
                self.reset_keys();
            }
            cmd["key"] = json!(REDACTED);
            cmd["redacted"] = json!(true);
        }
    }

    /// A raw key event (`keyboard` without a text subaction, or
    /// `input_keyboard`) sent to a secret field is redacted like a `press`:
    /// its `key`, `code` and `text` are not stored, and the character it
    /// inserts joins the keys before it so a request carrying the whole value
    /// is dropped at save. An event whose effect cannot be told fails closed:
    /// the step's requests are not saved.
    fn record_raw_key(&mut self, action: &str, cmd: &mut Value, traits: Option<&FieldTraits>) {
        let key = cmd["key"].as_str().unwrap_or("").to_string();
        let text = cmd["text"].as_str().unwrap_or("").to_string();
        if text.is_empty() && key_modifier_bit(&key).is_some() {
            return;
        }
        if !traits.is_some_and(FieldTraits::looks_secret) {
            self.reset_keys();
            return;
        }
        let event_field = if action == "input_keyboard" {
            "type"
        } else {
            "eventType"
        };
        let event = cmd[event_field].as_str().unwrap_or("keyDown");
        let inserts = matches!(event, "keyDown" | "char");
        let mods = cmd["modifiers"].as_i64().unwrap_or(0) as i32 | self.held_modifiers;
        let shortcut = mods & (1 | 2 | 4) != 0;
        let control = text.is_empty() && is_non_printable_control_key(&key);
        if inserts {
            if shortcut || (mods & 8 != 0 && key.eq_ignore_ascii_case("insert")) {
                // A shortcut may paste or edit the value in ways the recorder
                // cannot follow.
                self.unknown_secret_seqs.push(self.next_seq);
                if key.eq_ignore_ascii_case("v") || key.eq_ignore_ascii_case("insert") {
                    self.paste_pending = Some(self.next_seq);
                }
                self.reset_keys();
            } else if !text.is_empty() {
                let mut buffer = self.key_buffer.clone();
                buffer.push_str(&text);
                self.set_key_buffer(buffer);
            } else if key == "Backspace" {
                let mut buffer = self.key_buffer.clone();
                buffer.pop();
                self.set_key_buffer(buffer);
            } else if control {
                self.reset_keys();
            } else if event == "keyDown" && key.chars().count() == 1 {
                let mut buffer = self.key_buffer.clone();
                buffer.push_str(&key);
                self.set_key_buffer(buffer);
            } else {
                self.unknown_secret_seqs.push(self.next_seq);
                self.reset_keys();
            }
        }
        if control && !shortcut {
            return;
        }
        let mut redacted = false;
        for field in ["key", "code", "text", "unmodifiedText", "keyIdentifier"] {
            if cmd[field].is_string() {
                cmd[field] = json!(REDACTED);
                redacted = true;
            }
        }
        if redacted {
            cmd["redacted"] = json!(true);
        }
    }

    /// `clipboard write` text is a secret; a `clipboard paste` into a secret
    /// field puts an unknown value there.
    fn record_clipboard(&mut self, cmd: &mut Value, traits: Option<&FieldTraits>) {
        match cmd["operation"].as_str() {
            Some("write") => {
                if let Some(text) = cmd["text"].as_str().map(String::from) {
                    cmd["text"] = json!(REDACTED);
                    cmd["redacted"] = json!(true);
                    self.add_secret(&text);
                }
            }
            Some("paste") if traits.is_some_and(FieldTraits::looks_secret) => {
                cmd["redacted"] = json!(true);
                self.unknown_secret_seqs.push(self.next_seq);
                self.paste_pending = Some(self.next_seq);
                self.reset_keys();
            }
            _ => {}
        }
    }

    /// The paste step has finished: the field's value, read from the page,
    /// becomes a secret in full (any typed prefix included) and later keys
    /// extend it. When the value cannot be read the step stays unknown and
    /// the requests it tagged are dropped.
    pub(super) fn resolve_paste(&mut self, seq: u64, value: Option<String>) {
        if self.paste_pending != Some(seq) {
            return;
        }
        self.paste_pending = None;
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            self.unknown_secret_seqs.retain(|s| *s != seq);
            self.reset_keys();
            self.set_key_buffer(value);
        }
    }

    pub(super) fn mark_saved(&mut self, last: u64) {
        self.last_save_seq = self.last_save_seq.max(last);
    }

    pub(super) fn is_ok(&self, seq: u64) -> bool {
        self.meta.get(&seq).is_some_and(|m| m.ok)
    }
}

/// What the page says about the field a command types into.
#[derive(Clone, Default, Debug)]
pub struct FieldTraits {
    /// The `type` property: `password`, `text`, `email`, ...
    pub input_type: String,
    /// The `autocomplete` attribute.
    pub autocomplete: String,
    /// Name, id, aria-label, aria-labelledby text, placeholder, title, test id
    /// and label text, space separated.
    pub hint: String,
    /// Focus sits in a frame or shadow root the page cannot read into, so the
    /// field that receives the keys is unknown and counts as a secret.
    pub opaque: bool,
}

impl FieldTraits {
    pub fn from_value(v: &Value) -> FieldTraits {
        let text = |k: &str| v[k].as_str().unwrap_or("").to_string();
        FieldTraits {
            input_type: text("type"),
            autocomplete: text("autocomplete"),
            hint: text("hint"),
            opaque: v["opaque"].as_bool().unwrap_or(false),
        }
    }

    /// A credential field by its type or autocomplete, or by what it is called.
    pub(super) fn looks_secret(&self) -> bool {
        self.is_secret() || has_secret_marker(&self.hint)
    }

    /// Fields whose value is a credential, whatever the page calls them: a
    /// password input whatever its name, an autocomplete token that names a
    /// credential (`current-password`, `new-password`, `one-time-code`, any
    /// `cc-` token), or a field that could not be read.
    pub(super) fn is_secret(&self) -> bool {
        let ac = self.autocomplete.trim().to_ascii_lowercase();
        self.opaque
            || self.input_type.trim().eq_ignore_ascii_case("password")
            || ac
                .split_whitespace()
                .any(|t| t == "one-time-code" || t.starts_with("cc-") || has_secret_marker(t))
    }
}

/// Whether a field name, id, label or other text names a credential. The text
/// is split into words on punctuation, whitespace and camelCase boundaries, in
/// any letter case, and each word is checked alone and joined to the one or
/// two words after it, so `api_key`, `security-code` and `privateKey` match as
/// their one-word spellings do.
pub(super) fn has_secret_marker(text: &str) -> bool {
    let words = secret_marker_words(text);
    (0..words.len()).any(|i| {
        is_secret_word(&words[i])
            || (2..=3)
                .any(|n| i + n <= words.len() && is_secret_compound(&words[i..i + n].concat()))
    })
}

/// Whether one word of the text names a credential on its own, without
/// joining words. Query parameters use this: a publishable key such as
/// `x-algolia-api-key` rides in the URL and is replayed as recorded.
pub(super) fn has_secret_word(text: &str) -> bool {
    secret_marker_words(text).iter().any(|w| is_secret_word(w))
}

/// Lowercase words of a name, split on anything but letters and digits and
/// where a lowercase letter or digit meets an uppercase one.
fn secret_marker_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut after_lower = false;
    for ch in text.chars() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            after_lower = false;
            continue;
        }
        if ch.is_uppercase() && after_lower && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        after_lower = ch.is_lowercase() || ch.is_numeric();
        for lc in ch.to_lowercase() {
            current.push(lc);
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// Whether words joined across a separator spell a credential name. Only full
/// names and specific stems count here, so two ordinary words that happen to
/// end in a short marker (`shop` + `pin`) are not joined into one.
fn is_secret_compound(joined: &str) -> bool {
    let without_digits: String = joined.chars().filter(|c| !c.is_ascii_digit()).collect();
    [joined, without_digits.as_str()]
        .iter()
        .any(|w| SECRET_WORDS.contains(w) || SECRET_STEMS.iter().any(|stem| w.contains(stem)))
}

/// Whether one lowercase word names a credential. A field is rarely called
/// plain `password`: it is `userPassword`, `password2`, `api_token_value`, or
/// `secretKey1`, so a word counts when it holds a specific stem or matches a
/// marker once its digits are dropped. Short markers such as `pin` match whole
/// words only, so `shipping` and `passengers` stay ordinary words.
pub(super) fn is_secret_word(word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    if word_is_secret(word) {
        return true;
    }
    let without_digits: String = word.chars().filter(|c| !c.is_ascii_digit()).collect();
    !without_digits.is_empty() && without_digits != word && word_is_secret(&without_digits)
}

fn word_is_secret(word: &str) -> bool {
    SECRET_MARKERS.contains(&word)
        || SECRET_WORDS.contains(&word)
        || (word.ends_with("pin")
            && !matches!(
                word,
                "spin" | "hairpin" | "kingpin" | "pushpin" | "linchpin" | "tailspin" | "tenpin"
            ))
        || SECRET_STEMS.iter().any(|stem| word.contains(stem))
}

/// Marker names that are a credential on their own.
pub(super) const SECRET_MARKERS: &[&str] = &[
    "pass",
    "contraseña",
    "secret",
    "token",
    "otp",
    "pin",
    "cvv",
    "card",
];

/// Full credential names a field is called, beyond the short markers.
const SECRET_WORDS: &[&str] = &[
    "password",
    "passwd",
    "passcode",
    "passphrase",
    "passkey",
    "contrasena",
    "contraseña",
    "pwd",
    "userpass",
    "userpasswd",
    "cvc",
    "pincode",
    "cardnumber",
    "creditcard",
    "securitycode",
    "totp",
    "hotp",
    "mfa",
    "2fa",
    "apikey",
    "accesskey",
    "privatekey",
    "pw",
    "pword",
    "pswd",
    "psw",
    "passwort",
    "kennwort",
    "senha",
    "motdepasse",
    "csc",
    "ccv",
    "cvn",
    "ccnum",
    "ccnumber",
    "cardnum",
    "cardno",
    "otc",
    "onetimecode",
    "authcode",
    "verificationcode",
    "twofactor",
    "credential",
    "credentials",
];

/// Stems specific enough to name a credential inside a compound word, so
/// `userpassword` and `clientsecret` stay redacted while a short marker inside
/// an innocent word (`pin` in `shipping`) does not match.
const SECRET_STEMS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "passcode",
    "passkey",
    "contraseña",
    "contrasena",
    "secret",
    "token",
    "apikey",
    "accesskey",
    "privatekey",
    "cardnumber",
    "creditcard",
    "securitycode",
    "pincode",
    "passwort",
    "kennwort",
    "motdepasse",
    "credential",
    "onetimecode",
    "verificationcode",
    "twofactor",
    "seedphrase",
    "recoverycode",
    "backupcode",
];

/// The field a command stores typed input in: `fill` and `find ... fill` use
/// `value`, `type` uses `text`.
fn typed_field(cmd: &Value) -> Option<&'static str> {
    let action = cmd["action"].as_str().unwrap_or("");
    let sub = cmd["subaction"].as_str().unwrap_or("");
    let kind = if matches!(action, "fill" | "setvalue" | "type" | "inserttext") {
        action
    } else {
        sub
    };
    let field = match kind {
        "fill" | "setvalue" => "value",
        "type" | "inserttext" | "insertText" => "text",
        _ => return None,
    };
    cmd[field].as_str().map(|_| field)
}

fn redact_header_map(
    headers: &mut serde_json::Map<String, Value>,
    found: &mut Vec<String>,
) -> bool {
    let mut redacted = false;
    for (name, value) in headers.iter_mut() {
        let lower = name.to_ascii_lowercase();
        let secret = classify_header(&lower) == HeaderClass::Credential
            || matches!(lower.as_str(), "cookie" | "set-cookie");
        if secret {
            if let Some(text) = value.as_str().filter(|t| !t.is_empty()) {
                found.push(text.to_string());
            }
            *value = json!(REDACTED);
            redacted = true;
        }
    }
    redacted || headers.values().any(|v| v == REDACTED)
}

/// Headers a command sends or injects, such as `navigate --headers` or `route`,
/// are classified like a request's: a credential or cookie value is never
/// stored. The step is marked redacted, and the values count as secrets.
fn redact_headers(cmd: &mut Value) -> Vec<String> {
    let mut found = Vec::new();
    let mut any_redacted = false;
    if let Some(headers) = cmd.get_mut("headers").and_then(|h| h.as_object_mut()) {
        any_redacted |= redact_header_map(headers, &mut found);
    }
    if let Some(headers) = cmd
        .get_mut("response")
        .and_then(|r| r.get_mut("headers"))
        .and_then(|h| h.as_object_mut())
    {
        any_redacted |= redact_header_map(headers, &mut found);
    }
    if !found.is_empty() || any_redacted {
        cmd["redacted"] = json!(true);
    }
    found
}

/// A value typed into a field that looks like a password or code is never
/// stored; the flow keeps a marker and cannot be replayed through the UI.
/// Returns the removed value. `fill` stores input in `value`, `type` in `text`.
fn redact_secret(cmd: &mut Value, traits: Option<&FieldTraits>) -> Option<String> {
    let typed = typed_field(cmd);
    let obj = cmd.as_object_mut()?;
    let field = match typed {
        Some(f) => f,
        None => ["value", "text"]
            .into_iter()
            .find(|k| obj.get(*k).and_then(|v| v.as_str()).is_some())?,
    };
    let mut target = ["selector", "name", "label", "placeholder"]
        .iter()
        .filter_map(|k| obj.get(*k).and_then(|v| v.as_str()))
        .chain(
            obj.get("locator")
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str()),
        )
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(t) = traits {
        target.push(' ');
        target.push_str(&t.hint);
    }
    // The matcher folds case itself; it needs the original case to split
    // camelCase names such as `cardHolder` or `otpInput` into words.
    if !(traits.is_some_and(|t| t.is_secret()) || has_secret_marker(&target)) {
        return None;
    }
    let original = obj.get(field)?.as_str()?.to_string();
    obj.insert(field.to_string(), json!(REDACTED));
    obj.insert("redacted".to_string(), json!(true));
    (!original.is_empty()).then_some(original)
}

/// A param name from what the page calls the field: lowercase letters,
/// digits and underscores, starting with a letter.
pub(super) fn typed_param_name(traits: Option<&FieldTraits>, taken: &[String]) -> String {
    let base: String = traits
        .and_then(|t| t.hint.split_whitespace().next())
        .map(|w| {
            w.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        })
        .map(|w| w.trim_matches('_').chars().take(24).collect::<String>())
        .filter(|w| w.chars().next().is_some_and(|c| c.is_ascii_lowercase()))
        .unwrap_or_else(|| "typed".to_string());
    let mut name = base.clone();
    let mut n = 1;
    while taken.contains(&name) {
        n += 1;
        name = format!("{}{}", base, n);
    }
    name
}

pub const REDACTED: &str = "<redacted>";

/// Commands that count as the user acting on the page. A passive recording
/// keeps no request before one of them has run, so `open` and `snapshot` alone
/// record nothing.
const INTERACTIVE_ACTIONS: &[&str] = &[
    "click", "dblclick", "fill", "type", "press", "select", "check", "uncheck",
];

fn is_interactive(action: &str) -> bool {
    INTERACTIVE_ACTIONS.contains(&action)
}

/// Whether a step dispatches one raw key event into whatever has focus:
/// `input_keyboard`, or `keyboard` without a `type` or `insertText` subaction.
fn is_raw_key_event(action: &str, cmd: &Value) -> bool {
    action == "input_keyboard" || (action == "keyboard" && typed_field(cmd).is_none())
}

/// Whether a step puts characters into whatever field has focus without
/// naming it, so the field can only be judged by reading it afterwards. A key
/// that only navigates or submits types nothing, so it leaves no value behind
/// to keep a password in.
fn writes_an_unread_field(action: &str, cmd: &Value) -> bool {
    match action {
        "press" | "keydown" => {
            let Some(raw) = cmd["key"].as_str() else {
                return false;
            };
            let (key, chord_mods) = parse_key_chord(raw);
            let mods = chord_mods.unwrap_or(0);
            let paste = ((mods & (2 | 4)) != 0 && key.eq_ignore_ascii_case("v"))
                || ((mods & 8) != 0 && key.eq_ignore_ascii_case("insert"));
            paste || ((mods & (2 | 4)) == 0 && !is_non_printable_control_key(&key))
        }
        // A keyboard type carries the text, so the field is read afterwards.
        "keyboard" => typed_field(cmd).is_none(),
        "input_keyboard" => true,
        "clipboard" => cmd["operation"].as_str() == Some("paste"),
        _ => false,
    }
}

fn is_recordable(action: &str) -> bool {
    !(action.is_empty()
        || action.starts_with("flow_")
        || action.starts_with("har_")
        || action.starts_with("auth_")
        || action.starts_with("credentials")
        || matches!(action, "cookies_set" | "storage_set")
        || matches!(
            action,
            "launch" | "close" | "session_info" | "requests" | "request_detail" | "cookies_get"
        ))
}

/// Top-level actions that target one element through `selector`, so a recorded
/// `@ref` is stored as the role, name, and duplicate ordinal it stood for.
pub(crate) const LOCATOR_ACTIONS: &[&str] = &[
    "click",
    "dblclick",
    "fill",
    "type",
    "select",
    "check",
    "uncheck",
    "hover",
    "focus",
    "scroll",
    "scrollintoview",
    "gettext",
    "getattribute",
    "isvisible",
    "isenabled",
    "ischecked",
    "boundingbox",
    "innertext",
    "innerhtml",
    "inputvalue",
    "setvalue",
    "count",
    "styles",
    "clear",
    "selectall",
    "highlight",
    "tap",
    "dispatch",
    "multiselect",
    "snapshot",
    "wait",
];

/// Replaces a `@ref` target with the role and name it stood for, keeping every
/// other field so options such as button, modifiers, and values survive a replay.
pub(crate) fn stable_command(action: &str, cmd: &Value, refs: &RefMap) -> Value {
    if !LOCATOR_ACTIONS.contains(&action) {
        return cmd.clone();
    }
    let Some(entry) = cmd
        .get("selector")
        .and_then(|v| v.as_str())
        .and_then(crate::native::element::parse_ref)
        .and_then(|r| refs.get(&r))
        .filter(|entry| !entry.role.is_empty() && entry.frame_id.is_none())
    else {
        return cmd.clone();
    };
    let mut locator = json!({
        "role": entry.role.clone(),
        "name": entry.name.clone(),
        "exact": true,
    });
    if let Some(index) = entry.nth {
        locator["index"] = json!(index);
    }
    let mut out = cmd.clone();
    out["locator"] = locator;
    out
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_commands_record_locators_options_and_edge_cases() {
        let mut refs = RefMap::new();
        refs.add("e1".to_string(), Some(1), "button", "Delete", Some(1));
        refs.add("e2".to_string(), Some(2), "button", "", None);
        refs.add_with_frame(
            "e3".to_string(),
            Some(3),
            "button",
            "Delete",
            None,
            Some("frame-1"),
        );

        let dbl = stable_command(
            "dblclick",
            &json!({ "action": "dblclick", "selector": "@e1", "button": "right", "modifiers": 2 }),
            &refs,
        );
        assert_eq!(dbl["button"], "right");
        assert_eq!(dbl["modifiers"], 2);
        assert_eq!(
            dbl["locator"],
            json!({ "role": "button", "name": "Delete", "exact": true, "index": 1 })
        );

        for selector in ["@e2", "ref=e2", "e2", "  e2  "] {
            let unnamed = stable_command(
                "gettext",
                &json!({ "action": "gettext", "selector": selector }),
                &refs,
            );
            assert_eq!(
                unnamed["locator"],
                json!({ "role": "button", "name": "", "exact": true }),
                "{selector}"
            );
        }

        let framed = json!({ "action": "click", "selector": "@e3" });
        assert_eq!(stable_command("click", &framed, &refs), framed);

        let dead = json!({ "action": "text", "selector": "@e1" });
        assert_eq!(stable_command("text", &dead, &refs), dead);
    }

    #[test]
    fn every_locator_action_can_be_replayed() {
        for action in LOCATOR_ACTIONS {
            assert!(
                crate::native::flow::replay::REPLAY_ACTIONS.contains(action),
                "{action} is recorded with a locator but not replayable"
            );
        }
    }

    #[test]
    fn capabilities_never_reach_a_recorded_step_or_a_saved_flow() {
        let mut recorder = FlowRecorder::default();
        recorder.begin_capture(Some("https://app.example/".to_string()));
        let cmd = json!({
            "id": "1",
            "action": "navigate",
            "url": "https://app.example/",
            "headers": { "X-Trace": "ordinary-arg" },
            "capabilities": {
                "vendor:options": {
                    "deviceToken": "vendor-private-token",
                    "nested": { "signingKey": "vendor-private-key" }
                }
            }
        });
        assert_eq!(
            recorder.begin("navigate", &cmd, &RefMap::new(), None, None, 0),
            Some(1)
        );
        let recorded = &recorder.commands[0].1;
        assert_eq!(recorded["url"], json!("https://app.example/"));
        assert_eq!(recorded["headers"]["X-Trace"], json!("ordinary-arg"));
        assert!(recorded.get("capabilities").is_none());
        assert!(!recorded.to_string().contains("vendor-private"));

        recorder.tag_now("api");
        recorder.end(
            1,
            true,
            Some("https://app.example/".to_string()),
            None,
            None,
        );
        let entry = HarEntry {
            request_id: "api".to_string(),
            method: "GET".to_string(),
            url: "https://app.example/api/items".to_string(),
            resource_type: "Fetch".to_string(),
            status: Some(200),
            mime_type: "application/json".to_string(),
            response_body: Some(r#"{"items":[{"id":"one"}]}"#.to_string()),
            ..HarEntry::default()
        };
        let (flow, _) = build_flow(SaveInput {
            name: "t",
            recorder: &recorder,
            commands: &recorder.commands,
            description: None,
            entries: &[entry],
            params: &[],
            output: None,
            created_at: String::new(),
            login_wall: false,
            local_names: &[],
        })
        .unwrap();
        let persisted = serde_json::to_string(&flow).unwrap();
        assert!(!persisted.contains("vendor-private"), "{persisted}");
        assert!(flow.steps[0].command.get("capabilities").is_none());
        assert_eq!(flow.steps[0].command["url"], json!("https://app.example/"));
        assert_eq!(
            flow.steps[0].command["headers"]["X-Trace"],
            json!("ordinary-arg")
        );
    }

    fn begin_passive_click(recorder: &mut FlowRecorder) -> u64 {
        recorder
            .begin_command(
                "click",
                &json!({ "action": "click", "selector": "#go" }),
                None,
                None,
            )
            .expect("a passive step")
    }

    /// A page that keeps posting to its own origin sends a write per tick with
    /// no user action, and a form post or a beacon is no request a flow
    /// replays: the list of noted writes must not grow with the page.
    #[test]
    fn a_page_that_keeps_posting_runs_out_of_noted_writes() {
        let mut recorder = FlowRecorder::default();
        recorder.begin_passive(None);
        let seq = begin_passive_click(&mut recorder);
        for index in 0..MAX_UNKEPT_WRITES {
            let url = format!("https://shop.test/orders/{index}");
            assert!(
                !recorder.note_unkept_write(now(), "POST", &url),
                "{url} still fits"
            );
        }
        assert_eq!(recorder.unkept_writes().len(), MAX_UNKEPT_WRITES);
        // The next write is refused instead of held, and the recording keeps
        // the step whose write it dropped, so a save knows it lost one.
        assert!(recorder.note_unkept_write(now(), "POST", "https://shop.test/orders/more"));
        assert_eq!(recorder.unkept_writes().len(), MAX_UNKEPT_WRITES);
        assert_eq!(recorder.unkept_overflow, Some((seq, seq)));
        assert!(recorder.unkept_write_bytes <= MAX_UNKEPT_WRITE_URL_BYTES);
    }

    /// One long URL is no more room than many short ones: a page that posts its
    /// whole state back must not fill the list by itself.
    #[test]
    fn a_single_long_write_url_does_not_fill_the_noted_writes() {
        let mut recorder = FlowRecorder::default();
        recorder.begin_passive(None);
        let seq = begin_passive_click(&mut recorder);
        let url = format!(
            "https://shop.test/orders?state={}",
            "a".repeat(MAX_UNKEPT_WRITE_URL_BYTES)
        );
        assert!(recorder.note_unkept_write(now(), "POST", &url));
        assert!(recorder.unkept_writes().is_empty());
        assert_eq!(recorder.unkept_overflow, Some((seq, seq)));
        // What still fits is still noted.
        assert!(!recorder.note_unkept_write(now(), "POST", "https://shop.test/orders"));
        assert_eq!(recorder.unkept_writes().len(), 1);
    }

    /// A flow that lists no write for a step that sends one would go out
    /// unapproved, so a save covering a dropped write refuses instead.
    #[test]
    fn a_save_over_a_dropped_write_writes_nothing() {
        let mut recorder = FlowRecorder::default();
        recorder.begin_capture(Some("https://shop.test/".to_string()));
        let seq = recorder
            .begin(
                "navigate",
                &json!({ "action": "navigate", "url": "https://shop.test/" }),
                &RefMap::new(),
                None,
                None,
                0,
            )
            .expect("a step");
        recorder.end(
            seq,
            true,
            Some("https://shop.test/".to_string()),
            None,
            None,
        );
        for _ in 0..MAX_UNKEPT_WRITES {
            recorder.note_unkept_write(now(), "POST", "https://shop.test/orders");
        }
        assert!(recorder.note_unkept_write(now(), "POST", "https://shop.test/orders"));
        let err = recorder
            .save(SaveArgs {
                name: "t",
                from: None,
                to: None,
                description: None,
                params: &[],
                output: None,
                entries: &[],
                login_wall: false,
                local_names: &[],
            })
            .unwrap_err();
        assert!(err.contains("nothing was saved"), "{err}");
    }
}
