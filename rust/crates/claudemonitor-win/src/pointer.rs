//! Reports what the mouse pointer does to a window: rest, leave, left click, right click.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use windows::Win32::Foundation::{HWND, LRESULT};
use windows::Win32::UI::Controls::{HOVER_DEFAULT, WM_MOUSEHOVER, WM_MOUSELEAVE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_HOVER, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MA_NOACTIVATE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCDESTROY,
    WM_RBUTTONDOWN, WM_RBUTTONUP,
};

/// Something the pointer did to the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerEvent {
    /// The pointer rests on the window.
    Rest,
    /// A pointer that rested has left, or the window disappeared below it.
    Leave,
    LeftClick,
    /// A right click. `Leave` comes first when the pointer rested on the window.
    RightClick,
}

/// Called with each event.
type OnPointer = Rc<dyn Fn(PointerEvent)>;

/// Pointer state of one window. It is shared with the window procedure, so every method
/// takes `&self`.
#[derive(Default)]
pub struct PointerTracker {
    on_event: RefCell<Option<OnPointer>>,
    /// Whether Windows was asked to report the next hover and leave.
    armed: Cell<bool>,
    resting: Cell<bool>,
    /// The button message that started a click on this window.
    pressed: Cell<Option<u32>>,
}

impl PointerTracker {
    /// Set the callback that gets each event.
    pub fn set_on_event(&self, on_event: impl Fn(PointerEvent) + 'static) {
        *self.on_event.borrow_mut() = Some(Rc::new(on_event));
    }

    /// Handle one message of the window. Returns `None` for a message that is not about the
    /// pointer.
    pub fn handle_message(&self, hwnd: HWND, msg: u32) -> Option<LRESULT> {
        match msg {
            WM_MOUSEMOVE => self.arm(hwnd),
            WM_MOUSEHOVER => self.set_resting(true),
            WM_MOUSELEAVE => self.end(),
            WM_LBUTTONDOWN | WM_RBUTTONDOWN => self.pressed.set(Some(msg)),
            WM_LBUTTONUP => {
                if self.take_press(WM_LBUTTONDOWN) {
                    self.report(PointerEvent::LeftClick);
                }
            }
            WM_RBUTTONUP => {
                if self.take_press(WM_RBUTTONDOWN) {
                    self.set_resting(false);
                    self.report(PointerEvent::RightClick);
                }
            }
            // A click must not take the focus from the active window.
            WM_MOUSEACTIVATE => return Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_NCDESTROY => {
                self.end();
                return None;
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    /// Forget the pointer, also when the window disappears below it.
    pub fn end(&self) {
        self.armed.set(false);
        self.pressed.set(None);
        self.set_resting(false);
    }

    /// Forget the press of `button` and return whether there was one. A press of the other
    /// button stays.
    fn take_press(&self, button: u32) -> bool {
        let pressed = self.pressed.get() == Some(button);
        if pressed {
            self.pressed.set(None);
        }
        pressed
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

    /// Store whether the pointer rests on the window and report a change.
    fn set_resting(&self, resting: bool) {
        if self.resting.replace(resting) != resting {
            self.report(if resting {
                PointerEvent::Rest
            } else {
                PointerEvent::Leave
            });
        }
    }

    /// Give one event to the callback.
    fn report(&self, event: PointerEvent) {
        let on_event = self.on_event.borrow().clone();
        if let Some(on_event) = on_event {
            on_event(event);
        }
    }
}
