//! Main-thread Win32 message window bridge that coexists with Slint's winit event loop.
//!
//! All native Win32 surfaces (tray icon, taskbar label, usage card flyout, and arbitrary
//! `WM_APP` message receivers) build on [`Win32MessageWindow`] so they share the exact
//! same OS thread and message queue as Slint without spawning secondary UI threads.

use std::cell::Cell;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::rc::Rc;
use std::thread::{self, ThreadId};

use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetWindowLongPtrW, IDC_ARROW, IsWindow, LoadCursorW, MSG,
    PM_REMOVE, PeekMessageW, PostMessageW, RegisterClassExW, SetWindowLongPtrW, TranslateMessage,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_NCCREATE, WM_NCDESTROY, WNDCLASSEXW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::PCWSTR;

use crate::error::WinError;

/// Signature of a per-window message handler.
///
/// Returning `Some(lresult)` completes handling of the message; returning `None`
/// delegates to `DefWindowProcW`. Taking `&self` rather than `&mut self` keeps
/// re-entrant Win32 dispatch (for example modal menus or nested destruction) free
/// from aliasing violations.
pub type WindowMessageHandler = dyn Fn(HWND, u32, WPARAM, LPARAM) -> Option<LRESULT> + 'static;

/// One window's message handler.
///
/// `GWLP_USERDATA` holds a `Box<Rc<WindowCallback>>`. The window procedure clones the `Rc`
/// before each call, so a handler that destroys its own window keeps running on live memory.
struct WindowCallback {
    handler: Box<WindowMessageHandler>,
}

/// Creation argument that shows who owns the callback pointer.
///
/// `WM_NCCREATE` takes the pointer and leaves null. A pointer that is still here after
/// `CreateWindowExW` returns was never given to a window, so the creator must free it.
struct CreateParams {
    callback: Cell<*mut Rc<WindowCallback>>,
}

/// Thread-safe handle to a main-thread Win32 window for posting asynchronous messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Win32WindowHandle(pub isize);

impl Win32WindowHandle {
    /// Wrap a raw Win32 `HWND` into a sendable handle.
    pub fn from_hwnd(hwnd: HWND) -> Self {
        Self(hwnd.0 as isize)
    }

    /// Recover the underlying raw Win32 `HWND`.
    pub fn hwnd(self) -> HWND {
        HWND(self.0 as *mut c_void)
    }

    /// Post an asynchronous message to this window from any thread.
    pub fn post_message(self, msg: u32, wparam: usize, lparam: isize) -> Result<(), WinError> {
        let hwnd = self.hwnd();
        if hwnd.0.is_null() {
            return Err(WinError::InvalidArgument(
                "cannot post message to null HWND".to_string(),
            ));
        }
        unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(lparam)) }
            .map_err(|err| WinError::api("PostMessageW", err))
    }
}

/// Geometry and style options for creating a custom Win32 window.
#[derive(Debug, Clone, Copy)]
pub struct WindowSpec<'a> {
    /// Registered Win32 window class name.
    pub class_name: &'a str,
    /// Initial native window title.
    pub title: &'a str,
    /// Standard window style bits (`WS_*`).
    pub style: WINDOW_STYLE,
    /// Extended window style bits (`WS_EX_*`).
    pub ex_style: WINDOW_EX_STYLE,
    /// Initial X coordinate.
    pub x: i32,
    /// Initial Y coordinate.
    pub y: i32,
    /// Initial width in pixels.
    pub width: i32,
    /// Initial height in pixels.
    pub height: i32,
    /// Optional parent or owner window.
    pub parent: Option<HWND>,
}

impl<'a> WindowSpec<'a> {
    /// Build a hidden, non-activating 1×1 tool popup suitable for message dispatch.
    pub fn hidden_message(class_name: &'a str) -> Self {
        Self {
            class_name,
            title: "",
            style: WS_POPUP,
            ex_style: WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            parent: None,
        }
    }
}

/// Owned native Win32 window bound to its creating thread (`!Send`, `!Sync`).
///
/// Destroys the underlying `HWND` on `Drop`, which triggers `WM_NCDESTROY` and frees
/// the boxed message handler cleanly.
pub struct Win32MessageWindow {
    hwnd: HWND,
    owner_thread: ThreadId,
    _not_send_sync: PhantomData<*const ()>,
}

