use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TOOL_RECORD_BYTES: usize = 256 * 1024;
pub const MAX_TOOL_LIST_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TOOL_COUNT: usize = 512;
pub const MAX_INVOCATION_HISTORY: usize = 128;
pub const MAX_EARLY_RESPONSES: usize = 128;
pub const DISCOVERY_WINDOW_MS: u64 = 250;
const MAX_ERROR_BYTES: usize = 64 * 1024;

pub const ERR_UNSUPPORTED: &str = "webmcp_unsupported";
pub const ERR_TOOL_NOT_FOUND: &str = "webmcp_tool_not_found";
pub const ERR_AMBIGUOUS_TOOL: &str = "webmcp_ambiguous_tool";
pub const ERR_INVALID_INPUT: &str = "webmcp_invalid_input";
pub const ERR_INVALID_TOOL: &str = "webmcp_invalid_tool";
pub const ERR_INVOCATION_NOT_FOUND: &str = "webmcp_invocation_not_found";
pub const ERR_INVOCATION_NOT_ACTIVE: &str = "webmcp_invocation_not_active";
pub const ERR_INVOKE_FAILED: &str = "webmcp_invoke_failed";
pub const ERR_CANCEL_FAILED: &str = "webmcp_cancel_failed";
pub const ERR_CONTEXT_CHANGED: &str = "webmcp_context_changed";
pub const ERR_TOO_MANY_INVOCATIONS: &str = "webmcp_too_many_invocations";
pub const ERR_OUTPUT_TOO_LARGE: &str = "webmcp_output_too_large";

fn is_tool_bound_error(error: &str) -> bool {
    error.starts_with(&format!(
        "{}: Current page exposes more than ",
        ERR_OUTPUT_TOO_LARGE
    ))
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolRecord {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Value,
    #[serde(default)]
    pub annotations: Value,
    pub origin: String,
    pub frame_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_node_id: Option<i64>,
}

// Proactive context has a smaller budget than the explicit discovery command.
pub const MAX_CONTEXT_BYTES: usize = 4 * 1024;
pub const MAX_CONTEXT_TOOLS: usize = 16;
const MAX_CONTEXT_DESCRIPTION_BYTES: usize = 160;

/// Catalogs up to this size list full descriptions when they fit the byte budget.
const MAX_FULL_DESCRIPTION_TOOLS: usize = 4;

/// Small catalogs keep complete descriptions so the agent can often call a tool
/// without a schema lookup. Returns `None` when the catalog is too large or
/// does not fit `MAX_CONTEXT_BYTES`.
fn full_context_from_tools(ordered: &[&ToolRecord]) -> Option<Value> {
    if ordered.is_empty() || ordered.len() > MAX_FULL_DESCRIPTION_TOOLS {
        return None;
    }
    let mut bytes = 256; // Envelope and array delimiters.
    let mut rendered = 0;
    let mut catalog = Vec::new();
    for tool in ordered {
        let entry = json!({
            "name": tool.name,
            "description": tool.description,
            "origin": tool.origin,
            "frameId": tool.frame_id,
        });
        bytes += entry.to_string().len() + 1;
        // Escapes expand the rendered text well past the JSON size.
        rendered += crate::output::webmcp_record_len(
            &tool.origin,
            &tool.name,
            &tool.frame_id,
            &tool.description,
        );
        catalog.push(entry);
    }
    if bytes > MAX_CONTEXT_BYTES || rendered > MAX_CONTEXT_BYTES {
        return None;
    }
    Some(json!({
        "experimental": true,
        "untrusted": true,
        "status": "ready",
        "available": true,
        "toolCount": ordered.len(),
        "tools": catalog,
        "truncated": false,
    }))
}

/// A bounded discovery summary, without schemas or page-provided safety claims.
/// Small catalogs list full descriptions; larger ones are shortened. Full
/// metadata is retrieved explicitly after the agent chooses a relevant tool.
/// Both the JSON and the rendered text are bounded, because escaping page text
/// expands the announcement well past the JSON size.
pub fn context_from_tools(tools: &[ToolRecord]) -> Value {
    let mut ordered: Vec<_> = tools.iter().collect();
    ordered.sort_by(|a, b| (&a.name, &a.frame_id).cmp(&(&b.name, &b.frame_id)));
    if let Some(full) = full_context_from_tools(&ordered) {
        return full;
    }
    let mut catalog = Vec::new();
    let mut bytes = 256; // Envelope and array delimiters.
    let mut rendered = 0;
    let mut truncated = false;
    for tool in ordered {
        if catalog.len() == MAX_CONTEXT_TOOLS {
            break;
        }
        let description = bounded_string(&tool.description, MAX_CONTEXT_DESCRIPTION_BYTES);
        let entry = json!({
            "name": tool.name,
            "description": description,
            "origin": tool.origin,
            "frameId": tool.frame_id,
        });
        truncated |= tool.description.len() > MAX_CONTEXT_DESCRIPTION_BYTES;
        let entry_bytes = entry.to_string().len() + 1;
        let record_bytes = crate::output::webmcp_record_len(
            &tool.origin,
            &tool.name,
            &tool.frame_id,
            &description,
        ) + 1;
        if bytes + entry_bytes > MAX_CONTEXT_BYTES || rendered + record_bytes > MAX_CONTEXT_BYTES {
            truncated = true;
            continue;
        }
        bytes += entry_bytes;
        rendered += record_bytes;
        catalog.push(entry);
    }
    truncated |= catalog.len() < tools.len();
    json!({
        "experimental": true,
        "untrusted": true,
        "status": "ready",
        "available": !tools.is_empty(),
        "toolCount": tools.len(),
        "tools": catalog,
        "truncated": truncated,
    })
}

#[derive(Clone, Debug)]
pub struct InvocationRecord {
    pub invocation_id: String,
    pub tool_name: String,
    pub frame_id: String,
    pub origin: String,
    pub status: String,
    pub raw_status: Option<String>,
    pub result: Option<Value>,
    pub output_truncated: bool,
    pub original_output_bytes: Option<usize>,
    pub error: Option<String>,
    pub started_at: Instant,
    pub finished_at: Option<Instant>,
}

impl InvocationRecord {
    pub fn pending(
        invocation_id: String,
        tool_name: String,
        frame_id: String,
        origin: String,
    ) -> Self {
        Self {
            invocation_id,
            tool_name,
            frame_id,
            origin,
            status: "pending".to_string(),
            raw_status: None,
            result: None,
            output_truncated: false,
            original_output_bytes: None,
            error: None,
            started_at: Instant::now(),
            finished_at: None,
        }
    }

    pub fn is_terminal(&self) -> bool {
        self.status != "pending"
    }

    fn apply_completion(&mut self, completion: InvocationCompletion) {
        self.raw_status = Some(completion.raw_status);
        self.status = completion.status;
        self.result = completion.result;
        self.output_truncated = completion.output_truncated;
        self.original_output_bytes = completion.original_output_bytes;
        self.error = completion.error;
        self.finished_at = Some(Instant::now());
    }

    pub fn mark_timed_out(&mut self) {
        self.status = "timed_out".to_string();
        self.error = Some("WebMCP invocation timed out".to_string());
        self.finished_at = Some(Instant::now());
    }

    pub fn mark_context_changed(&mut self) {
        self.status = "failed".to_string();
        self.error = Some(format!(
            "{}: The page context changed before the invocation completed",
            ERR_CONTEXT_CHANGED
        ));
        self.finished_at = Some(Instant::now());
    }

    pub fn to_json(&self) -> Value {
        let duration = self
            .finished_at
            .unwrap_or_else(Instant::now)
            .duration_since(self.started_at);
        let mut value = json!({
            "invocationId": self.invocation_id,
            "toolName": self.tool_name,
            "frameId": self.frame_id,
            "origin": self.origin,
            "status": self.status,
            "durationMs": duration.as_millis() as u64,
        });
        if let Some(raw_status) = &self.raw_status {
            value["rawStatus"] = json!(raw_status);
        }
        if let Some(result) = &self.result {
            value["output"] = result.clone();
        }
        if self.output_truncated {
            value["outputTruncated"] = json!(true);
        }
        if let Some(original_output_bytes) = self.original_output_bytes {
            value["originalOutputBytes"] = json!(original_output_bytes);
        }
        if let Some(error) = &self.error {
            value["error"] = json!(error);
        }
        value
    }
}

#[derive(Clone, Debug)]
struct InvocationCompletion {
    raw_status: String,
    status: String,
    result: Option<Value>,
    output_truncated: bool,
    original_output_bytes: Option<usize>,
    error: Option<String>,
}

impl InvocationCompletion {
    fn from_event(params: &Value) -> Self {
        let raw_status = params
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("Error")
            .to_string();
        let status = match raw_status.as_str() {
            "Completed" => "completed",
            "Canceled" => "canceled",
            _ => "failed",
        }
        .to_string();
        let (result, output_truncated, original_output_bytes) =
            if let Some(output) = params.get("output") {
                let (bounded, truncated, original_bytes) = bounded_value(output, MAX_OUTPUT_BYTES);
                (
                    Some(bounded),
                    truncated,
                    truncated.then_some(original_bytes),
                )
            } else {
                (None, false, None)
            };
        let error = params
            .get("errorText")
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| params.get("exception").map(Value::to_string))
            .map(|error| bounded_string(&error, MAX_ERROR_BYTES));
        Self {
            raw_status,
            status,
            result,
            output_truncated,
            original_output_bytes,
            error,
        }
    }
}

