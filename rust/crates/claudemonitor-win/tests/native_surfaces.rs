//! Unit and live Win32 surface tests for `tray`, `taskbar`, and `usage_card`.
//!
//! All live Win32 tests self-terminate in well under 2 seconds and clean up every
//! native window and tray icon on drop.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration as StdDuration;

use chrono::{Duration, TimeZone, Utc};
use claudemonitor_core::models::{
    AllowanceKind, CardDesign, Forecast, IconColor, LabelSegment, NotificationEvent, ProviderId,
    ProviderView, Rect, SurfaceFailureReason, TaskbarLabelView, ThemeMode, TrayView, UsageCardView,
    WindowView,
};
use claudemonitor_core::placement::place_taskbar_label;
use claudemonitor_core::time::{ObservedAt, ResetsAt};
use claudemonitor_win::bridge::{Win32MessageWindow, pump_pending_messages};
use claudemonitor_win::pointer::PointerEvent;
use claudemonitor_win::taskbar::{
    REPOSITION_TIMER_ID, TaskbarLabelSurface, discover_taskbar_geometry, filter_sibling_rects,
    is_shell_chrome_class, label_window_rect,
};
use claudemonitor_win::tray::{
    TrayAction, TrayMenuState, TraySurface, WM_TRAY_CALLBACK, clamp_tooltip, request_tray_menu,
};
use claudemonitor_win::usage_card::{UsageCardSurface, anchor_card_rect, top_center};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::UI::Controls::{WM_MOUSEHOVER, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, GetForegroundWindow, GetWindowRect, IsWindowVisible, MA_NOACTIVATE,
    SendMessageW, WA_INACTIVE, WM_ACTIVATE, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETTINGCHANGE,
    WM_TIMER, WindowFromPoint,
};

const VK_ESCAPE: usize = 0x1B;

/// Held by each test that shows a card. The desktop has only one focus, and tests run in
/// parallel.
static DESKTOP_FOCUS: Mutex<()> = Mutex::new(());

/// Wait until no other test shows a card. A test that failed does not block the next one.
fn own_desktop_focus() -> MutexGuard<'static, ()> {
    DESKTOP_FOCUS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Make this test thread see physical pixels, as the real application does.
fn use_physical_pixels() {
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Return a window's rectangle on the screen.
fn screen_rect(hwnd: HWND) -> Rect {
    let mut raw = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut raw) }.expect("GetWindowRect");
    Rect::new(raw.left, raw.top, raw.right, raw.bottom)
}

/// Return the screen slot directly left of the tray, `shift` pixels further left.
fn slot_left_of_tray(taskbar: Rect, tray: Rect, w: i32, h: i32, shift: i32) -> Rect {
    let right = tray.left - shift;
    let top = taskbar.top + (taskbar.height() - h) / 2;
    Rect::new(right - w, top, right, top + h)
}

fn sample_tray_view(pct: u8) -> TrayView {
    TrayView {
        icon_color: IconColor::Green,
        badge_remaining_pct: Some(pct),
        tooltip: format!("Claude: {pct}% left"),
        status_lines: vec![format!("Claude: {pct}% left (5h)")],
    }
}

fn sample_label_view() -> TaskbarLabelView {
    TaskbarLabelView {
        segments: vec![LabelSegment {
            provider: ProviderId::Claude,
            text: "78% · 3h".to_string(),
            is_stale: false,
            color: IconColor::Green,
        }],
        tooltip: "Claude: 78% left".to_string(),
    }
}

