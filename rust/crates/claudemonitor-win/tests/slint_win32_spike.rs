//! Critical architecture spike proving Slint's winit event loop and a raw Win32
//! custom `HWND` coexist and dispatch messages on the exact same thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use claudemonitor_win::bridge::Win32MessageWindow;
use windows::Win32::Foundation::LRESULT;
use windows::Win32::UI::WindowsAndMessaging::WM_APP;

const WM_SPIKE_PING: u32 = WM_APP + 1;
const EXPECTED_WPARAM: usize = 0x1234;
const EXPECTED_LPARAM: isize = 0x5678;

#[test]
fn slint_event_loop_and_raw_win32_hwnd_share_one_thread() {
    let main_thread = thread::current().id();
    let hwnd_received_flag = Arc::new(AtomicBool::new(false));
    let hwnd_event: Arc<Mutex<Option<(usize, isize, thread::ThreadId)>>> =
        Arc::new(Mutex::new(None));
    let slint_callback_thread: Arc<Mutex<Option<thread::ThreadId>>> = Arc::new(Mutex::new(None));

    let flag_for_wndproc = Arc::clone(&hwnd_received_flag);
    let event_for_wndproc = Arc::clone(&hwnd_event);

    let window = Win32MessageWindow::new_hidden(
        "ClaudeMonitorSlintWin32SpikeClass",
        move |_hwnd, msg, wparam, lparam| {
            if msg == WM_SPIKE_PING {
                *event_for_wndproc.lock().unwrap() =
                    Some((wparam.0, lparam.0, thread::current().id()));
                flag_for_wndproc.store(true, Ordering::SeqCst);
                return Some(LRESULT(0));
            }
            None
        },
    )
    .expect("hidden Win32 message window must be created on the main thread");

    assert_eq!(window.owner_thread(), main_thread);
    let handle = window.handle();

    let flag_for_worker = Arc::clone(&hwnd_received_flag);
    let slint_thread_for_worker = Arc::clone(&slint_callback_thread);

    let worker = thread::spawn(move || {
        // Give Slint's event loop a moment to enter its Win32 message pump.
        thread::sleep(Duration::from_millis(50));

        handle
            .post_message(WM_SPIKE_PING, EXPECTED_WPARAM, EXPECTED_LPARAM)
            .expect("PostMessageW to main-thread HWND must succeed");

        // Wait up to 1s for Slint's event loop to dispatch our raw Win32 message
        // before waking Slint itself via invoke_from_event_loop.
        let deadline = Instant::now() + Duration::from_millis(1000);
        while !flag_for_worker.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }

        let _ = slint::invoke_from_event_loop(move || {
            *slint_thread_for_worker.lock().unwrap() = Some(thread::current().id());
            let _ = slint::quit_event_loop();
        });
    });

    let started = Instant::now();
    slint::run_event_loop_until_quit().expect("Slint event loop must run and quit cleanly");
    let elapsed = started.elapsed();

    worker.join().expect("worker thread must not panic");
    drop(window);

    assert!(
        elapsed < Duration::from_secs(2),
        "spike test must self-terminate in < 2s, took {elapsed:?}"
    );

    let received = hwnd_event
        .lock()
        .unwrap()
        .expect("raw Win32 WndProc must receive WM_APP + 1 during Slint event loop");
    assert_eq!(received.0, EXPECTED_WPARAM, "WPARAM must match");
    assert_eq!(received.1, EXPECTED_LPARAM, "LPARAM must match");
    assert_eq!(
        received.2, main_thread,
        "Win32 WndProc must execute on the exact same thread as Slint"
    );

    let slint_tid = slint_callback_thread
        .lock()
        .unwrap()
        .expect("slint::invoke_from_event_loop callback must execute");
    assert_eq!(
        slint_tid, main_thread,
        "Slint callback must execute on the exact same main thread"
    );
}
