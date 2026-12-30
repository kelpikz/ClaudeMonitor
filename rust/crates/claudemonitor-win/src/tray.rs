//! Native `Shell_NotifyIconW` system tray controller with change detection,
//! native popup menu, notifications, and Explorer `TaskbarCreated` recovery.

use std::cell::RefCell;
use std::rc::Rc;

use claudemonitor_core::models::{NotificationEvent, TrayView};
use windows::Win32::Foundation::{HWND, LRESULT, POINT};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFY_ICON_MESSAGE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, MENU_ITEM_FLAGS, MF_CHECKED,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, PostMessageW, RegisterWindowMessageW, SetForegroundWindow,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_APP, WM_CONTEXTMENU,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_SETTINGCHANGE,
};
use windows::core::PCWSTR;

use crate::bridge::{Win32MessageWindow, Win32WindowHandle, to_wide_null};
use crate::d2d::D2dRenderer;
use crate::dpi::monitor_dpi_for_window;
use crate::error::WinError;
use crate::tray_icon_art::{OwnedHicon, create_tray_hicon};

/// Custom `WM_APP` message ID delivered by the Windows shell for tray icon mouse events.
pub const WM_TRAY_CALLBACK: u32 = WM_APP + 10;

/// Maximum number of UTF-16 code units permitted in `NOTIFYICONDATAW::szTip` (128 minus NUL).
pub const MAX_TOOLTIP_UTF16: usize = 127;

const TRAY_ICON_ID: u32 = 1;
const CMD_REFRESH_NOW: usize = 1001;
const CMD_TOGGLE_TASKBAR: usize = 1002;
const CMD_OPEN_USAGE: usize = 1003;
const CMD_OPEN_SETTINGS: usize = 1004;
const CMD_QUIT: usize = 1005;

/// User or shell interaction emitted by [`TraySurface`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    /// User left-clicked the tray icon (toggles the usage card flyout).
    LeftClick,
    /// User picked "Refresh now" from the context menu.
    RefreshNow,
    /// User toggled "Show taskbar usage" in the context menu.
    ToggleTaskbar,
    /// User picked "Usage" from the context menu.
    OpenUsage,
    /// User picked "Settings…" from the context menu.
    OpenSettings,
    /// User picked "Quit" from the context menu.
    Quit,
    /// Windows Explorer restarted and broadcast `TaskbarCreated`; icon was re-added.
    TaskbarCreated,
    /// Windows changed a setting (theme, work area), the display layout, or the DPI.
    /// Every surface must read the theme and the DPI again.
    DisplayOrThemeChanged,
}

/// Dynamic menu flags shown in the tray right-click context menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuState {
    pub taskbar_visible: bool,
    pub taskbar_available: bool,
    pub taskbar_unavailable_reason: Option<String>,
}

impl Default for TrayMenuState {
    fn default() -> Self {
        Self {
            taskbar_visible: true,
            taskbar_available: true,
            taskbar_unavailable_reason: None,
        }
    }
}

/// Mutable tray state shared between [`TraySurface`] methods and its `WndProc`.
struct TraySharedState {
    status_lines: Vec<String>,
    menu_state: TrayMenuState,
    icon_added: bool,
    current_icon: Option<OwnedHicon>,
    last_tooltip: String,
}

/// Native Win32 system tray surface owning one hidden message window and one tray icon.
pub struct TraySurface {
    window: Win32MessageWindow,
    renderer: D2dRenderer,
    shared: Rc<RefCell<TraySharedState>>,
    taskbar_created_msg: Option<u32>,
    last_view: Option<TrayView>,
    last_dpi: u32,
}

