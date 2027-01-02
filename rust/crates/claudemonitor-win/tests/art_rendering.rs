//! Rendering, DPI, theme, and pixel-sanity tests for tray icon, taskbar label,
//! usage card, and allowance history chart artwork.

use chrono::{DateTime, Duration, TimeZone, Utc};
use claudemonitor_core::allowance::build_allowance_report;
use claudemonitor_core::models::{
    AllowanceFilter, AllowanceKind, AllowanceObservation, AllowancePeriod, AllowancePoint,
    AllowanceReport, AllowanceResetMarker, AllowanceSegment, CardDesign, Forecast, IconColor,
    LabelSegment, ProviderAllowanceChart, ProviderId, ProviderView, Rect, TaskbarLabelView,
    ThemeMode, TrayView, UsageCardView, UsageWindow, WindowView,
};
use claudemonitor_core::placement::place_taskbar_label;
use claudemonitor_core::time::{ObservedAt, ResetsAt};
use claudemonitor_win::card_art::{measure_usage_card, render_usage_card};
use claudemonitor_win::chart_art::render_allowance_chart;
use claudemonitor_win::d2d::{D2dRenderer, RgbaBitmap};
use claudemonitor_win::label_art::{measure_taskbar_label, render_taskbar_label};
use claudemonitor_win::tray_icon_art::{
    create_tray_hicon, hicon_from_bgra, render_tray_icon_bitmap, tray_icon_size_for_dpi,
};

fn mean_luma_of_opaque_pixels(rgba: &RgbaBitmap) -> f64 {
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for px in rgba.pixels.as_chunks::<4>().0 {
        if px[3] >= 200 {
            sum += 0.299 * px[0] as f64 + 0.587 * px[1] as f64 + 0.114 * px[2] as f64;
            count += 1;
        }
    }
    if count == 0 { 0.0 } else { sum / count as f64 }
}

fn sample_usage_card() -> UsageCardView {
    let now = Utc.with_ymd_and_hms(2026, 12, 27, 14, 30, 0).unwrap();
    let claude = ProviderView {
        provider: ProviderId::Claude,
        icon_color: IconColor::Amber,
        five_hour: WindowView {
            kind: AllowanceKind::FiveHour,
            used_pct: Some(64.0),
            remaining_pct: Some(36),
            resets_at: Some(ResetsAt(now + Duration::hours(2))),
            reset_label: "Resets in 2h 0m".to_string(),
            is_limiting: true,
        },
        seven_day: WindowView {
            kind: AllowanceKind::SevenDay,
            used_pct: Some(42.0),
            remaining_pct: Some(58),
            resets_at: Some(ResetsAt(now + Duration::days(3))),
            reset_label: "Resets Wed 14:00".to_string(),
            is_limiting: false,
        },
        is_stale: false,
        limiting_window: Some(AllowanceKind::FiveHour),
        limiting_remaining_pct: Some(36),
        forecast: Forecast::EmptyAt {
            at: now + Duration::minutes(75),
            label: "Empty at 15:45".to_string(),
        },
        taskbar_text: "36% · 2h".to_string(),
        tray_line: "Claude: 36% left (5h)".to_string(),
        tooltip: "Claude: 36% left".to_string(),
        menu_status_line: "Claude: 36% left (5h)".to_string(),
        error_summary: None,
        retry_after_at: None,
        last_updated_label: "Updated 12s ago".to_string(),
        observed_at: Some(ObservedAt(now)),
    };

    let codex = ProviderView {
        provider: ProviderId::Codex,
        icon_color: IconColor::Red,
        five_hour: WindowView {
            kind: AllowanceKind::FiveHour,
            used_pct: Some(88.0),
            remaining_pct: Some(12),
            resets_at: Some(ResetsAt(now + Duration::minutes(45))),
            reset_label: "Resets in 45m".to_string(),
            is_limiting: true,
        },
        seven_day: WindowView {
            kind: AllowanceKind::SevenDay,
            used_pct: Some(25.0),
            remaining_pct: Some(75),
            resets_at: Some(ResetsAt(now + Duration::days(5))),
            reset_label: "Resets Fri 09:00".to_string(),
            is_limiting: false,
        },
        is_stale: true,
        limiting_window: Some(AllowanceKind::FiveHour),
        limiting_remaining_pct: Some(12),
        forecast: Forecast::LastsUntilReset,
        taskbar_text: "12% · 45m".to_string(),
        tray_line: "Codex: 12% left (5h)".to_string(),
        tooltip: "Codex: 12% left".to_string(),
        menu_status_line: "Codex: 12% left (5h)".to_string(),
        error_summary: Some("Rate limited — retrying shortly".to_string()),
        retry_after_at: Some(now + Duration::seconds(45)),
        last_updated_label: "Updated 6m ago".to_string(),
        observed_at: Some(ObservedAt(now - Duration::minutes(6))),
    };

    UsageCardView {
        design: CardDesign::Boxes,
        providers: vec![claude, codex],
        generated_at: ObservedAt(now),
    }
}

