//! Pure domain models, state machine, formatting, placement, and analytics for ClaudeMonitor.
//!
//! This crate has zero Windows, HTTP, SQLite, or UI dependencies.

pub mod allowance;
pub mod cli_command;
pub mod config;
pub mod gemini_log;
pub mod models;
pub mod notifications;
pub mod nudge;
pub mod placement;
pub mod projects;
pub mod protobuf;
pub mod scheduler;
pub mod session_logs;
pub mod session_pricing;
pub mod state;
pub mod time;
pub mod view;
pub mod wording;