impl Win32MessageWindow {
    /// Create a hidden top-level message window on the current thread.
    pub fn new_hidden<F>(class_name: &str, handler: F) -> Result<Self, WinError>
    where
        F: Fn(HWND, u32, WPARAM, LPARAM) -> Option<LRESULT> + 'static,
    {
        Self::new_with_spec(WindowSpec::hidden_message(class_name), handler)
    }

    /// Create a custom Win32 window described by `spec` on the current thread.
    pub fn new_with_spec<F>(spec: WindowSpec<'_>, handler: F) -> Result<Self, WinError>
    where
        F: Fn(HWND, u32, WPARAM, LPARAM) -> Option<LRESULT> + 'static,
    {
        let hinstance = current_module_instance()?;
        register_window_class(spec.class_name, hinstance)?;

        let class_wide = to_wide_null(spec.class_name);
        let title_wide = to_wide_null(spec.title);
        let callback = Rc::new(WindowCallback {
            handler: Box::new(handler),
        });
        let params = CreateParams {
            callback: Cell::new(Box::into_raw(Box::new(callback))),
        };

        let hwnd_result = unsafe {
            CreateWindowExW(
                spec.ex_style,
                PCWSTR(class_wide.as_ptr()),
                PCWSTR(title_wide.as_ptr()),
                spec.style,
                spec.x,
                spec.y,
                spec.width,
                spec.height,
                spec.parent,
                None,
                Some(hinstance),
                Some(ptr::from_ref(&params).cast::<c_void>()),
            )
        };

        let unclaimed = params.callback.get();
        if !unclaimed.is_null() {
            unsafe { drop(Box::from_raw(unclaimed)) };
        }

        match hwnd_result {
            Ok(hwnd) if !hwnd.0.is_null() => Ok(Self {
                hwnd,
                owner_thread: thread::current().id(),
                _not_send_sync: PhantomData,
            }),
            Ok(_) => Err(WinError::last_os("CreateWindowExW")),
            Err(err) => Err(WinError::api("CreateWindowExW", err)),
        }
    }

    /// Return the underlying raw Win32 `HWND`.
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Return a cloneable, thread-safe handle for posting messages from worker threads.
    pub fn handle(&self) -> Win32WindowHandle {
        Win32WindowHandle::from_hwnd(self.hwnd)
    }

    /// Return the `ThreadId` of the thread that created and owns this window.
    pub fn owner_thread(&self) -> ThreadId {
        self.owner_thread
    }
}

impl Drop for Win32MessageWindow {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                if IsWindow(Some(self.hwnd)).as_bool() {
                    let _ = DestroyWindow(self.hwnd);
                }
            }
        }
    }
}

/// Pump all currently queued Win32 messages on the calling thread without blocking.
pub fn pump_pending_messages() {
    let mut msg = MSG::default();
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Convert a Rust string slice into a NUL-terminated UTF-16 buffer for Win32 `*W` calls.
pub fn to_wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Return the `HINSTANCE` of the currently running executable module.
pub(crate) fn current_module_instance() -> Result<HINSTANCE, WinError> {
    let module =
        unsafe { GetModuleHandleW(None) }.map_err(|err| WinError::api("GetModuleHandleW", err))?;
    Ok(HINSTANCE(module.0))
}

/// Register a reusable Win32 window class backed by [`bridge_wnd_proc`].
fn register_window_class(class_name: &str, hinstance: HINSTANCE) -> Result<(), WinError> {
    let class_wide = to_wide_null(class_name);
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(bridge_wnd_proc),
        hInstance: hinstance,
        hCursor: cursor,
        lpszClassName: PCWSTR(class_wide.as_ptr()),
        ..Default::default()
    };

    let atom = unsafe { RegisterClassExW(&wc) };
    if atom != 0 {
        return Ok(());
    }
    let last_err = unsafe { GetLastError() };
    if last_err == ERROR_CLASS_ALREADY_EXISTS {
        return Ok(());
    }
    Err(WinError::last_os("RegisterClassExW"))
}