fn sample_allowance_report(period: AllowancePeriod) -> AllowanceReport {
    let end = Utc.with_ymd_and_hms(2026, 12, 27, 18, 0, 0).unwrap();
    let start = match period {
        AllowancePeriod::Hours24 => end - Duration::hours(24),
        AllowancePeriod::Days7 => end - Duration::days(7),
    };

    let claude_chart = ProviderAllowanceChart {
        provider: ProviderId::Claude,
        segments: vec![
            AllowanceSegment {
                points: vec![
                    AllowancePoint {
                        timestamp: start + Duration::hours(1),
                        used_pct: 12.0,
                    },
                    AllowancePoint {
                        timestamp: start + Duration::hours(4),
                        used_pct: 48.0,
                    },
                    AllowancePoint {
                        timestamp: start + Duration::hours(7),
                        used_pct: 82.0,
                    },
                ],
            },
            // Explicit gap before reset, then fresh ramp
            AllowanceSegment {
                points: vec![
                    AllowancePoint {
                        timestamp: start + Duration::hours(12),
                        used_pct: 5.0,
                    },
                    AllowancePoint {
                        timestamp: start + Duration::hours(18),
                        used_pct: 61.0,
                    },
                ],
            },
        ],
        resets: vec![AllowanceResetMarker {
            timestamp: start + Duration::hours(11),
        }],
        latest_used_pct: Some(61.0),
        five_hour_label: "61% used".to_string(),
        seven_day_label: "42% used".to_string(),
        reset_label: "in 2h".to_string(),
        weekly_reset_label: "Wed 14:00".to_string(),
        freshness_label: "1m ago".to_string(),
        detail_label: "Active".to_string(),
    };

    let codex_chart = ProviderAllowanceChart {
        provider: ProviderId::Codex,
        segments: vec![AllowanceSegment {
            points: vec![AllowancePoint {
                timestamp: start + Duration::hours(15),
                used_pct: 33.0,
            }],
        }],
        resets: vec![],
        latest_used_pct: Some(33.0),
        five_hour_label: "33% used".to_string(),
        seven_day_label: "20% used".to_string(),
        reset_label: "in 3h".to_string(),
        weekly_reset_label: "Fri 09:00".to_string(),
        freshness_label: "2m ago".to_string(),
        detail_label: "Active".to_string(),
    };

    AllowanceReport {
        filter: AllowanceFilter {
            window: AllowanceKind::FiveHour,
            period,
        },
        range_start: start,
        range_end: end,
        folds: vec![],
        providers: vec![claude_chart, codex_chart],
    }
}

