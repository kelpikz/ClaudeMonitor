//! Direct2D/DirectWrite renderer for the Fluent-styled left-click usage card flyout.
//!
//! Renders a rounded dark/light card containing one block per tracked provider with
//! 5-hour and 7-day progress bars, reset times, limiting-window highlight badge,
//! burn-rate forecast, last-updated time, and error / Retry-After wait banner.

use chrono::{DateTime, Local, Utc};
use claudemonitor_core::models::{
    Forecast, IconColor, ProviderView, ThemeMode, UsageCardView, WindowView,
};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{D2D1_ELLIPSE, D2D1_ROUNDED_RECT, ID2D1RenderTarget};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_WORD_WRAPPING_WRAP, IDWriteTextFormat,
};

use crate::d2d::{BgraBitmap, D2dRenderer};
use crate::d2d_point;
use crate::dpi::{scale_f32_for_dpi, scale_for_dpi};
use crate::error::WinError;
use crate::label_art::provider_glyph_rgb;
use crate::tray_icon_art::status_tile_rgb;

const BASE_CARD_WIDTH: i32 = 344;
const BASE_OUTER_PAD: i32 = 14;
const BASE_HEADER_HEIGHT: i32 = 28;
const BASE_BLOCK_GAP: i32 = 10;
const BASE_PROVIDER_BASE_HEIGHT: i32 = 142;
const BASE_BLOCK_PAD: i32 = 10;
const BASE_BANNER_TEXT_INSET: i32 = 6;
const BASE_BANNER_FONT_SIZE: f32 = 10.5;
/// Height of a banner with one line of text, and of each line after it.
const BASE_BANNER_HEIGHT: i32 = 22;
const BASE_BANNER_LINE_HEIGHT: i32 = 14;
const BASE_BANNER_GAP: i32 = 8;
/// How many characters surely fit on one banner line, with room left for a word break.
const BANNER_CHARS_PER_LINE: usize = 38;
const BASE_EMPTY_HEIGHT: i32 = 96;

/// Theme color palette for the usage card flyout.
struct CardPalette {
    card_bg: (u8, u8, u8),
    card_border: (u8, u8, u8),
    block_bg: (u8, u8, u8),
    block_border: (u8, u8, u8),
    fg: (u8, u8, u8),
    muted: (u8, u8, u8),
    track_bg: (u8, u8, u8),
    limiting_bg: (u8, u8, u8),
    limiting_fg: (u8, u8, u8),
    banner_bg: (u8, u8, u8),
    banner_fg: (u8, u8, u8),
}

fn palette_for(theme: ThemeMode) -> CardPalette {
    match theme {
        ThemeMode::Dark => CardPalette {
            card_bg: (32, 32, 32),
            card_border: (64, 64, 64),
            block_bg: (43, 43, 43),
            block_border: (58, 58, 58),
            fg: (245, 245, 245),
            muted: (176, 176, 176),
            track_bg: (66, 66, 66),
            limiting_bg: (74, 52, 24),
            limiting_fg: (255, 198, 92),
            banner_bg: (76, 34, 34),
            banner_fg: (255, 176, 170),
        },
        ThemeMode::Light => CardPalette {
            card_bg: (246, 246, 246),
            card_border: (208, 208, 208),
            block_bg: (255, 255, 255),
            block_border: (226, 226, 226),
            fg: (28, 28, 28),
            muted: (96, 96, 96),
            track_bg: (228, 228, 228),
            limiting_bg: (255, 241, 214),
            limiting_fg: (154, 92, 0),
            banner_bg: (253, 234, 234),
            banner_fg: (168, 32, 32),
        },
    }
}

/// Return the error or Retry-After sentence for a provider block, with the time in local time.
fn banner_text(provider: &ProviderView) -> Option<String> {
    match (&provider.error_summary, provider.retry_after_at) {
        (Some(err), Some(retry_at)) => Some(format!("{err} · retry at {}", local_clock(retry_at))),
        (Some(err), None) => Some(err.clone()),
        (None, Some(retry_at)) => Some(format!("Waiting · retry at {}", local_clock(retry_at))),
        (None, None) => None,
    }
}

/// Format an instant as a wall-clock time in the user's time zone.
fn local_clock(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local).format("%H:%M:%S").to_string()
}

/// Return the 96-DPI height of a banner that shows all of `text`.
fn banner_height(text: &str) -> i32 {
    let lines = text.chars().count().div_ceil(BANNER_CHARS_PER_LINE).max(1) as i32;
    BASE_BANNER_HEIGHT + (lines - 1) * BASE_BANNER_LINE_HEIGHT
}

