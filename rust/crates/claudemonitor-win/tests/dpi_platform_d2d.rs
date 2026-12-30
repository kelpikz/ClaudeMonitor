//! Integration tests for `dpi`, `platform`, and `d2d` modules.

use std::cell::RefCell;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use claudemonitor_core::models::{ProviderId, ThemeMode};
use claudemonitor_win::bridge::Win32MessageWindow;
use claudemonitor_win::d2d::{BgraBitmap, D2dRenderer, GEMINI_GLYPH_RGB, RgbaBitmap};
use claudemonitor_win::dpi::{
    DEFAULT_DPI, detect_apps_theme, detect_system_theme, enable_per_monitor_dpi_awareness,
    monitor_dpi_for_window, scale_f32_for_dpi, scale_for_dpi, system_dpi,
    theme_from_registry_value,
};
use claudemonitor_win::error::WinError;
use claudemonitor_win::platform::{
    AutostartManager, AutostartStore, SingleInstanceGuard, format_startup_command,
    set_app_user_model_id,
};

#[test]
fn dpi_scaling_handles_standard_factors_and_zero_fallback() {
    assert_eq!(scale_for_dpi(16, DEFAULT_DPI), 16);
    assert_eq!(scale_for_dpi(16, 120), 20);
    assert_eq!(scale_for_dpi(16, 144), 24);
    assert_eq!(scale_for_dpi(16, 192), 32);
    assert_eq!(scale_for_dpi(16, 0), 16);
    assert!((scale_f32_for_dpi(10.0, 120) - 12.5).abs() < 1e-4);
    assert!((scale_f32_for_dpi(10.0, 0) - 10.0).abs() < 1e-4);
}

#[test]
fn theme_mapping_and_live_dpi_detection_work() {
    assert_eq!(theme_from_registry_value(Some(1)), ThemeMode::Light);
    assert_eq!(theme_from_registry_value(Some(0)), ThemeMode::Dark);
    assert_eq!(theme_from_registry_value(None), ThemeMode::Dark);

    // Live calls must never panic and must return valid values.
    let _ = enable_per_monitor_dpi_awareness();
    assert!(system_dpi() >= 96);
    let _ = detect_system_theme();
    let _ = detect_apps_theme();

    let win = Win32MessageWindow::new_hidden("ClaudeMonitorDpiTestClass", |_, _, _, _| None)
        .expect("create hidden window for DPI query");
    let dpi = monitor_dpi_for_window(win.hwnd());
    assert!(dpi >= 96, "window DPI should be >= 96, got {dpi}");
}

#[test]
fn single_instance_guard_blocks_duplicate_until_dropped() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mutex_name = format!(
        "Local\\ClaudeMonitorTestMutex_{}_{}",
        std::process::id(),
        stamp
    );

    let first = SingleInstanceGuard::acquire(&mutex_name)
        .expect("first mutex acquire must succeed")
        .expect("first instance must own the mutex");

    let second =
        SingleInstanceGuard::acquire(&mutex_name).expect("second mutex acquire must not error");
    assert!(
        second.is_none(),
        "second instance with same mutex name must return None"
    );

    drop(first);

    let third =
        SingleInstanceGuard::acquire(&mutex_name).expect("re-acquire after drop must succeed");
    assert!(
        third.is_some(),
        "dropping guard must release mutex for a subsequent instance"
    );
}

