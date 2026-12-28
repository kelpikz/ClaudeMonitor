//! One-shot `claudemonitor poll` CLI subcommand.

use std::collections::BTreeMap;

use claudemonitor_core::models::Reading;
use claudemonitor_sources::ProviderRegistry;

/// Fetch every registered provider once, serialize pretty JSON keyed by provider key,
/// and return `(json_output, exit_code)` where `0` means at least one provider succeeded.
pub fn run_poll_with_registry(registry: &ProviderRegistry) -> (String, i32) {
    let mut results: BTreeMap<String, Reading> = BTreeMap::new();
    let mut any_ok = false;

    for source in registry.sources() {
        let reading = source.fetch();
        if reading.error.is_none() {
            any_ok = true;
        }
        results.insert(reading.provider.key().to_string(), reading);
    }

    let json = serde_json::to_string_pretty(&results).unwrap_or_else(|_| "{}".to_string());
    let exit_code = if any_ok { 0 } else { 1 };
    (json, exit_code)
}

/// `AttachConsole` argument for the console of the parent process.
const ATTACH_PARENT_PROCESS: u32 = u32::MAX;

/// `GetStdHandle` argument for standard output.
const STD_OUTPUT_HANDLE: u32 = -11_i32 as u32;

/// `GetFileType` answer for a handle that refers to nothing.
const FILE_TYPE_UNKNOWN: u32 = 0;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn AttachConsole(process_id: u32) -> i32;
    fn GetStdHandle(which: u32) -> *mut std::ffi::c_void;
    fn GetFileType(file: *mut std::ffi::c_void) -> u32;
}

/// Return whether standard output already goes to a console, a file, or a pipe.
fn stdout_is_connected() -> bool {
    unsafe { GetFileType(GetStdHandle(STD_OUTPUT_HANDLE)) != FILE_TYPE_UNKNOWN }
}

/// Use the console of the parent process when this process has no output of its own.
///
/// The release build is a windowed program, so Windows gives it no console. Redirected
/// output is left alone. Returns whether a console was attached.
pub fn attach_parent_console() -> bool {
    !stdout_is_connected() && unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0
}

/// Execute the `poll` CLI subcommand against the default provider registry, printing to stdout.
pub fn run_poll_command() -> i32 {
    attach_parent_console();
    let registry = ProviderRegistry::with_defaults();
    let (json, exit_code) = run_poll_with_registry(&registry);
    println!("{json}");
    exit_code
}