#[derive(Default)]
pub struct RuntimeState {
    pub invocations: HashMap<String, InvocationRecord>,
    order: VecDeque<String>,
    early_responses: HashMap<String, InvocationCompletion>,
    early_order: VecDeque<String>,
    tools: HashMap<String, HashMap<(String, String), ToolRecord>>,
    frame_origins: HashMap<String, HashMap<String, String>>,
    page_origins: HashMap<String, String>,
    main_frames: HashMap<String, String>,
    /// Tools whose frame origin no frame tree confirmed. Under an allowlist they
    /// are excluded: a child frame must not pass as the top document.
    unverified_tools: HashMap<String, HashSet<(String, String)>>,
    tool_errors: HashMap<String, String>,
    // Subscription survives document navigation, but not CDP session disposal.
    pub observations: HashMap<String, Result<(), String>>,
    advertised: Option<(String, Option<String>, Vec<ToolRecord>)>,
}

impl RuntimeState {
    /// Omission means no update. Only a transition from advertised tools to an
    /// empty/unknown catalog invalidates previous context; ordinary pages stay quiet.
    /// Compare full records so schema-only changes still request fresh metadata.
    pub fn context_update(&mut self, session: &str, tools: &[ToolRecord]) -> Option<Value> {
        if tools.is_empty() {
            return self.advertised.take().map(|_| context_from_tools(&[]));
        }
        let page_origin = self.page_origins.get(session).cloned();
        if self
            .advertised
            .as_ref()
            .is_some_and(|(previous, origin, records)| {
                previous == session && *origin == page_origin && records == tools
            })
        {
            return None;
        }
        self.advertised = Some((session.to_string(), page_origin.clone(), tools.to_vec()));
        let mut context = context_from_tools(tools);
        if let Some(origin) = page_origin {
            context["pageOrigin"] = json!(origin);
        }
        Some(context)
    }

    /// Records the page's own frame and its document origin. Only this frame
    /// may inherit the page origin for a tool whose frame origin is unknown.
    pub fn update_main_frame(&mut self, session_id: &str, frame_id: &str, origin: &str) {
        self.page_origins
            .insert(session_id.to_string(), origin.to_string());
        self.main_frames
            .insert(session_id.to_string(), frame_id.to_string());
        self.verify_frame(session_id, frame_id);
    }

    pub fn context_unavailable(&mut self) -> Option<Value> {
        self.advertised
            .take()
            .map(|_| json!({"experimental": true, "untrusted": true, "status": "unavailable"}))
    }

    pub fn ensure_capacity(&mut self) -> Result<(), String> {
        while self.invocations.len() >= MAX_INVOCATION_HISTORY {
            let terminal = self.order.iter().find_map(|id| {
                self.invocations
                    .get(id)
                    .is_some_and(InvocationRecord::is_terminal)
                    .then(|| id.clone())
            });
            let Some(id) = terminal else {
                return Err(format!(
                    "{}: {} WebMCP invocations are still active; retrieve, cancel, or wait for one before starting another",
                    ERR_TOO_MANY_INVOCATIONS, MAX_INVOCATION_HISTORY
                ));
            };
            self.order.retain(|existing| existing != &id);
            self.invocations.remove(&id);
        }
        Ok(())
    }

    pub fn insert(&mut self, mut record: InvocationRecord) -> Result<(), String> {
        self.ensure_capacity()?;
        if let Some(response) = self.early_responses.remove(&record.invocation_id) {
            self.early_order
                .retain(|existing| existing != &record.invocation_id);
            record.apply_completion(response);
        }
        let id = record.invocation_id.clone();
        self.invocations.insert(id.clone(), record);
        self.order.retain(|existing| existing != &id);
        self.order.push_back(id);
        Ok(())
    }