fn sample_card_view() -> UsageCardView {
    let now = Utc.with_ymd_and_hms(2026, 12, 27, 16, 0, 0).unwrap();
    UsageCardView {
        design: CardDesign::default(),
        providers: vec![ProviderView {
            provider: ProviderId::Claude,
            icon_color: IconColor::Green,
            five_hour: WindowView {
                kind: AllowanceKind::FiveHour,
                used_pct: Some(22.0),
                remaining_pct: Some(78),
                resets_at: Some(ResetsAt(now + Duration::hours(3))),
                reset_label: "Resets in 3h 0m".to_string(),
                is_limiting: true,
            },
            seven_day: WindowView {
                kind: AllowanceKind::SevenDay,
                used_pct: Some(15.0),
                remaining_pct: Some(85),
                resets_at: Some(ResetsAt(now + Duration::days(4))),
                reset_label: "Resets Thu 12:00".to_string(),
                is_limiting: false,
            },
            is_stale: false,
            limiting_window: Some(AllowanceKind::FiveHour),
            limiting_remaining_pct: Some(78),
            forecast: Forecast::LastsUntilReset,
            taskbar_text: "78% · 3h".to_string(),
            tray_line: "Claude: 78% left".to_string(),
            tooltip: "Claude: 78% left".to_string(),
            menu_status_line: "Claude: 78% left".to_string(),
            error_summary: None,
            retry_after_at: None,
            last_updated_label: "Updated just now".to_string(),
            observed_at: Some(ObservedAt(now)),
        }],
        generated_at: ObservedAt(now),
    }
}

#[test]
fn tray_tooltip_clamps_to_127_utf16_code_units_cleanly() {
    assert_eq!(clamp_tooltip("short"), "short");

    let exact = "a".repeat(127);
    assert_eq!(clamp_tooltip(&exact), exact);
    assert_eq!(clamp_tooltip(&exact).encode_utf16().count(), 127);

    let over = "b".repeat(200);
    let clamped = clamp_tooltip(&over);
    assert_eq!(clamped.encode_utf16().count(), 127);
    assert!(clamped.ends_with('…'));

    // Non-BMP emoji (2 UTF-16 code units each) must never exceed 127 UTF-16 units.
    let emoji = "🔥".repeat(80);
    let clamped_emoji = clamp_tooltip(&emoji);
    assert!(clamped_emoji.encode_utf16().count() <= 127);
    assert!(clamped_emoji.ends_with('…'));
}

#[test]
fn tray_surface_dispatches_left_click_taskbar_created_and_deduplicates_updates() {
    let actions = Rc::new(RefCell::new(Vec::<TrayAction>::new()));
    let actions_cb = Rc::clone(&actions);

    let mut tray = TraySurface::new(move |action| {
        actions_cb.borrow_mut().push(action);
    })
    .expect("TraySurface must initialize hidden message window");

    let menu_state = TrayMenuState {
        taskbar_visible: true,
        taskbar_available: true,
        taskbar_unavailable_reason: None,
    };

    let view1 = sample_tray_view(75);
    let first_update = tray.update(&view1, menu_state.clone());
    if let Ok(changed) = first_update {
        assert!(changed, "first update must push to Shell_NotifyIconW");

        // Identical view must be deduplicated without another Shell_NotifyIconW call.
        let second_changed = tray
            .update(&view1, menu_state.clone())
            .expect("second identical update");
        assert!(
            !second_changed,
            "unchanged TrayView must skip Win32 icon update"
        );

        // Changed view must trigger an update.
        let view2 = sample_tray_view(42);
        let third_changed = tray.update(&view2, menu_state).expect("changed update");
        assert!(third_changed, "changed TrayView must update icon");

        // Notification API should succeed cleanly.
        let notif = NotificationEvent {
            provider: ProviderId::Claude,
            title: "ClaudeMonitor test".to_string(),
            body: "Allowance test notification".to_string(),
        };
        let _ = tray.show_notification(&notif);
    }

    // Dispatch synthetic left-click message through hidden window WndProc.
    tray.window_handle()
        .post_message(WM_TRAY_CALLBACK, 0, WM_LBUTTONUP as isize)
        .expect("post tray left click");

    // Dispatch synthetic TaskbarCreated message if registered.
    if let Some(msg_id) = tray.taskbar_created_message() {
        tray.window_handle()
            .post_message(msg_id, 0, 0)
            .expect("post TaskbarCreated");
    }

    pump_pending_messages();

    let recorded = actions.borrow();
    assert!(
        recorded.contains(&TrayAction::LeftClick),
        "left click must invoke TrayAction::LeftClick, got {recorded:?}"
    );
    if tray.taskbar_created_message().is_some() {
        assert!(
            recorded.contains(&TrayAction::TaskbarCreated),
            "TaskbarCreated must invoke TrayAction::TaskbarCreated, got {recorded:?}"
        );
    }
}