#[test]
fn tray_icon_art_renders_badge_and_starburst_and_creates_hicon() {
    assert_eq!(tray_icon_size_for_dpi(96), 16);
    assert_eq!(tray_icon_size_for_dpi(120), 20);
    assert_eq!(tray_icon_size_for_dpi(192), 32);

    let renderer = D2dRenderer::new().expect("init D2D");

    for (color, badge) in [
        (IconColor::Green, Some(87)),
        (IconColor::Amber, Some(35)),
        (IconColor::Red, Some(9)),
        (IconColor::Green, Some(100)),
        (IconColor::Grey, None),
    ] {
        let view = TrayView {
            icon_color: color,
            badge_remaining_pct: badge,
            tooltip: "ClaudeMonitor".to_string(),
            status_lines: vec![],
        };

        for dpi in [96u32, 120u32] {
            let size = tray_icon_size_for_dpi(dpi);
            let bmp = render_tray_icon_bitmap(&renderer, &view, size).expect("render tray bitmap");
            assert_eq!(bmp.width, size);
            assert_eq!(bmp.height, size);

            // Top-left corner (0,0) must be transparent due to rounded tile corners.
            assert_eq!(bmp.pixels[3], 0, "corner pixel must be transparent");

            // Interior must contain strongly opaque pixels.
            let opaque = bmp
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[3] >= 220)
                .count();
            assert!(
                opaque > ((size * size) as usize / 2),
                "tile must fill majority of icon area"
            );

            // Converting to HICON must produce a valid handle and drop cleanly.
            let icon = hicon_from_bgra(&bmp).expect("create HICON from BGRA");
            assert!(!icon.raw().0.is_null());

            let png = bmp.to_rgba_straight().encode_png().expect("encode PNG");
            assert_eq!(&png[0..4], &[137, 80, 78, 71]);
        }

        let direct_icon = create_tray_hicon(&renderer, &view, 96).expect("create_tray_hicon");
        assert!(!direct_icon.raw().0.is_null());
    }
}

#[test]
fn taskbar_label_renders_stacked_rows_at_100_and_125_dpi_in_light_and_dark() {
    let renderer = D2dRenderer::new().expect("init D2D");

    let view = TaskbarLabelView {
        segments: vec![
            LabelSegment {
                provider: ProviderId::Claude,
                text: "64% · 2h 15m".to_string(),
                is_stale: false,
                color: IconColor::Green,
            },
            LabelSegment {
                provider: ProviderId::Codex,
                text: "18% · 45m".to_string(),
                is_stale: true,
                color: IconColor::Red,
            },
        ],
        tooltip: "Claude & Codex".to_string(),
    };

    let (w96, h96) = measure_taskbar_label(&renderer, &view, 96, None).expect("measure 96 DPI");
    let (w120, h120) =
        measure_taskbar_label(&renderer, &view, 120, None).expect("measure 125% DPI");
    assert!(w120 > w96, "125% width ({w120}) must exceed 100% ({w96})");
    assert!(h120 > h96, "125% height ({h120}) must exceed 100% ({h96})");

    let dark96 = render_taskbar_label(&renderer, &view, w96, h96, 96, ThemeMode::Dark)
        .expect("render dark 96")
        .to_rgba_straight();
    let light96 = render_taskbar_label(&renderer, &view, w96, h96, 96, ThemeMode::Light)
        .expect("render light 96")
        .to_rgba_straight();
    let dark120 = render_taskbar_label(&renderer, &view, w120, h120, 120, ThemeMode::Dark)
        .expect("render dark 120")
        .to_rgba_straight();
    let light120 = render_taskbar_label(&renderer, &view, w120, h120, 120, ThemeMode::Light)
        .expect("render light 120")
        .to_rgba_straight();

    assert!(
        mean_luma_of_opaque_pixels(&dark96) > mean_luma_of_opaque_pixels(&light96) + 40.0,
        "dark-theme taskbar text must be significantly brighter than light-theme text"
    );
    assert!(mean_luma_of_opaque_pixels(&dark120) > mean_luma_of_opaque_pixels(&light120) + 40.0);

    assert!(dark96.encode_png().expect("dark96 PNG").len() > 64);
    assert!(light120.encode_png().expect("light120 PNG").len() > 64);

    // Windows sends the mouse through pixels with an alpha of 0, so no pixel may have it.
    let background = [dark96.pixels[3], light120.pixels[3]];
    assert_eq!(background, [1, 1], "the background must stay invisible");
    for label in [&dark96, &light96, &dark120, &light120] {
        assert!(label.pixels.as_chunks::<4>().0.iter().all(|px| px[3] > 0));
    }

    // Empty label produces a valid minimal transparent bitmap without error.
    let empty_view = TaskbarLabelView {
        segments: vec![],
        tooltip: String::new(),
    };
    let (ew, eh) = measure_taskbar_label(&renderer, &empty_view, 96, None).expect("measure empty");
    assert_eq!((ew, eh), (0, 0));
}

