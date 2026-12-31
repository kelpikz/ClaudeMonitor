//! Drawing tests for the designs of the usage card.

use chrono::{DateTime, TimeZone, Utc};
use claudemonitor_core::models::{
    AllowanceKind, CardDesign, Forecast, IconColor, ProviderId, ProviderView, ThemeMode,
    UsageCardView, WindowView,
};
use claudemonitor_core::time::ObservedAt;
use claudemonitor_win::card_art::{measure_usage_card, render_usage_card};
use claudemonitor_win::d2d::{BgraBitmap, D2dRenderer, RgbaBitmap};

const DARK_BANNER: (u8, u8, u8) = (76, 34, 34);
const GREEN_BAR: (u8, u8, u8) = (46, 160, 67);
const RED_BAR: (u8, u8, u8) = (218, 54, 51);
const RED_TEXT: (u8, u8, u8) = (255, 138, 128);
const GREEN_TEXT: (u8, u8, u8) = (95, 212, 122);

/// Return the time of every reading in these tests.
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 31, 14, 30, 0).unwrap()
}

/// Build one limit with this percentage left, or without a value.
fn window(kind: AllowanceKind, remaining: Option<u8>, is_limiting: bool) -> WindowView {
    WindowView {
        kind,
        used_pct: remaining.map(|left| f64::from(100 - left)),
        remaining_pct: remaining,
        resets_at: None,
        reset_label: "Resets in 3h 41m".to_string(),
        is_limiting,
    }
}

/// Build a provider with these percentages left. The 7-day limit is the one that limits.
fn provider(provider: ProviderId, five_hour: Option<u8>, seven_day: Option<u8>) -> ProviderView {
    ProviderView {
        provider,
        icon_color: seven_day.map_or(IconColor::Grey, |_| IconColor::Green),
        five_hour: window(AllowanceKind::FiveHour, five_hour, false),
        seven_day: window(AllowanceKind::SevenDay, seven_day, seven_day.is_some()),
        is_stale: false,
        limiting_window: None,
        limiting_remaining_pct: seven_day,
        forecast: Forecast::LastsUntilReset,
        taskbar_text: String::new(),
        tray_line: String::new(),
        tooltip: String::new(),
        menu_status_line: String::new(),
        error_summary: None,
        retry_after_at: None,
        last_updated_label: "Updated 5s ago".to_string(),
        observed_at: Some(ObservedAt(now())),
    }
}

/// Build a card with these providers.
fn card(design: CardDesign, providers: Vec<ProviderView>) -> UsageCardView {
    UsageCardView {
        design,
        providers,
        generated_at: ObservedAt(now()),
    }
}

/// Build a card with all three providers and no failures.
fn usual_card(design: CardDesign) -> UsageCardView {
    card(
        design,
        vec![
            provider(ProviderId::Claude, Some(83), Some(6)),
            provider(ProviderId::Codex, Some(100), Some(59)),
            provider(ProviderId::Gemini, Some(97), Some(11)),
        ],
    )
}

/// Draw `view` at 96 DPI in the dark theme.
fn draw_dark(view: &UsageCardView) -> RgbaBitmap {
    let renderer = D2dRenderer::new().expect("init D2D");
    render_usage_card(&renderer, view, 96, ThemeMode::Dark)
        .expect("render card")
        .to_rgba_straight()
}

/// Count the pixels that have this color, with a small tolerance.
fn count_pixels(bitmap: &RgbaBitmap, (r, g, b): (u8, u8, u8)) -> usize {
    let near = |a: u8, b: u8| a.abs_diff(b) <= 3;
    let pixels = bitmap.pixels.as_chunks::<4>().0;
    pixels
        .iter()
        .filter(|px| near(px[0], r) && near(px[1], g) && near(px[2], b))
        .count()
}

/// Return the mean brightness of all pixels.
fn mean_brightness(bitmap: &RgbaBitmap) -> f64 {
    let pixels = bitmap.pixels.as_chunks::<4>().0;
    let sum: f64 = pixels
        .iter()
        .map(|px| f64::from(px[0]) + f64::from(px[1]) + f64::from(px[2]))
        .sum();
    sum / (3 * pixels.len()) as f64
}

#[test]
fn a_shrunk_picture_keeps_its_shape_and_its_mean_color() {
    let mut pixels = Vec::new();
    for y in 0..40u32 {
        for _ in 0..80u32 {
            // Rows are white and transparent in turn.
            let value = if y % 2 == 0 { 255 } else { 0 };
            pixels.extend([value; 4]);
        }
    }
    let big = BgraBitmap {
        width: 80,
        height: 40,
        pixels,
    };

    let small = big.shrunk_to_fit(20, 20);
    assert_eq!((small.width, small.height), (20, 10));
    assert_eq!(small.pixels.len(), 20 * 10 * 4);
    let is_half = |&byte: &u8| (126..=129).contains(&byte);
    assert!(small.pixels.iter().all(is_half), "all rows are half white");

    let uneven = big.shrunk_to_fit(70, 7);
    assert_eq!((uneven.width, uneven.height), (14, 7));
    assert_eq!(big.shrunk_to_fit(500, 500), big, "it never grows");
}

