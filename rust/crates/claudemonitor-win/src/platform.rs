//! Windows platform helpers: single-instance mutex, AppUserModelID, autostart Run key,
//! clipboard copy, and Explorer folder launch.

use std::ffi::c_void;
use std::path::Path;
use std::ptr;
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GetLastError, GlobalFree, HANDLE,
    HGLOBAL,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyW,
    RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::Win32::UI::Shell::{SetCurrentProcessExplicitAppUserModelID, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_MESSAGE, SW_SHOWNORMAL, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::PCWSTR;

use crate::bridge::{Win32MessageWindow, WindowSpec, to_wide_null};
use crate::error::WinError;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(
        lp_mutex_attributes: *const c_void,
        b_initial_owner: i32,
        lp_name: *const u16,
    ) -> HANDLE;
}

const DEFAULT_RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const DEFAULT_RUN_VALUE: &str = "ClaudeMonitor";
const CF_UNICODETEXT: u32 = 13;

/// How often, and how far apart, to try a clipboard that another program holds open.
const CLIPBOARD_ATTEMPTS: u32 = 10;
const CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(10);

/// RAII wrapper around a named Windows mutex guaranteeing a single running app instance.
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    /// Attempt to claim a named mutex.
    ///
    /// Returns `Ok(Some(guard))` when this process is the sole owner, or `Ok(None)` if
    /// another instance already owns the mutex (`ERROR_ALREADY_EXISTS`).
    pub fn acquire(mutex_name: &str) -> Result<Option<Self>, WinError> {
        let wide = to_wide_null(mutex_name);
        let handle = unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) };
        if handle.is_invalid() || handle.0.is_null() {
            return Err(WinError::last_os("CreateMutexW"));
        }

        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Ok(None);
        }

        Ok(Some(Self { handle }))
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// Register an explicit Windows Application User Model ID for toast/tray identity.
pub fn set_app_user_model_id(app_id: &str) -> Result<(), WinError> {
    let wide = to_wide_null(app_id);
    unsafe { SetCurrentProcessExplicitAppUserModelID(PCWSTR(wide.as_ptr())) }
        .map_err(|err| WinError::api("SetCurrentProcessExplicitAppUserModelID", err))
}

/// Format an executable path as a quoted HKCU Run command string.
pub fn format_startup_command(executable: &Path) -> String {
    let raw = executable.to_string_lossy();
    let trimmed = raw.trim_matches('"');
    format!("\"{trimmed}\"")
}

/// RAII guard for an open Windows registry key handle.
struct OwnedHkey(HKEY);

impl Drop for OwnedHkey {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// Backing key-value store for [`AutostartManager`], enabling deterministic tests without mutating HKCU.
pub trait AutostartStore {
    /// Read the currently stored startup command, or `Ok(None)` when absent.
    fn read(&self) -> Result<Option<String>, WinError>;
    /// Persist `command` as the startup command.
    fn write(&self, command: &str) -> Result<(), WinError>;
    /// Remove any stored startup command (no-op if already absent).
    fn delete(&self) -> Result<(), WinError>;
}

/// Production [`AutostartStore`] backed by a Windows HKCU registry subkey and value name.
#[derive(Debug, Clone)]
pub struct Win32RegistryStore {
    key_path: String,
    value_name: String,
}

impl Win32RegistryStore {
    /// Create a store targeting a specific HKCU subkey and string value.
    pub fn new(key_path: impl Into<String>, value_name: impl Into<String>) -> Self {
        Self {
            key_path: key_path.into(),
            value_name: value_name.into(),
        }
    }
}

impl AutostartStore for Win32RegistryStore {
    fn read(&self) -> Result<Option<String>, WinError> {
        let subkey = to_wide_null(&self.key_path);
        let value = to_wide_null(&self.value_name);
        let mut byte_len: u32 = 0;

        let probe = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                PCWSTR(value.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                None,
                Some(&mut byte_len),
            )
        };
        if probe == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        probe
            .ok()
            .map_err(|err| WinError::api("RegGetValueW(size)", err))?;

