//! Numbers design: a table with one row for each provider and no bars.

use claudemonitor_core::models::{ProviderView, WindowView};
use windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT_LEADING;

use crate::card_art::canvas::{
    BASE_OUTER_PAD, CardCanvas, TextStyle, banner_space, banner_text, edges, forecast_text,
};
use crate::error::WinError;

const PAD_TOP: i32 = 11;
const PAD_BOTTOM: i32 = 6;
const HEADER: i32 = 17;
const HEADER_GAP: i32 = 5;
const DIVIDER: i32 = 1;
const ROW_PAD_TOP: i32 = 7;
const ROW_PAD_BOTTOM: i32 = 8;
const NUMBER: i32 = 26;
const DETAIL: i32 = 15;
const BANNER_GAP: i32 = 6;
/// Width of the column of one limit.
const COLUMN: f32 = 92.0;
/// Space between a number and its percent sign.
const SIGN_GAP: f32 = 1.0;
/// How much lower the small percent sign is, to stand on the same line as the number.
const SIGN_DROP: f32 = 3.0;

const HEADER_STYLE: TextStyle = TextStyle::regular(11.0, DWRITE_TEXT_ALIGNMENT_LEADING);
const DETAIL_STYLE: TextStyle = TextStyle::regular(10.5, DWRITE_TEXT_ALIGNMENT_LEADING);
const NUMBER_STYLE: TextStyle = TextStyle::semi_bold(20.0, DWRITE_TEXT_ALIGNMENT_LEADING);
const SIGN_STYLE: TextStyle = TextStyle::regular(12.0, DWRITE_TEXT_ALIGNMENT_LEADING);

/// Return the height of one provider at 96 DPI, with its divider.
fn row_height(provider: &ProviderView) -> i32 {
    let banner = banner_space(provider, BANNER_GAP);
    DIVIDER + ROW_PAD_TOP + NUMBER + DETAIL + banner + ROW_PAD_BOTTOM
}

/// Return the height of the card at 96 DPI.
pub(super) fn base_height(providers: &[ProviderView]) -> i32 {
    let rows: i32 = providers.iter().map(row_height).sum();
    PAD_TOP + HEADER + HEADER_GAP + rows + PAD_BOTTOM
}

/// Return the text below the provider name: the forecast, or the age of old data.
fn detail_text(provider: &ProviderView) -> &str {
    if provider.is_stale {
        &provider.last_updated_label
    } else {
        forecast_text(&provider.forecast)
    }
}

/// Draw the column titles and one row for each provider.
pub(super) fn draw(
    canvas: &CardCanvas<'_>,
    providers: &[ProviderView],
    width: f32,
) -> Result<(), WinError> {
    let left = canvas.px(BASE_OUTER_PAD as f32);
    let right = width - left;
    let column = canvas.px(COLUMN);

    let header_top = canvas.px(PAD_TOP as f32);
    let header_bottom = header_top + canvas.px(HEADER as f32);
    for (title, title_left) in [
        ("Left", left),
        ("5-hour", right - 2.0 * column),
        ("7-day", right - column),
    ] {
        canvas.text(
            title,
            HEADER_STYLE,
            edges(title_left, header_top, title_left + column, header_bottom),
            canvas.palette.muted,
        )?;
    }

    let mut top = PAD_TOP + HEADER + HEADER_GAP;
    for provider in providers {
        draw_provider(canvas, provider, left, right, canvas.px(top as f32))?;
        top += row_height(provider);
    }
    Ok(())
}

/// Draw the line above a provider, its name, its two limits, and the optional error.
fn draw_provider(
    canvas: &CardCanvas<'_>,
    provider: &ProviderView,
    left: f32,
    right: f32,
    top: f32,
) -> Result<(), WinError> {
    canvas.divider(left, right, top)?;

    let column = canvas.px(COLUMN);
    let number_top = top + canvas.px((DIVIDER + ROW_PAD_TOP) as f32);
    let detail_top = number_top + canvas.px(NUMBER as f32);
    let detail_bottom = detail_top + canvas.px(DETAIL as f32);

    canvas.provider_name(
        provider.provider,
        left,
        number_top,
        canvas.px(NUMBER as f32),
    )?;
    canvas.text(
        detail_text(provider),
        DETAIL_STYLE,
        edges(left, detail_top, right - 2.0 * column, detail_bottom),
        canvas.palette.muted,
    )?;
    draw_limit(
        canvas,
        &provider.five_hour,
        right - 2.0 * column,
        number_top,
    )?;
    draw_limit(canvas, &provider.seven_day, right - column, number_top)?;

    if let Some(banner) = banner_text(provider) {
        let banner_top = detail_bottom + canvas.px(BANNER_GAP as f32);
        canvas.banner(&banner, left, right, banner_top)?;
    }
    Ok(())
}

/// Draw the percentage left of one limit, with the time to the reset below it.
fn draw_limit(
    canvas: &CardCanvas<'_>,
    window: &WindowView,
    left: f32,
    top: f32,
) -> Result<(), WinError> {
    let palette = &canvas.palette;
    let right = left + canvas.px(COLUMN);
    let detail_top = top + canvas.px(NUMBER as f32);
    let Some(remaining) = window.remaining_pct else {
        return canvas.text(
            "—",
            NUMBER_STYLE,
            edges(left, top, right, detail_top),
            palette.muted,
        );
    };

    let number = remaining.to_string();
    let color = palette.remaining_text(remaining);
    canvas.text(
        &number,
        NUMBER_STYLE,
        edges(left, top, right, detail_top),
        color,
    )?;
    let format = NUMBER_STYLE.format(canvas.d2d, canvas.dpi)?;
    let (number_width, _) = canvas.d2d.measure_text(&number, &format, 4096.0, 4096.0)?;
    let drop = canvas.px(SIGN_DROP);
    canvas.text(
        "%",
        SIGN_STYLE,
        edges(
            left + number_width + canvas.px(SIGN_GAP),
            top + drop,
            right,
            detail_top + drop,
        ),
        color,
    )?;
    canvas.text(
        window.short_reset_label(),
        DETAIL_STYLE,
        edges(
            left,
            detail_top,
            right,
            detail_top + canvas.px(DETAIL as f32),
        ),
        palette.muted,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card_art::canvas::{BASE_CARD_WIDTH, assert_text_fits};

    #[test]
    fn the_longest_texts_fit_in_their_places() {
        let inner = (BASE_CARD_WIDTH - 2 * BASE_OUTER_PAD) as f32;
        let name_column = inner - 2.0 * COLUMN;

        for detail in [
            "Forecast unavailable",
            "Empty Wed 22:44",
            "Last seen 100h ago",
        ] {
            assert_text_fits(detail, DETAIL_STYLE, name_column);
        }
        for reset in ["Reset unknown", "Reset pending", "Not started", "23h 59m"] {
            assert_text_fits(reset, DETAIL_STYLE, COLUMN);
        }
        assert_text_fits("100", NUMBER_STYLE, COLUMN - 20.0);
    }
}
