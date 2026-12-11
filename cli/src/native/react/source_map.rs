//! Source mapping for the stack frames the React DevTools backend reports.
//!
//! A frame names a script URL and a position in that script. For a bundled
//! client chunk that is a position in the bundle, and for a Server Component
//! it is an `about://React/<Env>/<file>?<n>` URL with a position in the server
//! bundle. Neither is a place a reader can open.
//!
//! This follows what React DevTools does: find the script behind the frame,
//! read its `sourceMappingURL`, load that map, and look the position up. The
//! script list comes from `Debugger.scriptParsed`, and the map is loaded by
//! the browser, so it is fetched with the page's cookies and network route.
//! A frame that cannot be mapped is left as it was.

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::super::browser::BrowserManager;
use super::super::cdp::client::CdpClient;
use super::super::network::DomainFilter;

/// Largest source map that is read from the browser.
const MAX_MAP_BYTES: usize = 64 * 1024 * 1024;
/// Time allowed for mapping all frames of one command.
const SYMBOLICATION_BUDGET: Duration = Duration::from_secs(10);

/// A position in an original source file. Line and column are 1-based.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Original {
    pub file: String,
    pub line: i64,
    pub column: i64,
    /// Whether the source is on the map's ignore list, which marks framework
    /// and library code.
    pub ignored: bool,
}

/// A decoded source map. Index maps are kept as their sections.
#[derive(Debug)]
pub struct SourceMap {
    sections: Vec<Section>,
}

#[derive(Debug)]
struct Section {
    /// 0-based position in the generated file where the section starts.
    line: u32,
    column: u32,
    sources: Vec<String>,
    ignored: Vec<bool>,
    /// Sorted by generated position.
    mappings: Vec<Mapping>,
}

#[derive(Debug, Clone, Copy)]
struct Mapping {
    generated_line: u32,
    generated_column: u32,
    /// `None` marks generated code that has no original position.
    original: Option<(u32, u32, u32)>,
}

#[derive(Deserialize)]
struct RawMap {
    #[serde(default)]
    sections: Option<Vec<RawSection>>,
    #[serde(default)]
    mappings: Option<String>,
    #[serde(default)]
    sources: Vec<Option<String>>,
    #[serde(default, rename = "sourceRoot")]
    source_root: Option<String>,
    #[serde(default, rename = "ignoreList")]
    ignore_list: Option<Vec<u32>>,
    #[serde(default, rename = "x_google_ignoreList")]
    google_ignore_list: Option<Vec<u32>>,
}

#[derive(Deserialize)]
struct RawSection {
    offset: RawOffset,
    #[serde(default)]
    map: Option<RawMap>,
}

#[derive(Deserialize)]
struct RawOffset {
    line: u32,
    column: u32,
}

impl SourceMap {
    /// Parses a source map. `map_url` is where the map was loaded from, and
    /// relative source names are resolved against it.
    pub fn parse(text: &str, map_url: &str) -> Result<Self, String> {
        // Some servers prefix JSON with `)]}'` and a newline to stop it from
        // being loaded as a script.
        let text = match text.strip_prefix(")]}") {
            Some(rest) => rest.split_once('\n').map(|(_, json)| json).unwrap_or(""),
            None => text,
        };
        let raw: RawMap =
            serde_json::from_str(text).map_err(|e| format!("Invalid source map: {}", e))?;
        let mut sections = Vec::new();
        collect_sections(raw, 0, 0, map_url, &mut sections)?;
        sections.sort_by_key(|s| (s.line, s.column));
        Ok(Self { sections })
    }

    /// Maps a 1-based position in the generated file to its original position.
    pub fn lookup(&self, line: i64, column: i64) -> Option<Original> {
        let line = u32::try_from(line.checked_sub(1)?).ok()?;
        let column = u32::try_from(column.checked_sub(1)?).ok()?;
        let at = self
            .sections
            .partition_point(|s| (s.line, s.column) <= (line, column));
        let section = &self.sections[at.checked_sub(1)?];
        let local_line = line - section.line;
        let local_column = if local_line == 0 {
            column - section.column
        } else {
            column
        };

        let at = section.mappings.partition_point(|m| {
            (m.generated_line, m.generated_column) <= (local_line, local_column)
        });
        let mapping = section.mappings[at.checked_sub(1)?];
        if mapping.generated_line != local_line {
            return None;
        }
        let (source, original_line, original_column) = mapping.original?;
        let file = section.sources.get(source as usize)?;
        if file.is_empty() {
            return None;
        }
        Some(Original {
            file: file.clone(),
            line: i64::from(original_line) + 1,
            column: i64::from(original_column) + 1,
            ignored: section
                .ignored
                .get(source as usize)
                .copied()
                .unwrap_or(false),
        })
    }
}