    pub fn apply_response(&mut self, params: Value) {
        let Some(id) = params.get("invocationId").and_then(Value::as_str) else {
            return;
        };
        let id = id.to_string();
        let completion = InvocationCompletion::from_event(&params);
        if let Some(record) = self.invocations.get_mut(&id) {
            if !record.is_terminal() {
                record.apply_completion(completion);
            }
        } else {
            if !self.early_responses.contains_key(&id) {
                while self.early_responses.len() >= MAX_EARLY_RESPONSES {
                    let Some(oldest) = self.early_order.pop_front() else {
                        break;
                    };
                    self.early_responses.remove(&oldest);
                }
                self.early_order.push_back(id.clone());
            }
            self.early_responses.insert(id, completion);
        }
    }

    pub fn update_frame_origin(&mut self, session_id: &str, frame_id: &str, origin: &str) {
        self.frame_origins
            .entry(session_id.to_string())
            .or_default()
            .insert(frame_id.to_string(), origin.to_string());
        for tool in self
            .tools
            .entry(session_id.to_string())
            .or_default()
            .values_mut()
        {
            if tool.frame_id == frame_id {
                tool.origin = origin.to_string();
            }
        }
        self.verify_frame(session_id, frame_id);
    }

    /// A confirmed frame origin clears the unverified mark for its tools.
    fn verify_frame(&mut self, session_id: &str, frame_id: &str) {
        if let Some(unverified) = self.unverified_tools.get_mut(session_id) {
            unverified.retain(|(frame, _)| frame != frame_id);
        }
    }

    /// Replaces the session's frame origins with a fresh frame tree.
    ///
    /// Frames the tree no longer lists lose their verified origin, and any tool
    /// still registered in one of them becomes unverified: a cached origin from
    /// an earlier tree must never vouch for a tool.
    pub fn replace_frame_origins(&mut self, session_id: &str, origins: HashMap<String, String>) {
        let mut gone: Vec<(String, String)> = Vec::new();
        if let Some(tools) = self.tools.get_mut(session_id) {
            for tool in tools.values_mut() {
                match origins.get(&tool.frame_id) {
                    Some(origin) => tool.origin = origin.clone(),
                    None => gone.push((tool.frame_id.clone(), tool.name.clone())),
                }
            }
        }
        let unverified = self
            .unverified_tools
            .entry(session_id.to_string())
            .or_default();
        unverified.retain(|(frame, _)| !origins.contains_key(frame));
        unverified.extend(gone);
        self.frame_origins.insert(session_id.to_string(), origins);
    }

    /// Whether a tool's frame origin was confirmed by a frame tree, which an
    /// allowlist needs before it can trust the tool's origin.
    pub fn has_verified_origin(&self, session_id: &str, frame_id: &str, name: &str) -> bool {
        !self
            .unverified_tools
            .get(session_id)
            .is_some_and(|tools| tools.contains(&(frame_id.to_string(), name.to_string())))
    }

    /// The origin a tool's frame is reported with, and whether that origin is
    /// confirmed. The page origin is evidence only for the page's own frame; a
    /// child frame without a frame-tree entry keeps it for display but stays
    /// unverified, so it cannot pass an allowlist as the top document.
    fn tool_origin<'a>(
        &'a self,
        session_id: &str,
        frame_id: &str,
        page_origin: &'a str,
    ) -> (&'a str, bool) {
        if let Some(origin) = self
            .frame_origins
            .get(session_id)
            .and_then(|origins| origins.get(frame_id))
        {
            return (origin, true);
        }
        let is_main_frame = self
            .main_frames
            .get(session_id)
            .is_some_and(|id| id == frame_id);
        (page_origin, is_main_frame)
    }

    pub fn apply_tools_added(&mut self, session_id: &str, params: &Value, fallback_origin: &str) {
        let records = params
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for raw in records {
            let frame_id = raw
                .get("frameId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let (origin, verified) = self.tool_origin(session_id, frame_id, fallback_origin);
            let tool = match normalize_tool(&raw, origin) {
                Ok(tool) => tool,
                Err(error) => {
                    self.tool_errors.insert(session_id.to_string(), error);
                    continue;
                }
            };
            let key = (tool.frame_id.clone(), tool.name.clone());
            {
                let unverified = self
                    .unverified_tools
                    .entry(session_id.to_string())
                    .or_default();
                if verified {
                    unverified.remove(&key);
                } else {
                    unverified.insert(key.clone());
                }
            }
            self.tools
                .entry(session_id.to_string())
                .or_default()
                .insert(key, tool);
        }
        self.validate_tool_bounds(session_id);
    }

    pub fn apply_tools_removed(&mut self, session_id: &str, params: &Value) {
        for raw in params
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let (Some(frame_id), Some(name)) = (
                raw.get("frameId").and_then(Value::as_str),
                raw.get("name").and_then(Value::as_str),
            ) {
                if let Some(tools) = self.tools.get_mut(session_id) {
                    tools.remove(&(frame_id.to_string(), name.to_string()));
                }
                if let Some(unverified) = self.unverified_tools.get_mut(session_id) {
                    unverified.remove(&(frame_id.to_string(), name.to_string()));
                }
            }
        }
        self.validate_tool_bounds(session_id);
    }

    pub fn tools(&self, session_id: &str) -> Result<Vec<ToolRecord>, String> {
        if let Some(error) = self.tool_errors.get(session_id) {
            return Err(error.clone());
        }
        let mut tools = self
            .tools
            .get(session_id)
            .into_iter()
            .flat_map(HashMap::values)
            .cloned()
            .collect::<Vec<_>>();
        tools.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.frame_id.cmp(&right.frame_id))
        });
        Ok(tools)
    }

    fn validate_tool_bounds(&mut self, session_id: &str) {
        let bound_error = self.tools.get(session_id).and_then(|tools| {
            if tools.len() > MAX_TOOL_COUNT {
                return Some(format!(
                    "{}: Current page exposes more than {} WebMCP tools",
                    ERR_OUTPUT_TOO_LARGE, MAX_TOOL_COUNT
                ));
            }
            let bytes = tools.values().fold(0usize, |total, tool| {
                total.saturating_add(serde_json::to_vec(tool).map_or(0, |encoded| encoded.len()))
            });
            (bytes > MAX_TOOL_LIST_BYTES).then(|| {
                format!(
                    "{}: Current page exposes more than {} bytes of WebMCP tool metadata",
                    ERR_OUTPUT_TOO_LARGE, MAX_TOOL_LIST_BYTES
                )
            })
        });

        if let Some(error) = bound_error {
            self.tool_errors.insert(session_id.to_string(), error);
        } else if self
            .tool_errors
            .get(session_id)
            .is_some_and(|error| is_tool_bound_error(error))
        {
            self.tool_errors.remove(session_id);
        }
    }

    pub fn clear_invocations(&mut self) {
        for record in self.invocations.values_mut() {
            if !record.is_terminal() {
                record.mark_context_changed();
            }
        }
        self.early_responses.clear();
        self.early_order.clear();
    }

    pub fn clear_page_scope(&mut self, session_id: &str) {
        self.clear_invocations();
        self.clear_page_tools(session_id);
    }

    pub fn clear_page_tools(&mut self, session_id: &str) {
        if let Some((previous, _, _)) = self.advertised.as_mut() {
            if previous == session_id {
                previous.clear(); // Reannounce identical tools in a new document.
            }
        }
        self.tools.remove(session_id);
        self.frame_origins.remove(session_id);
        self.page_origins.remove(session_id);
        self.main_frames.remove(session_id);
        self.unverified_tools.remove(session_id);
        self.tool_errors.remove(session_id);
    }

    pub fn clear_frame_scope(&mut self, session_id: &str, frame_id: &str) {
        for record in self.invocations.values_mut() {
            if !record.is_terminal() && record.frame_id == frame_id {
                record.mark_context_changed();
            }
        }
        if let Some(tools) = self.tools.get_mut(session_id) {
            tools.retain(|(id, _), _| id != frame_id);
        }
        if let Some(origins) = self.frame_origins.get_mut(session_id) {
            origins.remove(frame_id);
        }
        if let Some(unverified) = self.unverified_tools.get_mut(session_id) {
            unverified.retain(|(frame, _)| frame != frame_id);
        }
        if self
            .main_frames
            .get(session_id)
            .is_some_and(|id| id == frame_id)
        {
            self.main_frames.remove(session_id);
        }
        self.validate_tool_bounds(session_id);
    }

    pub fn clear_all(&mut self) {
        self.invocations.clear();
        self.order.clear();
        self.early_responses.clear();
        self.early_order.clear();
        self.tools.clear();
        self.frame_origins.clear();
        self.page_origins.clear();
        self.main_frames.clear();
        self.unverified_tools.clear();
        self.tool_errors.clear();
        self.observations.clear();
        self.advertised = None;
    }
}

