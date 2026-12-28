//! Main-thread message inbox and event-loop wakeup bridge.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::Duration;

use claudemonitor_core::state::Msg;

/// Callback invoked whenever a message is pushed into an [`Inbox`], waking the main event loop.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// Return a no-op waker for deterministic unit and end-to-end tests.
pub fn noop_waker() -> Waker {
    Arc::new(|| {})
}

/// Stands for one drain that is posted to the event loop and has not started.
///
/// Drop it just before draining. It is also dropped when the drain could not be posted, and
/// then the next message posts a new one.
pub struct PendingDrain {
    flag: Arc<AtomicBool>,
}

impl Drop for PendingDrain {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// Make a waker that keeps at most one drain posted, however many messages arrive.
pub fn coalescing_waker(post_drain: impl Fn(PendingDrain) + Send + Sync + 'static) -> Waker {
    let flag = Arc::new(AtomicBool::new(false));
    Arc::new(move || {
        if !flag.swap(true, Ordering::SeqCst) {
            post_drain(PendingDrain {
                flag: Arc::clone(&flag),
            });
        }
    })
}

/// Make the waker of the running application: it calls `drain` inside Slint's event loop.
///
/// Slint refuses every call before a backend is selected.
pub fn event_loop_waker(drain: fn()) -> Waker {
    coalescing_waker(move |pending| {
        let _ = slint::invoke_from_event_loop(move || {
            drop(pending);
            drain();
        });
    })
}

/// Thread-safe handle used by workers, timers, and UI callbacks to post [`Msg`]s to the main thread.
#[derive(Clone)]
pub struct Inbox {
    tx: Sender<Msg>,
    wake: Waker,
}

impl Inbox {
    /// Create a connected `(Inbox, InboxReceiver)` pair with the given `wake` callback.
    pub fn channel(wake: Waker) -> (Self, InboxReceiver) {
        let (tx, rx) = mpsc::channel();
        (Self { tx, wake }, InboxReceiver { rx })
    }

    /// Push `msg` onto the inbox queue and wake the main thread.
    ///
    /// Silently ignores send failures once the runtime has shut down.
    pub fn send(&self, msg: Msg) {
        if self.tx.send(msg).is_ok() {
            (self.wake)();
        }
    }
}

/// Main-thread receiving end of an [`Inbox`].
pub struct InboxReceiver {
    rx: Receiver<Msg>,
}

impl InboxReceiver {
    /// Pop the next queued message without blocking.
    pub fn try_recv(&self) -> Result<Msg, TryRecvError> {
        self.rx.try_recv()
    }

    /// Wait up to `timeout` for the next message (used in timer integration tests).
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Msg, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}