        let u16_len = (byte_len as usize).div_ceil(2).max(1);
        let mut buf = vec![0u16; u16_len];
        let read = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                PCWSTR(value.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast::<c_void>()),
                Some(&mut byte_len),
            )
        };
        read.ok()
            .map_err(|err| WinError::api("RegGetValueW(data)", err))?;

        let nul_pos = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Ok(Some(String::from_utf16_lossy(&buf[..nul_pos])))
    }

    fn write(&self, command: &str) -> Result<(), WinError> {
        let subkey = to_wide_null(&self.key_path);
        let value = to_wide_null(&self.value_name);

        let mut hkey = HKEY::default();
        let status =
            unsafe { RegCreateKeyW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr()), &mut hkey) };
        status
            .ok()
            .map_err(|err| WinError::api("RegCreateKeyW", err))?;
        let _guard = OwnedHkey(hkey);

        let cmd_wide = to_wide_null(command);
        let bytes = unsafe {
            std::slice::from_raw_parts(
                cmd_wide.as_ptr().cast::<u8>(),
                cmd_wide.len() * std::mem::size_of::<u16>(),
            )
        };
        let set_status =
            unsafe { RegSetValueExW(hkey, PCWSTR(value.as_ptr()), None, REG_SZ, Some(bytes)) };
        set_status
            .ok()
            .map_err(|err| WinError::api("RegSetValueExW", err))
    }

    fn delete(&self) -> Result<(), WinError> {
        let subkey = to_wide_null(&self.key_path);
        let value = to_wide_null(&self.value_name);

        let mut hkey = HKEY::default();
        let open = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                None,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if open == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        open.ok()
            .map_err(|err| WinError::api("RegOpenKeyExW", err))?;
        let _guard = OwnedHkey(hkey);

        let del = unsafe { RegDeleteValueW(hkey, PCWSTR(value.as_ptr())) };
        if del == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        del.ok()
            .map_err(|err| WinError::api("RegDeleteValueW", err))
    }
}

/// Manages ClaudeMonitor's per-user Windows sign-in autostart registration in HKCU.
pub struct AutostartManager {
    store: Box<dyn AutostartStore>,
}

impl AutostartManager {
    /// Create a manager targeting the standard Windows HKCU `Run` key for `ClaudeMonitor`.
    pub fn default_for_app() -> Self {
        Self::with_registry_path(DEFAULT_RUN_KEY, DEFAULT_RUN_VALUE)
    }

    /// Create a manager targeting a custom HKCU subkey and value name.
    pub fn with_registry_path(key_path: impl Into<String>, value_name: impl Into<String>) -> Self {
        Self {
            store: Box::new(Win32RegistryStore::new(key_path, value_name)),
        }
    }

    /// Create a manager backed by a custom [`AutostartStore`] (useful for unit tests).
    pub fn with_store(store: Box<dyn AutostartStore>) -> Self {
        Self { store }
    }

    /// Read the currently registered startup command, or `Ok(None)` when absent.
    pub fn registered_command(&self) -> Result<Option<String>, WinError> {
        self.store.read()
    }

    /// Return true when autostart is registered for `executable`.
    pub fn is_enabled(&self, executable: &Path) -> Result<bool, WinError> {
        Ok(self.registered_command()?.as_deref()
            == Some(format_startup_command(executable).as_str()))
    }

    /// Enable or disable the startup entry for `executable`.
    pub fn set_enabled(&self, enabled: bool, executable: &Path) -> Result<(), WinError> {
        if enabled {
            self.store.write(&format_startup_command(executable))
        } else {
            self.store.delete()
        }
    }

    /// Update a stale registered path without enabling an opted-out installation.
    ///
    /// Returns `Ok(true)` if an entry existed (whether unchanged or repaired), and
    /// `Ok(false)` when autostart is currently disabled.
    pub fn repair_if_enabled(&self, executable: &Path) -> Result<bool, WinError> {
        let Some(registered) = self.registered_command()? else {
            return Ok(false);
        };
        let expected = format_startup_command(executable);
        if registered != expected {
            self.store.write(&expected)?;
        }
        Ok(true)
    }
}