#[test]
fn every_design_draws_at_each_scale_in_both_themes() {
    let renderer = D2dRenderer::new().expect("init D2D");
    for design in CardDesign::ALL {
        let view = usual_card(design);
        for dpi in [96u32, 120, 144, 192] {
            let draw = |theme| {
                render_usage_card(&renderer, &view, dpi, theme)
                    .expect("render card")
                    .to_rgba_straight()
            };
            let (dark, light) = (draw(ThemeMode::Dark), draw(ThemeMode::Light));
            assert_eq!(
                (dark.width, dark.height),
                measure_usage_card(&view, dpi),
                "{design:?} at {dpi} DPI"
            );
            assert_eq!(dark.pixels[3], 0, "the card corner must be transparent");
            assert!(mean_brightness(&light) > mean_brightness(&dark) + 120.0);
        }
    }
}

#[test]
fn the_new_designs_are_about_half_as_high_as_the_boxes() {
    let height = |design| measure_usage_card(&usual_card(design), 96).1;
    let boxes = height(CardDesign::Boxes);
    for design in [CardDesign::SlimBars, CardDesign::Numbers] {
        let new = height(design);
        assert!(new * 100 < boxes * 55, "{design:?}: {new} px, not {boxes}");
        assert!(new > 180, "{design:?} must have room for three providers");
    }
}

#[test]
fn every_design_has_the_same_width() {
    let widths = CardDesign::ALL.map(|design| measure_usage_card(&usual_card(design), 96).0);
    assert_eq!(widths, [widths[0]; 3]);
}

#[test]
fn every_design_gets_room_for_the_error_and_draws_it() {
    for design in CardDesign::ALL {
        let mut view = usual_card(design);
        let usual_height = measure_usage_card(&view, 96).1;
        assert_eq!(count_pixels(&draw_dark(&view), DARK_BANNER), 0);

        view.providers[1].error_summary = Some("Offline — last update 6m ago".to_string());
        let short_error_height = measure_usage_card(&view, 96).1;
        assert!(short_error_height > usual_height, "{design:?}");
        assert!(count_pixels(&draw_dark(&view), DARK_BANNER) > 2_000);

        view.providers[1].retry_after_at = Some(now());
        view.providers[1].error_summary =
            Some("Codex sign-in expired — open Codex to sign in again".to_string());
        let long_error_height = measure_usage_card(&view, 96).1;
        assert!(long_error_height > short_error_height, "{design:?}");
    }
}

#[test]
fn slim_bars_are_as_long_as_the_amount_that_is_left() {
    let green_pixels = |left| {
        let providers = vec![provider(ProviderId::Claude, Some(left), None)];
        count_pixels(
            &draw_dark(&card(CardDesign::SlimBars, providers)),
            GREEN_BAR,
        ) as f64
    };
    let ratio = green_pixels(100) / green_pixels(50);
    assert!((1.9..2.2).contains(&ratio), "ratio is {ratio}");
}

#[test]
fn slim_bars_color_only_the_percentage_of_the_limit_that_limits() {
    let mut claude = provider(ProviderId::Claude, Some(83), Some(6));
    let draw = |claude: &ProviderView| draw_dark(&card(CardDesign::SlimBars, vec![claude.clone()]));

    let limited = draw(&claude);
    assert!(count_pixels(&limited, RED_TEXT) > 0);
    assert_eq!(count_pixels(&limited, GREEN_TEXT), 0);

    claude.seven_day.is_limiting = false;
    let not_limited = draw(&claude);
    assert_eq!(count_pixels(&not_limited, RED_TEXT), 0);
    assert!(count_pixels(&not_limited, RED_BAR) > 0, "the bar stays red");
}

#[test]
fn numbers_have_colored_percentages_and_no_bars() {
    let bitmap = draw_dark(&card(
        CardDesign::Numbers,
        vec![provider(ProviderId::Claude, Some(83), Some(6))],
    ));
    assert!(count_pixels(&bitmap, GREEN_TEXT) > 0);
    assert!(count_pixels(&bitmap, RED_TEXT) > 0);
    assert_eq!(count_pixels(&bitmap, GREEN_BAR), 0);
    assert_eq!(count_pixels(&bitmap, RED_BAR), 0);
}

#[test]
fn a_provider_without_values_has_no_bar_and_no_colored_number() {
    for design in CardDesign::ALL {
        let bitmap = draw_dark(&card(design, vec![provider(ProviderId::Codex, None, None)]));
        for color in [GREEN_BAR, RED_BAR, GREEN_TEXT, RED_TEXT] {
            assert_eq!(count_pixels(&bitmap, color), 0, "{design:?}");
        }
    }
}

#[test]
fn a_card_without_providers_is_the_same_in_every_design() {
    let pictures = CardDesign::ALL.map(|design| draw_dark(&card(design, vec![])));
    assert!(pictures[0].width > 100 && pictures[0].height > 60);
    assert_eq!(pictures[0].pixels, pictures[1].pixels);
    assert_eq!(pictures[0].pixels, pictures[2].pixels);
}