#[test]
fn taskbar_sibling_filter_removes_tray_empty_and_full_bar_hosts() {
    let taskbar = Rect::new(0, 1032, 1920, 1080);
    let tray = Rect::new(1720, 1032, 1920, 1080);
    let widget = Rect::new(1560, 1036, 1710, 1076);
    let full_bar_xaml_host = Rect::new(0, 1032, 1920, 1080);
    let zero_area = Rect::new(500, 1032, 500, 1080);

    let filtered = filter_sibling_rects(
        taskbar,
        tray,
        &[tray, widget, full_bar_xaml_host, zero_area],
    );
    assert_eq!(filtered, vec![widget]);
}

#[test]
fn taskbar_surface_isolates_no_room_and_handles_live_lifecycle() {
    // Live discovery should either succeed cleanly or return typed WindowUnavailable.
    let discovered = discover_taskbar_geometry(None);
    if let Ok(geom) = &discovered {
        assert!(geom.taskbar.width() > 0 && geom.taskbar.height() > 0);
        assert!(geom.tray.width() > 0 && geom.tray.height() > 0);
    }

    // Placement callback returning NoRoom must isolate error without panicking.
    let mut no_room_surface =
        TaskbarLabelSurface::new(Box::new(|_, _, _, _, _| Err(SurfaceFailureReason::NoRoom)))
            .expect("create TaskbarLabelSurface");

    let view = sample_label_view();
    // Hidden update is always Ok(()) even if placement would fail.
    no_room_surface
        .apply(&view, false, ThemeMode::Dark)
        .expect("hidden apply must succeed");
    assert!(!no_room_surface.is_visible());

    if discovered.is_ok() {
        let err = no_room_surface
            .apply(&view, true, ThemeMode::Dark)
            .expect_err("NoRoom must propagate cleanly as Err");
        assert_eq!(err, SurfaceFailureReason::NoRoom);
        assert!(!no_room_surface.is_visible());
    }

    // Valid placement callback renders + pushes layered bitmap, then hides cleanly.
    let mut live_surface = TaskbarLabelSurface::new(Box::new(|taskbar, tray, w, h, _sibs| {
        Ok(slot_left_of_tray(taskbar, tray, w, h, 0))
    }))
    .expect("create live TaskbarLabelSurface");

    // Empty segments hides cleanly.
    let empty_view = TaskbarLabelView {
        segments: vec![],
        tooltip: String::new(),
    };
    live_surface
        .apply(&empty_view, true, ThemeMode::Dark)
        .expect("empty label hides cleanly");
    assert!(!live_surface.is_visible());

    if discovered.is_ok() {
        let _ = live_surface.apply(&view, true, ThemeMode::Dark);
        pump_pending_messages();
        live_surface.hide();
        assert!(!live_surface.is_visible());
    }
}

#[test]
fn usage_card_anchoring_keeps_card_inside_work_area() {
    let work_area = Rect::new(0, 0, 1920, 1032);

    // Near bottom-right tray corner: shifts left and sits above anchor.
    let br = anchor_card_rect((1860, 1040), 344, 300, work_area);
    assert!(br.left >= work_area.left && br.right <= work_area.right);
    assert!(br.top >= work_area.top && br.bottom <= work_area.bottom);
    assert_eq!(br.width(), 344);
    assert_eq!(br.height(), 300);

    // Near top-left corner: stays clamped within work_area.
    let tl = anchor_card_rect((10, 10), 344, 300, work_area);
    assert!(tl.left >= work_area.left && tl.right <= work_area.right);
    assert!(tl.top >= work_area.top && tl.bottom <= work_area.bottom);
}