impl TraySurface {
    /// Create the hidden tray message window and register for Explorer's `TaskbarCreated` broadcast.
    pub fn new<F>(on_action: F) -> Result<Self, WinError>
    where
        F: Fn(TrayAction) + 'static,
    {
        let renderer = D2dRenderer::new()?;
        let shared = Rc::new(RefCell::new(TraySharedState {
            status_lines: Vec::new(),
            menu_state: TrayMenuState::default(),
            icon_added: false,
            current_icon: None,
            last_tooltip: String::new(),
        }));

        let taskbar_created_w = to_wide_null("TaskbarCreated");
        let registered = unsafe { RegisterWindowMessageW(PCWSTR(taskbar_created_w.as_ptr())) };
        let taskbar_created_msg = if registered != 0 {
            Some(registered)
        } else {
            None
        };

        let shared_cb = Rc::clone(&shared);
        let action_cb = Rc::new(on_action);

        let window = Win32MessageWindow::new_hidden(
            "ClaudeMonitorTrayMessageWindow",
            move |hwnd, msg, _wparam, lparam| {
                if msg == WM_TRAY_CALLBACK {
                    let event = (lparam.0 & 0xFFFF) as u32;
                    if event == WM_LBUTTONUP {
                        action_cb(TrayAction::LeftClick);
                        return Some(LRESULT(0));
                    }
                    if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                        let (lines, menu_state) = {
                            let s = shared_cb.borrow();
                            (s.status_lines.clone(), s.menu_state.clone())
                        };
                        if let Some(action) = show_context_menu(hwnd, &lines, &menu_state) {
                            action_cb(action);
                        }
                        return Some(LRESULT(0));
                    }
                }

                if matches!(msg, WM_SETTINGCHANGE | WM_DISPLAYCHANGE | WM_DPICHANGED) {
                    action_cb(TrayAction::DisplayOrThemeChanged);
                    return None;
                }

                if let Some(tc_msg) = taskbar_created_msg
                    && msg == tc_msg
                {
                    readd_tray_icon_after_explorer_restart(hwnd, &shared_cb);
                    action_cb(TrayAction::TaskbarCreated);
                    return Some(LRESULT(0));
                }
                None
            },
        )?;

        Ok(Self {
            window,
            renderer,
            shared,
            taskbar_created_msg,
            last_view: None,
            last_dpi: 0,
        })
    }

    /// Return a sendable handle to the tray's hidden Win32 message window.
    pub fn window_handle(&self) -> Win32WindowHandle {
        self.window.handle()
    }

    /// Return the registered `TaskbarCreated` message ID, if Windows registered it.
    pub fn taskbar_created_message(&self) -> Option<u32> {
        self.taskbar_created_msg
    }

    /// Apply `view` and `menu_state` to the native tray icon, skipping Win32 calls when unchanged.
    ///
    /// Returns `Ok(true)` if the Win32 tray icon was added or updated, or `Ok(false)` when
    /// skipped by change detection.
    pub fn update(&mut self, view: &TrayView, menu_state: TrayMenuState) -> Result<bool, WinError> {
        let dpi = monitor_dpi_for_window(self.window.hwnd());
        {
            let mut s = self.shared.borrow_mut();
            s.status_lines = view.status_lines.clone();
            s.menu_state = menu_state;
        }

        let icon_already_added = self.shared.borrow().icon_added;
        if icon_already_added && self.last_dpi == dpi && self.last_view.as_ref() == Some(view) {
            return Ok(false);
        }

        let new_icon = create_tray_hicon(&self.renderer, view, dpi)?;
        let clamped_tip = clamp_tooltip(&view.tooltip);

        let data = icon_notify_data(self.window.hwnd(), &new_icon, &clamped_tip);
        let icon_added =
            put_icon_in_tray(icon_already_added, |command| notify_shell(command, &data));

        // The icon is kept even when the shell refused it: Explorer may not be ready yet, and
        // its `TaskbarCreated` broadcast then adds this icon.
        {
            let mut s = self.shared.borrow_mut();
            s.icon_added = icon_added;
            s.current_icon = Some(new_icon);
            s.last_tooltip = clamped_tip;
        }
        self.last_view = Some(view.clone());
        self.last_dpi = dpi;
        if !icon_added {
            return Err(WinError::Message(
                "Shell_NotifyIconW could not add or modify the tray icon".to_string(),
            ));
        }
        Ok(true)
    }

    /// Show a desktop notification balloon/toast anchored to the tray icon (`NIF_INFO`).
    pub fn show_notification(&mut self, event: &NotificationEvent) -> Result<(), WinError> {
        if !self.shared.borrow().icon_added {
            return Err(WinError::Message(
                "cannot show notification before tray icon is added".to_string(),
            ));
        }

        let mut data = base_notify_data(self.window.hwnd());
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_INFO;
        copy_wide_truncated(&event.title, &mut data.szInfoTitle);
        copy_wide_truncated(&event.body, &mut data.szInfo);

        if !notify_shell(NIM_MODIFY, &data) {
            return Err(WinError::Message(
                "Shell_NotifyIconW(NIM_MODIFY/NIF_INFO) returned false".to_string(),
            ));
        }
        Ok(())
    }
}

impl Drop for TraySurface {
    fn drop(&mut self) {
        // Delete it even when `icon_added` is false: an add that timed out can still have worked.
        if self.shared.borrow().current_icon.is_some() {
            notify_shell(NIM_DELETE, &base_notify_data(self.window.hwnd()));
            self.shared.borrow_mut().icon_added = false;
        }
    }
}