#[test]
fn usage_card_renders_at_100_and_125_dpi_in_light_and_dark_themes() {
    let renderer = D2dRenderer::new().expect("init D2D");
    let card = sample_usage_card();

    let (w96, h96) = measure_usage_card(&card, 96);
    let (w120, h120) = measure_usage_card(&card, 120);
    assert!(w120 > w96 && h120 > h96);

    let dark96 = render_usage_card(&renderer, &card, 96, ThemeMode::Dark)
        .expect("render dark card 96")
        .to_rgba_straight();
    let light96 = render_usage_card(&renderer, &card, 96, ThemeMode::Light)
        .expect("render light card 96")
        .to_rgba_straight();
    let dark120 = render_usage_card(&renderer, &card, 120, ThemeMode::Dark)
        .expect("render dark card 120")
        .to_rgba_straight();
    let light120 = render_usage_card(&renderer, &card, 120, ThemeMode::Light)
        .expect("render light card 120")
        .to_rgba_straight();

    assert_eq!((dark96.width, dark96.height), (w96, h96));
    assert_eq!((light120.width, light120.height), (w120, h120));

    // Rounded corners must leave (0, 0) transparent.
    assert_eq!(dark96.pixels[3], 0, "card corner must be transparent");
    assert_eq!(light120.pixels[3], 0, "card corner must be transparent");

    // Light card must have much higher average luminance than dark card.
    assert!(mean_luma_of_opaque_pixels(&light96) > mean_luma_of_opaque_pixels(&dark96) + 120.0);
    assert!(mean_luma_of_opaque_pixels(&light120) > mean_luma_of_opaque_pixels(&dark120) + 120.0);

    assert!(dark96.encode_png().expect("card PNG").len() > 200);
    assert!(light120.encode_png().expect("card PNG").len() > 200);

    // Empty providers card also renders cleanly.
    let empty_card = UsageCardView {
        design: CardDesign::Boxes,
        providers: vec![],
        generated_at: card.generated_at,
    };
    let empty_bmp =
        render_usage_card(&renderer, &empty_card, 96, ThemeMode::Dark).expect("render empty card");
    assert!(empty_bmp.width > 100 && empty_bmp.height > 60);
}

#[test]
fn allowance_chart_renders_slint_ready_rgba_at_100_and_125_dpi_in_both_themes() {
    let renderer = D2dRenderer::new().expect("init D2D");

    for period in [AllowancePeriod::Hours24, AllowancePeriod::Days7] {
        let report = sample_allowance_report(period);
        for (dpi, w, h) in [(96u32, 640u32, 340u32), (120u32, 800u32, 425u32)] {
            let dark = render_allowance_chart(&renderer, &report, w, h, dpi, ThemeMode::Dark)
                .expect("render dark chart");
            let light = render_allowance_chart(&renderer, &report, w, h, dpi, ThemeMode::Light)
                .expect("render light chart");

            assert_eq!((dark.width, dark.height), (w, h));
            assert_eq!(dark.pixels.len(), (w * h * 4) as usize);
            assert!(mean_luma_of_opaque_pixels(&light) > mean_luma_of_opaque_pixels(&dark) + 120.0);

            // Prove direct Slint SharedPixelBuffer compatibility (zero copy-shape mismatch).
            let slint_buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                &dark.pixels,
                dark.width,
                dark.height,
            );
            assert_eq!(slint_buf.width(), w);
            assert_eq!(slint_buf.height(), h);

            // Verify Claude's chart accent color appears on plotted segments.
            let (cr, cg, cb) = ProviderId::Claude.chart_color_rgb();
            let has_claude_line = dark.pixels.as_chunks::<4>().0.iter().any(|px| {
                (px[0] as i32 - cr as i32).abs() <= 12
                    && (px[1] as i32 - cg as i32).abs() <= 12
                    && (px[2] as i32 - cb as i32).abs() <= 12
            });
            assert!(
                has_claude_line,
                "Claude series accent color must appear in chart"
            );

            assert!(dark.encode_png().expect("chart PNG").len() > 500);
            assert!(light.encode_png().expect("chart PNG").len() > 500);
        }
    }
}