#[test]
fn usage_card_surface_renders_and_auto_dismisses_on_escape_and_deactivate() {
    let _focus = own_desktop_focus();
    let close_count = Rc::new(RefCell::new(0usize));
    let close_cb = Rc::clone(&close_count);

    let mut card = UsageCardSurface::new(move || {
        *close_cb.borrow_mut() += 1;
    })
    .expect("create UsageCardSurface");

    let view = sample_card_view();
    card.show(&view, Some((400, 400)), ThemeMode::Dark)
        .expect("show usage card");
    assert!(card.is_visible());

    // Escape key dismisses card and fires close callback.
    card.window_handle()
        .post_message(WM_KEYDOWN, VK_ESCAPE, 0)
        .expect("post VK_ESCAPE");
    pump_pending_messages();
    assert!(!card.is_visible(), "VK_ESCAPE must hide usage card");
    assert_eq!(*close_count.borrow(), 1);

    // Re-show and dismiss via WM_ACTIVATE(WA_INACTIVE).
    card.show(&view, Some((400, 400)), ThemeMode::Light)
        .expect("re-show usage card in light theme");
    assert!(card.is_visible());

    card.window_handle()
        .post_message(WM_ACTIVATE, WA_INACTIVE as usize, 0)
        .expect("post WM_ACTIVATE(WA_INACTIVE)");
    pump_pending_messages();
    assert!(!card.is_visible(), "WA_INACTIVE must hide usage card");
    assert_eq!(*close_count.borrow(), 2);
}

#[test]
fn real_placement_lands_inside_a_bottom_taskbar_as_child_and_as_popup() {
    let taskbar = Rect::new(0, 1392, 2560, 1440);
    let tray = Rect::new(2300, 1392, 2560, 1440);
    let slot = place_taskbar_label(taskbar, tray, 120, 44, &[]).expect("room on an empty bar");
    assert_eq!(slot, Rect::new(2180, 1394, 2300, 1438));

    let child = label_window_rect(slot, taskbar, true);
    assert_eq!(child, Rect::new(2180, 2, 2300, 46));

    let popup = label_window_rect(slot, taskbar, false);
    assert_eq!(popup, slot, "a popup uses the screen slot as it is");
}

#[test]
fn child_coordinates_are_relative_on_a_monitor_left_of_the_primary() {
    let taskbar = Rect::new(-1920, 1032, 0, 1080);
    let slot = Rect::new(-400, 1034, -280, 1078);
    assert_eq!(
        label_window_rect(slot, taskbar, true),
        Rect::new(1520, 2, 1640, 46)
    );
}

#[test]
fn usage_card_anchors_within_secondary_and_negative_monitor_work_areas() {
    use claudemonitor_win::usage_card::{anchor_card_rect, work_area_for_point};

    // Secondary display to the right of primary: 1920..3840 x 0..1040.
    let right_work = Rect::new(1920, 0, 3840, 1040);
    let r = anchor_card_rect((3780, 1030), 340, 220, right_work);
    assert!(r.left >= right_work.left + 8 && r.right <= right_work.right - 8);
    assert!(r.top >= right_work.top + 8 && r.bottom <= right_work.bottom - 8);

    // Secondary display to the left of primary: -1920..0 x 0..1040.
    let left_work = Rect::new(-1920, 0, 0, 1040);
    let l = anchor_card_rect((-40, 1030), 340, 220, left_work);
    assert!(l.left >= left_work.left + 8 && l.right <= left_work.right - 8);
    assert!(l.top >= left_work.top + 8 && l.bottom <= left_work.bottom - 8);

    // Live query returns a non-empty work area for the origin.
    let live_work = work_area_for_point((0, 0));
    assert!(live_work.width() > 0 && live_work.height() > 0);
}

#[test]
fn shell_chrome_is_not_a_blocker_but_other_widgets_are() {
    for class in [
        "ReBarWindow32",
        "Start",
        "TrayDummySearchControl",
        "MSTaskSwWClass",
        "MSTaskListWClass",
        "TrayNotifyWnd",
    ] {
        assert!(is_shell_chrome_class(class), "{class} is part of the shell");
    }
    assert!(!is_shell_chrome_class("ClaudeMonitorTaskbarLabelWindow"));
    assert!(!is_shell_chrome_class("#32770"));
    assert!(!is_shell_chrome_class(""));
}