/// Ask the tray window behind `tray` to open its menu at the pointer, as a right click on the
/// icon does.
pub fn request_tray_menu(tray: Win32WindowHandle) -> Result<(), WinError> {
    tray.post_message(WM_TRAY_CALLBACK, 0, WM_RBUTTONUP as isize)
}

/// Clamp a tray tooltip to at most 127 UTF-16 code units, appending `'…'` if truncated.
pub fn clamp_tooltip(text: &str) -> String {
    if text.encode_utf16().count() <= MAX_TOOLTIP_UTF16 {
        return text.to_string();
    }
    let mut out = String::new();
    let mut utf16_len = 0usize;
    let limit = MAX_TOOLTIP_UTF16 - 1;
    for ch in text.chars() {
        let ch_len = ch.len_utf16();
        if utf16_len + ch_len > limit {
            break;
        }
        out.push(ch);
        utf16_len += ch_len;
    }
    out.push('…');
    out
}

/// Copy `text` into a fixed-size UTF-16 Win32 buffer, always preserving a trailing NUL.
fn copy_wide_truncated(text: &str, dest: &mut [u16]) {
    dest.fill(0);
    if dest.is_empty() {
        return;
    }
    let max_units = dest.len() - 1;
    let mut idx = 0usize;
    for ch in text.chars() {
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        if idx + units.len() > max_units {
            break;
        }
        dest[idx..idx + units.len()].copy_from_slice(units);
        idx += units.len();
    }
    dest[idx] = 0;
}

/// Build a zeroed `NOTIFYICONDATAW` pre-populated with `cbSize`, `hWnd`, and `uID`.
fn base_notify_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    }
}

/// Build the shell request that sets the icon, the tooltip, and the callback message.
fn icon_notify_data(hwnd: HWND, icon: &OwnedHicon, tooltip: &str) -> NOTIFYICONDATAW {
    let mut data = base_notify_data(hwnd);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY_CALLBACK;
    data.hIcon = icon.raw();
    copy_wide_truncated(tooltip, &mut data.szTip);
    data
}