/// Return true when a pixel differs clearly from the chart background.
fn is_ink(rgba: &RgbaBitmap, x: u32, y: u32) -> bool {
    let at = |x: u32, y: u32| {
        let i = ((y * rgba.width + x) * 4) as usize;
        [rgba.pixels[i], rgba.pixels[i + 1], rgba.pixels[i + 2]]
    };
    let (px, bg) = (at(x, y), at(0, 0));
    px.iter().zip(bg).any(|(a, b)| a.abs_diff(b) > 6)
}

/// Count the separate lines of text below the lowest full-width gridline.
fn text_bands_below_graph(rgba: &RgbaBitmap, left: u32) -> usize {
    let ink_in_row = |y: u32| (left..rgba.width).filter(|&x| is_ink(rgba, x, y)).count();
    let half = ((rgba.width - left) / 2) as usize;
    let mut bands = 0;
    let mut in_band = false;
    for y in (0..rgba.height).rev() {
        let ink = ink_in_row(y);
        if ink > half {
            break;
        }
        if ink > 0 && !in_band {
            bands += 1;
        }
        in_band = ink > 0;
    }
    bands
}

#[test]
fn the_dates_are_the_only_text_below_the_graphs_at_every_scale() {
    let renderer = D2dRenderer::new().expect("init D2D");
    let report = sample_allowance_report(AllowancePeriod::Hours24);
    for dpi in [96u32, 120, 144, 192, 288] {
        let chart = render_allowance_chart(&renderer, &report, 740, 260, dpi, ThemeMode::Dark)
            .expect("render chart");
        assert_eq!(
            text_bands_below_graph(&chart, 240),
            1,
            "the dates must be one line at {dpi} DPI"
        );
    }
}

/// A Claude reading of 50% taken `minutes_ago`, as the app stores it.
fn claude_observation(end: DateTime<Utc>, minutes_ago: i64) -> AllowanceObservation {
    AllowanceObservation {
        provider: ProviderId::Claude,
        observed_at: ObservedAt(end - Duration::minutes(minutes_ago)),
        poll_interval_seconds: 300,
        five_hour: Some(UsageWindow {
            utilization_pct: 50.0,
            resets_at: Some(ResetsAt(end + Duration::hours(1))),
        }),
        seven_day: None,
        fetch_error: None,
    }
}

/// Build the 24-hour report of a PC that was off between two times, given in minutes ago.
fn report_with_pc_off(off_from: i64, off_to: i64) -> AllowanceReport {
    let end = Utc.with_ymd_and_hms(2026, 12, 27, 14, 0, 0).unwrap();
    let rows: Vec<_> = (0..=24 * 12)
        .map(|step| step * 5)
        .filter(|minutes_ago| !(off_to + 1..off_from).contains(minutes_ago))
        .map(|minutes_ago| claude_observation(end, minutes_ago))
        .collect();
    let filter = AllowanceFilter {
        window: AllowanceKind::FiveHour,
        period: AllowancePeriod::Hours24,
    };
    build_allowance_report(&rows, &[], &[], filter, end, &[ProviderId::Claude])
}

/// Return the width of the widest hole in Claude's line, in pixels.
fn widest_hole_in_claude_line(rgba: &RgbaBitmap) -> u32 {
    let is_orange = |x: u32, y: u32| {
        let i = ((y * rgba.width + x) * 4) as usize;
        rgba.pixels[i] as i32 - rgba.pixels[i + 2] as i32 > 40
    };
    let columns: Vec<u32> = (0..rgba.width)
        .filter(|&x| (0..rgba.height).any(|y| is_orange(x, y)))
        .collect();
    columns.windows(2).map(|p| p[1] - p[0]).max().unwrap_or(0)
}