#[test]
fn live_label_sits_on_the_exact_screen_slot_and_moves_on_the_timer() {
    use_physical_pixels();
    if discover_taskbar_geometry(None).is_err() {
        return;
    }
    let shift = Rc::new(Cell::new(0));
    let last_slot = Rc::new(Cell::new(Rect::new(0, 0, 0, 0)));
    let (shift_cb, slot_cb) = (Rc::clone(&shift), Rc::clone(&last_slot));
    let mut surface = TaskbarLabelSurface::new(Box::new(move |taskbar, tray, w, h, _| {
        let slot = slot_left_of_tray(taskbar, tray, w, h, shift_cb.get());
        slot_cb.set(slot);
        Ok(slot)
    }))
    .expect("create surface");

    surface
        .apply(&sample_label_view(), true, ThemeMode::Dark)
        .expect("live apply");
    assert_eq!(screen_rect(surface.window_handle().hwnd()), last_slot.get());

    // A tray that grows moves the slot. The next tick must follow it.
    shift.set(60);
    surface
        .window_handle()
        .post_message(WM_TIMER, REPOSITION_TIMER_ID, 0)
        .expect("post tick");
    pump_pending_messages();
    assert!(surface.is_visible());
    assert_eq!(screen_rect(surface.window_handle().hwnd()), last_slot.get());
    surface.hide();
}

#[test]
fn a_failed_tick_hides_the_label_and_reports_the_reason() {
    use_physical_pixels();
    if discover_taskbar_geometry(None).is_err() {
        return;
    }
    let full = Rc::new(Cell::new(false));
    let full_cb = Rc::clone(&full);
    let mut surface = TaskbarLabelSurface::new(Box::new(move |taskbar, tray, w, h, _| {
        if full_cb.get() {
            return Err(SurfaceFailureReason::NoRoom);
        }
        Ok(slot_left_of_tray(taskbar, tray, w, h, 0))
    }))
    .expect("create surface");
    let reasons = Rc::new(RefCell::new(Vec::new()));
    let reasons_cb = Rc::clone(&reasons);
    surface.set_on_reposition_failed(move |reason| reasons_cb.borrow_mut().push(reason));

    surface
        .apply(&sample_label_view(), true, ThemeMode::Dark)
        .expect("live apply");
    full.set(true);
    let handle = surface.window_handle();
    handle
        .post_message(WM_TIMER, REPOSITION_TIMER_ID, 0)
        .expect("post tick");
    pump_pending_messages();

    assert!(!surface.is_visible());
    assert!(!unsafe { IsWindowVisible(handle.hwnd()) }.as_bool());
    assert_eq!(*reasons.borrow(), vec![SurfaceFailureReason::NoRoom]);
}

#[test]
fn any_apply_error_hides_a_label_that_was_visible() {
    use_physical_pixels();
    if discover_taskbar_geometry(None).is_err() {
        return;
    }
    let failure = Rc::new(RefCell::new(None::<SurfaceFailureReason>));
    let failure_cb = Rc::clone(&failure);
    let mut surface = TaskbarLabelSurface::new(Box::new(move |taskbar, tray, w, h, _| {
        match failure_cb.borrow().clone() {
            Some(reason) => Err(reason),
            None => Ok(slot_left_of_tray(taskbar, tray, w, h, 0)),
        }
    }))
    .expect("create surface");
    let view = sample_label_view();

    for reason in [
        SurfaceFailureReason::NoRoom,
        SurfaceFailureReason::WindowUnavailable("gone".to_string()),
        SurfaceFailureReason::RenderFailed("broken".to_string()),
    ] {
        *failure.borrow_mut() = None;
        surface.apply(&view, true, ThemeMode::Dark).expect("shown");
        assert!(surface.is_visible());

        *failure.borrow_mut() = Some(reason.clone());
        assert_eq!(surface.apply(&view, true, ThemeMode::Dark), Err(reason));
        assert!(!surface.is_visible());
        assert!(!unsafe { IsWindowVisible(surface.window_handle().hwnd()) }.as_bool());
    }
}

