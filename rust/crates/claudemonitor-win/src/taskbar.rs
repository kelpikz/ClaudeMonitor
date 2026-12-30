//! Native per-pixel alpha taskbar usage label surface embedded in `Shell_TrayWnd`.
//!
//! Discovers `Shell_TrayWnd` and `TrayNotifyWnd`, walks visible direct sibling windows
//! using repeated `FindWindowExW` (preserving the Start-menu isolation fix), delegates
//! layout math to an injected placement callback, and composites premultiplied BGRA via
//! `UpdateLayeredWindow`. All Win32 failures are isolated into [`SurfaceFailureReason`].

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use claudemonitor_core::models::{Rect, SurfaceFailureReason, TaskbarLabelView, ThemeMode};
use claudemonitor_core::placement::to_taskbar_relative;
use windows::Win32::Foundation::{HWND, LRESULT, RECT};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, GA_PARENT, GWL_STYLE, GetAncestor, GetClassNameW,
    GetWindowLongPtrW, GetWindowRect, HWND_TOPMOST, IsWindow, IsWindowVisible, KillTimer, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SetParent, SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, WM_PAINT,
    WM_TIMER, WS_CHILD, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::PCWSTR;

use crate::bridge::{Win32MessageWindow, Win32WindowHandle, WindowSpec, to_wide_null};
use crate::d2d::{BgraBitmap, D2dRenderer, push_layered_bgra};
use crate::dpi::monitor_dpi_for_window;
use crate::error::WinError;
use crate::label_art::{measure_taskbar_label, render_taskbar_label};
use crate::pointer::{PointerEvent, PointerTracker};

/// Safety ceiling on sibling enumeration iterations so Explorer z-order mutations cannot loop.
const MAX_SIBLING_WALK: usize = 256;

/// Identifier of the `WM_TIMER` that repositions a visible label.
pub const REPOSITION_TIMER_ID: usize = 1;

/// How often a visible label checks for a new tray icon or a wider sibling.
const REPOSITION_INTERVAL_MS: u32 = 1_000;

/// Taskbar children that belong to Windows. The task list of Windows 10 covers almost the
/// whole bar, so counting it as a blocker would leave no room for the label.
const SHELL_CHROME_CLASSES: [&str; 6] = [
    "ReBarWindow32",
    "Start",
    "TrayDummySearchControl",
    "MSTaskSwWClass",
    "MSTaskListWClass",
    "TrayNotifyWnd",
];

/// Placement callback connecting [`TaskbarLabelSurface`] to `claudemonitor_core::placement`.
///
/// It gets, and it returns, absolute screen coordinates in physical pixels.
pub type PlacementFn =
    Box<dyn Fn(Rect, Rect, i32, i32, &[Rect]) -> Result<Rect, SurfaceFailureReason>>;

/// Discovered live taskbar geometry in absolute physical screen coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskbarGeometry {
    pub taskbar_hwnd: isize,
    pub taskbar: Rect,
    pub tray: Rect,
    pub siblings: Vec<Rect>,
}

/// Filter raw taskbar sibling rects to exclude the tray, zero-area helpers, and full-bar hosts.
pub fn filter_sibling_rects(taskbar: Rect, tray: Rect, raw_siblings: &[Rect]) -> Vec<Rect> {
    let full_bar_threshold = ((taskbar.width() as f64) * 0.95) as i32;
    raw_siblings
        .iter()
        .copied()
        .filter(|&r| r.width() > 0 && r.height() > 0 && r != tray && r.width() < full_bar_threshold)
        .collect()
}

/// Return whether a taskbar child window class is a part of the Windows shell itself.
pub fn is_shell_chrome_class(class_name: &str) -> bool {
    SHELL_CHROME_CLASSES
        .iter()
        .any(|chrome| chrome.eq_ignore_ascii_case(class_name))
}

/// Convert a placed screen `slot` into the coordinates `SetWindowPos` needs.
///
/// A child window is positioned from the corner of its parent, and a popup from the screen.
pub fn label_window_rect(slot: Rect, taskbar: Rect, attached_as_child: bool) -> Rect {
    if attached_as_child {
        to_taskbar_relative(slot, taskbar)
    } else {
        slot
    }
}