/// Shared Win32 window procedure that routes messages to each window's stored handler.
unsafe extern "system" fn bridge_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        return unsafe { claim_callback(hwnd, wparam, lparam) };
    }

    let raw_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Rc<WindowCallback>;
    if raw_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    // This clone keeps the handler alive when the handler destroys its own window.
    let callback = unsafe { Rc::clone(&*raw_ptr) };
    if msg == WM_NCDESTROY {
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(raw_ptr));
        }
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        (callback.handler)(hwnd, msg, wparam, lparam)
    }));
    match result {
        Ok(Some(lresult)) if msg != WM_NCDESTROY => lresult,
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Answer `WM_NCCREATE`: move the callback pointer from the creator to the new window.
///
/// When Windows refuses the window here, the pointer goes back to the creator to free.
unsafe fn claim_callback(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let create_struct = lparam.0 as *const CREATESTRUCTW;
    let params = unsafe { create_struct.as_ref() }
        .and_then(|cs| unsafe { cs.lpCreateParams.cast::<CreateParams>().as_ref() });
    if let Some(params) = params {
        let claimed = params.callback.replace(ptr::null_mut());
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, claimed as isize) };
    }

    let result = unsafe { DefWindowProcW(hwnd, WM_NCCREATE, wparam, lparam) };
    if result.0 == 0
        && let Some(params) = params
    {
        let returned = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
        params.callback.set(returned as *mut Rc<WindowCallback>);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex};
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_APP, WM_CREATE, WS_CHILD};

    #[test]
    fn a_handler_can_drop_its_own_window() {
        let slot: Rc<RefCell<Option<Win32MessageWindow>>> = Rc::new(RefCell::new(None));
        let seen = Rc::new(RefCell::new(Vec::new()));
        let (slot_cb, seen_cb) = (Rc::clone(&slot), Rc::clone(&seen));
        let captured = "still alive".to_string();

        let window = Win32MessageWindow::new_hidden(
            "ClaudeMonitorSelfDropTestClass",
            move |_, msg, _, _| {
                if msg == WM_APP + 1 {
                    let own_window = slot_cb.borrow_mut().take();
                    drop(own_window);
                    seen_cb.borrow_mut().push(captured.clone());
                    return Some(LRESULT(7));
                }
                None
            },
        )
        .expect("create window");
        let hwnd = window.hwnd();
        *slot.borrow_mut() = Some(window);

        let answer = unsafe { SendMessageW(hwnd, WM_APP + 1, None, None) };
        assert_eq!(answer.0, 7);
        assert_eq!(*seen.borrow(), vec!["still alive".to_string()]);
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
        assert_eq!(Rc::strong_count(&seen), 1, "the handler must be freed once");
    }

    #[test]
    fn a_window_that_fails_before_nccreate_frees_its_handler() {
        let token = Rc::new(());
        let held = Rc::clone(&token);
        let mut spec = WindowSpec::hidden_message("ClaudeMonitorEarlyFailTestClass");
        spec.style = WS_CHILD; // A child window without a parent is refused at once.

        let result = Win32MessageWindow::new_with_spec(spec, move |_, _, _, _| {
            let _ = &held;
            None
        });
        assert!(result.is_err());
        assert_eq!(Rc::strong_count(&token), 1);
    }

    #[test]
    fn a_window_that_fails_after_nccreate_frees_its_handler_once() {
        let token = Rc::new(());
        let held = Rc::clone(&token);
        let result = Win32MessageWindow::new_hidden(
            "ClaudeMonitorLateFailTestClass",
            move |_, msg, _, _| {
                let _ = &held;
                (msg == WM_CREATE).then_some(LRESULT(-1))
            },
        );
        assert!(result.is_err());
        assert_eq!(Rc::strong_count(&token), 1);
    }

    #[test]
    fn to_wide_null_encodes_utf16_with_nul_terminator() {
        let wide = to_wide_null("AB");
        assert_eq!(wide, vec![b'A' as u16, b'B' as u16, 0]);
    }

    #[test]
    fn hidden_window_receives_posted_wm_app_on_owner_thread() {
        let received = Arc::new(Mutex::new(Vec::<(u32, usize, isize)>::new()));
        let received_cb = Arc::clone(&received);

        let win = Win32MessageWindow::new_hidden(
            "ClaudeMonitorBridgeUnitTestClass",
            move |_hwnd, msg, wp, lp| {
                if msg == WM_APP + 7 {
                    received_cb.lock().unwrap().push((msg, wp.0, lp.0));
                    return Some(LRESULT(0));
                }
                None
            },
        )
        .expect("create hidden window");

        win.handle()
            .post_message(WM_APP + 7, 42, -9)
            .expect("post message");
        pump_pending_messages();

        assert_eq!(*received.lock().unwrap(), vec![(WM_APP + 7, 42, -9)]);
    }
}