#[test]
fn a_label_window_destroyed_with_explorer_is_made_again() {
    use_physical_pixels();
    if discover_taskbar_geometry(None).is_err() {
        return;
    }
    let mut surface = TaskbarLabelSurface::new(Box::new(|taskbar, tray, w, h, _| {
        Ok(slot_left_of_tray(taskbar, tray, w, h, 0))
    }))
    .expect("create surface");
    let view = sample_label_view();
    surface.apply(&view, true, ThemeMode::Dark).expect("shown");

    // Explorer destroys its child windows when it exits.
    let first = surface.window_handle();
    unsafe { DestroyWindow(first.hwnd()) }.expect("destroy label window");
    surface
        .apply(&view, true, ThemeMode::Dark)
        .expect("apply after Explorer restart");
    let second = surface.window_handle();
    assert_ne!(first, second);
    assert!(surface.is_visible());
    assert!(unsafe { IsWindowVisible(second.hwnd()) }.as_bool());

    // A reposition finds the same problem and repairs it in the same way.
    unsafe { DestroyWindow(second.hwnd()) }.expect("destroy label window");
    surface.reposition().expect("reposition after restart");
    assert_ne!(second, surface.window_handle());
    assert!(surface.is_visible());
    surface.hide();
}

#[test]
fn tray_reports_theme_display_and_dpi_broadcasts() {
    let actions = Rc::new(RefCell::new(Vec::<TrayAction>::new()));
    let actions_cb = Rc::clone(&actions);
    let tray = TraySurface::new(move |action| actions_cb.borrow_mut().push(action))
        .expect("create TraySurface");
    for msg in [WM_SETTINGCHANGE, WM_DISPLAYCHANGE, WM_DPICHANGED] {
        actions.borrow_mut().clear();
        unsafe { SendMessageW(tray.window_handle().hwnd(), msg, None, None) };
        assert_eq!(*actions.borrow(), vec![TrayAction::DisplayOrThemeChanged]);
    }
}

#[test]
fn a_card_refresh_keeps_its_place_and_does_not_take_focus() {
    let _focus = own_desktop_focus();
    let mut card = UsageCardSurface::new(|| {}).expect("create UsageCardSurface");
    let view = sample_card_view();

    // A hidden card must stay hidden.
    card.update_if_visible(&view, ThemeMode::Dark)
        .expect("hidden update");
    assert!(!card.is_visible());

    card.show(&view, Some((500, 500)), ThemeMode::Dark)
        .expect("open card");
    let hwnd = card.window_handle().hwnd();
    let opened_at = screen_rect(hwnd);
    let foreground = unsafe { GetForegroundWindow() };

    card.update_if_visible(&view, ThemeMode::Light)
        .expect("refresh card");
    assert_eq!(screen_rect(hwnd), opened_at);
    card.show(&view, None, ThemeMode::Dark)
        .expect("show without anchor");
    assert_eq!(screen_rect(hwnd), opened_at);
    assert_eq!(unsafe { GetForegroundWindow() }, foreground);

    // A taller card grows away from the same anchor.
    let mut taller = view.clone();
    taller.providers[0].error_summary = Some("Offline".to_string());
    card.update_if_visible(&taller, ThemeMode::Dark)
        .expect("taller card");
    let grown = screen_rect(hwnd);
    assert!(grown.height() > opened_at.height());
    assert_eq!(
        (grown.left, grown.bottom),
        (opened_at.left, opened_at.bottom)
    );
    card.hide();
}