/// Create the banner's text format, which wraps between words.
fn banner_text_format(d2d: &D2dRenderer, dpi: u32) -> Result<IDWriteTextFormat, WinError> {
    let format = d2d.ui_text_format(
        scale_f32_for_dpi(BASE_BANNER_FONT_SIZE, dpi),
        DWRITE_FONT_WEIGHT_SEMI_BOLD,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    )?;
    unsafe { format.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP) }
        .map_err(|err| WinError::api("IDWriteTextFormat::SetWordWrapping", err))?;
    Ok(format)
}

/// Return the physical pixel height of one provider block at `dpi`.
fn provider_block_height(provider: &ProviderView, dpi: u32) -> i32 {
    let banner = banner_text(provider).map_or(0, |text| banner_height(&text) + BASE_BANNER_GAP);
    scale_for_dpi(BASE_PROVIDER_BASE_HEIGHT + banner, dpi)
}

/// Measure the exact physical `(width, height)` required to render `view` at `dpi`.
pub fn measure_usage_card(view: &UsageCardView, dpi: u32) -> (u32, u32) {
    let width = scale_for_dpi(BASE_CARD_WIDTH, dpi).max(240) as u32;
    let pad = scale_for_dpi(BASE_OUTER_PAD, dpi);
    let header_h = scale_for_dpi(BASE_HEADER_HEIGHT, dpi);
    let gap = scale_for_dpi(BASE_BLOCK_GAP, dpi);

    if view.providers.is_empty() {
        let height = (pad * 2 + header_h + scale_for_dpi(BASE_EMPTY_HEIGHT, dpi)) as u32;
        return (width, height);
    }

    let blocks_h: i32 = view
        .providers
        .iter()
        .map(|p| provider_block_height(p, dpi))
        .sum();
    let total_gaps = gap * (view.providers.len() as i32);
    let height = (pad * 2 + header_h + blocks_h + total_gaps).max(120) as u32;
    (width, height)
}

/// Render `view` into a premultiplied BGRA Fluent card bitmap at `dpi` and `theme`.
pub fn render_usage_card(
    renderer: &D2dRenderer,
    view: &UsageCardView,
    dpi: u32,
    theme: ThemeMode,
) -> Result<BgraBitmap, WinError> {
    let (width, height) = measure_usage_card(view, dpi);
    let pal = palette_for(theme);
    let s = |v: f32| scale_f32_for_dpi(v, dpi);

    renderer.render_bgra(width, height, |rt, d2d| {
        let outer_rect = D2D_RECT_F {
            left: 0.5,
            top: 0.5,
            right: width as f32 - 0.5,
            bottom: height as f32 - 0.5,
        };
        let outer_rr = D2D1_ROUNDED_RECT {
            rect: outer_rect,
            radiusX: s(10.0),
            radiusY: s(10.0),
        };
        let bg_brush = d2d.solid_brush(rt, pal.card_bg, 0.98)?;
        let border_brush = d2d.solid_brush(rt, pal.card_border, 1.0)?;
        unsafe {
            rt.FillRoundedRectangle(&outer_rr, &bg_brush);
            rt.DrawRoundedRectangle(&outer_rr, &border_brush, s(1.0).max(1.0), None);
        }

        let pad = s(BASE_OUTER_PAD as f32);
        let header_h = s(BASE_HEADER_HEIGHT as f32);
        let title_fmt = d2d.ui_text_format(
            s(13.5),
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        )?;
        let muted_right_fmt = d2d.ui_text_format(
            s(11.0),
            DWRITE_FONT_WEIGHT_REGULAR,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        )?;
        let fg_brush = d2d.solid_brush(rt, pal.fg, 1.0)?;
        let muted_brush = d2d.solid_brush(rt, pal.muted, 1.0)?;

        d2d.draw_text(
            rt,
            "ClaudeMonitor",
            &title_fmt,
            D2D_RECT_F {
                left: pad,
                top: pad,
                right: width as f32 - pad,
                bottom: pad + header_h,
            },
            &fg_brush,
        );
        d2d.draw_text(
            rt,
            "Allowance",
            &muted_right_fmt,
            D2D_RECT_F {
                left: pad,
                top: pad,
                right: width as f32 - pad,
                bottom: pad + header_h,
            },
            &muted_brush,
        );

        let mut cursor_y = pad + header_h + s(BASE_BLOCK_GAP as f32) * 0.5;

        if view.providers.is_empty() {
            let empty_fmt = d2d.ui_text_format(
                s(12.0),
                DWRITE_FONT_WEIGHT_REGULAR,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            )?;
            d2d.draw_text(
                rt,
                "No providers tracked — open Settings to enable one.",
                &empty_fmt,
                D2D_RECT_F {
                    left: pad,
                    top: cursor_y,
                    right: width as f32 - pad,
                    bottom: height as f32 - pad,
                },
                &muted_brush,
            );
            return Ok(());
        }

        let gap = s(BASE_BLOCK_GAP as f32);
        for provider in &view.providers {
            let block_h = provider_block_height(provider, dpi) as f32;
            let block_rect = D2D_RECT_F {
                left: pad,
                top: cursor_y,
                right: width as f32 - pad,
                bottom: cursor_y + block_h,
            };
            draw_provider_block(rt, d2d, provider, block_rect, dpi, theme, &pal)?;
            cursor_y += block_h + gap;
        }

        Ok(())
    })
}

