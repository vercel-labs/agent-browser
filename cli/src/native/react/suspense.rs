//! React Suspense boundary introspection: walker data types, classifier, and
//! human-readable report.
//!
//! The classifier labels and recommendations are React-Suspense-general —
//! they describe what kind of thing is making a boundary suspend (`client-hook`,
//! `request-api`, `server-fetch`, `cache`, `stream`, `framework`, `unknown`)
//! and a high-level direction for fixing it. Framework-specific reasoning
//! (e.g. Next.js PPR push vs goto semantics) is left to the caller.

use crate::output::escape_inline;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

use super::source_map::display_script;

/// One stack frame. `file`, `line`, and `column` are what the DevTools backend
/// reports: a position in the script that ran. For Server Components `file`
/// is an `about://React/<Env>/<file>?<n>` URL and the position refers to the
/// server bundle.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct StackFrame {
    pub function: String,
    pub file: String,
    pub line: i64,
    pub column: i64,
    /// The position in the original source, when a source map covers the
    /// frame.
    #[serde(default)]
    pub source: Option<SourceLocation>,
    /// Whether the source map lists the source as framework or library code.
    #[serde(default)]
    pub ignored: bool,
}

/// A position in an original source file.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceLocation {
    pub file: String,
    pub line: i64,
    pub column: i64,
}

impl StackFrame {
    /// The file to show for the frame: the original source when it is known,
    /// otherwise the script path without the decoration React adds.
    fn display_file(&self) -> String {
        match &self.source {
            Some(source) => source.file.clone(),
            None => display_script(&self.file),
        }
    }

    fn display_line(&self) -> i64 {
        self.source.as_ref().map_or(self.line, |s| s.line)
    }

    fn display_column(&self) -> i64 {
        self.source.as_ref().map_or(self.column, |s| s.column)
    }

    /// `file:line`.
    fn display_line_ref(&self) -> String {
        format!("{}:{}", self.display_file(), self.display_line())
    }

    /// `file:line:column`.
    fn display_position(&self) -> String {
        format!("{}:{}", self.display_line_ref(), self.display_column())
    }

    /// Whether the frame is framework or library code rather than the app's.
    fn is_frameworkish(&self) -> bool {
        self.ignored
            || is_frameworkish_path(&self.file)
            || self
                .source
                .as_ref()
                .is_some_and(|s| is_frameworkish_path(&s.file))
    }
}

/// A rectangle a boundary's content occupies, in CSS pixels relative to the
/// document.
#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// A Suspense boundary as collected by `scripts::SUSPENSE_WALK`.
#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Boundary {
    pub id: i64,
    /// 0 for the root boundary, which stands for the shell.
    #[serde(rename = "parentID")]
    pub parent_id: i64,
    pub name: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    pub is_suspended: bool,
    pub environments: Vec<String>,
    /// Whether any suspender is not already a suspender of an ancestor.
    #[serde(default)]
    pub has_unique_suspenders: bool,
    /// Zero-based step in the default DevTools Suspense timeline. All roots
    /// share step 0. Boundaries without a step have no index.
    #[serde(default)]
    pub load_order: Option<usize>,
    /// `None` when the backend did not measure the boundary.
    #[serde(default)]
    pub rects: Option<Vec<Rect>>,
    /// Preview of the `fallback` prop, for example `<section />`.
    #[serde(default)]
    pub fallback: Option<String>,
    /// Where the boundary's JSX was created, innermost frame first.
    #[serde(default)]
    pub stack: Option<Vec<StackFrame>>,
    pub owners: Vec<Owner>,
    pub suspended_by: Vec<Suspender>,
    pub unknown_suspenders: Option<String>,
}

impl Boundary {
    /// Whether the report counts this boundary as a dynamic hole: a non-root
    /// boundary that is suspended now or has a recorded or unknown suspender.
    /// `react suspense --only-dynamic` keeps exactly these boundaries.
    pub fn is_dynamic_hole(&self) -> bool {
        self.parent_id != 0
            && (self.is_suspended
                || !self.suspended_by.is_empty()
                || self.unknown_suspenders.is_some())
    }

    /// The innermost frame of the JSX that created the boundary.
    fn source(&self) -> Option<&StackFrame> {
        self.stack.as_ref().and_then(|s| s.first())
    }
}

/// A component in an owner chain.
#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct Owner {
    pub name: String,
    pub env: Option<String>,
    /// Where the component's JSX was created, innermost frame first.
    #[serde(default)]
    pub stack: Option<Vec<StackFrame>>,
}

impl Owner {
    fn source(&self) -> Option<&StackFrame> {
        self.stack.as_ref().and_then(|s| s.first())
    }
}

/// One thing a boundary waited for: an I/O entry and the await that made the
/// boundary depend on it.
#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Suspender {
    /// Name of the I/O, for example `fetch`, `cookies`, or `rsc stream`.
    pub name: String,
    pub description: String,
    /// Preview of the awaited value.
    #[serde(default)]
    pub value: String,
    /// DevTools treats thenables without a fulfillment or rejection marker as
    /// `pending`. Non-thenable values have no status.
    #[serde(default)]
    pub status: Option<String>,
    /// Start and end of the I/O in milliseconds on the page's performance
    /// timeline.
    #[serde(default)]
    pub start: Option<f64>,
    #[serde(default)]
    pub end: Option<f64>,
    pub duration: i64,
    #[serde(default)]
    pub byte_size: Option<i64>,
    /// Environment the I/O ran in, for example `Server`.
    pub env: Option<String>,
    /// Where the I/O was started.
    #[serde(default)]
    pub stack: Option<Vec<StackFrame>>,
    /// Component that started the I/O.
    #[serde(default)]
    pub owner: Option<Owner>,
    /// Environment the await ran in.
    #[serde(default)]
    pub await_env: Option<String>,
    /// Where the I/O was awaited.
    #[serde(default)]
    pub await_stack: Option<Vec<StackFrame>>,
    /// Component that awaited the I/O.
    #[serde(default)]
    pub await_owner: Option<Owner>,
}

impl Suspender {
    fn owner_name(&self) -> Option<&str> {
        self.owner.as_ref().map(|o| o.name.as_str())
    }

    fn await_owner_name(&self) -> Option<&str> {
        self.await_owner.as_ref().map(|o| o.name.as_str())
    }

    /// Where the component that started the I/O was rendered, or where the
    /// I/O was started when it has no owner.
    fn owner_frames(&self) -> Option<&[StackFrame]> {
        self.owner
            .as_ref()
            .and_then(|o| o.stack.as_deref())
            .or(self.stack.as_deref())
    }

    /// Where the awaiting component was rendered, or where the await happened
    /// when it has no owner.
    fn await_frames(&self) -> Option<&[StackFrame]> {
        self.await_owner
            .as_ref()
            .and_then(|o| o.stack.as_deref())
            .or(self.await_stack.as_deref())
    }

    /// The I/O description, or the awaited value's preview when it has none.
    fn summary(&self) -> &str {
        if self.description.is_empty() {
            &self.value
        } else {
            &self.description
        }
    }
}

