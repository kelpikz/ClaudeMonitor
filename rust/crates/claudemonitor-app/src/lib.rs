//! ClaudeMonitor Windows desktop application library.
//!
//! Exposes the main-thread runtime, Slint settings bridge, rotating logger,
//! scheduler timer, worker helpers, and `poll` CLI subcommand so end-to-end and
//! unit tests can exercise every layer without launching a desktop window.

slint::include_modules!();

pub mod app_icon;
pub mod card_picker;
pub mod inbox;
pub mod label_editor;
pub mod label_layout;
pub mod live;
pub mod logging;
pub mod poll_cmd;
pub mod runtime;
pub mod settings_bridge;
pub mod settings_dialog;
pub mod surfaces;
pub mod timer;
pub mod win_resource;
pub mod workers;
pub mod writer;

/// Name of the mutex that allows one running monitor.
///
/// The retired v0.1 Python application used the same name. Two monitors would renew the same
/// Codex token at the same time, and OpenAI can then sign the user out.
pub const SINGLE_INSTANCE_MUTEX: &str = "ClaudeMonitor.SingleInstance";
