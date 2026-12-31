//! Slim bars design: the two limits of a provider are side by side, each with a thin bar.

use claudemonitor_core::models::{ProviderView, WindowView};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
};

use crate::card_art::canvas::{
    BASE_OUTER_PAD, CardCanvas, TextStyle, banner_space, banner_text, edges, forecast_text,
};
use crate::error::WinError;

const CARD_PAD: i32 = 4;
const DIVIDER: i32 = 1;
const BLOCK_PAD_TOP: i32 = 10;
const BLOCK_PAD_BOTTOM: i32 = 11;
const ROW: i32 = 17;
const ROW_GAP: i32 = 6;
const BAR_GAP: i32 = 3;
const BAR: i32 = 5;
const COLUMN_GAP: f32 = 16.0;
/// Space for the provider mark and name, before the forecast starts.
const NAME_SPACE: f32 = 80.0;
/// Where the percentage starts in its column.
const PERCENT_LEFT: f32 = 19.0;
/// Space for the longest percentage, `100%`.
const PERCENT_WIDTH: f32 = 36.0;

const FORECAST_STYLE: TextStyle = TextStyle::regular(11.5, DWRITE_TEXT_ALIGNMENT_TRAILING);
const LABEL_STYLE: TextStyle = TextStyle::regular(11.5, DWRITE_TEXT_ALIGNMENT_LEADING);
const PERCENT_STYLE: TextStyle = TextStyle::semi_bold(12.0, DWRITE_TEXT_ALIGNMENT_LEADING);
const RESET_STYLE: TextStyle = TextStyle::regular(11.5, DWRITE_TEXT_ALIGNMENT_TRAILING);

/// Return the height of one provider at 96 DPI, without the divider.
fn block_height(provider: &ProviderView) -> i32 {
    let limits = ROW + BAR_GAP + BAR;
    let banner = banner_space(provider, ROW_GAP);
    BLOCK_PAD_TOP + ROW + banner + ROW_GAP + limits + BLOCK_PAD_BOTTOM
}

/// Return the height of the card at 96 DPI.
pub(super) fn base_height(providers: &[ProviderView]) -> i32 {
    let blocks: i32 = providers
        .iter()
        .map(|provider| block_height(provider) + DIVIDER)
        .sum();
    CARD_PAD * 2 + blocks - DIVIDER
}

/// Return the text at the right of the provider name.
fn header_text(provider: &ProviderView) -> String {
    let forecast = forecast_text(&provider.forecast);
    if provider.is_stale {
        format!("Stale · {forecast}")
    } else {
        forecast.to_string()
    }
}

/// Draw all providers with a line between them.
pub(super) fn draw(
    canvas: &CardCanvas<'_>,
    providers: &[ProviderView],
    width: f32,
) -> Result<(), WinError> {
    let left = canvas.px(BASE_OUTER_PAD as f32);
    let right = width - left;
    let mut top = CARD_PAD;
    for (index, provider) in providers.iter().enumerate() {
        if index > 0 {
            canvas.divider(left, right, canvas.px(top as f32))?;
            top += DIVIDER;
        }
        draw_provider(canvas, provider, left, right, canvas.px(top as f32))?;
        top += block_height(provider);
    }
    Ok(())
}

/// Draw the name, the forecast, the optional error, and the two limits of one provider.
fn draw_provider(
    canvas: &CardCanvas<'_>,
    provider: &ProviderView,
    left: f32,
    right: f32,
    top: f32,
) -> Result<(), WinError> {
    let row = canvas.px(ROW as f32);
    let row_gap = canvas.px(ROW_GAP as f32);
    let mut y = top + canvas.px(BLOCK_PAD_TOP as f32);

    canvas.provider_name(provider.provider, left, y, row)?;
    canvas.text(
        &header_text(provider),
        FORECAST_STYLE,
        edges(left + canvas.px(NAME_SPACE), y, right, y + row),
        canvas.palette.muted,
    )?;
    y += row + row_gap;

    if let Some(banner) = banner_text(provider) {
        y += canvas.banner(&banner, left, right, y)? + row_gap;
    }

    let gap = canvas.px(COLUMN_GAP);
    let column = (right - left - gap) * 0.5;
    draw_limit(canvas, "5h", &provider.five_hour, left, left + column, y)?;
    draw_limit(canvas, "7d", &provider.seven_day, right - column, right, y)
}

/// Draw one limit: its name, the percentage left, the time to the reset, and the bar.
fn draw_limit(
    canvas: &CardCanvas<'_>,
    label: &str,
    window: &WindowView,
    left: f32,
    right: f32,
    top: f32,
) -> Result<(), WinError> {
    let palette = &canvas.palette;
    let row_bottom = top + canvas.px(ROW as f32);
    let percent_left = left + canvas.px(PERCENT_LEFT);
    let percent_right = percent_left + canvas.px(PERCENT_WIDTH);

    canvas.text(
        label,
        LABEL_STYLE,
        edges(left, top, percent_left, row_bottom),
        palette.muted,
    )?;
    let (percent, color) = match window.remaining_pct {
        Some(left) if window.is_limiting => (format!("{left}%"), palette.remaining_text(left)),
        Some(left) => (format!("{left}%"), palette.fg),
        None => ("—".to_string(), palette.muted),
    };
    canvas.text(
        &percent,
        PERCENT_STYLE,
        edges(percent_left, top, percent_right, row_bottom),
        color,
    )?;
    if window.remaining_pct.is_some() {
        canvas.text(
            window.short_reset_label(),
            RESET_STYLE,
            edges(percent_right, top, right, row_bottom),
            palette.muted,
        )?;
    }

    let bar_top = row_bottom + canvas.px(BAR_GAP as f32);
    canvas.bar(
        window.remaining_pct,
        edges(left, bar_top, right, bar_top + canvas.px(BAR as f32)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card_art::canvas::{BASE_CARD_WIDTH, assert_text_fits};

    #[test]
    fn the_longest_texts_fit_in_their_places() {
        let inner = (BASE_CARD_WIDTH - 2 * BASE_OUTER_PAD) as f32;
        let column = (inner - COLUMN_GAP) * 0.5;

        assert_text_fits(
            "Stale · Forecast unavailable",
            FORECAST_STYLE,
            inner - NAME_SPACE,
        );
        assert_text_fits(
            "Stale · Empty Wed 22:44",
            FORECAST_STYLE,
            inner - NAME_SPACE,
        );
        assert_text_fits("7d", LABEL_STYLE, PERCENT_LEFT);
        assert_text_fits("100%", PERCENT_STYLE, PERCENT_WIDTH);
        for reset in ["Reset unknown", "Reset pending", "Not started", "23h 59m"] {
            assert_text_fits(reset, RESET_STYLE, column - PERCENT_LEFT - PERCENT_WIDTH);
        }
    }
}
