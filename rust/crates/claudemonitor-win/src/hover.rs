//! Reports when the mouse pointer rests on a window and when it leaves again.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use windows::Win32::Foundation::{HWND, LRESULT};
use windows::Win32::UI::Controls::{HOVER_DEFAULT, WM_MOUSEHOVER, WM_MOUSELEAVE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_HOVER, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::WindowsAndMessaging::WM_MOUSEMOVE;

/// Called with `true` when a hover starts and with `false` when it ends.
type HoverChanged = Rc<dyn Fn(bool)>;

/// Hover state of one window. It is shared with the window procedure, so every method
/// takes `&self`.
#[derive(Default)]
pub struct HoverTracker {
    on_change: RefCell<Option<HoverChanged>>,
    /// Whether Windows was asked to report the next hover and leave.
    armed: Cell<bool>,
    hovering: Cell<bool>,
}

impl HoverTracker {
    /// Set the callback that gets each start and each end of a hover.
    pub fn set_on_change(&self, on_change: impl Fn(bool) + 'static) {
        *self.on_change.borrow_mut() = Some(Rc::new(on_change));
    }

    /// Handle one message of the window. Returns `None` for a message that is not about hover.
    pub fn handle_message(&self, hwnd: HWND, msg: u32) -> Option<LRESULT> {
        match msg {
            WM_MOUSEMOVE => self.arm(hwnd),
            WM_MOUSEHOVER => self.set_hovering(true),
            WM_MOUSELEAVE => self.end(),
            _ => return None,
        }
        Some(LRESULT(0))
    }

    /// End the hover, also when the window disappears below the pointer.
    pub fn end(&self) {
        self.armed.set(false);
        self.set_hovering(false);
    }

    /// Ask Windows for one hover and one leave message, unless it was asked already.
    fn arm(&self, hwnd: HWND) {
        if self.armed.get() {
            return;
        }
        let mut request = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_HOVER | TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: HOVER_DEFAULT,
        };
        match unsafe { TrackMouseEvent(&mut request) } {
            Ok(()) => self.armed.set(true),
            Err(err) => tracing::debug!(error = %err, "the pointer cannot be tracked"),
        }
    }

    /// Store the hover state and report it when it changed.
    fn set_hovering(&self, hovering: bool) {
        if self.hovering.replace(hovering) == hovering {
            return;
        }
        let on_change = self.on_change.borrow().clone();
        if let Some(on_change) = on_change {
            on_change(hovering);
        }
    }
}