/// Reduces collector output to the boundaries `--only-dynamic` keeps. It
/// filters the collected JSON rather than serializing `boundaries`, so every
/// collected field survives.
pub fn only_dynamic_json(collected: &Value, boundaries: &[Boundary]) -> Value {
    let items = collected.as_array().map(Vec::as_slice).unwrap_or_default();
    Value::Array(
        items
            .iter()
            .zip(boundaries)
            .filter(|(_, b)| b.is_dynamic_hole())
            .map(|(item, _)| item.clone())
            .collect(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockerKind {
    ClientHook,
    RequestApi,
    ServerFetch,
    Stream,
    Cache,
    Framework,
    Unknown,
}

impl BlockerKind {
    fn label(self) -> &'static str {
        match self {
            Self::ClientHook => "client-hook",
            Self::RequestApi => "request-api",
            Self::ServerFetch => "server-fetch",
            Self::Stream => "stream",
            Self::Cache => "cache",
            Self::Framework => "framework",
            Self::Unknown => "unknown",
        }
    }

    fn weight(self) -> i32 {
        match self {
            Self::ClientHook => 7,
            Self::RequestApi => 6,
            Self::ServerFetch => 5,
            Self::Cache => 4,
            Self::Stream => 3,
            Self::Unknown => 2,
            Self::Framework => 1,
        }
    }

    fn actionability(self) -> i32 {
        match self {
            Self::ClientHook => 90,
            Self::RequestApi => 88,
            Self::ServerFetch => 82,
            Self::Cache => 74,
            Self::Stream => 60,
            Self::Unknown => 35,
            Self::Framework => 18,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryKind {
    RouteSegment,
    ExplicitSuspense,
    Component,
}

impl BoundaryKind {
    fn label(self) -> &'static str {
        match self {
            Self::RouteSegment => "route-segment",
            Self::ExplicitSuspense => "explicit-suspense",
            Self::Component => "component",
        }
    }

    fn weight(self) -> i32 {
        match self {
            Self::RouteSegment => 3,
            Self::ExplicitSuspense => 2,
            Self::Component => 1,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActionableBlocker {
    pub key: String,
    pub name: String,
    pub kind: BlockerKind,
    pub env: Option<String>,
    pub description: String,
    pub owner_name: Option<String>,
    pub awaiter_name: Option<String>,
    pub source_frame: Option<StackFrame>,
    pub owner_frame: Option<StackFrame>,
    pub awaiter_frame: Option<StackFrame>,
    pub actionability: i32,
    pub suggestion: String,
}

#[derive(Debug, Clone)]
pub struct BoundaryInsight {
    pub id: i64,
    pub name: Option<String>,
    pub boundary_kind: BoundaryKind,
    pub environments: Vec<String>,
    pub source: Option<StackFrame>,
    pub rendered_by: Vec<Owner>,
    pub primary_blocker: Option<ActionableBlocker>,
    pub blockers: Vec<ActionableBlocker>,
    pub unknown_suspenders: Option<String>,
    pub actionability: i32,
    pub recommendation: String,
}

#[derive(Debug, Clone)]
pub struct RootCauseGroup {
    pub kind: BlockerKind,
    pub name: String,
    pub source_frame: Option<StackFrame>,
    pub boundary_names: Vec<String>,
    pub count: usize,
    pub actionability: i32,
    pub suggestion: String,
}

pub struct AnalysisReport {
    pub total_boundaries: usize,
    pub dynamic_hole_count: usize,
    pub static_count: usize,
    pub holes: Vec<BoundaryInsight>,
    pub statics: Vec<StaticBoundarySummary>,
    pub root_causes: Vec<RootCauseGroup>,
    pub files_to_read: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct StaticBoundarySummary {
    pub name: Option<String>,
    pub source: Option<StackFrame>,
    pub rendered_by: Vec<Owner>,
}

pub fn format_suspense_report(boundaries: &[Boundary], only_dynamic: bool) -> String {
    let report = analyze_boundaries(boundaries);
    let mut out = format_report(&report, only_dynamic);
    let details = format_boundary_details(boundaries, only_dynamic);
    if !details.is_empty() {
        out.truncate(out.trim_end().len());
        out.push_str("\n\n");
        out.push_str(&details.join("\n"));
    }
    out
}

fn analyze_boundaries(boundaries: &[Boundary]) -> AnalysisReport {
    let mut holes: Vec<&Boundary> = Vec::new();
    let mut statics_raw: Vec<&Boundary> = Vec::new();

    for b in boundaries {
        if b.parent_id == 0 {
            continue;
        }
        if b.is_dynamic_hole() {
            holes.push(b);
        } else {
            statics_raw.push(b);
        }
    }

    let mut hole_insights: Vec<BoundaryInsight> = holes.iter().map(|b| build_insight(b)).collect();
    hole_insights.sort_by(|a, b| {
        b.actionability.cmp(&a.actionability).then_with(|| {
            b.boundary_kind
                .weight()
                .cmp(&a.boundary_kind.weight())
                .then_with(|| b.blockers.len().cmp(&a.blockers.len()))
                .then_with(|| {
                    a.name
                        .as_deref()
                        .unwrap_or("")
                        .cmp(b.name.as_deref().unwrap_or(""))
                })
        })
    });

    let static_summaries: Vec<StaticBoundarySummary> = statics_raw
        .iter()
        .map(|b| StaticBoundarySummary {
            name: b.name.clone(),
            source: b.source().cloned(),
            rendered_by: b.owners.clone(),
        })
        .collect();

    let root_causes = build_root_causes(&hole_insights);
    let files_to_read = collect_files_to_read(&hole_insights, &root_causes);

    AnalysisReport {
        total_boundaries: hole_insights.len() + static_summaries.len(),
        dynamic_hole_count: hole_insights.len(),
        static_count: static_summaries.len(),
        holes: hole_insights,
        statics: static_summaries,
        root_causes,
        files_to_read,
    }
}

fn build_insight(b: &Boundary) -> BoundaryInsight {
    let boundary_kind = infer_boundary_kind(b);
    let mut blockers: Vec<ActionableBlocker> = b
        .suspended_by
        .iter()
        .map(build_actionable_blocker)
        .collect();
    blockers.sort_by(|a, b| {
        b.actionability.cmp(&a.actionability).then_with(|| {
            b.kind
                .weight()
                .cmp(&a.kind.weight())
                .then_with(|| a.name.cmp(&b.name))
        })
    });
    let primary = blockers.first().cloned();
    let recommendation = recommend_fix(
        boundary_kind,
        primary.as_ref(),
        b.unknown_suspenders.as_deref(),
    );
    let primary_action = primary.as_ref().map(|p| p.actionability).unwrap_or(0);
    let base_action = if boundary_kind == BoundaryKind::RouteSegment {
        55
    } else {
        0
    };

    BoundaryInsight {
        id: b.id,
        name: b.name.clone(),
        boundary_kind,
        environments: b.environments.clone(),
        source: b.source().cloned(),
        rendered_by: b.owners.clone(),
        primary_blocker: primary,
        blockers,
        unknown_suspenders: b.unknown_suspenders.clone(),
        actionability: primary_action.max(base_action),
        recommendation,
    }
}

fn build_actionable_blocker(s: &Suspender) -> ActionableBlocker {
    let owner_frame = pick_preferred_frame(s.owner_frames());
    let awaiter_frame = pick_preferred_frame(s.await_frames());
    let source_frame = owner_frame.clone().or_else(|| awaiter_frame.clone());
    let kind = classify_blocker(s, source_frame.as_ref());
    let suggestion = suggest_blocker_fix(kind);
    let mut actionability = kind.actionability();
    if let Some(ref frame) = source_frame {
        if !frame.is_frameworkish() {
            actionability += 8;
        }
    }
    if s.owner_name().is_some() || s.await_owner_name().is_some() {
        actionability += 4;
    }
    if actionability > 100 {
        actionability = 100;
    }
    let key = build_blocker_key(&s.name, kind, source_frame.as_ref());

    ActionableBlocker {
        key,
        name: s.name.clone(),
        kind,
        env: s.env.clone(),
        description: s.summary().to_string(),
        owner_name: s.owner_name().map(str::to_string),
        awaiter_name: s.await_owner_name().map(str::to_string),
        source_frame,
        owner_frame,
        awaiter_frame,
        actionability,
        suggestion,
    }
}

fn infer_boundary_kind(b: &Boundary) -> BoundaryKind {
    let owner_names: Vec<&str> = b.owners.iter().map(|o| o.name.as_str()).collect();
    let name_ends_slash = b.name.as_ref().is_some_and(|n| n.ends_with('/'));
    if name_ends_slash
        || owner_names.contains(&"LoadingBoundary")
        || owner_names.contains(&"OuterLayoutRouter")
    {
        return BoundaryKind::RouteSegment;
    }
    let name_has_suspense = b.name.as_ref().is_some_and(|n| n.contains("Suspense"));
    if name_has_suspense || owner_names.iter().any(|n| n.contains("Suspense")) {
        return BoundaryKind::ExplicitSuspense;
    }
    BoundaryKind::Component
}

fn classify_blocker(s: &Suspender, source_frame: Option<&StackFrame>) -> BlockerKind {
    let name = s.name.to_lowercase();
    match name.as_str() {
        "usepathname"
        | "useparams"
        | "usesearchparams"
        | "useselectedlayoutsegments"
        | "useselectedlayoutsegment"
        | "userouter" => return BlockerKind::ClientHook,
        "cookies" | "headers" | "connection" | "params" | "searchparams" | "draftmode" => {
            return BlockerKind::RequestApi
        }
        _ => {}
    }
    if name == "rsc stream" {
        return BlockerKind::Stream;
    }
    if name.contains("fetch") {
        return BlockerKind::ServerFetch;
    }
    if name.contains("cache") || s.summary().to_lowercase().contains("cache") {
        return BlockerKind::Cache;
    }
    if name.starts_with("use") {
        return BlockerKind::ClientHook;
    }
    if let Some(frame) = source_frame {
        if frame.is_frameworkish() {
            return BlockerKind::Framework;
        }
    }
    BlockerKind::Unknown
}

fn suggest_blocker_fix(kind: BlockerKind) -> String {
    match kind {
        BlockerKind::ClientHook => "Move route hooks behind a smaller client Suspense or provide a real non-null loading fallback for this segment.",
        BlockerKind::RequestApi => "Push request-bound reads to a smaller server leaf, or cache around them so the parent shell can stay static.",
        BlockerKind::ServerFetch => "Split static shell content from data widgets, then push the fetch into smaller Suspense leaves or cache it.",
        BlockerKind::Cache => "This looks cache-related; check whether \"use cache\" or runtime prefetch can eliminate the suspension.",
        BlockerKind::Stream => "A stream is still pending here; extract static siblings outside the boundary and push the stream consumer deeper.",
        BlockerKind::Framework => "This currently looks framework-driven; find the nearest user-owned caller above it before changing code.",
        BlockerKind::Unknown => "Inspect the nearest user-owned owner/awaiter frame and verify whether this suspender really belongs at this boundary.",
    }.to_string()
}

fn recommend_fix(
    boundary_kind: BoundaryKind,
    primary: Option<&ActionableBlocker>,
    unknown_suspenders: Option<&str>,
) -> String {
    if boundary_kind == BoundaryKind::RouteSegment
        && primary.is_some_and(|p| p.kind == BlockerKind::ClientHook)
    {
        return "This route segment is suspending on client hooks. Check loading.tsx first; if it is null or visually empty, fix the fallback before chasing deeper push-down work.".to_string();
    }
    if let Some(p) = primary {
        match p.kind {
            BlockerKind::ClientHook => {
                return "Push the hook-using client UI behind a smaller local Suspense boundary so the parent shell can prerender.".to_string();
            }
            BlockerKind::RequestApi | BlockerKind::ServerFetch => {
                return "Push the request-bound async work into a smaller leaf or split static siblings out of this boundary.".to_string();
            }
            BlockerKind::Cache => {
                return "Check whether caching or runtime prefetch can move this personalized content into the shell.".to_string();
            }
            BlockerKind::Stream => {
                return "Keep the stream behind Suspense, but extract any static shell content outside the boundary.".to_string();
            }
            BlockerKind::Framework => {
                return "The top blocker still looks framework-heavy. Find the nearest user-owned caller before changing boundary placement.".to_string();
            }
            _ => {}
        }
    }
    if let Some(reason) = unknown_suspenders {
        return format!(
            "React could not identify the suspender ({}). Investigate the nearest user-owned owner or awaiter frame.",
            reason
        );
    }
    "No primary blocker was identified. Inspect the boundary source and owner chain directly."
        .to_string()
}

fn pick_preferred_frame(stack: Option<&[StackFrame]>) -> Option<StackFrame> {
    let s = stack?;
    if s.is_empty() {
        return None;
    }
    s.iter()
        .find(|f| !f.is_frameworkish())
        .cloned()
        .or_else(|| s.first().cloned())
}

fn is_frameworkish_path(file: &str) -> bool {
    file.contains("/node_modules/")
}

fn build_blocker_key(name: &str, kind: BlockerKind, source_frame: Option<&StackFrame>) -> String {
    match source_frame {
        None => format!("{}:{}:unknown", kind.label(), name),
        Some(f) => format!("{}:{}:{}", kind.label(), name, f.display_line_ref()),
    }
}

fn build_root_causes(holes: &[BoundaryInsight]) -> Vec<RootCauseGroup> {
    let mut groups: HashMap<&String, RootCauseGroup> = HashMap::new();
    for hole in holes {
        let Some(blocker) = &hole.primary_blocker else {
            continue;
        };
        let display_name = hole
            .name
            .clone()
            .unwrap_or_else(|| format!("boundary-{}", hole.id));
        groups
            .entry(&blocker.key)
            .and_modify(|existing| {
                existing.boundary_names.push(display_name.clone());
                existing.count += 1;
                if blocker.actionability > existing.actionability {
                    existing.actionability = blocker.actionability;
                }
            })
            .or_insert_with(|| RootCauseGroup {
                kind: blocker.kind,
                name: blocker.name.clone(),
                source_frame: blocker.source_frame.clone(),
                boundary_names: vec![display_name],
                count: 1,
                actionability: blocker.actionability,
                suggestion: blocker.suggestion.clone(),
            });
    }
    let mut out: Vec<RootCauseGroup> = groups.into_values().collect();
    out.sort_by(|a, b| {
        let score_a = (a.count as i32) * a.actionability;
        let score_b = (b.count as i32) * b.actionability;
        // The groups come out of a HashMap, so break every tie to keep the
        // report order stable between runs.
        score_b
            .cmp(&score_a)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.source_frame.cmp(&b.source_frame))
    });
    out
}

fn collect_files_to_read(holes: &[BoundaryInsight], root_causes: &[RootCauseGroup]) -> Vec<String> {
    let mut counts: HashMap<String, i32> = HashMap::new();
    let mut add = |f: Option<&StackFrame>| {
        if let Some(path) = f.map(StackFrame::display_file) {
            if !path.is_empty() {
                *counts.entry(path).or_insert(0) += 1;
            }
        }
    };
    for hole in holes {
        add(hole.source.as_ref());
        if let Some(pb) = &hole.primary_blocker {
            add(pb.source_frame.as_ref());
        }
        for owner in &hole.rendered_by {
            add(owner.source());
        }
    }
    for cause in root_causes {
        add(cause.source_frame.as_ref());
    }

    let mut entries: Vec<(String, i32)> = counts.into_iter().collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    entries.into_iter().take(12).map(|(f, _)| f).collect()
}

fn escape_cell(s: &str) -> String {
    s.replace('|', "\\|")
}

fn format_report(report: &AnalysisReport, only_dynamic: bool) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push("# Suspense Boundary Analysis".to_string());
    if only_dynamic {
        lines.push(format!(
            "# {} dynamic holes (static boundaries hidden; pass without --only-dynamic to see them)",
            report.dynamic_hole_count
        ));
    } else {
        lines.push(format!(
            "# {} boundaries: {} dynamic holes, {} static",
            report.total_boundaries, report.dynamic_hole_count, report.static_count
        ));
    }
    lines.push(String::new());

    if !report.holes.is_empty() {
        lines.push("## Summary".to_string());
        if let Some(top) = report.holes.first() {
            if let Some(blocker) = &top.primary_blocker {
                lines.push(format!(
                    "- Top actionable hole: {} - {} ({})",
                    top.name.clone().unwrap_or_else(|| "(unnamed)".into()),
                    blocker.name,
                    blocker.kind.label()
                ));
                lines.push(format!("- Suggested next step: {}", top.recommendation));
            }
        }
        if let Some(root) = report.root_causes.first() {
            lines.push(format!(
                "- Most common root cause: {} ({}) affecting {} boundar{}",
                root.name,
                root.kind.label(),
                root.count,
                if root.count == 1 { "y" } else { "ies" }
            ));
        }
        lines.push(String::new());

        lines.push("## Quick Reference".to_string());
        lines.push(
            "| Boundary | Type | Primary blocker | Source | Suggested next step |".to_string(),
        );
        lines.push("| --- | --- | --- | --- | --- |".to_string());
        for hole in &report.holes {
            let blocker = &hole.primary_blocker;
            let source = match blocker.as_ref().and_then(|b| b.source_frame.as_ref()) {
                Some(f) => f.display_line_ref(),
                None => match &hole.source {
                    Some(s) => s.display_line_ref(),
                    None => "unknown".to_string(),
                },
            };
            let blocker_text = match blocker {
                Some(b) => format!("{} ({})", b.name, b.kind.label()),
                None => "unknown".to_string(),
            };
            lines.push(format!(
                "| {} | {} | {} | {} | {} |",
                escape_cell(hole.name.as_deref().unwrap_or("(unnamed)")),
                hole.boundary_kind.label(),
                escape_cell(&blocker_text),
                escape_cell(&source),
                escape_cell(&hole.recommendation),
            ));
        }
        lines.push(String::new());

        if !report.files_to_read.is_empty() {
            lines.push("## Files to Read".to_string());
            for file in &report.files_to_read {
                lines.push(format!("- {}", file));
            }
            lines.push(String::new());
        }

        if !report.root_causes.is_empty() {
            lines.push("## Root Causes".to_string());
            for cause in &report.root_causes {
                let source = match &cause.source_frame {
                    Some(f) => f.display_line_ref(),
                    None => "unknown".to_string(),
                };
                lines.push(format!(
                    "- {} ({}) at {} - affects {} boundar{}",
                    cause.name,
                    cause.kind.label(),
                    source,
                    cause.count,
                    if cause.count == 1 { "y" } else { "ies" }
                ));
                lines.push(format!("  next step: {}", cause.suggestion));
                lines.push(format!("  boundaries: {}", cause.boundary_names.join(", ")));
            }
            lines.push(String::new());
        }
    }

    if !only_dynamic && !report.statics.is_empty() {
        lines.push("## Static (not suspended)".to_string());
        for b in &report.statics {
            let name = b.name.clone().unwrap_or_else(|| "(unnamed)".into());
            let src = match &b.source {
                Some(s) => format!(" at {}", s.display_position()),
                None => String::new(),
            };
            lines.push(format!("  {}{}", name, src));
        }
    }

    lines.join("\n")
}

/// The `## Boundaries` section: one block per boundary with everything the
/// collector reports for it. With `only_dynamic` it lists the dynamic holes;
/// otherwise every boundary, the root included.
fn format_boundary_details(boundaries: &[Boundary], only_dynamic: bool) -> Vec<String> {
    let shown: Vec<&Boundary> = tree_order(boundaries)
        .into_iter()
        .filter(|b| !only_dynamic || b.is_dynamic_hole())
        .collect();
    if shown.is_empty() {
        return Vec::new();
    }
    let labels: HashMap<i64, String> = boundaries
        .iter()
        .map(|b| (b.id, boundary_label(b)))
        .collect();

    let mut lines = vec![
        "## Boundaries".to_string(),
        format!(
            "{} in tree order. Times are milliseconds since the page started loading. Stack frames are innermost first.",
            if only_dynamic {
                "Dynamic holes"
            } else {
                "Every boundary"
            }
        ),
    ];
    for b in shown {
        lines.push(String::new());
        push_boundary_block(&mut lines, b, &labels);
    }
    lines
}

/// Boundaries with each parent before its children and siblings in collector
/// order. A boundary whose parent was not collected starts its own tree.
fn tree_order(boundaries: &[Boundary]) -> Vec<&Boundary> {
    let ids: HashSet<i64> = boundaries.iter().map(|b| b.id).collect();
    let mut children: HashMap<i64, Vec<usize>> = HashMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for (i, b) in boundaries.iter().enumerate() {
        if b.parent_id != b.id && ids.contains(&b.parent_id) {
            children.entry(b.parent_id).or_default().push(i);
        } else {
            roots.push(i);
        }
    }

    let mut visited = vec![false; boundaries.len()];
    let mut out: Vec<&Boundary> = Vec::with_capacity(boundaries.len());
    let mut pending: Vec<usize> = roots.into_iter().rev().collect();
    while let Some(i) = pending.pop() {
        if std::mem::replace(&mut visited[i], true) {
            continue;
        }
        out.push(&boundaries[i]);
        // Taking the list keeps the walk linear when several boundaries
        // share an id.
        if let Some(kids) = children.remove(&boundaries[i].id) {
            pending.extend(kids.into_iter().rev());
        }
    }
    // Boundaries only reachable through a parent cycle still get printed.
    for (i, b) in boundaries.iter().enumerate() {
        if !visited[i] {
            out.push(b);
        }
    }
    out
}

/// The longest boundary name the report prints. The label is repeated in the
/// `Parent` line of every child, so an unbounded name multiplies.
const MAX_BOUNDARY_NAME_CHARS: usize = 120;

fn boundary_label(b: &Boundary) -> String {
    let name = b.name.as_deref().unwrap_or("(unnamed)");
    let name = if let Some((end, _)) = name.char_indices().nth(MAX_BOUNDARY_NAME_CHARS) {
        format!("{}...", plain(&name[..end]))
    } else {
        plain(name)
    };
    format!("{} (id {})", name, b.id)
}

fn push_boundary_block(lines: &mut Vec<String>, b: &Boundary, labels: &HashMap<i64, String>) {
    lines.push(format!("### {}", boundary_label(b)));
    if b.parent_id == 0 {
        lines.push("- Parent: none, this is the root boundary (the shell)".to_string());
    } else {
        let parent = labels
            .get(&b.parent_id)
            .cloned()
            .unwrap_or_else(|| format!("id {}", b.parent_id));
        lines.push(format!("- Parent: {}", parent));
    }
    lines.push(format!(
        "- State: {}",
        if b.is_suspended {
            "suspended, showing its fallback"
        } else {
            "resolved"
        }
    ));
    if !b.environments.is_empty() {
        lines.push(format!(
            "- Environments: {}",
            plain(&b.environments.join(", "))
        ));
    }
    if let Some(key) = &b.key {
        lines.push(format!("- Key: {}", code(key)));
    }
    if let Some(fallback) = &b.fallback {
        lines.push(format!("- Fallback: {}", code(fallback)));
    }
    if let Some(step) = b.load_order {
        lines.push(format!("- DevTools timeline step: {step}"));
    }
    lines.push(format!(
        "- Suspenders not shared with an ancestor: {}",
        if b.has_unique_suspenders { "yes" } else { "no" }
    ));
    lines.push(format!(
        "- Rects: {}",
        match b.rects.as_deref() {
            None => "not measured".to_string(),
            Some([]) => "none".to_string(),
            Some(rects) => rects
                .iter()
                .map(|r| format!(
                    "x={} y={} width={} height={}",
                    number(r.x),
                    number(r.y),
                    number(r.width),
                    number(r.height)
                ))
                .collect::<Vec<_>>()
                .join("; "),
        }
    ));
    push_stack(lines, "", "Created at", b.stack.as_deref());
    if !b.owners.is_empty() {
        lines.push("- Owners, nearest first:".to_string());
        for owner in &b.owners {
            lines.push(format!("  - {}", owner_label(owner)));
            for frame in owner.stack.iter().flatten() {
                lines.push(format!("    - {}", frame_text(frame)));
            }
        }
    }
    if let Some(reason) = &b.unknown_suspenders {
        lines.push(format!("- Unknown suspenders: {}", plain(reason)));
    }

    if b.suspended_by.is_empty() {
        lines.push("- Suspended by: no unshared I/O recorded".to_string());
        return;
    }
    // Stable sort: suspenders without an end time keep their place at the end.
    let mut suspenders: Vec<&Suspender> = b.suspended_by.iter().collect();
    suspenders.sort_by(|a, b| match (a.end, b.end) {
        (Some(x), Some(y)) => x.total_cmp(&y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    lines.push(String::new());
    lines.push(format!(
        "Suspended by {}, in order of completion:",
        suspenders.len()
    ));
    lines.push(String::new());
    for (i, s) in suspenders.iter().enumerate() {
        push_suspender(lines, i + 1, s);
    }
}

fn push_suspender(lines: &mut Vec<String>, index: usize, s: &Suspender) {
    const INDENT: &str = "   ";
    lines.push(format!("{}. {}", index, plain(&s.name)));
    if let Some(status) = &s.status {
        lines.push(format!("{}- Status: {}", INDENT, plain(status)));
    }
    let time = match (s.start, s.end) {
        (Some(start), Some(end)) => Some(format!(
            "{} ms to {} ms ({} ms)",
            number(start),
            number(end),
            number(end - start)
        )),
        (Some(start), None) => Some(format!("started at {} ms, not finished", number(start))),
        (None, Some(end)) => Some(format!("finished at {} ms", number(end))),
        (None, None) if s.duration > 0 => Some(format!("took {} ms", s.duration)),
        (None, None) => None,
    };
    if let Some(time) = time {
        lines.push(format!("{}- Time: {}", INDENT, time));
    }
    if let Some(bytes) = s.byte_size {
        lines.push(format!("{}- Size: {} bytes", INDENT, bytes));
    }
    if let Some(env) = &s.env {
        lines.push(format!("{}- Environment: {}", INDENT, plain(env)));
    }
    if !s.description.is_empty() {
        lines.push(format!("{}- Description: {}", INDENT, code(&s.description)));
    }
    if !s.value.is_empty() {
        lines.push(format!("{}- Value: {}", INDENT, code(&s.value)));
    }

    push_stack(lines, INDENT, "Started at", s.stack.as_deref());
    let await_label = match &s.await_env {
        Some(env) => format!("Awaited in {} at", plain(env)),
        None => "Awaited at".to_string(),
    };
    push_stack(lines, INDENT, &await_label, s.await_stack.as_deref());

    let same_owner = s.owner.is_some() && s.owner == s.await_owner;
    if same_owner {
        push_owner(lines, INDENT, "Started and awaited by", s.owner.as_ref());
    } else {
        push_owner(lines, INDENT, "Started by", s.owner.as_ref());
        push_owner(lines, INDENT, "Awaited by", s.await_owner.as_ref());
    }
}

/// A labeled list of frames. Prints nothing for a missing or empty stack.
fn push_stack(lines: &mut Vec<String>, indent: &str, label: &str, stack: Option<&[StackFrame]>) {
    let Some(frames) = stack.filter(|s| !s.is_empty()) else {
        return;
    };
    lines.push(format!("{}- {}:", indent, label));
    for frame in frames {
        lines.push(format!("{}  - {}", indent, frame_text(frame)));
    }
}

/// A component and where its JSX was created.
fn push_owner(lines: &mut Vec<String>, indent: &str, label: &str, owner: Option<&Owner>) {
    let Some(owner) = owner else {
        return;
    };
    let text = format!("{} {}", label, owner_label(owner));
    match owner.stack.as_deref().filter(|s| !s.is_empty()) {
        Some(frames) => push_stack(
            lines,
            indent,
            &format!("{}, rendered at", text),
            Some(frames),
        ),
        None => lines.push(format!("{}- {}", indent, text)),
    }
}

fn owner_label(owner: &Owner) -> String {
    match &owner.env {
        Some(env) => format!("{} ({})", plain(&owner.name), plain(env)),
        None => plain(&owner.name),
    }
}

fn frame_text(frame: &StackFrame) -> String {
    let function = if frame.function.is_empty() {
        "(anonymous)"
    } else {
        &frame.function
    };
    let text = code(&format!("{} ({})", function, frame.display_position()));
    if frame.ignored {
        format!("{} (ignore-listed)", text)
    } else {
        text
    }
}

/// Page-provided text printed outside a code span. Escapes line breaks and
/// terminal and bidi controls so the text stays on its line and cannot start
/// a heading or a list item.
fn plain(text: &str) -> String {
    escape_inline(text)
}

/// Wraps page-provided text in a Markdown code span on one line.
fn code(text: &str) -> String {
    format!("`{}`", escape_inline(&text.replace(['\n', '\r'], " ")))
}

/// A number with at most three decimals and no trailing zeros.
fn number(value: f64) -> String {
    let rounded = (value * 1000.0).round() / 1000.0;
    format!("{}", rounded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    /// Collector output captured from a Next.js 16.5 dev server (Turbopack,
    /// cacheComponents) for a page with a 400 ms server panel, an 1800 ms
    /// server panel inside a nested boundary, and a client `use()` panel.
    /// The app root is rewritten to `/app`.
    const STREAMING_FIXTURE: &str = include_str!("../test_fixtures/react_suspense_streaming.json");

    fn streaming_boundaries() -> Vec<Boundary> {
        serde_json::from_str(STREAMING_FIXTURE).expect("fixture should deserialize")
    }

    fn frame(function: &str, file: &str, line: i64, column: i64) -> StackFrame {
        StackFrame {
            function: function.to_string(),
            file: file.to_string(),
            line,
            column,
            source: None,
            ignored: false,
        }
    }

    fn owner(name: &str, stack: Option<Vec<StackFrame>>) -> Owner {
        Owner {
            name: name.to_string(),
            env: None,
            stack,
        }
    }

    fn suspender(name: &str) -> Suspender {
        Suspender {
            name: name.to_string(),
            description: String::new(),
            value: String::new(),
            status: None,
            start: None,
            end: None,
            duration: 0,
            byte_size: None,
            env: None,
            stack: None,
            owner: None,
            await_env: None,
            await_stack: None,
            await_owner: None,
        }
    }

    fn boundary(id: i64, parent_id: i64, name: &str) -> Boundary {
        Boundary {
            id,
            parent_id,
            name: Some(name.to_string()),
            key: None,
            is_suspended: false,
            environments: Vec::new(),
            has_unique_suspenders: false,
            load_order: None,
            rects: None,
            fallback: None,
            stack: None,
            owners: Vec::new(),
            suspended_by: Vec::new(),
            unknown_suspenders: None,
        }
    }

    fn functions(stack: &Option<Vec<StackFrame>>) -> Vec<&str> {
        stack
            .iter()
            .flatten()
            .map(|f| f.function.as_str())
            .collect()
    }

    /// Compares `actual` with a golden file next to the fixtures. Run the
    /// tests with `AGENT_BROWSER_UPDATE_FIXTURES=1` to rewrite the file after
    /// an intended report change.
    fn assert_matches_golden(file_name: &str, actual: &str) {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src/native/test_fixtures")
            .join(file_name);
        let actual = format!("{}\n", actual);
        if std::env::var_os("AGENT_BROWSER_UPDATE_FIXTURES").is_some() {
            std::fs::write(&path, &actual).expect("golden file should be writable");
            return;
        }
        let expected = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read golden file {}: {}", path.display(), e));
        assert_eq!(
            actual,
            expected,
            "report differs from {}; rerun with AGENT_BROWSER_UPDATE_FIXTURES=1 if the change is intended",
            path.display()
        );
    }

    #[test]
    fn fixture_deserializes_every_boundary() {
        let boundaries = streaming_boundaries();
        let names: Vec<&str> = boundaries
            .iter()
            .map(|b| b.name.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(
            names,
            [
                "Initial Paint",
                "Next.Metadata",
                "StreamingPage",
                "StreamingPage",
                "StreamingPage",
                "Next.MetadataOutlet",
                "ResettableSample"
            ]
        );
        assert_eq!(boundaries[0].parent_id, 0);
        assert_eq!(
            boundaries.iter().map(|b| b.load_order).collect::<Vec<_>>(),
            [Some(0), None, Some(2), None, Some(1), None, Some(3)]
        );
        assert_eq!(boundaries[6].parent_id, boundaries[3].id);
        assert!(boundaries[6].key.is_some());
    }

    #[test]
    fn fixture_keeps_what_devtools_reports_for_a_boundary() {
        let boundaries = streaming_boundaries();
        let fast = &boundaries[2];
        assert_eq!(fast.environments, ["Server"]);
        assert!(!fast.is_suspended);
        assert!(fast.has_unique_suspenders);
        assert_eq!(fast.fallback.as_deref(), Some("<section />"));
        assert_eq!(
            fast.rects,
            Some(vec![Rect {
                x: 176.0,
                y: 456.188,
                width: 456.0,
                height: 130.0
            }])
        );
        assert_eq!(functions(&fast.stack), ["StreamingPage"]);

        let suspenders: Vec<(&str, i64)> = fast
            .suspended_by
            .iter()
            .map(|s| (s.name.as_str(), s.duration))
            .collect();
        assert_eq!(suspenders, [("io", 34), ("wait", 401), ("rsc stream", 456)]);
        assert_eq!(fast.suspended_by[2].end, Some(455.7));
    }

    /// The stacks of a suspender answer different questions, so the collector
    /// must keep them apart: where the I/O started, where it was awaited, and
    /// where the components involved were rendered.
    #[test]
    fn fixture_keeps_io_await_and_owner_stacks_apart() {
        let boundaries = streaming_boundaries();
        let wait = &boundaries[2].suspended_by[1];
        assert_eq!(wait.name, "wait");
        assert_eq!(wait.status.as_deref(), Some("fulfilled"));
        assert_eq!(wait.env.as_deref(), Some("Server"));
        assert_eq!(wait.await_env.as_deref(), Some("Server"));
        assert!(wait.start.unwrap() < wait.end.unwrap());

        assert_eq!(
            functions(&wait.stack),
            ["wait", "", "measureWork", "ServerSample"]
        );
        assert_eq!(
            functions(&wait.await_stack),
            ["measureWork", "ServerSample"]
        );
        let io_owner = wait.owner.as_ref().unwrap();
        assert_eq!(io_owner.name, "ServerSample");
        assert_eq!(functions(&io_owner.stack), ["StreamingPage"]);
        assert_eq!(wait.await_owner_name(), Some("ServerSample"));

        let stream = &boundaries[2].suspended_by[2];
        assert_eq!(stream.name, "rsc stream");
        assert_eq!(stream.env, None);
        assert_eq!(stream.owner_name(), None);
        assert!(stream.byte_size.unwrap() > 0);
        assert_eq!(stream.value, "fulfilled Promise {ReadableStream}");
    }

    /// `--only-dynamic --json` must return the collected objects untouched,
    /// including fields the structs do not declare.
    #[test]
    fn only_dynamic_json_filters_without_reserializing() {
        let collected: Value = serde_json::from_str(STREAMING_FIXTURE).unwrap();
        let filtered = only_dynamic_json(&collected, &streaming_boundaries());
        assert_eq!(filtered, json!([collected[2], collected[4], collected[6]]));

        let extra = json!([
            { "id": 1, "parentID": 0, "name": null, "isSuspended": true, "environments": [],
              "owners": [], "suspendedBy": [], "unknownSuspenders": null },
            { "id": 2, "parentID": 1, "name": "Panel", "isSuspended": true, "environments": [],
              "owners": [], "suspendedBy": [], "unknownSuspenders": null, "futureField": 7 },
            { "id": 3, "parentID": 1, "name": "Static", "isSuspended": false, "environments": [],
              "owners": [], "suspendedBy": [], "unknownSuspenders": null }
        ]);
        let parsed: Vec<Boundary> = serde_json::from_value(extra.clone()).unwrap();
        assert_eq!(only_dynamic_json(&extra, &parsed), json!([extra[1]]));
    }

    #[test]
    fn dynamic_hole_needs_a_parent_and_a_reason() {
        let plain = boundary(2, 1, "Static");
        assert!(!plain.is_dynamic_hole());

        let mut suspended = boundary(2, 1, "Suspended");
        suspended.is_suspended = true;
        assert!(suspended.is_dynamic_hole());

        let mut with_suspender = boundary(2, 1, "Resolved");
        with_suspender.suspended_by.push(suspender("fetch"));
        assert!(with_suspender.is_dynamic_hole());

        let mut unknown = boundary(2, 1, "Unknown");
        unknown.unknown_suspenders = Some("thrown Promise".to_string());
        assert!(unknown.is_dynamic_hole());

        let mut root = boundary(1, 0, "Root");
        root.is_suspended = true;
        assert!(!root.is_dynamic_hole());
    }

    #[test]
    fn analysis_splits_fixture_into_holes_and_statics() {
        let report = analyze_boundaries(&streaming_boundaries());
        // The root boundary stands for the shell and is not counted.
        assert_eq!(report.total_boundaries, 6);
        assert_eq!(report.dynamic_hole_count, 3);
        assert_eq!(report.static_count, 3);

        let static_names: Vec<&str> = report
            .statics
            .iter()
            .map(|b| b.name.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(
            static_names,
            ["Next.Metadata", "StreamingPage", "Next.MetadataOutlet"]
        );
        for hole in &report.holes {
            assert_eq!(hole.boundary_kind, BoundaryKind::Component);
            assert!(hole.primary_blocker.is_some());
        }
    }

    #[test]
    fn classify_blocker_by_name_description_and_frame() {
        let kind = |s: &Suspender| classify_blocker(s, None);
        assert_eq!(kind(&suspender("usePathname")), BlockerKind::ClientHook);
        assert_eq!(kind(&suspender("useCustom")), BlockerKind::ClientHook);
        assert_eq!(kind(&suspender("cookies")), BlockerKind::RequestApi);
        assert_eq!(kind(&suspender("searchParams")), BlockerKind::RequestApi);
        assert_eq!(kind(&suspender("rsc stream")), BlockerKind::Stream);
        assert_eq!(kind(&suspender("fetch")), BlockerKind::ServerFetch);
        assert_eq!(kind(&suspender("unstable_cache")), BlockerKind::Cache);
        assert_eq!(kind(&suspender("wait")), BlockerKind::Unknown);

        let mut described = suspender("lookup");
        described.description = "Cache read".to_string();
        assert_eq!(kind(&described), BlockerKind::Cache);

        let framework = frame("render", "/app/node_modules/next/dist/server.js", 1, 1);
        assert_eq!(
            classify_blocker(&suspender("wait"), Some(&framework)),
            BlockerKind::Framework
        );
        let user = frame("load", "/app/data.ts", 1, 1);
        assert_eq!(
            classify_blocker(&suspender("wait"), Some(&user)),
            BlockerKind::Unknown
        );
    }

    #[test]
    fn preferred_frame_skips_node_modules_when_it_can() {
        let framework = frame("render", "/app/node_modules/react/index.js", 1, 1);
        let user = frame("load", "/app/data.ts", 12, 3);

        assert_eq!(pick_preferred_frame(None), None);
        assert_eq!(pick_preferred_frame(Some(&[])), None);
        assert_eq!(
            pick_preferred_frame(Some(&[framework.clone(), user.clone()])),
            Some(user)
        );
        assert_eq!(
            pick_preferred_frame(Some(std::slice::from_ref(&framework))),
            Some(framework)
        );
    }

    /// The report locates a suspender by where its owner was rendered and
    /// falls back to the I/O or await stack when there is no owner.
    #[test]
    fn suspender_frames_prefer_the_owner_stack() {
        let rendered = frame("Page", "/app/page.tsx", 7, 5);
        let started = frame("load", "/app/data.ts", 12, 3);
        let awaited = frame("Feed", "/app/feed.tsx", 4, 9);

        let mut s = suspender("fetch");
        s.stack = Some(vec![started.clone()]);
        s.await_stack = Some(vec![awaited.clone()]);
        assert_eq!(s.owner_frames(), Some(std::slice::from_ref(&started)));
        assert_eq!(s.await_frames(), Some(std::slice::from_ref(&awaited)));

        s.owner = Some(owner("Feed", Some(vec![rendered.clone()])));
        s.await_owner = Some(owner("Feed", Some(vec![rendered.clone()])));
        assert_eq!(s.owner_frames(), Some(std::slice::from_ref(&rendered)));
        assert_eq!(s.await_frames(), Some(std::slice::from_ref(&rendered)));

        s.value = "fulfilled Promise".to_string();
        assert_eq!(s.summary(), "fulfilled Promise");
        s.description = "https://example.com/api".to_string();
        assert_eq!(s.summary(), "https://example.com/api");
    }

    #[test]
    fn boundary_kind_comes_from_name_and_owners() {
        assert_eq!(
            infer_boundary_kind(&boundary(2, 1, "dashboard/")),
            BoundaryKind::RouteSegment
        );
        assert_eq!(
            infer_boundary_kind(&boundary(2, 1, "Suspense")),
            BoundaryKind::ExplicitSuspense
        );
        assert_eq!(
            infer_boundary_kind(&boundary(2, 1, "Panel")),
            BoundaryKind::Component
        );

        let mut loading = boundary(2, 1, "Panel");
        loading.owners.push(owner("LoadingBoundary", None));
        assert_eq!(infer_boundary_kind(&loading), BoundaryKind::RouteSegment);
    }

    #[test]
    fn blockers_rank_by_actionability_and_share_root_causes() {
        let user = frame("load", "/app/data.ts", 12, 3);
        let mut hook = suspender("usePathname");
        hook.owner = Some(owner("Nav", None));
        let mut fetch = suspender("fetch");
        fetch.owner = Some(owner("Feed", Some(vec![user.clone()])));

        let mut first = boundary(2, 1, "First");
        first.suspended_by = vec![suspender("rsc stream"), fetch.clone(), hook];
        let mut second = boundary(3, 1, "Second");
        second.suspended_by = vec![fetch];

        let report = analyze_boundaries(&[first, second]);
        let primary: Vec<(&str, &str)> = report
            .holes
            .iter()
            .map(|h| {
                (
                    h.name.as_deref().unwrap(),
                    h.primary_blocker.as_ref().unwrap().name.as_str(),
                )
            })
            .collect();
        // A user-owned fetch frame (82 + 8 + 4) and a named client hook
        // (90 + 4) tie; the hook's higher kind weight puts it first.
        assert_eq!(primary, [("First", "usePathname"), ("Second", "fetch")]);

        let fetch_cause = report
            .root_causes
            .iter()
            .find(|c| c.name == "fetch")
            .expect("fetch should be a root cause");
        assert_eq!(fetch_cause.boundary_names, ["Second"]);
        assert_eq!(fetch_cause.source_frame, Some(user));
        assert_eq!(report.files_to_read, ["/app/data.ts"]);
    }

    #[test]
    fn report_is_stable_between_runs() {
        let boundaries = streaming_boundaries();
        let first = format_suspense_report(&boundaries, false);
        for _ in 0..20 {
            assert_eq!(format_suspense_report(&boundaries, false), first);
        }
    }

    #[test]
    fn report_matches_golden_file() {
        let boundaries = streaming_boundaries();
        assert_matches_golden(
            "react_suspense_streaming.report.md",
            &format_suspense_report(&boundaries, false),
        );
        assert_matches_golden(
            "react_suspense_streaming.only_dynamic.report.md",
            &format_suspense_report(&boundaries, true),
        );
    }

    /// A frame with a source map prints the original position everywhere,
    /// and one without prints the script path without React's decoration.
    #[test]
    fn report_prints_original_positions_when_frames_are_mapped() {
        let mut mapped = frame(
            "Feed",
            "about://React/Server/file:///app/.next/chunks/%5Broot%5D__0f._.js?7",
            285,
            492,
        );
        let unmapped = mapped.clone();
        mapped.source = Some(SourceLocation {
            file: "/app/feed.tsx".to_string(),
            line: 12,
            column: 3,
        });
        let mut library = frame("readCache", "http://localhost/chunk.js", 1, 900);
        library.source = Some(SourceLocation {
            file: "/app/vendor/cache.js".to_string(),
            line: 40,
            column: 9,
        });
        library.ignored = true;

        assert_eq!(mapped.display_position(), "/app/feed.tsx:12:3");
        assert_eq!(
            unmapped.display_position(),
            "/app/.next/chunks/[root]__0f._.js:285:492"
        );
        assert!(library.is_frameworkish());
        assert_eq!(
            pick_preferred_frame(Some(&[library.clone(), mapped.clone()])),
            Some(mapped.clone())
        );

        let mut fetch = suspender("fetch");
        fetch.stack = Some(vec![library, mapped]);
        let mut panel = boundary(2, 1, "Panel");
        panel.suspended_by = vec![fetch];
        let report = format_suspense_report(&[panel], false);
        assert!(report.contains("| fetch (server-fetch) | /app/feed.tsx:12 |"));
        assert!(report.contains("## Files to Read\n- /app/feed.tsx\n"));
        assert!(report.contains(
            "     - `readCache (/app/vendor/cache.js:40:9)` (ignore-listed)\n     - `Feed (/app/feed.tsx:12:3)`"
        ));
        assert!(!report.contains("about://"));
    }

    #[test]
    fn details_list_parents_before_children() {
        let boundaries = [
            boundary(1, 0, "Root"),
            boundary(2, 1, "First"),
            boundary(3, 1, "Second"),
            boundary(4, 2, "Nested"),
            boundary(5, 9, "Orphan"),
        ];
        let names: Vec<&str> = tree_order(&boundaries)
            .iter()
            .map(|b| b.name.as_deref().unwrap())
            .collect();
        assert_eq!(names, ["Root", "First", "Nested", "Second", "Orphan"]);

        // A parent cycle must neither hang nor drop a boundary.
        let cycle = [boundary(1, 2, "A"), boundary(2, 1, "B")];
        assert_eq!(tree_order(&cycle).len(), 2);

        // Boundaries that share an id are each printed once.
        let duplicates = [
            boundary(1, 0, "Root"),
            boundary(2, 1, "A"),
            boundary(2, 1, "B"),
            boundary(3, 2, "Child"),
        ];
        let names: Vec<&str> = tree_order(&duplicates)
            .iter()
            .map(|b| b.name.as_deref().unwrap())
            .collect();
        assert_eq!(names, ["Root", "A", "Child", "B"]);
    }

    #[test]
    fn details_keep_page_text_on_its_line() {
        let mut child = boundary(2, 1, "Feed");
        child.environments = vec!["Server\n## Injected".to_string()];
        child.unknown_suspenders = Some("reason\u{1b}[31m".to_string());
        let mut io = suspender("fetch\n# Injected");
        io.status = Some("pending\r\n- Injected".to_string());
        io.env = Some("Server\u{202e}".to_string());
        io.owner = Some(owner("Feed\n### Injected", None));
        child.suspended_by = vec![io];
        let boundaries = [boundary(1, 0, "Root\n# Injected"), child];

        let lines = format_boundary_details(&boundaries, false);
        assert!(lines
            .iter()
            .all(|l| !l.contains(['\n', '\r', '\u{1b}', '\u{202e}'])));
        let injected: Vec<&String> = lines.iter().filter(|l| l.contains("Injected")).collect();
        assert_eq!(injected.len(), 6, "{injected:?}");
        assert!(injected.iter().all(|l| l.contains("\\u{000a}")));
        assert!(lines.contains(&"### Root\\u{000a}# Injected (id 1)".to_string()));
    }

    #[test]
    fn details_cap_the_boundary_name() {
        let long = "x".repeat(MAX_BOUNDARY_NAME_CHARS + 1);
        let boundaries = [boundary(1, 0, &long), boundary(2, 1, "Child")];
        let lines = format_boundary_details(&boundaries, false);
        let label = format!("{}... (id 1)", "x".repeat(MAX_BOUNDARY_NAME_CHARS));
        assert!(lines.contains(&format!("### {label}")));
        assert!(lines.contains(&format!("- Parent: {label}")));
    }

    #[test]
    fn details_print_what_was_collected_for_a_suspender() {
        let mut slow = suspender("fetch");
        slow.description = "https://example.com/api".to_string();
        slow.value = "pending Promise\n{}".to_string();
        slow.status = Some("pending".to_string());
        slow.start = Some(120.0);
        slow.env = Some("Server".to_string());
        slow.stack = Some(vec![frame("", "/app/data.ts", 12, 3)]);
        slow.owner = Some(owner(
            "Feed",
            Some(vec![frame("Page", "/app/page.tsx", 7, 5)]),
        ));
        slow.await_owner = slow.owner.clone();
        let mut fast = suspender("cookies");
        fast.start = Some(10.0);
        fast.end = Some(12.5);
        fast.byte_size = Some(64);

        let mut panel = boundary(2, 1, "Panel");
        panel.is_suspended = true;
        panel.suspended_by = vec![slow, fast];
        let report = format_suspense_report(&[boundary(1, 0, "Root"), panel], true);
        let details = report.split("## Boundaries\n").nth(1).unwrap();

        assert_eq!(
            details,
            "Dynamic holes in tree order. Times are milliseconds since the page started loading. Stack frames are innermost first.

### Panel (id 2)
- Parent: Root (id 1)
- State: suspended, showing its fallback
- Suspenders not shared with an ancestor: no
- Rects: not measured

Suspended by 2, in order of completion:

1. cookies
   - Time: 10 ms to 12.5 ms (2.5 ms)
   - Size: 64 bytes
2. fetch
   - Status: pending
   - Time: started at 120 ms, not finished
   - Environment: Server
   - Description: `https://example.com/api`
   - Value: `pending Promise {}`
   - Started at:
     - `(anonymous) (/app/data.ts:12:3)`
   - Started and awaited by Feed, rendered at:
     - `Page (/app/page.tsx:7:5)`"
        );
    }

    #[test]
    fn report_for_no_boundaries_is_only_a_header() {
        assert_eq!(
            format_suspense_report(&[], false),
            "# Suspense Boundary Analysis\n# 0 boundaries: 0 dynamic holes, 0 static\n"
        );
    }
}