/// Call `operation` until it succeeds, at most `attempts` times with `delay` between calls.
///
/// Returns the last error when every attempt fails.
fn retry_with_delay<T, E>(
    attempts: u32,
    delay: Duration,
    mut operation: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    for _ in 1..attempts {
        if let Ok(value) = operation() {
            return Ok(value);
        }
        thread::sleep(delay);
    }
    operation()
}

/// Copy UTF-16 text to the Windows clipboard cleanly without leaking global memory.
///
/// Opens the clipboard with a temporary message-only owner window so `EmptyClipboard` assigns
/// a valid owner before `SetClipboardData` runs (Microsoft documents that calling
/// `OpenClipboard(NULL)` followed by `EmptyClipboard()` causes `SetClipboardData` to fail).
/// Another program can hold the clipboard open briefly, so opening is retried for ~100 ms.
pub fn copy_text_to_clipboard(text: &str) -> Result<(), WinError> {
    let owner = Win32MessageWindow::new_with_spec(
        WindowSpec {
            class_name: "ClaudeMonitorClipboardOwner",
            title: "",
            style: WINDOW_STYLE(0),
            ex_style: WINDOW_EX_STYLE(0),
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            parent: Some(HWND_MESSAGE),
        },
        |_, _, _, _| None,
    )?;
    let hwnd = owner.hwnd();
    retry_with_delay(CLIPBOARD_ATTEMPTS, CLIPBOARD_RETRY_DELAY, || unsafe {
        OpenClipboard(Some(hwnd))
    })
    .map_err(|err| WinError::api("OpenClipboard", err))?;
    let result = write_unicode_clipboard(text);
    let _ = unsafe { CloseClipboard() };
    result
}

/// Populate the currently opened clipboard with NUL-terminated UTF-16 `text`.
fn write_unicode_clipboard(text: &str) -> Result<(), WinError> {
    unsafe { EmptyClipboard() }.map_err(|err| WinError::api("EmptyClipboard", err))?;

    let wide = to_wide_null(text);
    let byte_len = wide.len() * std::mem::size_of::<u16>();

    let hmem: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }
        .map_err(|err| WinError::api("GlobalAlloc", err))?;

    let locked = unsafe { GlobalLock(hmem) };
    if locked.is_null() {
        let err = WinError::last_os("GlobalLock");
        let _ = unsafe { GlobalFree(Some(hmem)) };
        return Err(err);
    }

    unsafe {
        ptr::copy_nonoverlapping(wide.as_ptr(), locked.cast::<u16>(), wide.len());
        let _ = GlobalUnlock(hmem);
    }

    let set_result = unsafe { SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))) };
    if let Err(err) = set_result {
        // Windows owns `hmem` only when SetClipboardData succeeds.
        let _ = unsafe { GlobalFree(Some(hmem)) };
        return Err(WinError::api("SetClipboardData", err));
    }
    Ok(())
}

/// Open `path` in Windows File Explorer.
pub fn open_folder_in_explorer(path: &Path) -> Result<(), WinError> {
    let verb = to_wide_null("open");
    let target = to_wide_null(&path.to_string_lossy());
    let instance = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    if (instance.0 as isize) <= 32 {
        return Err(WinError::Message(format!(
            "ShellExecuteW failed to open '{}' (code {})",
            path.display(),
            instance.0 as isize
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_stops_at_the_first_success() {
        let mut calls = 0;
        let result = retry_with_delay(10, Duration::ZERO, || {
            calls += 1;
            if calls == 3 { Ok(calls) } else { Err("busy") }
        });
        assert_eq!(result, Ok(3));
        assert_eq!(calls, 3);
    }

    #[test]
    fn retry_returns_the_last_error_after_all_attempts() {
        let mut calls = 0;
        let result: Result<(), i32> = retry_with_delay(10, Duration::ZERO, || {
            calls += 1;
            Err(calls)
        });
        assert_eq!(result, Err(10));
        assert_eq!(calls, 10);
    }
}