#[test]
fn card_remembers_a_dismissal_by_the_user_only() {
    let _focus = own_desktop_focus();
    let mut card = UsageCardSurface::new(|| {}).expect("create UsageCardSurface");
    let view = sample_card_view();
    let long = StdDuration::from_secs(60);
    assert!(!card.recently_dismissed(long));

    card.show(&view, Some((400, 400)), ThemeMode::Dark)
        .expect("open card");
    card.hide();
    assert!(!card.recently_dismissed(long), "hide() is not a dismissal");

    for (msg, wparam) in [(WM_KEYDOWN, VK_ESCAPE), (WM_ACTIVATE, WA_INACTIVE as usize)] {
        card.show(&view, Some((400, 400)), ThemeMode::Dark)
            .expect("open card");
        assert!(!card.recently_dismissed(long), "opening clears it");
        card.window_handle()
            .post_message(msg, wparam, 0)
            .expect("post dismissal");
        pump_pending_messages();
        assert!(card.recently_dismissed(long));
        std::thread::sleep(StdDuration::from_millis(5));
        assert!(!card.recently_dismissed(StdDuration::from_millis(1)));
    }
}

/// Send one mouse message without parameters to `hwnd` and wait for the answer.
fn send_mouse(hwnd: HWND, msg: u32) {
    unsafe { SendMessageW(hwnd, msg, None, None) };
}

/// Show a label next to the tray and record what the pointer does to it.
fn label_with_recorded_pointer() -> (TaskbarLabelSurface, Rc<RefCell<Vec<PointerEvent>>>) {
    let mut surface = TaskbarLabelSurface::new(Box::new(|taskbar, tray, w, h, _| {
        Ok(slot_left_of_tray(taskbar, tray, w, h, 0))
    }))
    .expect("create surface");
    let events = Rc::new(RefCell::new(Vec::new()));
    let events_cb = Rc::clone(&events);
    surface.set_on_pointer(move |event| events_cb.borrow_mut().push(event));
    assert_eq!(surface.screen_rect(), None, "a hidden label has no place");
    surface
        .apply(&sample_label_view(), true, ThemeMode::Dark)
        .expect("shown");
    (surface, events)
}

#[test]
fn the_label_reports_when_a_hover_starts_and_ends() {
    use PointerEvent::{Leave, Rest};
    use_physical_pixels();
    if discover_taskbar_geometry(None).is_err() {
        return;
    }
    let (mut surface, events) = label_with_recorded_pointer();
    let view = sample_label_view();
    let hwnd = surface.window_handle().hwnd();
    assert_eq!(surface.screen_rect(), Some(screen_rect(hwnd)));

    send_mouse(hwnd, WM_MOUSELEAVE);
    assert_eq!(events.take(), [], "nothing had started");
    send_mouse(hwnd, WM_MOUSEHOVER);
    send_mouse(hwnd, WM_MOUSEHOVER);
    assert_eq!(events.take(), [Rest]);
    send_mouse(hwnd, WM_MOUSELEAVE);
    assert_eq!(events.take(), [Leave]);

    // A label that disappears below the pointer ends the hover too.
    send_mouse(hwnd, WM_MOUSEHOVER);
    surface.hide();
    assert_eq!(events.take(), [Rest, Leave]);

    // The same is true when Explorer destroys it, and the new window reports hovers again.
    surface.apply(&view, true, ThemeMode::Dark).expect("shown");
    send_mouse(hwnd, WM_MOUSEHOVER);
    unsafe { DestroyWindow(hwnd) }.expect("destroy label window");
    assert_eq!(
        events.take(),
        [Rest, Leave],
        "at once, not at the next apply"
    );
    surface.apply(&view, true, ThemeMode::Dark).expect("again");
    assert_eq!(events.take(), []);
    send_mouse(surface.window_handle().hwnd(), WM_MOUSEHOVER);
    assert_eq!(events.take(), [Rest]);
}