/// Discover Explorer's primary taskbar (`Shell_TrayWnd`), notification area (`TrayNotifyWnd`),
/// and visible direct sibling windows via repeated `FindWindowExW`.
pub fn discover_taskbar_geometry(
    exclude_hwnd: Option<HWND>,
) -> Result<TaskbarGeometry, SurfaceFailureReason> {
    let taskbar_class = to_wide_null("Shell_TrayWnd");
    let taskbar_hwnd = unsafe { FindWindowW(PCWSTR(taskbar_class.as_ptr()), PCWSTR::null()) }
        .map_err(|err| {
            SurfaceFailureReason::WindowUnavailable(format!("Shell_TrayWnd not found: {err}"))
        })?;
    if taskbar_hwnd.0.is_null() {
        return Err(SurfaceFailureReason::WindowUnavailable(
            "Shell_TrayWnd not found".to_string(),
        ));
    }

    let tray_class = to_wide_null("TrayNotifyWnd");
    let tray_hwnd = unsafe {
        FindWindowExW(
            Some(taskbar_hwnd),
            None,
            PCWSTR(tray_class.as_ptr()),
            PCWSTR::null(),
        )
    }
    .map_err(|err| {
        SurfaceFailureReason::WindowUnavailable(format!("TrayNotifyWnd not found: {err}"))
    })?;
    if tray_hwnd.0.is_null() {
        return Err(SurfaceFailureReason::WindowUnavailable(
            "TrayNotifyWnd not found".to_string(),
        ));
    }

    let taskbar = window_rect(taskbar_hwnd)?;
    let tray = window_rect(tray_hwnd)?;

    // Walk direct children with repeated FindWindowExW rather than GetWindow to avoid
    // Start-menu / shell z-order loops while collecting visible sibling bounds.
    let mut raw_siblings = Vec::new();
    let mut prev_child: Option<HWND> = None;
    for _ in 0..MAX_SIBLING_WALK {
        let next = unsafe {
            FindWindowExW(
                Some(taskbar_hwnd),
                prev_child,
                PCWSTR::null(),
                PCWSTR::null(),
            )
        };
        let Ok(child) = next else {
            break;
        };
        if child.0.is_null() {
            break;
        }
        prev_child = Some(child);

        if Some(child) == exclude_hwnd || child == tray_hwnd {
            continue;
        }
        if !unsafe { IsWindowVisible(child) }.as_bool()
            || is_shell_chrome_class(&window_class_name(child))
        {
            continue;
        }
        if let Ok(r) = window_rect(child) {
            raw_siblings.push(r);
        }
    }

    let siblings = filter_sibling_rects(taskbar, tray, &raw_siblings);
    Ok(TaskbarGeometry {
        taskbar_hwnd: taskbar_hwnd.0 as isize,
        taskbar,
        tray,
        siblings,
    })
}

/// Read a window's class name, or an empty string when the window is gone.
fn window_class_name(hwnd: HWND) -> String {
    let mut buffer = [0u16; 256];
    let length = unsafe { GetClassNameW(hwnd, &mut buffer) }.max(0) as usize;
    String::from_utf16_lossy(&buffer[..length])
}

/// Read a window's screen rectangle into a domain [`Rect`].
fn window_rect(hwnd: HWND) -> Result<Rect, SurfaceFailureReason> {
    let mut raw = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut raw) }.map_err(|err| {
        SurfaceFailureReason::WindowUnavailable(format!("GetWindowRect failed: {err}"))
    })?;
    Ok(Rect::new(raw.left, raw.top, raw.right, raw.bottom))
}

/// Last bitmap given to the window, which `WM_PAINT` gives to it again.
type PaintCache = Rc<RefCell<Option<BgraBitmap>>>;

/// Way back from the window procedure to the label that owns the window.
type LabelLink = Rc<RefCell<Weak<RefCell<AttachedLabel>>>>;

/// Called with the reason when a timed reposition had to hide the label.
type RepositionFailed = Rc<dyn Fn(SurfaceFailureReason)>;

/// Everything the current bitmap was drawn from. An equal key means an equal bitmap.
#[derive(Debug, Clone, PartialEq)]
struct DrawnKey {
    view: TaskbarLabelView,
    theme: ThemeMode,
    dpi: u32,
    width: i32,
    height: i32,
}

/// Isolated native taskbar label surface.
///
/// While the label is visible, a one-second timer moves it out of the way of new tray icons
/// and wider siblings.
pub struct TaskbarLabelSurface {
    label: Rc<RefCell<AttachedLabel>>,
}

