//! Per-monitor DPI awareness, DPI scaling math, and Windows theme detection.

use std::ffi::c_void;

use claudemonitor_core::models::ThemeMode;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForSystem, GetDpiForWindow,
    MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::SetProcessDPIAware;
use windows::core::PCWSTR;

use crate::bridge::to_wide_null;

/// Standard unscaled Windows display DPI (100% scaling).
pub const DEFAULT_DPI: u32 = 96;

const PERSONALIZE_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
const SYSTEM_LIGHT_VALUE: &str = "SystemUsesLightTheme";
const APPS_LIGHT_VALUE: &str = "AppsUseLightTheme";

/// Request Per-Monitor V2 DPI awareness for this process, falling back to system DPI.
///
/// Must be called before creating any window so taskbar and flyout coordinates match
/// Explorer's physical pixels rather than being virtualized to 96 DPI.
pub fn enable_per_monitor_dpi_awareness() -> bool {
    let ok = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if ok.is_ok() {
        return true;
    }
    unsafe { SetProcessDPIAware() }.as_bool()
}

/// Convert a 96-DPI design pixel constant into physical pixels for `dpi`.
pub fn scale_for_dpi(px: i32, dpi: u32) -> i32 {
    if dpi == 0 {
        return px;
    }
    ((px as f64) * (dpi as f64) / (DEFAULT_DPI as f64)).round() as i32
}

/// Convert a floating-point 96-DPI length into physical pixels for `dpi`.
pub fn scale_f32_for_dpi(px: f32, dpi: u32) -> f32 {
    if dpi == 0 {
        return px;
    }
    px * (dpi as f32) / (DEFAULT_DPI as f32)
}

/// Query the system-wide DPI, falling back to [`DEFAULT_DPI`] when unavailable.
pub fn system_dpi() -> u32 {
    let dpi = unsafe { GetDpiForSystem() };
    if dpi == 0 { DEFAULT_DPI } else { dpi }
}

/// Query the DPI of the monitor hosting `hwnd`, falling back to [`system_dpi`].
pub fn monitor_dpi_for_window(hwnd: HWND) -> u32 {
    if hwnd.0.is_null() {
        return system_dpi();
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 { system_dpi() } else { dpi }
}

/// Query the effective DPI of the monitor nearest screen point `anchor`, falling back to [`system_dpi`].
pub fn monitor_dpi_for_point(anchor: (i32, i32)) -> u32 {
    let pt = POINT {
        x: anchor.0,
        y: anchor.1,
    };
    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    if !hmon.is_invalid() {
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
            && dpi_x > 0
        {
            return dpi_x;
        }
    }
    system_dpi()
}

/// Map a Windows Personalize `REG_DWORD` value (`1` = light, `0` = dark) to [`ThemeMode`].
pub fn theme_from_registry_value(value: Option<u32>) -> ThemeMode {
    match value {
        Some(1) => ThemeMode::Light,
        _ => ThemeMode::Dark,
    }
}

/// Detect the Windows shell/taskbar theme from `SystemUsesLightTheme` (with `AppsUseLightTheme` fallback).
pub fn detect_system_theme() -> ThemeMode {
    let value = read_personalize_dword(SYSTEM_LIGHT_VALUE)
        .or_else(|| read_personalize_dword(APPS_LIGHT_VALUE));
    theme_from_registry_value(value)
}

/// Detect the Windows application theme from `AppsUseLightTheme` (with `SystemUsesLightTheme` fallback).
pub fn detect_apps_theme() -> ThemeMode {
    let value = read_personalize_dword(APPS_LIGHT_VALUE)
        .or_else(|| read_personalize_dword(SYSTEM_LIGHT_VALUE));
    theme_from_registry_value(value)
}

/// Read one `REG_DWORD` entry from HKCU Personalize, returning `None` if absent.
fn read_personalize_dword(value_name: &str) -> Option<u32> {
    let subkey = to_wide_null(PERSONALIZE_SUBKEY);
    let value = to_wide_null(value_name);
    let mut data: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;

    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut data as *mut u32).cast::<c_void>()),
            Some(&mut size),
        )
    };
    if status.is_ok() { Some(data) } else { None }
}