fn collect_sections(
    raw: RawMap,
    line: u32,
    column: u32,
    map_url: &str,
    out: &mut Vec<Section>,
) -> Result<(), String> {
    if let Some(sections) = raw.sections {
        for section in sections {
            // A section may also point at a map by URL. Bundlers inline the
            // map, and the standard has deprecated the URL form.
            let Some(map) = section.map else {
                continue;
            };
            let section_column = if section.offset.line == 0 {
                column.saturating_add(section.offset.column)
            } else {
                section.offset.column
            };
            collect_sections(
                map,
                line.saturating_add(section.offset.line),
                section_column,
                map_url,
                out,
            )?;
        }
        return Ok(());
    }

    let root = raw.source_root.as_deref().unwrap_or("");
    let sources: Vec<String> = raw
        .sources
        .iter()
        .map(|name| match name {
            Some(name) => display_source(&resolve_source(name, root, map_url)),
            None => String::new(),
        })
        .collect();
    let mut ignored = vec![false; sources.len()];
    for index in raw
        .ignore_list
        .or(raw.google_ignore_list)
        .unwrap_or_default()
    {
        if let Some(flag) = ignored.get_mut(index as usize) {
            *flag = true;
        }
    }
    out.push(Section {
        line,
        column,
        sources,
        ignored,
        mappings: decode_mappings(raw.mappings.as_deref().unwrap_or(""))?,
    });
    Ok(())
}

/// Decodes the `mappings` field: lines separated by `;`, segments by `,`,
/// each segment a run of base64 VLQ numbers relative to the previous segment.
fn decode_mappings(mappings: &str) -> Result<Vec<Mapping>, String> {
    let mut out = Vec::new();
    let mut generated_line: u32 = 0;
    let (mut source, mut original_line, mut original_column) = (0i64, 0i64, 0i64);
    for line in mappings.split(';') {
        let mut generated_column = 0i64;
        let mut sorted = true;
        let line_start = out.len();
        for segment in line.split(',') {
            if segment.is_empty() {
                continue;
            }
            let mut fields = [0i64; 5];
            let count = decode_vlq_segment(segment, &mut fields)?;
            generated_column += fields[0];
            let original = if count >= 4 {
                source += fields[1];
                original_line += fields[2];
                original_column += fields[3];
                match (
                    u32::try_from(source),
                    u32::try_from(original_line),
                    u32::try_from(original_column),
                ) {
                    (Ok(source), Ok(line), Ok(column)) => Some((source, line, column)),
                    _ => return Err("Source map position is out of range".to_string()),
                }
            } else {
                None
            };
            let column = u32::try_from(generated_column)
                .map_err(|_| "Source map column is out of range".to_string())?;
            if out[line_start..]
                .last()
                .is_some_and(|m: &Mapping| m.generated_column > column)
            {
                sorted = false;
            }
            out.push(Mapping {
                generated_line,
                generated_column: column,
                original,
            });
        }
        if !sorted {
            out[line_start..].sort_by_key(|m| m.generated_column);
        }
        generated_line = generated_line
            .checked_add(1)
            .ok_or("Source map has too many lines")?;
    }
    Ok(out)
}

/// Decodes one segment into `fields` and returns how many numbers it held.
/// Numbers past the fifth are ignored.
fn decode_vlq_segment(segment: &str, fields: &mut [i64; 5]) -> Result<usize, String> {
    let mut count = 0;
    let mut value: u64 = 0;
    let mut shift = 0u32;
    for byte in segment.bytes() {
        let digit = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("Source map has an invalid mapping character".to_string()),
        };
        if shift > 60 {
            return Err("Source map has an oversized mapping number".to_string());
        }
        value |= u64::from(digit & 31) << shift;
        if digit & 32 != 0 {
            shift += 5;
            continue;
        }
        let magnitude = (value >> 1) as i64;
        if count < fields.len() {
            fields[count] = if value & 1 == 1 {
                -magnitude
            } else {
                magnitude
            };
        }
        count += 1;
        value = 0;
        shift = 0;
    }
    if shift != 0 {
        return Err("Source map has a truncated mapping number".to_string());
    }
    Ok(count)
}