/// Draw one provider's inner surface card: header, optional error banner, 5h bar, 7d bar, forecast.
fn draw_provider_block(
    rt: &ID2D1RenderTarget,
    d2d: &D2dRenderer,
    provider: &ProviderView,
    rect: D2D_RECT_F,
    dpi: u32,
    theme: ThemeMode,
    pal: &CardPalette,
) -> Result<(), WinError> {
    let s = |v: f32| scale_f32_for_dpi(v, dpi);
    let inner_rr = D2D1_ROUNDED_RECT {
        rect,
        radiusX: s(8.0),
        radiusY: s(8.0),
    };
    let block_bg = d2d.solid_brush(rt, pal.block_bg, 1.0)?;
    let block_border = d2d.solid_brush(rt, pal.block_border, 1.0)?;
    unsafe {
        rt.FillRoundedRectangle(&inner_rr, &block_bg);
        rt.DrawRoundedRectangle(&inner_rr, &block_border, s(1.0).max(1.0), None);
    }

    let pad = s(BASE_BLOCK_PAD as f32);
    let left = rect.left + pad;
    let right = rect.right - pad;
    let mut y = rect.top + pad;

    let glyph_sz = scale_for_dpi(14, dpi).max(12) as u32;
    let header_h = s(20.0);
    let glyph_rgb = provider_glyph_rgb(provider.provider, theme);
    d2d.draw_provider_glyph(
        rt,
        provider.provider,
        left,
        y + (header_h - glyph_sz as f32) * 0.5,
        glyph_sz,
        glyph_rgb,
        1.0,
    )?;

    let name_fmt = d2d.ui_text_format(
        s(13.0),
        DWRITE_FONT_WEIGHT_SEMI_BOLD,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    )?;
    let fg_brush = d2d.solid_brush(rt, pal.fg, 1.0)?;
    let muted_brush = d2d.solid_brush(rt, pal.muted, 1.0)?;
    let name_left = left + glyph_sz as f32 + s(6.0);
    d2d.draw_text(
        rt,
        provider.provider.label(),
        &name_fmt,
        D2D_RECT_F {
            left: name_left,
            top: y,
            right: name_left + s(90.0),
            bottom: y + header_h,
        },
        &fg_brush,
    );

    let dot_r = s(3.5);
    let dot_brush = d2d.solid_brush(rt, status_tile_rgb(provider.icon_color), 1.0)?;
    let dot_ellipse = D2D1_ELLIPSE {
        point: d2d_point!(name_left + s(58.0), y + header_h * 0.5),
        radiusX: dot_r,
        radiusY: dot_r,
    };
    unsafe { rt.FillEllipse(&dot_ellipse, &dot_brush) };

    let updated_fmt = d2d.ui_text_format(
        s(10.5),
        DWRITE_FONT_WEIGHT_REGULAR,
        DWRITE_TEXT_ALIGNMENT_TRAILING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    )?;
    let updated_text = if provider.is_stale {
        format!("Stale · {}", provider.last_updated_label)
    } else {
        provider.last_updated_label.clone()
    };
    d2d.draw_text(
        rt,
        &updated_text,
        &updated_fmt,
        D2D_RECT_F {
            left: name_left + s(66.0),
            top: y,
            right,
            bottom: y + header_h,
        },
        &muted_brush,
    );
    y += header_h + s(6.0);

    if let Some(banner) = banner_text(provider) {
        let banner_h = s(banner_height(&banner) as f32);
        let banner_rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left,
                top: y,
                right,
                bottom: y + banner_h,
            },
            radiusX: s(4.0),
            radiusY: s(4.0),
        };
        let b_bg = d2d.solid_brush(rt, pal.banner_bg, 1.0)?;
        let b_fg = d2d.solid_brush(rt, pal.banner_fg, 1.0)?;
        let b_fmt = banner_text_format(d2d, dpi)?;
        let text_inset = s(BASE_BANNER_TEXT_INSET as f32);
        unsafe { rt.FillRoundedRectangle(&banner_rr, &b_bg) };
        d2d.draw_text(
            rt,
            &banner,
            &b_fmt,
            D2D_RECT_F {
                left: left + text_inset,
                top: y,
                right: right - text_inset,
                bottom: y + banner_h,
            },
            &b_fg,
        );
        y += banner_h + s(BASE_BANNER_GAP as f32);
    }

    y = draw_window_row(
        rt,
        d2d,
        "5-hour",
        &provider.five_hour,
        left,
        right,
        y,
        dpi,
        pal,
    )?;
    y += s(8.0);

    y = draw_window_row(
        rt,
        d2d,
        "7-day",
        &provider.seven_day,
        left,
        right,
        y,
        dpi,
        pal,
    )?;
    y += s(8.0);

    let forecast_text = match &provider.forecast {
        Forecast::EmptyAt { label, .. } => label.clone(),
        Forecast::LastsUntilReset => "Lasts until reset".to_string(),
        Forecast::Unavailable => "Forecast unavailable".to_string(),
    };
    let forecast_fmt = d2d.ui_text_format(
        s(11.0),
        DWRITE_FONT_WEIGHT_REGULAR,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    )?;
    d2d.draw_text(
        rt,
        &forecast_text,
        &forecast_fmt,
        D2D_RECT_F {
            left,
            top: y,
            right,
            bottom: (y + s(16.0)).min(rect.bottom - s(4.0)),
        },
        &muted_brush,
    );

    Ok(())
}

