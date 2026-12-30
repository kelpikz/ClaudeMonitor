//! Native borderless topmost flyout window for the left-click usage card.
//!
//! Renders [`UsageCardView`] via Direct2D/DirectWrite (`card_art`) onto a per-pixel alpha
//! layered window anchored near the tray/cursor, and auto-dismisses on `WM_ACTIVATE(WA_INACTIVE)`
//! or `VK_ESCAPE`.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::rc::Rc;
use std::time::{Duration, Instant};

use claudemonitor_core::models::{Rect, SurfaceFailureReason, ThemeMode, UsageCardView};
use windows::Win32::Foundation::{HWND, LRESULT, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, ValidateRect,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, HWND_TOPMOST, SM_CXSCREEN, SM_CYSCREEN, SPI_GETWORKAREA,
    SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SetForegroundWindow, SetWindowPos, ShowWindow, SystemParametersInfoW, WA_INACTIVE, WM_ACTIVATE,
    WM_KEYDOWN, WM_PAINT, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::bridge::{Win32MessageWindow, Win32WindowHandle, WindowSpec};
use crate::card_art::render_usage_card;
use crate::d2d::{BgraBitmap, D2dRenderer, push_layered_bgra};
use crate::dpi::{monitor_dpi_for_point, monitor_dpi_for_window};
use crate::error::WinError;

const VK_ESCAPE: usize = 0x1B;
const CARD_MARGIN: i32 = 8;

/// Compute a screen rectangle for a usage card anchored near `anchor`, clamped inside `work_area`.
pub fn anchor_card_rect(anchor: (i32, i32), card_w: i32, card_h: i32, work_area: Rect) -> Rect {
    let w = card_w.max(1);
    let h = card_h.max(1);

    // Horizontally center over the anchor, then clamp inside work_area with margin.
    let desired_left = anchor.0 - w / 2;
    let min_left = work_area.left + CARD_MARGIN;
    let max_left = (work_area.right - w - CARD_MARGIN).max(min_left);
    let left = desired_left.clamp(min_left, max_left);

    // Prefer placing the card immediately above the anchor (tray sits on bottom taskbar);
    // if that overflows the top, place below the anchor and clamp inside work_area.
    let above_top = anchor.1 - h - CARD_MARGIN;
    let min_top = work_area.top + CARD_MARGIN;
    let max_top = (work_area.bottom - h - CARD_MARGIN).max(min_top);
    let top = if above_top >= min_top {
        above_top.min(max_top)
    } else {
        (anchor.1 + CARD_MARGIN).clamp(min_top, max_top)
    };

    Rect::new(left, top, left + w, top + h)
}

/// Return the middle of the top edge of `rect`, the anchor for a card above it.
pub fn top_center(rect: Rect) -> (i32, i32) {
    (rect.left + rect.width() / 2, rect.top)
}

/// Query the primary monitor's desktop work area (excluding the taskbar).
fn primary_work_area() -> Rect {
    let mut raw = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&mut raw as *mut RECT).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    if ok.is_ok() && raw.right > raw.left && raw.bottom > raw.top {
        return Rect::new(raw.left, raw.top, raw.right, raw.bottom);
    }
    let w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(800);
    let h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(600);
    Rect::new(0, 0, w, h)
}

/// Query the work area (excluding taskbar) of the monitor nearest `anchor`.
pub fn work_area_for_point(anchor: (i32, i32)) -> Rect {
    let pt = POINT {
        x: anchor.0,
        y: anchor.1,
    };
    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    if !hmon.is_invalid() {
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(hmon, &mut info) }.as_bool() {
            let work = info.rcWork;
            if work.right > work.left && work.bottom > work.top {
                return Rect::new(work.left, work.top, work.right, work.bottom);
            }
        }
    }
    primary_work_area()
}

/// Return the screen rectangle of `bitmap` when the card opens at `anchor`, clamped to the
/// work area of the monitor containing `anchor`.
fn card_rect_for(anchor: (i32, i32), bitmap: &BgraBitmap) -> Rect {
    anchor_card_rect(
        anchor,
        bitmap.width as i32,
        bitmap.height as i32,
        work_area_for_point(anchor),
    )
}