#[test]
fn the_label_reports_clicks_that_start_and_end_on_it() {
    use PointerEvent::{Leave, LeftClick, Rest, RightClick};
    use_physical_pixels();
    if discover_taskbar_geometry(None).is_err() {
        return;
    }
    let (surface, events) = label_with_recorded_pointer();
    let hwnd = surface.window_handle().hwnd();

    send_mouse(hwnd, WM_LBUTTONUP);
    send_mouse(hwnd, WM_RBUTTONUP);
    assert_eq!(events.take(), [], "the press was on another window");
    send_mouse(hwnd, WM_LBUTTONDOWN);
    send_mouse(hwnd, WM_MOUSELEAVE);
    send_mouse(hwnd, WM_LBUTTONUP);
    assert_eq!(events.take(), [], "the pointer left between the two");
    send_mouse(hwnd, WM_LBUTTONDOWN);
    send_mouse(hwnd, WM_RBUTTONUP);
    send_mouse(hwnd, WM_LBUTTONUP);
    assert_eq!(
        events.take(),
        [LeftClick],
        "the other button does not count"
    );

    send_mouse(hwnd, WM_MOUSEHOVER);
    send_mouse(hwnd, WM_LBUTTONDOWN);
    send_mouse(hwnd, WM_LBUTTONUP);
    assert_eq!(events.take(), [Rest, LeftClick]);

    // The menu takes the place of the preview.
    send_mouse(hwnd, WM_RBUTTONDOWN);
    send_mouse(hwnd, WM_RBUTTONUP);
    assert_eq!(events.take(), [Leave, RightClick]);

    // A press must not activate the taskbar, or an open card would close too early.
    let answer = unsafe { SendMessageW(hwnd, WM_MOUSEACTIVATE, None, None) };
    assert_eq!(answer.0, MA_NOACTIVATE as isize);
}

#[test]
fn the_tray_menu_can_be_opened_from_another_surface() {
    let received = Rc::new(RefCell::new(Vec::new()));
    let received_cb = Rc::clone(&received);
    let window = Win32MessageWindow::new_hidden(
        "ClaudeMonitorTrayMenuRequestTest",
        move |_, msg, _, lparam| {
            if msg == WM_TRAY_CALLBACK {
                received_cb.borrow_mut().push(lparam.0 as u32);
            }
            None
        },
    )
    .expect("create window");
    request_tray_menu(window.handle()).expect("post request");
    pump_pending_messages();
    assert_eq!(
        received.take(),
        [WM_RBUTTONUP],
        "same as a click on the icon"
    );
}

#[test]
fn the_whole_label_rectangle_gets_the_mouse() {
    use_physical_pixels();
    if discover_taskbar_geometry(None).is_err() {
        return;
    }
    // Far from the tray, so a label of a running app does not cover this one.
    let mut surface = TaskbarLabelSurface::new(Box::new(|taskbar, tray, w, h, _| {
        let shift = (tray.left - taskbar.left - w) / 2;
        Ok(slot_left_of_tray(taskbar, tray, w, h, shift))
    }))
    .expect("create surface");
    surface
        .apply(&sample_label_view(), true, ThemeMode::Dark)
        .expect("shown");
    let rect = surface.screen_rect().expect("visible label");
    for (x, y) in [
        (rect.left + 1, rect.top + 1),
        (rect.right - 2, rect.bottom - 2),
        ((rect.left + rect.right) / 2, rect.top + 1),
    ] {
        let hit = unsafe { WindowFromPoint(POINT { x, y }) };
        assert_eq!(hit, surface.window_handle().hwnd(), "at {x},{y}");
    }
}

#[test]
fn a_card_preview_opens_above_the_label_without_taking_focus() {
    let _focus = own_desktop_focus();
    use_physical_pixels();
    let label = Rect::new(700, 900, 900, 940);
    assert_eq!(top_center(label), (800, 900));

    let mut card = UsageCardSurface::new(|| {}).expect("create UsageCardSurface");
    let hwnd = card.window_handle().hwnd();
    card.preview(&sample_card_view(), top_center(label), ThemeMode::Dark)
        .expect("preview");

    assert!(card.is_visible());
    assert!(unsafe { IsWindowVisible(hwnd) }.as_bool());
    assert_ne!(unsafe { GetActiveWindow() }, hwnd);
    assert!(screen_rect(hwnd).bottom <= label.top);

    // A click on the label changes the open preview into a card with the focus.
    card.show(
        &sample_card_view(),
        Some(top_center(label)),
        ThemeMode::Dark,
    )
    .expect("clicked card");
    assert_eq!(unsafe { GetActiveWindow() }, hwnd, "a click does activate");
    assert!(card.is_visible());
    card.hide();
    assert!(!card.is_visible());
}
