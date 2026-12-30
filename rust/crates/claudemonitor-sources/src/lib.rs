//! External I/O adapters: CLI usage sources, CLI nudge runner, SQLite stores, and config store.

pub mod allowance_store;
pub mod claude;
pub mod cli_runner;
pub mod cli_session;
pub mod codex;
pub mod config_store;
pub mod gemini;
pub mod session_store;
pub mod source;

pub use allowance_store::{AllowanceHistoryStore, AllowanceSnapshot, StoreError};
pub use claude::ClaudeCliSource;
pub use cli_runner::{
    CliProcessOutput, CliRunner, quiet_nudge_dir, resolve_executable, resolve_executable_in,
    run_cli_process, run_cli_process_with_env,
};
pub use cli_session::{EnvChange, JsonLineSession, SessionError};
pub use codex::{CodexCliSource, codex_home};
pub use config_store::{ConfigStore, ConfigStoreError, default_config_path};
pub use gemini::GeminiCliSource;
pub use session_store::{
    SessionHistoryStore, SessionScanResult, claude_log_roots, codex_log_roots,
    gemini_conversation_roots, open_shared_read,
};
pub use source::{ProviderRegistry, ReadingSource};