#[test]
fn a_long_night_is_folded_and_a_short_gap_stays_empty() {
    let renderer = D2dRenderer::new().expect("init D2D");
    let hole = |report: &AllowanceReport, dpi: u32| {
        let (width, height) = (740 * dpi / 96, 420 * dpi / 96);
        let chart = render_allowance_chart(&renderer, report, width, height, dpi, ThemeMode::Dark)
            .expect("render chart");
        widest_hole_in_claude_line(&chart) * 96 / dpi
    };
    for dpi in [96, 144, 192] {
        let night = hole(&report_with_pc_off(870, 360), dpi);
        assert!((24..=34).contains(&night), "night: {night} px at {dpi} DPI");
        // 4 of 24 hours on a graph that is 596 pixels wide.
        let short = hole(&report_with_pc_off(600, 360), dpi);
        assert!(
            (90..=104).contains(&short),
            "short: {short} px at {dpi} DPI"
        );
    }
}

/// Return how much the pixel at `(x, y)` differs from the background in the top left corner.
fn contrast(rgba: &RgbaBitmap, x: u32, y: u32) -> i32 {
    let at = ((y * rgba.width + x) * 4) as usize;
    (0..3)
        .map(|i| (rgba.pixels[at + i] as i32 - rgba.pixels[i] as i32).abs())
        .max()
        .unwrap_or(0)
}

#[test]
fn a_fold_has_soft_stripes_that_do_not_look_like_a_reset_line() {
    let renderer = D2dRenderer::new().expect("init D2D");
    let report = report_with_pc_off(870, 360);
    for theme in [ThemeMode::Dark, ThemeMode::Light] {
        let chart =
            render_allowance_chart(&renderer, &report, 740, 420, 96, theme).expect("render chart");
        // The fold starts after 570 of the 930 minutes with readings, on 596 - 30 pixels.
        let fold_left = 130 + 566 * 570 / 930;
        for x in fold_left + 4..fold_left + 26 {
            // Only Claude's lane, because the other lanes have a text in the middle.
            let column: Vec<i32> = (20..120).map(|y| contrast(&chart, x, y)).collect();
            let striped = column.iter().filter(|c| **c >= 4).count();
            let strongest = column.iter().max().unwrap();
            assert!(striped > 20, "{theme:?}: column {x} has {striped} pixels");
            assert!(*strongest <= 24, "{theme:?}: column {x} has {strongest}");
        }
    }
}

#[test]
fn two_stacked_rows_fit_short_taskbars() {
    let renderer = D2dRenderer::new().expect("init D2D");
    let segment = |provider| LabelSegment {
        provider,
        text: "64% · 2h 15m".to_string(),
        is_stale: false,
        color: IconColor::Green,
    };
    let view = TaskbarLabelView {
        segments: vec![segment(ProviderId::Claude), segment(ProviderId::Codex)],
        tooltip: String::new(),
    };
    let (_, natural) = measure_taskbar_label(&renderer, &view, 96, None).expect("natural size");
    assert!(natural > 40, "the test needs a label taller than the bar");

    for (dpi, bar) in [(96u32, 40i32), (96, 30), (120, 50), (144, 60)] {
        let (w, h) = measure_taskbar_label(&renderer, &view, dpi, Some(bar)).expect("measure");
        assert!(h as i32 <= bar, "{h}px label on a {bar}px bar");
        let taskbar = Rect::new(0, 1040, 1920, 1040 + bar);
        let tray = Rect::new(1700, 1040, 1920, 1040 + bar);
        place_taskbar_label(taskbar, tray, w as i32, h as i32, &[]).expect("label has room");
        render_taskbar_label(&renderer, &view, w, h, dpi, ThemeMode::Dark).expect("render");
    }

    // A bar with enough height does not change the label.
    let roomy = measure_taskbar_label(&renderer, &view, 96, Some(200)).expect("roomy");
    assert_eq!(roomy.1, natural);
}

/// Return whether any pixel in columns `xs` and rows `ys` is clearly visible.
fn has_ink(
    label: &claudemonitor_win::d2d::BgraBitmap,
    xs: std::ops::Range<u32>,
    ys: std::ops::Range<u32>,
) -> bool {
    ys.into_iter().any(|y| {
        xs.clone()
            .any(|x| label.pixels[((y * label.width + x) * 4 + 3) as usize] > 100)
    })
}

