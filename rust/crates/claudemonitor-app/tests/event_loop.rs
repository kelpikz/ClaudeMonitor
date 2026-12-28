//! The inbox together with the real Slint event loop. Slint allows one loop per process,
//! so this file holds one test.

use std::cell::RefCell;
use std::thread;
use std::time::Duration;

use claudemonitor_app::inbox::{Inbox, InboxReceiver, event_loop_waker};
use claudemonitor_core::state::Msg;

thread_local! {
    static RECEIVER: RefCell<Option<InboxReceiver>> = const { RefCell::new(None) };
    static HANDLED: RefCell<Vec<Msg>> = const { RefCell::new(Vec::new()) };
}

/// Take every waiting message and stop the loop at `Quit`, as the application does.
fn drain() {
    RECEIVER.with_borrow(|slot| {
        while let Some(msg) = slot.as_ref().and_then(|receiver| receiver.try_recv().ok()) {
            let quit = msg == Msg::Quit;
            HANDLED.with_borrow_mut(|handled| handled.push(msg));
            if quit {
                slint::quit_event_loop().unwrap();
            }
        }
    });
}

#[test]
fn messages_sent_before_and_during_the_loop_are_all_handled() {
    let (inbox, receiver) = Inbox::channel(event_loop_waker(drain));
    RECEIVER.set(Some(receiver));

    // Slint has no backend yet and refuses this wake-up.
    inbox.send(Msg::Tick);
    slint::BackendSelector::new().select().unwrap();
    // A worker answers before the loop runs.
    let early = inbox.clone();
    thread::spawn(move || early.send(Msg::StaleCheck))
        .join()
        .unwrap();

    let worker = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        inbox.send(Msg::UserRefresh);
        inbox.send(Msg::Quit);
    });
    slint::Timer::single_shot(Duration::ZERO, drain);
    slint::run_event_loop_until_quit().unwrap();
    worker.join().unwrap();

    assert_eq!(
        HANDLED.take(),
        [Msg::Tick, Msg::StaleCheck, Msg::UserRefresh, Msg::Quit]
    );
}