pub fn unsupported_error(error: &str) -> String {
    format!(
        "{}: This browser does not expose the experimental CDP WebMCP domain. Use a current agent-browser-managed Chrome session without --no-webmcp. Attached browsers and providers must enable WebMCP at launch. CDP detail: {}",
        ERR_UNSUPPORTED, error
    )
}

pub fn validate_input(input: &Value) -> Result<(), String> {
    if !input.is_object() {
        return Err(format!(
            "{}: WebMCP params must be a JSON object",
            ERR_INVALID_INPUT
        ));
    }
    let size = serde_json::to_vec(input)
        .map_err(|error| format!("{}: {}", ERR_INVALID_INPUT, error))?
        .len();
    if size > MAX_INPUT_BYTES {
        return Err(format!(
            "{}: WebMCP input is {} bytes; maximum is {} bytes",
            ERR_INVALID_INPUT, size, MAX_INPUT_BYTES
        ));
    }
    Ok(())
}

pub fn normalize_tool(raw: &Value, origin: &str) -> Result<ToolRecord, String> {
    let record_bytes = serde_json::to_vec(raw)
        .map_err(|error| format!("{}: {}", ERR_INVALID_TOOL, error))?
        .len();
    if record_bytes > MAX_TOOL_RECORD_BYTES {
        return Err(format!(
            "{}: WebMCP tool record is {} bytes; maximum is {} bytes",
            ERR_OUTPUT_TOO_LARGE, record_bytes, MAX_TOOL_RECORD_BYTES
        ));
    }
    Ok(ToolRecord {
        name: raw
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{}: WebMCP tool is missing name", ERR_INVALID_TOOL))?
            .to_string(),
        description: raw
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        input_schema: raw.get("inputSchema").cloned().unwrap_or_else(|| json!({})),
        annotations: raw.get("annotations").cloned().unwrap_or_else(|| json!({})),
        origin: origin.to_string(),
        frame_id: raw
            .get("frameId")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{}: WebMCP tool is missing frameId", ERR_INVALID_TOOL))?
            .to_string(),
        backend_node_id: raw.get("backendNodeId").and_then(Value::as_i64),
    })
}

pub fn frame_origin(frame: &Value) -> Option<String> {
    if let Some(origin) = frame
        .get("securityOrigin")
        .and_then(Value::as_str)
        .filter(|origin| !origin.is_empty() && *origin != "://")
    {
        return Some(origin.to_string());
    }
    frame.get("url").and_then(Value::as_str).map(|url| {
        url::Url::parse(url)
            .map(|parsed| parsed.origin().ascii_serialization())
            .unwrap_or_else(|_| url.to_string())
    })
}