impl TaskbarLabelSurface {
    /// Create a hidden, layered, non-activating taskbar label window on the current thread.
    pub fn new(placement: PlacementFn) -> Result<Self, WinError> {
        let label = Rc::new(RefCell::new(AttachedLabel::new(placement)?));
        let link = Rc::clone(&label.borrow().link);
        *link.borrow_mut() = Rc::downgrade(&label);
        Ok(Self { label })
    }

    /// Set the callback for a timed reposition that failed and hid the label.
    ///
    /// Errors of `apply` and `reposition` are returned to their caller and do not come here.
    pub fn set_on_reposition_failed<F>(&mut self, on_failed: F)
    where
        F: Fn(SurfaceFailureReason) + 'static,
    {
        self.label.borrow_mut().on_reposition_failed = Some(Rc::new(on_failed));
    }

    /// Set the callback for a pointer that rests on the label, leaves it, or clicks it.
    pub fn set_on_pointer(&mut self, on_pointer: impl Fn(PointerEvent) + 'static) {
        self.label.borrow().pointer.set_on_event(on_pointer);
    }

    /// Return the place of a visible label on the screen.
    pub fn screen_rect(&self) -> Option<Rect> {
        let label = self.label.borrow();
        label
            .visible
            .then(|| window_rect(label.window.hwnd()).ok())
            .flatten()
    }

    /// Return a sendable handle to the current label `HWND`.
    ///
    /// The handle changes when the window is made again after an Explorer restart.
    pub fn window_handle(&self) -> Win32WindowHandle {
        self.label.borrow().window.handle()
    }

    /// Return whether the taskbar label is currently shown.
    pub fn is_visible(&self) -> bool {
        self.label.borrow().visible
    }

    /// Hide the taskbar label without altering stored placement policy.
    pub fn hide(&mut self) {
        self.label.borrow_mut().hide();
    }

    /// Synchronize the label's content, taskbar attachment, placement, and visibility.
    ///
    /// Every error hides the label, so an old value never stays on the screen.
    pub fn apply(
        &mut self,
        view: &TaskbarLabelView,
        visible: bool,
        theme: ThemeMode,
    ) -> Result<(), SurfaceFailureReason> {
        self.label.borrow_mut().apply(view, visible, theme)
    }

    /// Re-run geometry discovery and repositioning using the most recent view and theme.
    pub fn reposition(&mut self) -> Result<(), SurfaceFailureReason> {
        self.label.borrow_mut().reposition()
    }
}

/// The label window together with its position in the taskbar and what it shows.
struct AttachedLabel {
    window: Win32MessageWindow,
    renderer: D2dRenderer,
    placement: PlacementFn,
    paint_cache: PaintCache,
    link: LabelLink,
    pointer: Rc<PointerTracker>,
    on_reposition_failed: Option<RepositionFailed>,
    attached_taskbar: Option<HWND>,
    /// The taskbar that refused the label as a child. Only `apply` asks it again.
    refused_by: Option<HWND>,
    visible: bool,
    last_position: Option<Rect>,
    last_drawn: Option<DrawnKey>,
    last_view: Option<TaskbarLabelView>,
    last_theme: Option<ThemeMode>,
}

impl AttachedLabel {
    /// Create the hidden window and an empty state for it.
    fn new(placement: PlacementFn) -> Result<Self, WinError> {
        let renderer = D2dRenderer::new()?;
        let paint_cache = PaintCache::default();
        let link = LabelLink::default();
        let pointer = Rc::new(PointerTracker::default());
        Ok(Self {
            window: create_label_window(&paint_cache, &link, &pointer)?,
            renderer,
            placement,
            paint_cache,
            link,
            pointer,
            on_reposition_failed: None,
            attached_taskbar: None,
            refused_by: None,
            visible: false,
            last_position: None,
            last_drawn: None,
            last_view: None,
            last_theme: None,
        })
    }

    /// Hide the label and stop its timer.
    fn hide(&mut self) {
        if self.visible {
            let hwnd = self.window.hwnd();
            let _ = unsafe { KillTimer(Some(hwnd), REPOSITION_TIMER_ID) };
            let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
            self.visible = false;
            self.pointer.end();
        }
    }

