//! Boxes design: one box for each provider with all the data that the app has.

use claudemonitor_core::models::{ProviderView, WindowView};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{D2D1_ELLIPSE, D2D1_ROUNDED_RECT};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING,
};

use crate::card_art::canvas::{
    BASE_OUTER_PAD, CardCanvas, TextStyle, banner_space, banner_text, edges, forecast_text,
};
use crate::d2d_point;
use crate::dpi::scale_for_dpi;
use crate::error::WinError;
use crate::tray_icon_art::status_tile_rgb;

/// Space between the edge of a box and its content at 96 DPI.
pub(super) const BASE_BLOCK_PAD: i32 = 10;
const BASE_HEADER_HEIGHT: i32 = 28;
const BASE_BLOCK_GAP: i32 = 10;
const BASE_PROVIDER_BASE_HEIGHT: i32 = 142;
const BASE_BANNER_GAP: i32 = 8;
const BASE_EMPTY_HEIGHT: i32 = 96;

/// Return the physical pixel height of one provider block at `dpi`.
fn provider_block_height(provider: &ProviderView, dpi: u32) -> i32 {
    let banner = banner_space(provider, BASE_BANNER_GAP);
    scale_for_dpi(BASE_PROVIDER_BASE_HEIGHT + banner, dpi)
}

/// Return the physical pixel height of the card at `dpi`.
pub(super) fn height(providers: &[ProviderView], dpi: u32) -> i32 {
    let frame = scale_for_dpi(BASE_OUTER_PAD, dpi) * 2 + scale_for_dpi(BASE_HEADER_HEIGHT, dpi);
    if providers.is_empty() {
        return frame + scale_for_dpi(BASE_EMPTY_HEIGHT, dpi);
    }
    let gap = scale_for_dpi(BASE_BLOCK_GAP, dpi);
    let blocks: i32 = providers
        .iter()
        .map(|provider| provider_block_height(provider, dpi) + gap)
        .sum();
    frame + blocks
}

/// Draw the title and one box for each provider.
pub(super) fn draw(
    canvas: &CardCanvas<'_>,
    providers: &[ProviderView],
    width: f32,
    height: f32,
) -> Result<(), WinError> {
    let palette = &canvas.palette;
    let pad = canvas.px(BASE_OUTER_PAD as f32);
    let right = width - pad;
    let gap = canvas.px(BASE_BLOCK_GAP as f32);
    let header_bottom = pad + canvas.px(BASE_HEADER_HEIGHT as f32);

    canvas.text(
        "ClaudeMonitor",
        TextStyle::semi_bold(13.5, DWRITE_TEXT_ALIGNMENT_LEADING),
        edges(pad, pad, right, header_bottom),
        palette.fg,
    )?;
    canvas.text(
        "Allowance",
        TextStyle::regular(11.0, DWRITE_TEXT_ALIGNMENT_TRAILING),
        edges(pad, pad, right, header_bottom),
        palette.muted,
    )?;

    let mut top = header_bottom + gap * 0.5;
    if providers.is_empty() {
        return canvas.text(
            "No providers tracked — open Settings to enable one.",
            TextStyle::regular(12.0, DWRITE_TEXT_ALIGNMENT_CENTER),
            edges(pad, top, right, height - pad),
            palette.muted,
        );
    }
    for provider in providers {
        let bottom = top + provider_block_height(provider, canvas.dpi) as f32;
        draw_provider_block(canvas, provider, edges(pad, top, right, bottom))?;
        top = bottom + gap;
    }
    Ok(())
}

/// Draw one provider's box: header, optional error banner, 5h bar, 7d bar, forecast.
fn draw_provider_block(
    canvas: &CardCanvas<'_>,
    provider: &ProviderView,
    rect: D2D_RECT_F,
) -> Result<(), WinError> {
    let palette = &canvas.palette;
    draw_box(canvas, rect)?;

    let pad = canvas.px(BASE_BLOCK_PAD as f32);
    let (left, right) = (rect.left + pad, rect.right - pad);
    let mut y = rect.top + pad;

    let header_h = canvas.px(20.0);
    let name_left = canvas.provider_name(provider.provider, left, y, header_h)?;
    draw_status_dot(
        canvas,
        provider,
        name_left + canvas.px(58.0),
        y + header_h * 0.5,
    )?;
    let updated_text = if provider.is_stale {
        format!("Stale · {}", provider.last_updated_label)
    } else {
        provider.last_updated_label.clone()
    };
    canvas.text(
        &updated_text,
        TextStyle::regular(10.5, DWRITE_TEXT_ALIGNMENT_TRAILING),
        edges(name_left + canvas.px(66.0), y, right, y + header_h),
        palette.muted,
    )?;
    y += header_h + canvas.px(6.0);

    if let Some(banner) = banner_text(provider) {
        y += canvas.banner(&banner, left, right, y)? + canvas.px(BASE_BANNER_GAP as f32);
    }

    for (label, window) in [
        ("5-hour", &provider.five_hour),
        ("7-day", &provider.seven_day),
    ] {
        y = draw_window_row(canvas, label, window, left, right, y)? + canvas.px(8.0);
    }

    let forecast_bottom = (y + canvas.px(16.0)).min(rect.bottom - canvas.px(4.0));
    canvas.text(
        forecast_text(&provider.forecast),
        TextStyle::regular(11.0, DWRITE_TEXT_ALIGNMENT_LEADING),
        edges(left, y, right, forecast_bottom),
        palette.muted,
    )
}