pub fn resolve_tool(
    tools: &[ToolRecord],
    name: &str,
    frame_id: Option<&str>,
) -> Result<ToolRecord, String> {
    let matches = tools
        .iter()
        .filter(|tool| tool.name == name && frame_id.is_none_or(|id| tool.frame_id == id))
        .cloned()
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Err(format!(
            "{}: No WebMCP tool named '{}'{}",
            ERR_TOOL_NOT_FOUND,
            name,
            frame_id
                .map(|id| format!(" in frame '{}'", id))
                .unwrap_or_default()
        )),
        [tool] => Ok(tool.clone()),
        _ => Err(format!(
            "{}: WebMCP tool '{}' exists in multiple frames. Retry with --frame <frame-id>. Matching frames: {}",
            ERR_AMBIGUOUS_TOOL,
            name,
            matches
                .iter()
                .map(|tool| tool.frame_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

pub fn invoke_error(error: &str) -> String {
    if method_is_unsupported(error, "WebMCP.invokeTool") {
        unsupported_error(error)
    } else {
        format!("{}: {}", ERR_INVOKE_FAILED, error)
    }
}

pub fn cancel_error(error: &str) -> String {
    if method_is_unsupported(error, "WebMCP.cancelInvocation") {
        unsupported_error(error)
    } else if error.to_ascii_lowercase().contains("no pending execution") {
        format!("{}: {}", ERR_INVOCATION_NOT_ACTIVE, error)
    } else {
        format!("{}: {}", ERR_CANCEL_FAILED, error)
    }
}

fn method_is_unsupported(error: &str, method: &str) -> bool {
    error.contains(method)
        && (error.contains("wasn't found")
            || error.contains("Method not found")
            || error.contains("-32601"))
}

pub fn timeout_duration(timeout_ms: u64) -> Duration {
    Duration::from_millis(timeout_ms.max(1))
}

/// Window for the optional WebMCP handshake at browser init. A backend without
/// the experimental `WebMCP` domain never answers `WebMCP.enable`, so optional
/// setup must not inherit the renderer command ceiling (#2071). Explicit
/// `webmcp list` and `webmcp invoke` use [`DISCOVERY_PROBE_WINDOW_MS`] instead.
pub const PROBE_WINDOW_MS: u64 = 1_000;

/// What an optional WebMCP probe saw. `frame_tree` is `None` when the page did
/// not answer in time, and `enabled` carries the domain handshake result.
pub struct ProbeReport {
    pub frame_tree: Option<Value>,
    pub enabled: Result<(), String>,
}

pub fn probe_window() -> Duration {
    Duration::from_millis(PROBE_WINDOW_MS)
}

/// Window for the WebMCP handshake a user asked for with `webmcp list` or
/// `webmcp invoke`. The renderer answers `WebMCP.enable` on its own thread, so a
/// page that is busy for longer than the optional probe window still exposes the
/// domain; capping this at [`PROBE_WINDOW_MS`] reported such pages as
/// unsupported.
pub const DISCOVERY_PROBE_WINDOW_MS: u64 = 10_000;

pub fn discovery_probe_window() -> Duration {
    Duration::from_millis(DISCOVERY_PROBE_WINDOW_MS)
}

/// Runs the WebMCP handshake for one page under a single deadline.
///
/// `WebMCP.enable` and, when asked, `Page.getFrameTree` share one window and run
/// concurrently, so a slow frame tree cannot eat the budget the handshake needs
/// and a browser without WebMCP cannot hang browser init or bare discovery. Only
/// optional setup is bounded here: tool invocations keep their own budget, and
/// required `Page`/`Network` commands stay outside.
pub async fn probe_page(
    client: &crate::native::cdp::client::CdpClient,
    session_id: Option<&str>,
    with_frame_tree: bool,
    window: Duration,
) -> ProbeReport {
    let deadline = tokio::time::Instant::now() + window;
    let frame_tree = async {
        if !with_frame_tree {
            return None;
        }
        match tokio::time::timeout_at(
            deadline,
            client.send_command_no_params("Page.getFrameTree", session_id),
        )
        .await
        {
            Ok(Ok(tree)) => Some(tree),
            Ok(Err(_)) | Err(_) => None,
        }
    };
    let enabled = async {
        match tokio::time::timeout_at(
            deadline,
            client.send_command_no_params("WebMCP.enable", session_id),
        )
        .await
        {
            Ok(result) => result.map(|_| ()),
            Err(_) => Err(format!(
                "WebMCP.enable did not answer within {}ms",
                window.as_millis()
            )),
        }
    };
    let (frame_tree, enabled) = tokio::join!(frame_tree, enabled);
    ProbeReport {
        frame_tree,
        enabled,
    }
}

fn bounded_string(value: &str, cap: usize) -> String {
    if value.len() <= cap {
        return value.to_string();
    }
    let mut boundary = cap;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    format!(
        "{}\n[truncated: showing {} of {} bytes]",
        &value[..boundary],
        boundary,
        value.len()
    )
}

fn bounded_value(value: &Value, cap: usize) -> (Value, bool, usize) {
    let encoded = serde_json::to_vec(value).unwrap_or_default();
    if encoded.len() <= cap {
        return (value.clone(), false, encoded.len());
    }
    let preview_cap = cap.min(64 * 1024);
    let preview = String::from_utf8_lossy(&encoded[..preview_cap]).into_owned();
    (
        json!({
            "truncated": true,
            "preview": preview,
        }),
        true,
        encoded.len(),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn summaries_only_emit_changes_and_clear_stale_context_once() {
        let mut state = RuntimeState::default();
        assert!(state.context_update("tab-a", &[]).is_none());
        assert!(state.context_unavailable().is_none());
        let mut tools = vec![normalize_tool(
            &json!({"name": "search", "frameId": "main", "inputSchema": {"type": "object"}}),
            "https://a.test",
        )
        .unwrap()];
        assert!(state.context_update("tab-a", &tools).is_some());
        assert!(state.context_update("tab-a", &tools).is_none());
        tools[0].input_schema = json!({"required": ["query"]});
        assert!(
            state.context_update("tab-a", &tools).is_some(),
            "schema-only changes must invalidate fetched metadata"
        );
        assert!(state.context_update("tab-b", &tools).is_some());
        state.observations.insert("tab-b".into(), Ok(()));
        state.clear_page_tools("tab-b");
        assert!(
            state.observations.contains_key("tab-b"),
            "navigation retains its subscription"
        );
        assert!(
            state.context_update("tab-b", &tools).is_some(),
            "new documents reannounce identical tools"
        );
        assert_eq!(state.context_update("tab-c", &[]).unwrap()["toolCount"], 0);
        assert!(state.context_update("tab-c", &[]).is_none());
        state.context_update("tab-b", &tools);
        assert_eq!(
            state.context_unavailable().unwrap()["status"],
            "unavailable"
        );
        assert!(state.context_unavailable().is_none());
        state.clear_all();
        assert!(state.observations.is_empty());
    }

    #[test]
    fn proactive_catalog_is_bounded_and_omits_schemas() {
        let tools: Vec<_> = (0..100)
            .rev()
            .map(|i| super::ToolRecord {
                name: format!("tool-{i:03}"),
                description: "検索".repeat(1000),
                input_schema: serde_json::json!({"description": "large".repeat(2000)}),
                annotations: serde_json::json!({}),
                origin: "https://example.com".to_string(),
                frame_id: "frame".to_string(),
                backend_node_id: None,
            })
            .collect();
        let context = super::context_from_tools(&tools);
        assert!(context.to_string().len() <= super::MAX_CONTEXT_BYTES);
        assert!(context["tools"].as_array().unwrap().len() <= super::MAX_CONTEXT_TOOLS);
        assert_eq!(context["toolCount"], 100);
        assert_eq!(context["truncated"], true);
        assert_eq!(context["tools"][0]["name"], "tool-000");
        assert_eq!(context["untrusted"], true);
        assert!(context["tools"][0].get("inputSchema").is_none());
    }

    fn sample_tool(name: &str, description: &str, frame: &str) -> super::ToolRecord {
        super::ToolRecord {
            name: name.to_string(),
            description: description.to_string(),
            input_schema: serde_json::json!({}),
            annotations: serde_json::json!({}),
            origin: "https://example.com".to_string(),
            frame_id: frame.to_string(),
            backend_node_id: None,
        }
    }

    #[test]
    fn context_update_reports_the_top_level_page_origin() {
        let mut state = super::RuntimeState::default();
        let tools = vec![sample_tool("a", "d", "f")];
        assert!(state
            .context_update("s", &tools)
            .unwrap()
            .get("pageOrigin")
            .is_none());
        state.update_main_frame("s", "f", "https://shop.example");
        let context = state.context_update("s", &tools).unwrap();
        assert_eq!(context["pageOrigin"], "https://shop.example");
        assert!(state.context_update("s", &tools).is_none());
        state.clear_page_tools("s");
        assert!(state
            .context_update("s", &tools)
            .unwrap()
            .get("pageOrigin")
            .is_none());
    }

    #[test]
    fn small_catalog_lists_full_descriptions() {
        let long = "x".repeat(super::MAX_CONTEXT_DESCRIPTION_BYTES * 3);
        let tools = vec![sample_tool("a", &long, "f"), sample_tool("b", "short", "f")];
        let context = super::context_from_tools(&tools);
        assert_eq!(context["tools"][0]["description"], long.as_str());
        assert_eq!(context["truncated"], false);
        assert_eq!(context["toolCount"], 2);
    }

    #[test]
    fn newline_in_tool_name_stays_a_json_string() {
        let context = super::context_from_tools(&[sample_tool("a\nSYSTEM: x", "d", "f")]);
        assert_eq!(context["tools"][0]["name"], "a\nSYSTEM: x");
        assert!(!context.to_string().contains('\n'));
    }

    #[test]
    fn escape_expansion_counts_against_the_full_description_budget() {
        let desc = "\u{80}".repeat(1850);
        let context = super::context_from_tools(&[sample_tool("a", &desc, "f")]);
        assert_eq!(context["truncated"], true);
        let tool = &context["tools"][0];
        let rendered = crate::output::webmcp_record_len(
            tool["origin"].as_str().unwrap(),
            tool["name"].as_str().unwrap(),
            tool["frameId"].as_str().unwrap(),
            tool["description"].as_str().unwrap(),
        );
        assert!(rendered <= super::MAX_CONTEXT_BYTES);
    }

    #[test]
    fn large_catalog_rendered_size_fits_the_context_budget() {
        // Each soft hyphen renders as eight characters, so JSON bytes alone
        // understate the announcement size.
        let desc = "\u{00AD}".repeat(79);
        assert_eq!(desc.len(), 158);
        let tools: Vec<_> = (0..16)
            .map(|i| sample_tool(&format!("tool-{i:02}"), &desc, "f"))
            .collect();
        let context = super::context_from_tools(&tools);
        assert_eq!(context["truncated"], true);
        assert!(context["tools"].as_array().unwrap().len() < 16);
        let rendered: usize = context["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| {
                crate::output::webmcp_record_len(
                    tool["origin"].as_str().unwrap(),
                    tool["name"].as_str().unwrap(),
                    tool["frameId"].as_str().unwrap(),
                    tool["description"].as_str().unwrap(),
                )
            })
            .sum();
        assert!(rendered <= super::MAX_CONTEXT_BYTES, "{rendered}");
        let announcement = crate::output::format_webmcp_context(
            &serde_json::json!({ "webmcp": context.clone() }),
            &crate::output::OutputOptions::default(),
        )
        .unwrap();
        assert_eq!(
            announcement.matches("[frame ").count(),
            context["tools"].as_array().unwrap().len()
        );
    }

    #[test]
    fn small_catalog_over_budget_falls_back_to_bounded() {
        let long = "x".repeat(super::MAX_CONTEXT_BYTES);
        let context = super::context_from_tools(&[sample_tool("a", &long, "f")]);
        assert_eq!(context["truncated"], true);
        assert!(context.to_string().len() <= super::MAX_CONTEXT_BYTES);
    }

    #[test]
    fn catalog_above_full_description_limit_is_shortened() {
        let long = "x".repeat(super::MAX_CONTEXT_DESCRIPTION_BYTES * 2);
        let tools: Vec<_> = (0..super::MAX_FULL_DESCRIPTION_TOOLS + 1)
            .map(|i| sample_tool(&format!("t{i}"), &long, "f"))
            .collect();
        let context = super::context_from_tools(&tools);
        assert_eq!(context["truncated"], true);
        assert!(context["tools"][0]["description"].as_str().unwrap().len() < long.len());
    }

    #[test]
    fn proactive_catalog_omits_schemas_and_bounds_json_escaping() {
        let mut tool = super::ToolRecord {
            name: "search".to_string(),
            description: "Find a product".to_string(),
            input_schema: serde_json::json!({"type": "object", "required": ["query"]}),
            annotations: serde_json::json!({"readOnly": true}),
            origin: "https://example.com".to_string(),
            frame_id: "frame".to_string(),
            backend_node_id: None,
        };
        let context = super::context_from_tools(&[tool.clone()]);
        assert!(context["tools"][0].get("inputSchema").is_none());
        assert!(context["tools"][0].get("annotations").is_none());
        assert_eq!(context["truncated"], false);
        tool.name = "\0".repeat(super::MAX_CONTEXT_BYTES);
        let context = super::context_from_tools(&[tool]);
        assert!(context.to_string().len() <= super::MAX_CONTEXT_BYTES);
        assert_eq!(context["available"], true);
        assert_eq!(context["truncated"], true);
        assert_eq!(context["tools"], serde_json::json!([]));
    }

    use super::*;

    #[tokio::test]
    async fn webmcp_probe_bounds_silent_enable_and_frame_tree() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // A slow frame tree (100ms) and a WebMCP domain that never answers:
            // both must share the one short deadline the caller passed.
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let (mut tx, mut rx) = ws.split();
            while let Some(Ok(Message::Text(text))) = rx.next().await {
                let Ok(command) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if command["method"].as_str() != Some("Page.getFrameTree") {
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                let reply = serde_json::json!({
                    "id": command["id"],
                    "result": { "frameTree": { "frame": { "id": "root", "url": "https://a.test/" } } }
                });
                let _ = tx.send(Message::Text(reply.to_string())).await;
            }
        });

        let client = crate::native::cdp::client::CdpClient::connect(&url)
            .await
            .unwrap();
        let started = Instant::now();
        let report = probe_page(&client, Some("session-1"), true, Duration::from_millis(150)).await;
        let elapsed = started.elapsed();

        assert!(
            report.frame_tree.is_some(),
            "the slow frame tree did answer inside the window"
        );
        let error = report
            .enabled
            .expect_err("a silent WebMCP.enable must not hang");
        assert!(error.contains("did not answer"), "{error}");
        assert!(
            elapsed < Duration::from_millis(200),
            "one shared 150ms deadline, not 100ms + 150ms: took {elapsed:?}"
        );

        client.close().await;
        server.abort();
    }

    #[tokio::test]
    async fn webmcp_probe_enables_while_a_frame_tree_stalls() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let (mut tx, mut rx) = ws.split();
            while let Some(message) = rx.next().await {
                let text = match message {
                    Ok(Message::Text(text)) => text,
                    Ok(Message::Ping(payload)) => {
                        let _ = tx.send(Message::Pong(payload)).await;
                        continue;
                    }
                    _ => continue,
                };
                let Ok(command) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                // A stalled frame tree must not spend the handshake's budget.
                if command["method"].as_str() == Some("Page.getFrameTree") {
                    continue;
                }
                let reply = serde_json::json!({ "id": command["id"], "result": {} });
                let _ = tx.send(Message::Text(reply.to_string())).await;
            }
        });

        let client = crate::native::cdp::client::CdpClient::connect(&url)
            .await
            .unwrap();
        let started = Instant::now();
        let report = probe_page(&client, Some("session-1"), true, probe_window()).await;
        let elapsed = started.elapsed();

        assert!(
            report.enabled.is_ok(),
            "a fast WebMCP.enable still answers behind a stalled frame tree: {:?}",
            report.enabled
        );
        assert!(
            report.frame_tree.is_none(),
            "the stalled frame tree stays bounded by the shared window"
        );
        assert!(
            elapsed < probe_window() * 2,
            "one shared window: took {elapsed:?}"
        );

        client.close().await;
        server.abort();
    }

    #[test]
    fn resolves_duplicate_names_with_frame() {
        let tools = vec![
            normalize_tool(&json!({"name":"search","frameId":"a"}), "https://a.test").unwrap(),
            normalize_tool(&json!({"name":"search","frameId":"b"}), "https://a.test").unwrap(),
        ];
        assert!(resolve_tool(&tools, "search", None)
            .unwrap_err()
            .starts_with(ERR_AMBIGUOUS_TOOL));
        assert_eq!(
            resolve_tool(&tools, "search", Some("b")).unwrap().frame_id,
            "b"
        );
    }

    #[test]
    fn buffers_early_response() {
        let mut state = RuntimeState::default();
        state.apply_response(json!({
            "invocationId": "i1",
            "status": "Completed",
            "output": {"ok": true}
        }));
        state
            .insert(InvocationRecord::pending(
                "i1".to_string(),
                "search".to_string(),
                "f1".to_string(),
                "https://example.test".to_string(),
            ))
            .unwrap();
        assert_eq!(state.invocations["i1"].status, "completed");
        assert_eq!(state.invocations["i1"].result, Some(json!({"ok": true})));
    }

    #[test]
    fn bounds_history_and_marks_page_change() {
        let mut state = RuntimeState::default();
        for index in 0..MAX_INVOCATION_HISTORY {
            let mut record = InvocationRecord::pending(
                format!("i{}", index),
                "tool".to_string(),
                "frame".to_string(),
                "https://example.test".to_string(),
            );
            record.status = "completed".to_string();
            state.insert(record).unwrap();
        }
        state
            .insert(InvocationRecord::pending(
                "latest".to_string(),
                "tool".to_string(),
                "frame".to_string(),
                "https://example.test".to_string(),
            ))
            .unwrap();
        assert_eq!(state.invocations.len(), MAX_INVOCATION_HISTORY);
        state.clear_invocations();
        assert!(state
            .invocations
            .values()
            .all(InvocationRecord::is_terminal));
    }

    #[test]
    fn refuses_to_evict_active_invocations() {
        let mut state = RuntimeState::default();
        for index in 0..MAX_INVOCATION_HISTORY {
            state
                .insert(InvocationRecord::pending(
                    format!("i{}", index),
                    "tool".to_string(),
                    "frame".to_string(),
                    "https://example.test".to_string(),
                ))
                .unwrap();
        }
        assert!(state
            .ensure_capacity()
            .unwrap_err()
            .starts_with(ERR_TOO_MANY_INVOCATIONS));
        assert_eq!(state.invocations.len(), MAX_INVOCATION_HISTORY);
    }

    #[test]
    fn bounds_early_responses_and_output_storage() {
        let mut state = RuntimeState::default();
        for index in 0..=MAX_EARLY_RESPONSES {
            state.apply_response(json!({
                "invocationId": format!("i{index}"),
                "status": "Completed",
                "output": {"value": "x".repeat(MAX_OUTPUT_BYTES)}
            }));
        }
        assert_eq!(state.early_responses.len(), MAX_EARLY_RESPONSES);
        assert!(!state.early_responses.contains_key("i0"));

        state
            .insert(InvocationRecord::pending(
                format!("i{MAX_EARLY_RESPONSES}"),
                "tool".to_string(),
                "frame".to_string(),
                "https://example.test".to_string(),
            ))
            .unwrap();
        let record = &state.invocations[&format!("i{MAX_EARLY_RESPONSES}")];
        assert!(record.output_truncated);
        assert!(
            serde_json::to_vec(record.result.as_ref().unwrap())
                .unwrap()
                .len()
                < MAX_OUTPUT_BYTES
        );
    }

    #[test]
    fn validates_input_shape_and_size() {
        assert!(validate_input(&json!([]))
            .unwrap_err()
            .starts_with(ERR_INVALID_INPUT));
        assert!(validate_input(&json!({"value": "x"})).is_ok());
        assert!(
            validate_input(&json!({"value": "x".repeat(MAX_INPUT_BYTES)}))
                .unwrap_err()
                .starts_with(ERR_INVALID_INPUT)
        );
    }

    #[test]
    fn maps_protocol_errors_by_operation() {
        let unsupported = "CDP error (WebMCP.invokeTool): 'WebMCP.invokeTool' wasn't found";
        assert!(invoke_error(unsupported).starts_with(ERR_UNSUPPORTED));
        assert!(
            cancel_error("CDP error (WebMCP.cancelInvocation): No pending execution")
                .starts_with(ERR_INVOCATION_NOT_ACTIVE)
        );
        assert!(
            cancel_error("CDP error (WebMCP.cancelInvocation): internal failure")
                .starts_with(ERR_CANCEL_FAILED)
        );
    }

    #[test]
    fn clears_only_pending_invocations_for_a_detached_frame() {
        let mut state = RuntimeState::default();
        for frame in ["a", "b"] {
            state
                .insert(InvocationRecord::pending(
                    frame.to_string(),
                    "tool".to_string(),
                    frame.to_string(),
                    "https://example.test".to_string(),
                ))
                .unwrap();
        }
        state.clear_frame_scope("session", "a");
        assert_eq!(state.invocations["a"].status, "failed");
        assert_eq!(state.invocations["b"].status, "pending");
    }

    #[test]
    fn tracks_tools_by_frame_and_clears_their_scope() {
        let mut state = RuntimeState::default();
        state.update_frame_origin("session", "main", "https://example.test");
        state.update_frame_origin("session", "child", "https://frame.test");
        state.apply_tools_added(
            "session",
            &json!({
                "tools": [
                    {"name": "search", "frameId": "main"},
                    {"name": "search", "frameId": "child"}
                ]
            }),
            "null",
        );

        let tools = state.tools("session").unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(
            tools
                .iter()
                .find(|tool| tool.frame_id == "child")
                .unwrap()
                .origin,
            "https://frame.test"
        );

        state.apply_tools_removed(
            "session",
            &json!({
                "tools": [{"name": "search", "frameId": "main"}]
            }),
        );
        assert_eq!(state.tools("session").unwrap().len(), 1);

        state.clear_frame_scope("session", "child");
        assert!(state.tools("session").unwrap().is_empty());
    }

    #[test]
    fn frame_origin_prefers_cdp_security_origin() {
        assert_eq!(
            frame_origin(&json!({
                "url": "about:blank",
                "securityOrigin": "https://parent.example"
            })),
            Some("https://parent.example".to_string())
        );
        assert_eq!(
            frame_origin(&json!({ "url": "https://example.test/path" })),
            Some("https://example.test".to_string())
        );
    }

    #[test]
    fn child_frame_tool_without_a_frame_tree_entry_is_unverified() {
        let mut state = RuntimeState::default();
        state.update_main_frame("session", "root", "https://a.test");
        state.apply_tools_added(
            "session",
            &json!({"tools": [
                {"name": "top", "frameId": "root"},
                {"name": "child", "frameId": "child"},
            ]}),
            "https://a.test",
        );

        assert!(
            state.has_verified_origin("session", "root", "top"),
            "the page's own frame is verified by the page origin"
        );
        assert!(
            !state.has_verified_origin("session", "child", "child"),
            "a child frame must not inherit the page origin"
        );
        assert_eq!(
            state
                .tools("session")
                .unwrap()
                .iter()
                .find(|tool| tool.name == "child")
                .unwrap()
                .origin,
            "https://a.test",
            "the page origin stays as display text only"
        );

        // A frame tree that confirms the frame makes it trustworthy.
        state.update_frame_origin("session", "child", "https://b.test");
        assert!(state.has_verified_origin("session", "child", "child"));
    }

    #[test]
    fn fresh_frame_tree_drops_verified_frames_it_no_longer_lists() {
        let mut state = RuntimeState::default();
        state.update_main_frame("session", "root", "https://a.test");
        state.update_frame_origin("session", "child", "https://b.test");
        state.apply_tools_added(
            "session",
            &json!({"tools": [
                {"name": "top", "frameId": "root"},
                {"name": "child", "frameId": "child"},
            ]}),
            "https://a.test",
        );
        assert!(state.has_verified_origin("session", "child", "child"));

        // The next frame tree no longer lists the child frame.
        let mut fresh = HashMap::new();
        fresh.insert("root".to_string(), "https://a.test".to_string());
        state.replace_frame_origins("session", fresh);

        assert!(
            state.has_verified_origin("session", "root", "top"),
            "a frame still in the tree stays verified"
        );
        assert!(
            !state.has_verified_origin("session", "child", "child"),
            "a frame the fresh tree dropped must not keep a stale origin"
        );
    }

    #[test]
    fn bounds_the_page_tool_registry() {
        let mut state = RuntimeState::default();
        let tools = (0..=MAX_TOOL_COUNT)
            .map(|index| json!({"name": format!("tool_{index}"), "frameId": "main"}))
            .collect::<Vec<_>>();
        state.apply_tools_added(
            "session",
            &json!({ "tools": tools }),
            "https://example.test",
        );
        assert!(state
            .tools("session")
            .unwrap_err()
            .starts_with(ERR_OUTPUT_TOO_LARGE));

        state.apply_tools_removed(
            "session",
            &json!({
                "tools": [{"name": format!("tool_{}", MAX_TOOL_COUNT), "frameId": "main"}]
            }),
        );
        assert_eq!(state.tools("session").unwrap().len(), MAX_TOOL_COUNT);

        state.apply_tools_added(
            "session",
            &json!({
                "tools": [{
                    "name": "oversized",
                    "description": "x".repeat(MAX_TOOL_RECORD_BYTES),
                    "frameId": "main"
                }]
            }),
            "https://example.test",
        );
        state.apply_tools_removed(
            "session",
            &json!({
                "tools": [{"name": "tool_0", "frameId": "main"}]
            }),
        );
        assert!(state
            .tools("session")
            .unwrap_err()
            .starts_with(ERR_OUTPUT_TOO_LARGE));
    }

    #[test]
    fn isolates_tools_by_page_session() {
        let mut state = RuntimeState::default();
        state.apply_tools_added(
            "page-a",
            &json!({"tools": [{"name": "alpha", "frameId": "a"}]}),
            "https://a.test",
        );
        state.apply_tools_added(
            "page-b",
            &json!({"tools": [{"name": "beta", "frameId": "b"}]}),
            "https://b.test",
        );

        assert_eq!(state.tools("page-a").unwrap()[0].name, "alpha");
        assert_eq!(state.tools("page-b").unwrap()[0].name, "beta");

        state.clear_page_tools("page-a");
        assert!(state.tools("page-a").unwrap().is_empty());
        assert_eq!(state.tools("page-b").unwrap()[0].name, "beta");
    }
}
