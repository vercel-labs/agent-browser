//! React/web introspection primitives.
//!
//! Scripts and handlers for the `react` subcommands (tree, inspect, renders,
//! suspense) plus the universal `vitals` verb and the generic `pushstate`
//! SPA-navigation action. These primitives are framework-agnostic: React-side
//! commands only require the `__REACT_DEVTOOLS_GLOBAL_HOOK__` to be installed,
//! and `vitals` / `pushstate` are pure web-standard APIs.
//!
//! The React DevTools `installHook.js` is vendored from the React DevTools
//! Chrome extension (MIT, facebook/react). It's registered via
//! `addScriptToEvaluateOnNewDocument` before any page JS runs when the user
//! passes `--enable react-devtools` at launch.

pub mod scripts;

mod renders;
mod suspense;
mod tree;

use serde_json::Value;

pub use renders::{format_renders_report, RendersData};
pub use suspense::{format_suspense_report, Boundary};
pub use tree::{format_tree, TreeNode};

/// Text form of a `react tree` response, or `None` when `data` has no
/// `nodes` array of the expected shape.
pub fn tree_text(data: &Value) -> Option<String> {
    let nodes: Vec<TreeNode> = serde_json::from_value(data.get("nodes")?.clone()).ok()?;
    Some(format_tree(&nodes))
}

/// Text form of a `react renders stop` response, or `None` when `data` is not
/// a render profile.
pub fn renders_text(data: &Value) -> Option<String> {
    let profile: RendersData = serde_json::from_value(data.clone()).ok()?;
    Some(format_renders_report(&profile))
}

/// Text form of a `react suspense` response, or `None` when `data` has no
/// `boundaries` array of the expected shape. `onlyDynamic` in `data` selects
/// the report that hides static boundaries.
pub fn suspense_text(data: &Value) -> Option<String> {
    let boundaries: Vec<Boundary> = serde_json::from_value(data.get("boundaries")?.clone()).ok()?;
    let only_dynamic = data
        .get("onlyDynamic")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(format_suspense_report(&boundaries, only_dynamic))
}

/// React DevTools hook script (MIT, from facebook/react).
/// Registered via `addScriptToEvaluateOnNewDocument` to install
/// `window.__REACT_DEVTOOLS_GLOBAL_HOOK__` before any page JS runs. React
/// detects the hook on boot and registers its renderers against it, which
/// enables every `react …` command.
pub const INSTALL_HOOK_JS: &str = include_str!("installHook.js");