/// Draw one allowance window row (title, optional LIMITING badge, `% left`, reset label, progress bar).
#[allow(clippy::too_many_arguments)]
fn draw_window_row(
    rt: &ID2D1RenderTarget,
    d2d: &D2dRenderer,
    label: &str,
    window: &WindowView,
    left: f32,
    right: f32,
    top: f32,
    dpi: u32,
    pal: &CardPalette,
) -> Result<f32, WinError> {
    let s = |v: f32| scale_f32_for_dpi(v, dpi);
    let row_h = s(17.0);

    let label_fmt = d2d.ui_text_format(
        s(11.5),
        if window.is_limiting {
            DWRITE_FONT_WEIGHT_SEMI_BOLD
        } else {
            DWRITE_FONT_WEIGHT_REGULAR
        },
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    )?;
    let right_fmt = d2d.ui_text_format(
        s(11.0),
        DWRITE_FONT_WEIGHT_REGULAR,
        DWRITE_TEXT_ALIGNMENT_TRAILING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    )?;
    let fg_brush = d2d.solid_brush(rt, pal.fg, 1.0)?;
    let muted_brush = d2d.solid_brush(rt, pal.muted, 1.0)?;

    let pct_str = match window.remaining_pct {
        Some(rem) => format!("{label} · {rem}% left"),
        None => format!("{label} · —"),
    };
    d2d.draw_text(
        rt,
        &pct_str,
        &label_fmt,
        D2D_RECT_F {
            left,
            top,
            right: left + s(132.0),
            bottom: top + row_h,
        },
        &fg_brush,
    );

    if window.is_limiting {
        let pill_left = left + s(124.0);
        let pill_w = s(58.0);
        let pill_rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: pill_left,
                top: top + s(1.0),
                right: pill_left + pill_w,
                bottom: top + row_h - s(1.0),
            },
            radiusX: s(3.5),
            radiusY: s(3.5),
        };
        let p_bg = d2d.solid_brush(rt, pal.limiting_bg, 1.0)?;
        let p_fg = d2d.solid_brush(rt, pal.limiting_fg, 1.0)?;
        let p_fmt = d2d.ui_text_format(
            s(9.0),
            DWRITE_FONT_WEIGHT_BOLD,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        )?;
        unsafe { rt.FillRoundedRectangle(&pill_rr, &p_bg) };
        d2d.draw_text(rt, "LIMITING", &p_fmt, pill_rr.rect, &p_fg);
    }

    d2d.draw_text(
        rt,
        &window.reset_label,
        &right_fmt,
        D2D_RECT_F {
            left: left + s(184.0),
            top,
            right,
            bottom: top + row_h,
        },
        &muted_brush,
    );

    let bar_top = top + row_h + s(4.0);
    let bar_h = s(7.0).max(4.0);
    let track_rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left,
            top: bar_top,
            right,
            bottom: bar_top + bar_h,
        },
        radiusX: bar_h * 0.5,
        radiusY: bar_h * 0.5,
    };
    let track_brush = d2d.solid_brush(rt, pal.track_bg, 1.0)?;
    unsafe { rt.FillRoundedRectangle(&track_rr, &track_brush) };

    if let Some(rem) = window.remaining_pct {
        let fraction = (rem as f32 / 100.0).clamp(0.0, 1.0);
        let bar_w = (right - left) * fraction;
        if bar_w >= 1.0 {
            let color = bar_color_for_remaining(rem);
            let fill_brush = d2d.solid_brush(rt, status_tile_rgb(color), 1.0)?;
            let fill_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left,
                    top: bar_top,
                    right: (left + bar_w).min(right),
                    bottom: bar_top + bar_h,
                },
                radiusX: bar_h * 0.5,
                radiusY: bar_h * 0.5,
            };
            unsafe { rt.FillRoundedRectangle(&fill_rr, &fill_brush) };
        }
    }

    Ok(bar_top + bar_h)
}