/// Read the current cursor position in physical screen pixels.
fn cursor_position() -> (i32, i32) {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
        (pt.x, pt.y)
    } else {
        let area = primary_work_area();
        (area.right - CARD_MARGIN, area.bottom - CARD_MARGIN)
    }
}

/// Native borderless topmost flyout displaying [`UsageCardView`].
pub struct UsageCardSurface {
    window: Win32MessageWindow,
    renderer: D2dRenderer,
    visible: Rc<Cell<bool>>,
    paint_cache: Rc<RefCell<Option<BgraBitmap>>>,
    last_dismissed_at: Rc<Cell<Option<Instant>>>,
    /// The point the open card was anchored at.
    anchor: Option<(i32, i32)>,
    last_rect: Option<Rect>,
}

impl UsageCardSurface {
    /// Create a hidden layered topmost usage-card window that invokes `on_close` on dismissal.
    pub fn new<F>(on_close: F) -> Result<Self, WinError>
    where
        F: Fn() + 'static,
    {
        let renderer = D2dRenderer::new()?;
        let visible = Rc::new(Cell::new(false));
        let paint_cache: Rc<RefCell<Option<BgraBitmap>>> = Rc::new(RefCell::new(None));

        let last_dismissed_at = Rc::new(Cell::new(None));

        let vis_cb = Rc::clone(&visible);
        let cache_cb = Rc::clone(&paint_cache);
        let dismissed_cb = Rc::clone(&last_dismissed_at);
        let dismiss = move |hwnd: HWND| {
            if vis_cb.replace(false) {
                dismissed_cb.set(Some(Instant::now()));
                let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
                on_close();
            }
        };

        let spec = WindowSpec {
            class_name: "ClaudeMonitorUsageCardWindow",
            title: "ClaudeMonitor Usage",
            style: WS_POPUP,
            ex_style: WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            parent: None,
        };

        let window =
            Win32MessageWindow::new_with_spec(spec, move |hwnd, msg, wparam, _lparam| match msg {
                WM_PAINT => {
                    if let Some(bmp) = cache_cb.borrow().as_ref() {
                        let _ = push_layered_bgra(hwnd, bmp, None);
                    }
                    let _ = unsafe { ValidateRect(Some(hwnd), None) };
                    Some(LRESULT(0))
                }
                WM_KEYDOWN if wparam.0 == VK_ESCAPE => {
                    dismiss(hwnd);
                    Some(LRESULT(0))
                }
                WM_ACTIVATE if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE => {
                    dismiss(hwnd);
                    Some(LRESULT(0))
                }
                _ => None,
            })?;

        Ok(Self {
            window,
            renderer,
            visible,
            paint_cache,
            last_dismissed_at,
            anchor: None,
            last_rect: None,
        })
    }

    /// Return a sendable handle to the usage card's native `HWND`.
    pub fn window_handle(&self) -> Win32WindowHandle {
        self.window.handle()
    }

    /// Return whether the usage card flyout is currently visible.
    pub fn is_visible(&self) -> bool {
        self.visible.get()
    }

    /// Return whether the user closed the card (Escape or a click elsewhere) within `within`.
    ///
    /// A click on the tray icon closes an open card on mouse-down. The mouse-up that follows
    /// arrives as a new click, and this lets the application ignore it.
    pub fn recently_dismissed(&self, within: Duration) -> bool {
        self.last_dismissed_at
            .get()
            .is_some_and(|at| at.elapsed() <= within)
    }