/// Applies `sourceRoot` and resolves a relative name against the map's URL.
fn resolve_source(name: &str, root: &str, map_url: &str) -> String {
    let has_scheme = |s: &str| {
        s.split_once(':').is_some_and(|(scheme, _)| {
            !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        })
    };
    if has_scheme(name) {
        return name.to_string();
    }
    let joined = if root.is_empty() || name.starts_with('/') {
        name.to_string()
    } else {
        format!("{}/{}", root.trim_end_matches('/'), name)
    };
    if has_scheme(&joined) {
        return joined;
    }
    match url::Url::parse(map_url) {
        Ok(base) if matches!(base.scheme(), "http" | "https" | "file") => {
            base.join(&joined).map(|u| u.to_string()).unwrap_or(joined)
        }
        _ => joined,
    }
}

/// Turns a source name into the shortest form that still identifies the file:
/// a file system path for `file:` URLs, and a project-relative path for the
/// names bundlers invent.
fn display_source(source: &str) -> String {
    if let Some(path) = source.strip_prefix("file://") {
        return percent_decode(path);
    }
    for prefix in ["turbopack:///", "turbopack://"] {
        if let Some(rest) = source.strip_prefix(prefix) {
            let rest = rest.strip_prefix("[project]/").unwrap_or(rest);
            return percent_decode(rest);
        }
    }
    for prefix in ["webpack-internal:///", "webpack:///", "webpack://"] {
        if let Some(rest) = source.strip_prefix(prefix) {
            // `webpack://<namespace>/./<path>` and
            // `webpack-internal:///(<layer>)/./<path>`.
            let rest = match rest.split_once("/./") {
                Some((_, path)) => path,
                None => rest.strip_prefix("./").unwrap_or(rest),
            };
            return percent_decode(rest);
        }
    }
    source.to_string()
}