#[test]
fn the_third_provider_starts_a_second_column() {
    let renderer = D2dRenderer::new().expect("init D2D");
    let label_for = |providers: &[ProviderId]| TaskbarLabelView {
        segments: providers
            .iter()
            .map(|&provider| LabelSegment {
                provider,
                text: "64% · 2h 15m".to_string(),
                is_stale: false,
                color: IconColor::Green,
            })
            .collect(),
        tooltip: String::new(),
    };
    let two = label_for(&ProviderId::ALL[..2]);
    let three = label_for(&ProviderId::ALL);

    for (dpi, bar) in [(96u32, 48i32), (96, 40), (96, 30), (120, 60), (144, 72)] {
        let (column, two_high) = measure_taskbar_label(&renderer, &two, dpi, Some(bar)).unwrap();
        let (w, h) = measure_taskbar_label(&renderer, &three, dpi, Some(bar)).unwrap();
        assert_eq!((w, h), (2 * column, two_high), "{dpi} DPI, {bar}px bar");

        let label = render_taskbar_label(&renderer, &three, w, h, dpi, ThemeMode::Dark).unwrap();
        let middle = h / 2;
        assert!(has_ink(&label, 0..column, 0..middle), "first row");
        assert!(has_ink(&label, 0..column, middle..h), "second row");
        assert!(has_ink(&label, column..w, 0..middle), "second column");
        assert!(
            !has_ink(&label, column..w, middle + 1..h),
            "the place below the third provider stays empty"
        );
    }
}

#[test]
fn hicon_from_bgra_blends_without_double_premultiplication_on_black_and_white() {
    use claudemonitor_win::d2d::BgraBitmap;
    use std::ffi::c_void;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, GdiFlush, SelectObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DI_NORMAL, DrawIconEx};

    // Premultiplied white at alpha=128 is (128, 128, 128, 128) in BgraBitmap.
    // Drawn over black it must produce ~128 (0x80), and over white it must stay ~255 (0xFF).
    // Premultiplied pixels passed directly into HICON would darken to ~64 on black and ~191 on white!
    let size = 16u32;
    let mut premul = vec![0u8; (size * size * 4) as usize];
    for px in premul.as_chunks_mut::<4>().0 {
        *px = [128, 128, 128, 128];
    }
    let hicon = hicon_from_bgra(&BgraBitmap {
        width: size,
        height: size,
        pixels: premul,
    })
    .expect("create HICON");

    let draw_on_bg = |bg: u8| -> [u8; 4] {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: -(size as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        unsafe {
            let dc = CreateCompatibleDC(None);
            let dib = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old = SelectObject(dc, dib.into());
            let slice =
                std::slice::from_raw_parts_mut(bits.cast::<u8>(), (size * size * 4) as usize);
            for px in slice.as_chunks_mut::<4>().0 {
                *px = [bg, bg, bg, 255];
            }
            DrawIconEx(
                dc,
                0,
                0,
                hicon.raw(),
                size as i32,
                size as i32,
                0,
                None,
                DI_NORMAL,
            )
            .expect("DrawIconEx");
            let _ = GdiFlush();
            let center_idx = ((size / 2 * size + size / 2) * 4) as usize;
            let sample = [
                slice[center_idx],
                slice[center_idx + 1],
                slice[center_idx + 2],
                slice[center_idx + 3],
            ];
            SelectObject(dc, old);
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(dc);
            sample
        }
    };

    let on_black = draw_on_bg(0);
    let on_white = draw_on_bg(255);
    assert!(
        (on_black[0] as i32 - 128).abs() <= 4
            && (on_black[1] as i32 - 128).abs() <= 4
            && (on_black[2] as i32 - 128).abs() <= 4,
        "straight-alpha HICON on black must blend to ~128, got {on_black:?}"
    );
    assert!(
        on_white[0] >= 250 && on_white[1] >= 250 && on_white[2] >= 250,
        "straight-alpha HICON on white must stay ~255 (no dark fringe), got {on_white:?}"
    );
}