    /// Open the flyout near `anchor` (or the cursor) and give it the focus.
    ///
    /// A card that is already open and gets no `anchor` is only refreshed: it keeps its place
    /// and does not take the focus.
    pub fn show(
        &mut self,
        view: &UsageCardView,
        anchor: Option<(i32, i32)>,
        theme: ThemeMode,
    ) -> Result<(), SurfaceFailureReason> {
        if self.is_visible() && anchor.is_none() {
            return self
                .update_if_visible(view, theme)
                .map_err(WinError::into_render_failure);
        }

        self.place(view, anchor.unwrap_or_else(cursor_position), theme)?;
        let hwnd = self.window.hwnd();
        let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
        let _ = unsafe { SetForegroundWindow(hwnd) };
        self.visible.set(true);
        Ok(())
    }

    /// Open the flyout near `anchor` and leave the focus where it is.
    ///
    /// Such a card does not see a click elsewhere, so the caller must hide it.
    pub fn preview(
        &mut self,
        view: &UsageCardView,
        anchor: (i32, i32),
        theme: ThemeMode,
    ) -> Result<(), SurfaceFailureReason> {
        self.place(view, anchor, theme)?;
        let _ = unsafe { ShowWindow(self.window.hwnd(), SW_SHOWNOACTIVATE) };
        self.visible.set(true);
        Ok(())
    }

    /// Draw `view` and move the window to `anchor`. This does not show the window.
    fn place(
        &mut self,
        view: &UsageCardView,
        anchor: (i32, i32),
        theme: ThemeMode,
    ) -> Result<(), SurfaceFailureReason> {
        let hwnd = self.window.hwnd();
        let dpi = monitor_dpi_for_point(anchor);
        let bitmap = self
            .render_at_dpi(view, theme, dpi)
            .map_err(WinError::into_render_failure)?;
        let rect = card_rect_for(anchor, &bitmap);
        unsafe {
            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                rect.left,
                rect.top,
                rect.width(),
                rect.height(),
                SWP_NOACTIVATE,
            )
        }
        .map_err(|err| {
            SurfaceFailureReason::WindowUnavailable(format!("SetWindowPos failed: {err}"))
        })?;
        self.present(bitmap, rect)
            .map_err(WinError::into_render_failure)?;
        self.anchor = Some(anchor);
        self.last_dismissed_at.set(None);
        Ok(())
    }

    /// Draw new content into an open card without moving it or taking the focus.
    ///
    /// Does nothing when the card is closed. A card whose size changes is placed again from
    /// the anchor it was opened at.
    pub fn update_if_visible(
        &mut self,
        view: &UsageCardView,
        theme: ThemeMode,
    ) -> Result<(), WinError> {
        if !self.is_visible() {
            return Ok(());
        }
        let dpi = self
            .anchor
            .map(monitor_dpi_for_point)
            .unwrap_or_else(|| monitor_dpi_for_window(self.window.hwnd()));
        let bitmap = self.render_at_dpi(view, theme, dpi)?;
        let size = (bitmap.width as i32, bitmap.height as i32);
        let rect = match (self.last_rect, self.anchor) {
            (Some(rect), _) if (rect.width(), rect.height()) == size => rect,
            (_, anchor) => card_rect_for(anchor.unwrap_or_else(cursor_position), &bitmap),
        };
        self.present(bitmap, rect)
    }

    /// Draw `view` at `dpi`.
    fn render_at_dpi(
        &self,
        view: &UsageCardView,
        theme: ThemeMode,
        dpi: u32,
    ) -> Result<BgraBitmap, WinError> {
        render_usage_card(&self.renderer, view, dpi, theme)
    }

    /// Give the window its bitmap, size, and position. This never activates the window.
    fn present(&mut self, bitmap: BgraBitmap, rect: Rect) -> Result<(), WinError> {
        push_layered_bgra(self.window.hwnd(), &bitmap, Some((rect.left, rect.top)))?;
        *self.paint_cache.borrow_mut() = Some(bitmap);
        self.last_rect = Some(rect);
        Ok(())
    }

    /// Hide the usage card flyout programmatically without invoking `on_close`.
    pub fn hide(&mut self) {
        if self.visible.replace(false) {
            let _ = unsafe { ShowWindow(self.window.hwnd(), SW_HIDE) };
        }
    }
}