/// The script path inside a frame URL the DevTools backend reports, without
/// the `about://React/<Env>/` prefix and `?<n>` counter React adds for Server
/// Component frames. Used when a frame has no source map.
pub fn display_script(file: &str) -> String {
    let Some(rest) = file.strip_prefix("about://React/") else {
        return file.to_string();
    };
    let rest = rest.split_once('/').map(|(_, url)| url).unwrap_or(rest);
    let rest = match rest.rsplit_once('?') {
        Some((url, counter)) if counter.bytes().all(|b| b.is_ascii_digit()) => url,
        _ => rest,
    };
    match rest.strip_prefix("file://") {
        Some(path) => percent_decode(path),
        None => rest.to_string(),
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((high * 16 + low) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// Decodes the body of a `data:` URL, either base64 or percent-encoded.
fn decode_data_url(url: &str) -> Result<String, String> {
    let (header, body) = url
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(','))
        .ok_or("Malformed data URL")?;
    let bytes = if header
        .rsplit(';')
        .next()
        .is_some_and(|p| p.eq_ignore_ascii_case("base64"))
    {
        STANDARD
            .decode(percent_decode(body).trim())
            .map_err(|e| format!("Invalid base64 in data URL: {}", e))?
    } else {
        percent_decode(body).into_bytes()
    };
    String::from_utf8(bytes).map_err(|_| "Source map is not valid UTF-8".to_string())
}

fn is_frame(object: &serde_json::Map<String, Value>) -> bool {
    object.get("file").is_some_and(Value::is_string)
        && object.get("function").is_some_and(Value::is_string)
        && object.get("line").is_some_and(Value::is_number)
        && object.get("column").is_some_and(Value::is_number)
}

fn visit_frames(value: &mut Value, visit: &mut dyn FnMut(&mut serde_json::Map<String, Value>)) {
    match value {
        Value::Array(items) => {
            for item in items {
                visit_frames(item, visit);
            }
        }
        Value::Object(object) => {
            if is_frame(object) {
                visit(object);
            } else {
                for (_, child) in object.iter_mut() {
                    visit_frames(child, visit);
                }
            }
        }
        _ => {}
    }
}

/// Adds the original position to every stack frame in `collected` that a
/// source map covers: a `source` object with `file`, `line`, and `column`,
/// and `ignored: true` when the map lists the source as framework or library
/// code. Frames without a usable map are left untouched, and so is everything
/// when the browser has no `Debugger` domain.
pub async fn symbolicate_frames(
    mgr: &BrowserManager,
    filter: Option<&DomainFilter>,
    collected: &mut Value,
) {
    let mut files: HashSet<String> = HashSet::new();
    visit_frames(collected, &mut |frame| {
        if let Some(file) = frame.get("file").and_then(Value::as_str) {
            if !file.is_empty() {
                files.insert(file.to_string());
            }
        }
    });
    if files.is_empty() {
        return;
    }
    let Ok(session_id) = mgr.active_session_id().map(str::to_string) else {
        return;
    };
    let deadline = Instant::now() + SYMBOLICATION_BUDGET;
    let maps = match tokio::time::timeout_at(
        deadline.into(),
        load_maps(mgr, &session_id, filter, &files, deadline),
    )
    .await
    {
        Ok(maps) => maps,
        Err(_) => return,
    };
    if maps.is_empty() {
        return;
    }

    visit_frames(collected, &mut |frame| {
        let position = (
            frame.get("file").and_then(Value::as_str),
            frame.get("line").and_then(Value::as_i64),
            frame.get("column").and_then(Value::as_i64),
        );
        let (Some(file), Some(line), Some(column)) = position else {
            return;
        };
        let Some(original) = maps.get(file).and_then(|map| map.lookup(line, column)) else {
            return;
        };
        frame.insert(
            "source".to_string(),
            json!({ "file": original.file, "line": original.line, "column": original.column }),
        );
        if original.ignored {
            frame.insert("ignored".to_string(), Value::Bool(true));
        }
    });
}

/// Loads the source map of every script in `files` that has one, keyed by
/// script URL. Scripts that share a map share the decoded map.
async fn load_maps(
    mgr: &BrowserManager,
    session_id: &str,
    filter: Option<&DomainFilter>,
    files: &HashSet<String>,
    deadline: Instant,
) -> HashMap<String, std::sync::Arc<SourceMap>> {
    let mut out = HashMap::new();
    let client = &mgr.client;
    let map_urls = script_map_urls(client, session_id, files).await;
    if map_urls.is_empty() {
        return out;
    }
    let page_url = mgr.get_url().await.unwrap_or_default();
    let frame_id = client
        .send_command_no_params("Page.getFrameTree", Some(session_id))
        .await
        .ok()
        .and_then(|tree| {
            tree["frameTree"]["frame"]["id"]
                .as_str()
                .map(str::to_string)
        });

    let mut loaded: HashMap<String, Option<std::sync::Arc<SourceMap>>> = HashMap::new();
    for (script_url, map_url) in map_urls {
        if Instant::now() >= deadline {
            break;
        }
        let Some(resolved) = resolve_map_url(&map_url, &script_url, &page_url) else {
            continue;
        };
        if !loaded.contains_key(&resolved) {
            let text = if resolved.starts_with("data:") {
                decode_data_url(&resolved)
            } else {
                fetch_through_browser(client, session_id, frame_id.as_deref(), filter, &resolved)
                    .await
            };
            // A `data:` map has no location of its own; its relative sources
            // are relative to the script.
            let base = if resolved.starts_with("data:") {
                &script_url
            } else {
                &resolved
            };
            let map = text
                .and_then(|text| SourceMap::parse(&text, base))
                .ok()
                .map(std::sync::Arc::new);
            loaded.insert(resolved.clone(), map);
        }
        if let Some(Some(map)) = loaded.get(&resolved) {
            out.insert(script_url, std::sync::Arc::clone(map));
        }
    }
    out
}

/// The `sourceMapURL` of each script in `files`, as `Debugger.scriptParsed`
/// reports it. Enabling the debugger replays the event for every script the
/// page has loaded. The debugger is disabled again right away so that a
/// `debugger` statement cannot pause the page.
async fn script_map_urls(
    client: &CdpClient,
    session_id: &str,
    files: &HashSet<String>,
) -> HashMap<String, String> {
    let mut events = client.subscribe_methods(&["Debugger.scriptParsed"]);
    let enabled = client
        .send_command_no_params("Debugger.enable", Some(session_id))
        .await;
    let _ = client
        .send_command_no_params("Debugger.disable", Some(session_id))
        .await;
    let mut out = HashMap::new();
    if enabled.is_err() {
        return out;
    }
    while let Ok(event) = events.try_recv() {
        if event.session_id.as_deref() != Some(session_id) {
            continue;
        }
        let (Some(url), Some(map_url)) = (
            event.params.get("url").and_then(Value::as_str),
            event.params.get("sourceMapURL").and_then(Value::as_str),
        ) else {
            continue;
        };
        if !map_url.is_empty() && files.contains(url) {
            out.insert(url.to_string(), map_url.to_string());
        }
    }
    out
}

/// Resolves a script's `sourceMapURL`. A relative URL is relative to the
/// script, or to the page when the script has no location of its own, as with
/// the `about://React/` scripts React creates for Server Component frames.
fn resolve_map_url(map_url: &str, script_url: &str, page_url: &str) -> Option<String> {
    if map_url.starts_with("data:") {
        return Some(map_url.to_string());
    }
    let resolved = [script_url, page_url]
        .iter()
        .filter_map(|base| url::Url::parse(base).ok())
        .find(|base| matches!(base.scheme(), "http" | "https"))
        .and_then(|base| base.join(map_url).ok())
        .or_else(|| url::Url::parse(map_url).ok())?;
    matches!(resolved.scheme(), "http" | "https").then(|| resolved.to_string())
}

/// Loads `url` with `Network.loadNetworkResource`, which makes the request
/// from the page's frame: same cookies, proxy, and network route as the page.
/// With an allowed-domains list, a map on another domain is not requested.
async fn fetch_through_browser(
    client: &CdpClient,
    session_id: &str,
    frame_id: Option<&str>,
    filter: Option<&DomainFilter>,
    url: &str,
) -> Result<String, String> {
    if let Some(filter) = filter {
        filter.check_url(url)?;
    }
    let mut params = json!({
        "url": url,
        "options": { "disableCache": false, "includeCredentials": true },
    });
    if let Some(frame_id) = frame_id {
        params["frameId"] = json!(frame_id);
    }
    let result = client
        .send_command(
            "Network.loadNetworkResource",
            Some(params),
            Some(session_id),
        )
        .await?;
    let resource = &result["resource"];
    let handle = resource["stream"].as_str();
    let status = resource["httpStatusCode"].as_f64().unwrap_or(200.0);
    let ok = resource["success"].as_bool() == Some(true) && (200.0..300.0).contains(&status);
    let body = match (ok, handle) {
        (true, Some(handle)) => read_stream(client, session_id, handle).await,
        _ => Err(format!("Could not load source map {}", url)),
    };
    if let Some(handle) = handle {
        let _ = client
            .send_command(
                "IO.close",
                Some(json!({ "handle": handle })),
                Some(session_id),
            )
            .await;
    }
    body
}

async fn read_stream(client: &CdpClient, session_id: &str, handle: &str) -> Result<String, String> {
    let mut data: Vec<u8> = Vec::new();
    loop {
        let result = client
            .send_command(
                "IO.read",
                Some(json!({ "handle": handle, "size": 1024 * 1024 })),
                Some(session_id),
            )
            .await?;
        let chunk = result["data"].as_str().unwrap_or("");
        if result["base64Encoded"].as_bool() == Some(true) {
            data.extend(
                STANDARD
                    .decode(chunk)
                    .map_err(|e| format!("Invalid base64 chunk: {}", e))?,
            );
        } else {
            data.extend_from_slice(chunk.as_bytes());
        }
        if data.len() > MAX_MAP_BYTES {
            return Err("Source map is too large".to_string());
        }
        if result["eof"].as_bool().unwrap_or(true) {
            break;
        }
    }
    String::from_utf8(data).map_err(|_| "Source map is not valid UTF-8".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Line 1: column 1 maps to `a.ts` 1:1 and column 11 to the ignore-listed
    /// library file 5:3. Line 2: column 6 maps to `a.ts` 3:1.
    const PLAIN_MAP: &str = r#"{
        "version": 3,
        "sources": ["a.ts", "node_modules/lib/b.js"],
        "ignoreList": [1],
        "mappings": "AAAA,UCIE;KDFF"
    }"#;

    fn position(map: &SourceMap, line: i64, column: i64) -> Option<(String, i64, i64)> {
        map.lookup(line, column).map(|o| (o.file, o.line, o.column))
    }

    #[test]
    fn lookup_uses_the_closest_mapping_before_the_position() {
        let map = SourceMap::parse(PLAIN_MAP, "").unwrap();
        assert_eq!(position(&map, 1, 1), Some(("a.ts".to_string(), 1, 1)));
        assert_eq!(position(&map, 1, 10), Some(("a.ts".to_string(), 1, 1)));
        assert_eq!(
            position(&map, 1, 11),
            Some(("node_modules/lib/b.js".to_string(), 5, 3))
        );
        assert_eq!(
            position(&map, 1, 400),
            Some(("node_modules/lib/b.js".to_string(), 5, 3))
        );
        assert_eq!(position(&map, 2, 6), Some(("a.ts".to_string(), 3, 1)));

        // Before the first mapping of a line, past the last line, and
        // positions that are not 1-based.
        assert_eq!(position(&map, 2, 5), None);
        assert_eq!(position(&map, 3, 1), None);
        assert_eq!(position(&map, 0, 1), None);
        assert_eq!(position(&map, 1, 0), None);
    }

    #[test]
    fn lookup_reports_ignore_listed_sources() {
        let map = SourceMap::parse(PLAIN_MAP, "").unwrap();
        assert!(!map.lookup(1, 1).unwrap().ignored);
        assert!(map.lookup(1, 11).unwrap().ignored);

        let legacy = PLAIN_MAP.replace("ignoreList", "x_google_ignoreList");
        let map = SourceMap::parse(&legacy, "").unwrap();
        assert!(map.lookup(1, 11).unwrap().ignored);
    }

    #[test]
    fn index_map_sections_are_offset_into_the_generated_file() {
        let index = format!(
            r#"{{"version": 3, "sections": [
                {{"offset": {{"line": 0, "column": 0}}, "map": {}}},
                {{"offset": {{"line": 10, "column": 4}}, "map":
                    {{"version": 3, "sources": ["c.ts"], "mappings": "AAAA;AACA"}}}}
            ]}}"#,
            PLAIN_MAP
        );
        let map = SourceMap::parse(&index, "").unwrap();
        assert_eq!(position(&map, 2, 6), Some(("a.ts".to_string(), 3, 1)));
        // The second section starts at line 11, column 5.
        assert_eq!(position(&map, 11, 5), Some(("c.ts".to_string(), 1, 1)));
        assert_eq!(position(&map, 11, 4), None);
        assert_eq!(position(&map, 12, 1), Some(("c.ts".to_string(), 2, 1)));
    }

    #[test]
    fn mappings_decode_multi_digit_numbers_and_unmapped_segments() {
        // `gB` is 16. The one-number segment at column 16 has no source.
        let map = SourceMap::parse(
            r#"{"version": 3, "sources": ["a.ts"], "mappings": "AAAA,gB,gBAgBA"}"#,
            "",
        )
        .unwrap();
        assert_eq!(position(&map, 1, 16), Some(("a.ts".to_string(), 1, 1)));
        assert_eq!(position(&map, 1, 17), None);
        assert_eq!(position(&map, 1, 33), Some(("a.ts".to_string(), 17, 1)));

        assert!(SourceMap::parse(r#"{"sources": [], "mappings": "A*"}"#, "").is_err());
        assert!(SourceMap::parse(r#"{"sources": [], "mappings": "g"}"#, "").is_err());
        assert!(SourceMap::parse("not json", "").is_err());
    }

    #[test]
    fn parse_skips_an_xssi_prefix() {
        let map = SourceMap::parse(&format!(")]}}'\n{}", PLAIN_MAP), "").unwrap();
        assert_eq!(position(&map, 1, 1), Some(("a.ts".to_string(), 1, 1)));
    }

    #[test]
    fn sources_resolve_against_the_root_and_the_map_url() {
        let map = SourceMap::parse(
            r#"{"version": 3, "sourceRoot": "src", "sources": ["a.ts"], "mappings": "AAAA"}"#,
            "http://localhost:3000/assets/app.js.map",
        )
        .unwrap();
        assert_eq!(
            position(&map, 1, 1),
            Some(("http://localhost:3000/assets/src/a.ts".to_string(), 1, 1))
        );

        assert_eq!(
            display_source("file:///work/my%20app/page.tsx"),
            "/work/my app/page.tsx"
        );
        assert_eq!(
            display_source("turbopack:///[project]/app/page.tsx"),
            "app/page.tsx"
        );
        assert_eq!(
            display_source("webpack://_N_E/./app/page.tsx"),
            "app/page.tsx"
        );
        assert_eq!(
            display_source("webpack-internal:///(rsc)/./app/page.tsx"),
            "app/page.tsx"
        );
        assert_eq!(
            display_source("https://example.com/src/a.ts"),
            "https://example.com/src/a.ts"
        );
    }

    #[test]
    fn display_script_strips_what_react_adds_to_server_frames() {
        assert_eq!(
            display_script("about://React/Server/file:///app/.next/chunks/%5Broot%5D__0f._.js?14"),
            "/app/.next/chunks/[root]__0f._.js"
        );
        assert_eq!(
            display_script("about://React/Prerender/webpack-internal:///(rsc)/./app/page.tsx?3"),
            "webpack-internal:///(rsc)/./app/page.tsx"
        );
        assert_eq!(
            display_script("http://localhost:3000/_next/static/chunks/a.js?v=2"),
            "http://localhost:3000/_next/static/chunks/a.js?v=2"
        );
    }

    #[test]
    fn data_urls_decode_base64_and_percent_encoding() {
        let json = r#"{"sources":["a.ts"]}"#;
        let base64 = format!(
            "data:application/json;charset=utf-8;base64,{}",
            STANDARD.encode(json)
        );
        assert_eq!(decode_data_url(&base64).unwrap(), json);
        assert_eq!(
            decode_data_url("data:application/json,%7B%22sources%22%3A%5B%22a.ts%22%5D%7D")
                .unwrap(),
            json
        );
        assert!(decode_data_url("data:application/json;base64").is_err());
        assert!(decode_data_url("data:;base64,***").is_err());
    }

    #[test]
    fn map_urls_resolve_against_the_script_or_the_page() {
        let page = "http://localhost:3000/streaming";
        assert_eq!(
            resolve_map_url("a.js.map", "http://localhost:3000/_next/static/a.js", page).as_deref(),
            Some("http://localhost:3000/_next/static/a.js.map")
        );
        // React's Server Component scripts have no location of their own.
        assert_eq!(
            resolve_map_url(
                "/__nextjs_source-map?filename=x",
                "about://React/Server/file:///app/x.js?4",
                page
            )
            .as_deref(),
            Some("http://localhost:3000/__nextjs_source-map?filename=x")
        );
        assert_eq!(
            resolve_map_url("data:application/json,{}", "", page).as_deref(),
            Some("data:application/json,{}")
        );
        // Only maps the browser would load over HTTP are requested.
        assert_eq!(resolve_map_url("file:///etc/passwd", "", page), None);
        assert_eq!(resolve_map_url("a.js.map", "", "about:blank"), None);
    }

    #[test]
    fn frames_are_found_wherever_they_are_nested() {
        let mut collected = json!([{
            "stack": [{ "function": "A", "file": "a.js", "line": 1, "column": 1 }],
            "suspendedBy": [{
                "owner": { "name": "B", "stack": [
                    { "function": "B", "file": "b.js", "line": 2, "column": 3 }
                ] },
                "rects": [{ "x": 1, "y": 2, "width": 3, "height": 4 }]
            }]
        }]);
        let mut files = Vec::new();
        visit_frames(&mut collected, &mut |frame| {
            files.push(frame["file"].as_str().unwrap().to_string());
        });
        assert_eq!(files, ["a.js", "b.js"]);
    }
}
