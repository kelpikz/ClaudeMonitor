//! External I/O adapters: HTTP usage sources, CLI nudge runner, SQLite stores, and config store.

pub mod allowance_store;
pub mod claude;
pub mod cli_runner;
pub mod codex;
pub mod config_store;
pub mod http;
pub mod session_store;
pub mod source;

pub use allowance_store::{AllowanceHistoryStore, AllowanceSnapshot, StoreError};
pub use claude::ClaudeOAuthSource;
pub use cli_runner::{
    CliProcessOutput, CliRunner, quiet_nudge_dir, resolve_executable, resolve_executable_in,
    run_cli_process,
};
pub use codex::{CodexHttpSource, codex_home};
pub use config_store::{ConfigStore, ConfigStoreError, default_config_path};
pub use http::{DEFAULT_REQUEST_TIMEOUT, HttpFetchFailure, get_json, get_json_with_status};
pub use session_store::{
    SessionHistoryStore, SessionScanResult, claude_log_roots, codex_log_roots, open_shared_read,
};
pub use source::{ProviderRegistry, ReadingSource};