    /// Show the label and start its timer.
    fn show(&mut self) {
        if !self.visible {
            let hwnd = self.window.hwnd();
            let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
            let timer = unsafe {
                SetTimer(
                    Some(hwnd),
                    REPOSITION_TIMER_ID,
                    REPOSITION_INTERVAL_MS,
                    None,
                )
            };
            if timer == 0 {
                tracing::warn!("the taskbar label has no reposition timer");
            }
            self.visible = true;
        }
    }

    /// Show `view`, or hide the label when it is off, empty, or cannot be shown.
    fn apply(
        &mut self,
        view: &TaskbarLabelView,
        visible: bool,
        theme: ThemeMode,
    ) -> Result<(), SurfaceFailureReason> {
        self.last_view = Some(view.clone());
        self.last_theme = Some(theme);
        self.refused_by = None;

        if !visible || view.segments.is_empty() {
            self.hide();
            return Ok(());
        }
        self.apply_or_hide(view, theme)
    }

    /// Place a visible label again with the view and theme it already has.
    fn reposition(&mut self) -> Result<(), SurfaceFailureReason> {
        if !self.visible {
            return Ok(());
        }
        let (Some(view), Some(theme)) = (self.last_view.clone(), self.last_theme) else {
            return Ok(());
        };
        self.apply_or_hide(&view, theme)
    }

    /// Run `try_apply` and hide the label on any error.
    fn apply_or_hide(
        &mut self,
        view: &TaskbarLabelView,
        theme: ThemeMode,
    ) -> Result<(), SurfaceFailureReason> {
        let result = self.try_apply(view, theme);
        if result.is_err() {
            self.hide();
        }
        result
    }

    /// Attach, place, draw, and show the label. The caller hides it on an error.
    fn try_apply(
        &mut self,
        view: &TaskbarLabelView,
        theme: ThemeMode,
    ) -> Result<(), SurfaceFailureReason> {
        self.ensure_window()?;
        let geom = discover_taskbar_geometry(Some(self.window.hwnd()))?;
        let taskbar_hwnd = HWND(geom.taskbar_hwnd as *mut std::ffi::c_void);
        self.ensure_attached(taskbar_hwnd);

        let dpi = monitor_dpi_for_window(taskbar_hwnd);
        let (width, height) =
            measure_taskbar_label(&self.renderer, view, dpi, Some(geom.taskbar.height()))
                .map_err(WinError::into_render_failure)?;
        let slot = (self.placement)(
            geom.taskbar,
            geom.tray,
            width as i32,
            height as i32,
            &geom.siblings,
        )?;
        if slot.width() <= 0 || slot.height() <= 0 {
            return Err(SurfaceFailureReason::NoRoom);
        }

        let attached = self.attached_taskbar.is_some();
        self.position_window(label_window_rect(slot, geom.taskbar, attached))?;
        self.draw(DrawnKey {
            view: view.clone(),
            theme,
            dpi,
            width: slot.width(),
            height: slot.height(),
        })
        .map_err(WinError::into_render_failure)?;
        self.show();
        Ok(())
    }

    /// Make the window again when it was destroyed together with an old Explorer.
    fn ensure_window(&mut self) -> Result<(), SurfaceFailureReason> {
        if unsafe { IsWindow(Some(self.window.hwnd())) }.as_bool() {
            return Ok(());
        }
        self.visible = false;
        self.pointer.end();
        self.attached_taskbar = None;
        self.refused_by = None;
        self.last_position = None;
        self.last_drawn = None;
        self.window = create_label_window(&self.paint_cache, &self.link, &self.pointer)
            .map_err(WinError::into_window_unavailable)?;
        Ok(())
    }

    /// Give the window a new bitmap and title, unless it already shows exactly this one.
    fn draw(&mut self, key: DrawnKey) -> Result<(), WinError> {
        if self.last_drawn.as_ref() == Some(&key) {
            return Ok(());
        }
        let hwnd = self.window.hwnd();
        let bitmap = render_taskbar_label(
            &self.renderer,
            &key.view,
            key.width as u32,
            key.height as u32,
            key.dpi,
            key.theme,
        )?;

        // The title lets a screen reader read every provider segment.
        let title = key
            .view
            .segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join("  ");
        let title_w = to_wide_null(&title);
        let _ = unsafe { SetWindowTextW(hwnd, PCWSTR(title_w.as_ptr())) };

        push_layered_bgra(hwnd, &bitmap, None)?;
        *self.paint_cache.borrow_mut() = Some(bitmap);
        self.last_drawn = Some(key);
        Ok(())
    }