#[test]
fn set_app_user_model_id_and_autostart_command_formatting() {
    set_app_user_model_id("ClaudeMonitor.App").expect("setting AppUserModelID must succeed");

    let simple = format_startup_command(Path::new(r"C:\Apps\ClaudeMonitor.exe"));
    assert_eq!(simple, r#""C:\Apps\ClaudeMonitor.exe""#);

    let spaced = format_startup_command(Path::new(r"C:\Program Files\Claude Monitor\app.exe"));
    assert_eq!(spaced, r#""C:\Program Files\Claude Monitor\app.exe""#);
}

struct MemoryAutostartStore {
    value: RefCell<Option<String>>,
}

impl AutostartStore for MemoryAutostartStore {
    fn read(&self) -> Result<Option<String>, WinError> {
        Ok(self.value.borrow().clone())
    }

    fn write(&self, command: &str) -> Result<(), WinError> {
        *self.value.borrow_mut() = Some(command.to_string());
        Ok(())
    }

    fn delete(&self) -> Result<(), WinError> {
        *self.value.borrow_mut() = None;
        Ok(())
    }
}

#[test]
fn autostart_manager_round_trips_enable_repair_and_disable() {
    let mgr = AutostartManager::with_store(Box::new(MemoryAutostartStore {
        value: RefCell::new(None),
    }));

    let exe_v1 = Path::new(r"C:\Temp\v1\ClaudeMonitor.exe");
    let exe_v2 = Path::new(r"C:\Temp\v2\ClaudeMonitor.exe");

    // Absent initially
    assert!(!mgr.is_enabled(exe_v1).expect("read absent key"));
    assert!(!mgr.repair_if_enabled(exe_v1).expect("repair absent key"));

    // Enable for v1
    mgr.set_enabled(true, exe_v1).expect("enable v1");
    assert!(mgr.is_enabled(exe_v1).expect("v1 enabled"));
    assert!(!mgr.is_enabled(exe_v2).expect("v2 not yet enabled"));

    // Repair updates stale v1 path to v2
    assert!(mgr.repair_if_enabled(exe_v2).expect("repair to v2"));
    assert!(mgr.is_enabled(exe_v2).expect("v2 enabled after repair"));

    // Disable removes value
    mgr.set_enabled(false, exe_v2).expect("disable");
    assert!(!mgr.is_enabled(exe_v2).expect("disabled"));
    assert_eq!(mgr.registered_command().expect("read after disable"), None);

    // Live HKCU read on a non-existent key cleanly returns Ok(None) even under restricted ACLs.
    let live_probe = AutostartManager::with_registry_path(
        r"Software\ClaudeMonitorNonExistentProbeKey",
        "NoSuchValue",
    );
    assert_eq!(
        live_probe
            .registered_command()
            .expect("read absent HKCU key"),
        None
    );
}

#[test]
fn d2d_bitmap_format_conversions_and_png_encoding() {
    // Premultiplied BGRA pixel: alpha=128 (~0.5), straight RGB=(200, 100, 50)
    // premul B=25, G=50, R=100, A=128
    let bgra = BgraBitmap {
        width: 2,
        height: 1,
        pixels: vec![
            25, 50, 100, 128, // semi-transparent pixel
            0, 0, 0, 0, // fully transparent pixel
        ],
    };
    let rgba = bgra.to_rgba_straight();
    assert_eq!(rgba.width, 2);
    assert_eq!(rgba.height, 1);
    assert!((rgba.pixels[0] as i32 - 200).abs() <= 2);
    assert!((rgba.pixels[1] as i32 - 100).abs() <= 2);
    assert!((rgba.pixels[2] as i32 - 50).abs() <= 2);
    assert_eq!(rgba.pixels[3], 128);
    assert_eq!(&rgba.pixels[4..8], &[0, 0, 0, 0]);

    let roundtrip = rgba.to_bgra_premultiplied();
    assert_eq!(roundtrip.pixels[3], 128);
    assert_eq!(&roundtrip.pixels[4..8], &[0, 0, 0, 0]);

    let png_bytes = rgba.encode_png().expect("PNG encode must succeed");
    assert_eq!(&png_bytes[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
}

#[test]
fn d2d_renders_claude_starburst_and_tinted_codex_mask_without_color_drift() {
    let renderer = D2dRenderer::new().expect("Direct2D/DirectWrite/WIC renderer must initialize");

    // Claude 11-ray starburst at 16px and 32px
    for size in [16u32, 32u32] {
        let bmp = renderer
            .render_provider_glyph(ProviderId::Claude, size, (217, 119, 87))
            .expect("render Claude starburst");
        assert_eq!(bmp.width, size);
        assert_eq!(bmp.height, size);
        let non_empty = bmp
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 20)
            .count();
        assert!(
            non_empty > (size as usize),
            "Claude starburst at {size}px must have visible pixels, got {non_empty}"
        );
    }

    // Codex blossom tinted to an exact RGB color at 20px: verify ZERO color drift on covered pixels!
    let tint = (0x8d, 0x9b, 0xd4);
    let codex = renderer
        .render_provider_glyph(ProviderId::Codex, 20, tint)
        .expect("render Codex glyph");
    let straight = codex.to_rgba_straight();
    let opaque_pixels: Vec<&[u8; 4]> = straight
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[3] >= 200)
        .collect();
    assert!(
        !opaque_pixels.is_empty(),
        "Codex glyph must have strongly covered pixels"
    );
    for px in opaque_pixels {
        assert!(
            (px[0] as i32 - tint.0 as i32).abs() <= 2
                && (px[1] as i32 - tint.1 as i32).abs() <= 2
                && (px[2] as i32 - tint.2 as i32).abs() <= 2,
            "Codex glyph pixel drifted from tint {tint:?}: got {:?}",
            px
        );
    }

    // Validate RgbaBitmap conversion + PNG output
    let png = straight.encode_png().expect("encode Codex PNG");
    assert!(png.len() > 32);
    let _ = RgbaBitmap {
        width: 1,
        height: 1,
        pixels: vec![0, 0, 0, 0],
    };
}

/// Return the alpha of the mark at a polar position, as a share of the mark's size.
fn alpha_at(bmp: &BgraBitmap, radius: f32, angle: f32) -> u8 {
    let size = bmp.width as f32;
    let x = (size * (0.5 + radius * angle.cos())) as u32;
    let y = (size * (0.5 + radius * angle.sin())) as u32;
    bmp.pixels[((y * bmp.width + x) * 4 + 3) as usize]
}

#[test]
fn claude_starburst_has_eleven_rays_and_no_holes_where_they_overlap() {
    const STEPS: usize = 1440;
    let renderer = D2dRenderer::new().expect("init D2D");
    let bmp = renderer
        .render_provider_glyph(ProviderId::Claude, 200, (217, 119, 87))
        .expect("render Claude starburst");
    let angle = |i: usize| std::f32::consts::TAU * i as f32 / STEPS as f32;

    // Neighbouring rays overlap here, so the ring must be solid.
    for radius in [0.075, 0.09, 0.11] {
        for i in 0..STEPS {
            assert_eq!(
                alpha_at(&bmp, radius, angle(i)),
                255,
                "hole at radius {radius}, step {i}"
            );
        }
    }

    // Further out the rays are apart, so each one is a separate opaque run.
    let opaque = |i: usize| alpha_at(&bmp, 0.40, angle(i % STEPS)) > 127;
    let rays = (0..STEPS).filter(|&i| !opaque(i) && opaque(i + 1)).count();
    assert_eq!(rays, 11);
}

#[test]
fn gemini_spark_has_four_points_and_a_solid_center() {
    let renderer = D2dRenderer::new().expect("init D2D");
    let bmp = renderer
        .render_provider_glyph(ProviderId::Gemini, 200, GEMINI_GLYPH_RGB)
        .expect("render Gemini spark");
    let quarter = std::f32::consts::FRAC_PI_2;
    assert_eq!(alpha_at(&bmp, 0.05, 0.0), 255);
    for side in 0..4 {
        let point = quarter * side as f32;
        assert!(alpha_at(&bmp, 0.40, point) > 200, "point {side}");
        assert_eq!(alpha_at(&bmp, 0.30, point + quarter / 2.0), 0, "gap {side}");
    }

    for size in [10u32, 14, 28] {
        let small = renderer
            .render_provider_glyph(ProviderId::Gemini, size, GEMINI_GLYPH_RGB)
            .expect("render small spark");
        let covered = small
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 40);
        assert!(covered.count() > size as usize, "too faint at {size}px");
    }
}

#[test]
fn copy_text_to_clipboard_writes_and_reads_back_unicode_text() {
    use claudemonitor_win::platform::copy_text_to_clipboard;
    use std::time::Duration;
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, CountClipboardFormats, GetClipboardData, IsClipboardFormatAvailable,
        OpenClipboard,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;

    // If the clipboard currently holds non-text data (e.g. an image or file list), do not
    // overwrite the developer's clipboard during an automated test run.
    let has_non_text = unsafe {
        let count = CountClipboardFormats();
        count > 0 && IsClipboardFormatAvailable(CF_UNICODETEXT).is_err()
    };
    if has_non_text {
        return;
    }

    let read_clipboard = || -> Option<String> {
        for _ in 0..10 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                let text = unsafe {
                    GetClipboardData(CF_UNICODETEXT).ok().and_then(|handle| {
                        let ptr = GlobalLock(HGLOBAL(handle.0)) as *const u16;
                        if ptr.is_null() {
                            return None;
                        }
                        let mut len = 0usize;
                        while *ptr.add(len) != 0 {
                            len += 1;
                        }
                        let value = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
                        let _ = GlobalUnlock(HGLOBAL(handle.0));
                        Some(value)
                    })
                };
                let _ = unsafe { CloseClipboard() };
                return text;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    };

    let previous = read_clipboard();
    let expected = "claude -p \"ok\" — clipboard check";
    let result = copy_text_to_clipboard(expected);
    let actual = result.as_ref().ok().and_then(|()| read_clipboard());
    if let Some(prev) = previous {
        let _ = copy_text_to_clipboard(&prev);
    }

    result.expect("copy_text_to_clipboard must succeed with owner HWND");
    assert_eq!(actual.as_deref(), Some(expected));
}