/// Draw the background and the border of one box.
fn draw_box(canvas: &CardCanvas<'_>, rect: D2D_RECT_F) -> Result<(), WinError> {
    let radius = canvas.px(8.0);
    canvas.fill_rounded(rect, radius, canvas.palette.block_bg)?;
    let border = canvas
        .d2d
        .solid_brush(canvas.rt, canvas.palette.block_border, 1.0)?;
    let outline = D2D1_ROUNDED_RECT {
        rect,
        radiusX: radius,
        radiusY: radius,
    };
    unsafe {
        canvas
            .rt
            .DrawRoundedRectangle(&outline, &border, canvas.px(1.0).max(1.0), None);
    }
    Ok(())
}

/// Draw the dot that has the color of the provider's tray status.
fn draw_status_dot(
    canvas: &CardCanvas<'_>,
    provider: &ProviderView,
    center_x: f32,
    center_y: f32,
) -> Result<(), WinError> {
    let radius = canvas.px(3.5);
    let brush = canvas
        .d2d
        .solid_brush(canvas.rt, status_tile_rgb(provider.icon_color), 1.0)?;
    let dot = D2D1_ELLIPSE {
        point: d2d_point!(center_x, center_y),
        radiusX: radius,
        radiusY: radius,
    };
    unsafe { canvas.rt.FillEllipse(&dot, &brush) };
    Ok(())
}

/// Draw one limit (title, optional LIMITING badge, `% left`, reset label, bar). Return its bottom.
fn draw_window_row(
    canvas: &CardCanvas<'_>,
    label: &str,
    window: &WindowView,
    left: f32,
    right: f32,
    top: f32,
) -> Result<f32, WinError> {
    let palette = &canvas.palette;
    let row_bottom = top + canvas.px(17.0);
    let label_style = if window.is_limiting {
        TextStyle::semi_bold(11.5, DWRITE_TEXT_ALIGNMENT_LEADING)
    } else {
        TextStyle::regular(11.5, DWRITE_TEXT_ALIGNMENT_LEADING)
    };
    let remaining_text = match window.remaining_pct {
        Some(rem) => format!("{label} · {rem}% left"),
        None => format!("{label} · —"),
    };
    canvas.text(
        &remaining_text,
        label_style,
        edges(left, top, left + canvas.px(132.0), row_bottom),
        palette.fg,
    )?;

    if window.is_limiting {
        let badge_left = left + canvas.px(124.0);
        let badge = edges(
            badge_left,
            top + canvas.px(1.0),
            badge_left + canvas.px(58.0),
            row_bottom - canvas.px(1.0),
        );
        canvas.fill_rounded(badge, canvas.px(3.5), palette.limiting_bg)?;
        let badge_style = TextStyle {
            size: 9.0,
            weight: DWRITE_FONT_WEIGHT_BOLD,
            align: DWRITE_TEXT_ALIGNMENT_CENTER,
        };
        canvas.text("LIMITING", badge_style, badge, palette.limiting_fg)?;
    }

    canvas.text(
        &window.reset_label,
        TextStyle::regular(11.0, DWRITE_TEXT_ALIGNMENT_TRAILING),
        edges(left + canvas.px(184.0), top, right, row_bottom),
        palette.muted,
    )?;

    let bar_top = row_bottom + canvas.px(4.0);
    let bar_bottom = bar_top + canvas.px(7.0).max(4.0);
    canvas.bar(
        window.remaining_pct,
        edges(left, bar_top, right, bar_bottom),
    )?;
    Ok(bar_bottom)
}