    /// Make the label a child of the taskbar, or a topmost popup when Explorer refuses it.
    fn ensure_attached(&mut self, taskbar_hwnd: HWND) {
        if self.attached_taskbar == Some(taskbar_hwnd) || self.refused_by == Some(taskbar_hwnd) {
            return;
        }
        // Child and popup positions have different origins, so an old one means nothing now.
        self.last_position = None;

        let hwnd = self.window.hwnd();
        set_window_kind(hwnd, true);
        // A null result is not always a failure: it is also the answer when the window had no
        // parent before. The parent the window has now is the only sure sign.
        let result = unsafe { SetParent(hwnd, Some(taskbar_hwnd)) };
        if unsafe { GetAncestor(hwnd, GA_PARENT) } == taskbar_hwnd {
            self.attached_taskbar = Some(taskbar_hwnd);
            self.refused_by = None;
        } else {
            tracing::debug!(error = ?result.err(), "taskbar refused the label; using a popup");
            let _ = unsafe { SetParent(hwnd, None) };
            set_window_kind(hwnd, false);
            self.attached_taskbar = None;
            self.refused_by = Some(taskbar_hwnd);
        }
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            )
        };
    }

    /// Move and resize the native label window without stealing focus.
    fn position_window(&mut self, rect: Rect) -> Result<(), SurfaceFailureReason> {
        let topmost = self.attached_taskbar.is_none();
        if self.last_position == Some(rect) && !topmost {
            return Ok(());
        }
        let flags = if topmost {
            SWP_NOACTIVATE
        } else {
            SWP_NOACTIVATE | SWP_NOZORDER
        };
        let insert_after = if topmost { Some(HWND_TOPMOST) } else { None };
        unsafe {
            SetWindowPos(
                self.window.hwnd(),
                insert_after,
                rect.left,
                rect.top,
                rect.width(),
                rect.height(),
                flags,
            )
        }
        .map_err(|err| {
            SurfaceFailureReason::WindowUnavailable(format!("SetWindowPos failed: {err}"))
        })?;
        self.last_position = Some(rect);
        Ok(())
    }
}

/// Switch a window's style between child window and popup.
fn set_window_kind(hwnd: HWND, child: bool) {
    let (add, remove) = if child {
        (WS_CHILD, WS_POPUP)
    } else {
        (WS_POPUP, WS_CHILD)
    };
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
    let style = (style & !(remove.0 as isize)) | add.0 as isize;
    unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, style) };
}

/// Create the hidden, layered, non-activating label window.
fn create_label_window(
    paint_cache: &PaintCache,
    link: &LabelLink,
    pointer: &Rc<PointerTracker>,
) -> Result<Win32MessageWindow, WinError> {
    let spec = WindowSpec {
        class_name: "ClaudeMonitorTaskbarLabelWindow",
        title: "",
        style: WS_POPUP,
        ex_style: WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
        x: 0,
        y: 0,
        width: 1,
        height: 1,
        parent: None,
    };
    let paint_cache = Rc::clone(paint_cache);
    let link = Rc::clone(link);
    let pointer = Rc::clone(pointer);
    Win32MessageWindow::new_with_spec(spec, move |hwnd, msg, wparam, _| match msg {
        WM_PAINT => {
            if let Some(bitmap) = paint_cache.borrow().as_ref() {
                let _ = push_layered_bgra(hwnd, bitmap, None);
            }
            let _ = unsafe { ValidateRect(Some(hwnd), None) };
            Some(LRESULT(0))
        }
        WM_TIMER if wparam.0 == REPOSITION_TIMER_ID => {
            reposition_on_tick(&link);
            Some(LRESULT(0))
        }
        _ => pointer.handle_message(hwnd, msg),
    })
}

/// Reposition the label for one timer tick and report a failure to its owner.
fn reposition_on_tick(link: &LabelLink) {
    let Some(label) = link.borrow().upgrade() else {
        return;
    };
    // A label that is busy with an `apply` is already being placed.
    let Ok(mut busy) = label.try_borrow_mut() else {
        return;
    };
    let result = busy.reposition();
    let on_failed = busy.on_reposition_failed.clone();
    drop(busy);

    if let Err(reason) = result {
        tracing::warn!(?reason, "the taskbar label was hidden by a reposition");
        if let Some(on_failed) = on_failed {
            on_failed(reason);
        }
    }
}