/// Choose a progress-bar severity color from the window's remaining percentage.
const fn bar_color_for_remaining(remaining_pct: u8) -> IconColor {
    if remaining_pct < 20 {
        IconColor::Red
    } else if remaining_pct < 50 {
        IconColor::Amber
    } else {
        IconColor::Green
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use claudemonitor_core::models::{AllowanceKind, ProviderId};

    /// Build a provider view with the given failure and nothing else to show.
    fn failed_provider(error: Option<&str>, retry_at: Option<DateTime<Utc>>) -> ProviderView {
        let window = |kind| WindowView {
            kind,
            used_pct: None,
            remaining_pct: None,
            resets_at: None,
            reset_label: String::new(),
            is_limiting: false,
        };
        ProviderView {
            provider: ProviderId::Claude,
            icon_color: IconColor::Grey,
            five_hour: window(AllowanceKind::FiveHour),
            seven_day: window(AllowanceKind::SevenDay),
            is_stale: true,
            limiting_window: None,
            limiting_remaining_pct: None,
            forecast: Forecast::Unavailable,
            taskbar_text: String::new(),
            tray_line: String::new(),
            tooltip: String::new(),
            menu_status_line: String::new(),
            error_summary: error.map(str::to_string),
            retry_after_at: retry_at,
            last_updated_label: String::new(),
            observed_at: None,
        }
    }

    #[test]
    fn banner_shows_the_retry_time_in_local_time() {
        let at = Utc.with_ymd_and_hms(2026, 12, 27, 14, 30, 45).unwrap();
        let local = at.with_timezone(&Local).format("%H:%M:%S").to_string();

        assert_eq!(
            banner_text(&failed_provider(Some("Rate limited"), Some(at))),
            Some(format!("Rate limited · retry at {local}"))
        );
        assert_eq!(
            banner_text(&failed_provider(None, Some(at))),
            Some(format!("Waiting · retry at {local}"))
        );
        assert_eq!(
            banner_text(&failed_provider(Some("Offline"), None)),
            Some("Offline".to_string())
        );
        assert_eq!(banner_text(&failed_provider(None, None)), None);
    }

    #[test]
    fn banner_text_fits_inside_its_box_at_every_scale() {
        let d2d = D2dRenderer::new().expect("init D2D");
        let inner_width =
            BASE_CARD_WIDTH - 2 * (BASE_OUTER_PAD + BASE_BLOCK_PAD + BASE_BANNER_TEXT_INSET);
        for text in [
            "Offline",
            "Rate limited · retry at 14:30:45",
            "Rate limited — too many requests, will retry · retry at 14:30:45",
            "Claude credentials not found — log in via Claude Code",
            "Claude token expired — start Claude Code to refresh · retry at 14:30:45",
            "WWWWWWWWWW MMMMMMMMMM WWWWWWWWWW MMMMMMMMMM",
        ] {
            for dpi in [96u32, 120, 144, 192] {
                let format = banner_text_format(&d2d, dpi).expect("banner format");
                let max_width = scale_f32_for_dpi(inner_width as f32, dpi);
                let max_height = scale_f32_for_dpi(banner_height(text) as f32, dpi);
                // Wrapping keeps each line inside the width, so only the height can clip.
                let (_, height) = d2d
                    .measure_text(text, &format, max_width, 4000.0)
                    .expect("measure banner");
                assert!(height <= max_height, "{text:?} is too tall at {dpi} DPI");
            }
        }
    }
}