/// Send one request to the shell and return whether the shell accepted it.
fn notify_shell(command: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> bool {
    unsafe { Shell_NotifyIconW(command, data) }.as_bool()
}

/// Add or modify the tray icon through `notify` and return whether the icon is now there.
///
/// Each request has the other one as its second try. A modify fails when Explorer lost the
/// icon, and an add fails when an earlier add timed out but did work.
fn put_icon_in_tray(
    already_added: bool,
    mut notify: impl FnMut(NOTIFY_ICON_MESSAGE) -> bool,
) -> bool {
    let (first, second) = if already_added {
        (NIM_MODIFY, NIM_ADD)
    } else {
        (NIM_ADD, NIM_MODIFY)
    };
    notify(first) || notify(second)
}

/// Re-add the tray icon after Explorer broadcasts `TaskbarCreated`.
fn readd_tray_icon_after_explorer_restart(hwnd: HWND, shared: &Rc<RefCell<TraySharedState>>) {
    let data = {
        let s = shared.borrow();
        let Some(icon) = s.current_icon.as_ref() else {
            return;
        };
        icon_notify_data(hwnd, icon, &s.last_tooltip)
    };
    let icon_added = put_icon_in_tray(false, |command| notify_shell(command, &data));
    shared.borrow_mut().icon_added = icon_added;
    if !icon_added {
        tracing::warn!("the shell refused the tray icon after an Explorer restart");
    }
}

/// Return the label and flags of the "Show taskbar usage" menu item.
///
/// The item always stays clickable, so the user can try again after a failure.
fn taskbar_menu_item(menu_state: &TrayMenuState) -> (String, MENU_ITEM_FLAGS) {
    let label = if menu_state.taskbar_available {
        "Show taskbar usage".to_string()
    } else {
        let reason = menu_state
            .taskbar_unavailable_reason
            .as_deref()
            .unwrap_or("unavailable");
        format!("Show taskbar usage ({reason})")
    };
    let flags = if menu_state.taskbar_visible {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    (label, flags)
}

/// Build and track the native Win32 tray context menu at the current cursor position.
fn show_context_menu(
    hwnd: HWND,
    status_lines: &[String],
    menu_state: &TrayMenuState,
) -> Option<TrayAction> {
    let hmenu = unsafe { CreatePopupMenu() }.ok()?;

    // Disabled status lines at top of menu
    for (idx, line) in status_lines.iter().enumerate() {
        let wide = to_wide_null(line);
        let _ =
            unsafe { AppendMenuW(hmenu, MF_STRING | MF_GRAYED, idx + 1, PCWSTR(wide.as_ptr())) };
    }
    if !status_lines.is_empty() {
        let _ = unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()) };
    }

    let refresh_w = to_wide_null("Refresh now");
    let _ = unsafe {
        AppendMenuW(
            hmenu,
            MF_STRING,
            CMD_REFRESH_NOW,
            PCWSTR(refresh_w.as_ptr()),
        )
    };

    let (tb_label, tb_flags) = taskbar_menu_item(menu_state);
    let tb_w = to_wide_null(&tb_label);
    let _ = unsafe { AppendMenuW(hmenu, tb_flags, CMD_TOGGLE_TASKBAR, PCWSTR(tb_w.as_ptr())) };

    let usage_w = to_wide_null("Usage");
    let _ = unsafe { AppendMenuW(hmenu, MF_STRING, CMD_OPEN_USAGE, PCWSTR(usage_w.as_ptr())) };

    let settings_w = to_wide_null("Settings…");
    let _ = unsafe {
        AppendMenuW(
            hmenu,
            MF_STRING,
            CMD_OPEN_SETTINGS,
            PCWSTR(settings_w.as_ptr()),
        )
    };

    let _ = unsafe { AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null()) };

    let quit_w = to_wide_null("Quit");
    let _ = unsafe { AppendMenuW(hmenu, MF_STRING, CMD_QUIT, PCWSTR(quit_w.as_ptr())) };

    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    let _ = unsafe { SetForegroundWindow(hwnd) };

    let cmd = unsafe {
        TrackPopupMenuEx(
            hmenu,
            (TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        )
    };
    let _ = unsafe { PostMessageW(Some(hwnd), WM_NULL, Default::default(), Default::default()) };
    let _ = unsafe { DestroyMenu(hmenu) };

    match cmd.0 as usize {
        CMD_REFRESH_NOW => Some(TrayAction::RefreshNow),
        CMD_TOGGLE_TASKBAR => Some(TrayAction::ToggleTaskbar),
        CMD_OPEN_USAGE => Some(TrayAction::OpenUsage),
        CMD_OPEN_SETTINGS => Some(TrayAction::OpenSettings),
        CMD_QUIT => Some(TrayAction::Quit),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::MF_DISABLED;

    /// Run `put_icon_in_tray` against a shell that accepts only `accepted`.
    fn requests_sent(
        already_added: bool,
        accepted: &[NOTIFY_ICON_MESSAGE],
    ) -> (bool, Vec<NOTIFY_ICON_MESSAGE>) {
        let mut sent = Vec::new();
        let added = put_icon_in_tray(already_added, |command| {
            sent.push(command);
            accepted.contains(&command)
        });
        (added, sent)
    }

    #[test]
    fn an_accepted_request_is_sent_once() {
        let both = [NIM_ADD, NIM_MODIFY];
        assert_eq!(requests_sent(false, &both), (true, vec![NIM_ADD]));
        assert_eq!(requests_sent(true, &both), (true, vec![NIM_MODIFY]));
    }

    #[test]
    fn a_refused_request_is_followed_by_the_other_one() {
        assert_eq!(
            requests_sent(true, &[NIM_ADD]),
            (true, vec![NIM_MODIFY, NIM_ADD])
        );
        assert_eq!(
            requests_sent(false, &[NIM_MODIFY]),
            (true, vec![NIM_ADD, NIM_MODIFY])
        );
        assert_eq!(
            requests_sent(false, &[]),
            (false, vec![NIM_ADD, NIM_MODIFY])
        );
    }

    #[test]
    fn the_taskbar_item_shows_a_failure_but_stays_clickable() {
        for visible in [true, false] {
            for reason in [None, Some("No free room".to_string())] {
                let (label, flags) = taskbar_menu_item(&TrayMenuState {
                    taskbar_visible: visible,
                    taskbar_available: false,
                    taskbar_unavailable_reason: reason.clone(),
                });
                let shown = reason.unwrap_or("unavailable".to_string());
                assert_eq!(label, format!("Show taskbar usage ({shown})"));
                assert_eq!(flags.0 & (MF_GRAYED | MF_DISABLED).0, 0);
                assert_eq!(flags.contains(MF_CHECKED), visible);
            }
        }
        let (label, _) = taskbar_menu_item(&TrayMenuState::default());
        assert_eq!(label, "Show taskbar usage");
    }
}
