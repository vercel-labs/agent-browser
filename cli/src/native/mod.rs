#[allow(dead_code)]
pub mod a11y;
#[allow(dead_code)]
pub mod actions;
pub mod attach_record;
#[allow(dead_code)]
pub mod auth;
#[allow(dead_code)]
pub mod browser;
#[allow(dead_code)]
pub(crate) mod browser_process;
#[allow(dead_code)]
pub mod cdp;
#[allow(dead_code)]
pub mod click_point;
pub mod command_spec;
pub mod connect;
#[allow(dead_code)]
pub mod cookies;
#[allow(dead_code)]
pub mod daemon;
#[allow(dead_code)]
pub mod diff;
#[allow(dead_code)]
pub mod dom_walk;
#[allow(dead_code)]
pub mod downloads;
#[allow(dead_code)]
pub mod element;
pub(crate) mod error_code;

pub mod bidi;
#[allow(dead_code)]
pub mod flow;
pub mod forms;
#[allow(dead_code)]
pub mod inspect_server;
#[allow(dead_code)]
pub mod interaction;
#[allow(dead_code)]
pub mod network;
pub(crate) mod observe;
pub(crate) mod page;
pub(crate) mod page_commands;
#[allow(dead_code)]
pub mod pointer;
#[allow(dead_code)]
pub mod policy;
pub mod poppy;
pub(crate) mod poppy_proxy;
#[allow(dead_code)]
pub mod providers;
#[allow(dead_code)]
pub mod react;
#[allow(dead_code)]
pub mod recording;
#[allow(dead_code)]
pub mod screenshot;
pub(crate) mod scroll_settle;
#[allow(dead_code)]
pub mod snapshot;
#[allow(dead_code)]
pub mod state;
#[allow(dead_code)]
pub mod stream;
#[allow(dead_code)]
pub mod tab_binding;
#[allow(dead_code)]
pub mod tracing;
#[allow(dead_code)]
pub mod webdriver;
#[allow(dead_code)]
pub mod webmcp;

#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod parity_tests;
#[cfg(test)]
pub(crate) mod test_wire;

// Click and range campaign coverage, kept out of the shared e2e module.
#[cfg(test)]
mod click_range_e2e_tests;

#[cfg(test)]
pub(crate) mod test_support;
