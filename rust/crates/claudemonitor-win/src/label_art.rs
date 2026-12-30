//! Direct2D/DirectWrite per-pixel alpha taskbar usage label renderer.
//!
//! Draws one [`LabelSegment`] per provider, at most two in a column, each with its crisp
//! provider mark at exact band size and system UI text styled for light/dark taskbars
//! and stale-data indication.

use claudemonitor_core::models::{LabelSegment, ProviderId, TaskbarLabelView, ThemeMode};
use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D1_COLOR_F};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STYLE, DWRITE_FONT_STYLE_ITALIC, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_REGULAR, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    IDWriteTextFormat,
};

use crate::d2d::{
    BgraBitmap, CLAUDE_GLYPH_RGB, CODEX_DARK_THEME_RGB, CODEX_LIGHT_THEME_RGB, D2dRenderer,
    GEMINI_GLYPH_RGB,
};
use crate::dpi::{scale_f32_for_dpi, scale_for_dpi};
use crate::error::WinError;

/// Most providers in one column. The next provider starts a new column.
const MAX_ROWS_PER_COLUMN: usize = 2;
const BASE_ICON_SIZE: i32 = 14;
const BASE_LEFT_INSET: i32 = 6;
const BASE_ICON_TEXT_GAP: i32 = 6;
const BASE_RIGHT_PADDING: i32 = 8;
const BASE_VERTICAL_PADDING: i32 = 4;
const BASE_GLYPH_BAND_PADDING: i32 = 2;
const BASE_SINGLE_ROW_HEIGHT: i32 = 24;
const BASE_STACKED_ROW_HEIGHT: i32 = 18;
const BASE_FONT_SIZE_SINGLE: f32 = 12.0;
const BASE_FONT_SIZE_STACKED: f32 = 11.0;
/// Height of one Segoe UI text line, as a multiple of the font size.
const TEXT_LINE_RATIO: f32 = 1.33;

/// Background of the label. Windows sends the mouse through a pixel with an alpha of 0, so
/// the background has the lowest other alpha: nobody can see it, but it gets the mouse.
const MOUSE_CATCHING_BACKGROUND: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 1.0 / 255.0,
};

/// Return the theme-appropriate RGB color for one provider's taskbar mark.
pub const fn provider_glyph_rgb(provider: ProviderId, theme: ThemeMode) -> (u8, u8, u8) {
    match provider {
        ProviderId::Claude => CLAUDE_GLYPH_RGB,
        ProviderId::Codex => match theme {
            ThemeMode::Dark => CODEX_DARK_THEME_RGB,
            ThemeMode::Light => CODEX_LIGHT_THEME_RGB,
        },
        ProviderId::Gemini => GEMINI_GLYPH_RGB,
    }
}

/// Return the foreground text RGB color and opacity for a taskbar row.
const fn row_text_style(theme: ThemeMode, is_stale: bool) -> ((u8, u8, u8), f32) {
    match (theme, is_stale) {
        (ThemeMode::Dark, false) => ((245, 245, 245), 1.0),
        (ThemeMode::Dark, true) => ((180, 180, 180), 0.72),
        (ThemeMode::Light, false) => ((26, 26, 26), 1.0),
        (ThemeMode::Light, true) => ((96, 96, 96), 0.72),
    }
}

/// Split `height` into `(top, bottom)` pixel bands inset by `padding` for `rows` stacked rows.
pub fn stacked_bands(height: u32, rows: usize, padding: u32) -> Vec<(u32, u32)> {
    if rows == 0 || height == 0 {
        return Vec::new();
    }
    let effective_pad = if height > 2 * padding && (height - 2 * padding) as usize >= rows {
        padding
    } else {
        0
    };
    let usable = height.saturating_sub(2 * effective_pad);
    let band_h = (usable / rows as u32).max(1);
    (0..rows)
        .map(|i| {
            let top = effective_pad + (i as u32) * band_h;
            let bottom = (top + band_h).min(height);
            (top, bottom)
        })
        .collect()
}

/// Compute the square glyph extent fitting comfortably inside one row band.
pub fn glyph_extent(band_height: u32, nominal: u32, padding: u32) -> u32 {
    if band_height > 2 * padding {
        nominal.min(band_height - 2 * padding)
    } else {
        nominal.min(band_height)
    }
}

/// Return the font size in physical pixels for the given row count and display DPI.
fn font_size_for_rows(rows: usize, dpi: u32) -> f32 {
    let base = if rows <= 1 {
        BASE_FONT_SIZE_SINGLE
    } else {
        BASE_FONT_SIZE_STACKED
    };
    scale_f32_for_dpi(base, dpi).max(9.0)
}

/// Return the `(vertical padding, font size)` that let `rows` text rows fit into `height`.
///
/// A short taskbar loses the padding first. The font shrinks only when that is not enough.
fn fit_rows(rows: usize, height: i32, dpi: u32) -> (u32, f32) {
    let rows = rows.max(1) as i32;
    let nominal_font = font_size_for_rows(rows as usize, dpi);
    let line_height = (nominal_font * TEXT_LINE_RATIO).ceil() as i32;
    let spare = (height - rows * line_height).max(0) / 2;
    let padding = scale_for_dpi(BASE_VERTICAL_PADDING, dpi).clamp(0, spare);
    let band_height = (height - 2 * padding) / rows;
    let font = nominal_font.min(band_height as f32 / TEXT_LINE_RATIO);
    (padding as u32, font.max(1.0))
}

/// Return the physical height `rows` rows ask for when the taskbar has enough room.
fn natural_height(rows: usize, dpi: u32) -> i32 {
    let per_row = if rows == 1 {
        BASE_SINGLE_ROW_HEIGHT
    } else {
        BASE_STACKED_ROW_HEIGHT
    };
    (rows as i32 * scale_for_dpi(per_row, dpi) + 2 * scale_for_dpi(BASE_VERTICAL_PADDING, dpi))
        .max(16)
}

/// Return how many rows the tallest column has for `providers` providers.
fn row_count(providers: usize) -> usize {
    providers.min(MAX_ROWS_PER_COLUMN)
}

/// The two text formats of the label: upright for live rows, italic for stale rows.
struct RowFormats {
    live: IDWriteTextFormat,
    stale: IDWriteTextFormat,
}

impl RowFormats {
    /// Create both formats at `font_px` physical pixels.
    fn new(renderer: &D2dRenderer, font_px: f32) -> Result<Self, WinError> {
        let format = |style: DWRITE_FONT_STYLE| {
            renderer.text_format(
                "Segoe UI",
                font_px,
                DWRITE_FONT_WEIGHT_REGULAR,
                style,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            )
        };
        Ok(Self {
            live: format(DWRITE_FONT_STYLE_NORMAL)?,
            stale: format(DWRITE_FONT_STYLE_ITALIC)?,
        })
    }

    /// Return the format for one row.
    fn for_segment(&self, segment: &LabelSegment) -> &IDWriteTextFormat {
        if segment.is_stale {
            &self.stale
        } else {
            &self.live
        }
    }
}

/// Physical horizontal sizes that every column shares.
struct ColumnMetrics {
    left_inset: u32,
    icon_size: u32,
    icon_text_gap: u32,
    right_padding: u32,
}

impl ColumnMetrics {
    /// Scale the base sizes to `dpi`.
    fn for_dpi(dpi: u32) -> Self {
        Self {
            left_inset: scale_for_dpi(BASE_LEFT_INSET, dpi).max(2) as u32,
            icon_size: scale_for_dpi(BASE_ICON_SIZE, dpi).max(10) as u32,
            icon_text_gap: scale_for_dpi(BASE_ICON_TEXT_GAP, dpi).max(2) as u32,
            right_padding: scale_for_dpi(BASE_RIGHT_PADDING, dpi).max(4) as u32,
        }
    }

    /// Return the distance from the left edge of a column to its text.
    fn text_offset(&self) -> u32 {
        self.left_inset + self.icon_size + self.icon_text_gap
    }
}

/// Return the width of one column: its widest text plus the mark and the paddings.
fn column_width(
    renderer: &D2dRenderer,
    column: &[LabelSegment],
    formats: &RowFormats,
    metrics: &ColumnMetrics,
) -> Result<u32, WinError> {
    let mut widest_text = 0;
    for segment in column {
        let format = formats.for_segment(segment);
        let (text_width, _) = renderer.measure_text(&segment.text, format, 2000.0, 200.0)?;
        widest_text = widest_text.max(text_width.ceil() as u32);
    }
    Ok(metrics.text_offset() + widest_text + metrics.right_padding)
}

/// Measure the exact physical `(width, height)` required to display `view` at `dpi`.
///
/// `max_height` is the height of the taskbar. The label is never taller than it.
/// Returns `(0, 0)` when `view.segments` is empty (no tracked providers).
pub fn measure_taskbar_label(
    renderer: &D2dRenderer,
    view: &TaskbarLabelView,
    dpi: u32,
    max_height: Option<i32>,
) -> Result<(u32, u32), WinError> {
    let rows = row_count(view.segments.len());
    if rows == 0 {
        return Ok((0, 0));
    }

    let natural = natural_height(rows, dpi);
    let total_height = max_height.map_or(natural, |limit| natural.min(limit.max(1)));
    let (_, font_px) = fit_rows(rows, total_height, dpi);
    let formats = RowFormats::new(renderer, font_px)?;
    let metrics = ColumnMetrics::for_dpi(dpi);

    let mut total_width = 0;
    for column in view.segments.chunks(MAX_ROWS_PER_COLUMN) {
        total_width += column_width(renderer, column, &formats, &metrics)?;
    }
    Ok((total_width, total_height as u32))
}

/// Render `view` into a premultiplied BGRA per-pixel alpha bitmap of `width`×`height`.
pub fn render_taskbar_label(
    renderer: &D2dRenderer,
    view: &TaskbarLabelView,
    width: u32,
    height: u32,
    dpi: u32,
    theme: ThemeMode,
) -> Result<BgraBitmap, WinError> {
    if width == 0 || height == 0 {
        return Err(WinError::InvalidArgument(
            "taskbar label render dimensions must be positive".to_string(),
        ));
    }

    let rows = row_count(view.segments.len());
    let (vpad, font_px) = fit_rows(rows, height as i32, dpi);
    let formats = RowFormats::new(renderer, font_px)?;
    let metrics = ColumnMetrics::for_dpi(dpi);
    let glyph_pad = scale_for_dpi(BASE_GLYPH_BAND_PADDING, dpi).max(0) as u32;
    let bands = stacked_bands(height, rows, vpad);

    renderer.render_bgra(width, height, |rt, d2d| {
        unsafe { rt.Clear(Some(&MOUSE_CATCHING_BACKGROUND)) };
        let mut column_left = 0;
        for column in view.segments.chunks(MAX_ROWS_PER_COLUMN) {
            let column_right = column_left + column_width(d2d, column, &formats, &metrics)?;
            for (segment, (top, bottom)) in column.iter().zip(bands.iter().copied()) {
                let band_h = bottom.saturating_sub(top);
                let glyph_sz = glyph_extent(band_h, metrics.icon_size, glyph_pad);
                let glyph_alpha = if segment.is_stale { 0.65 } else { 1.0 };

                if glyph_sz > 0 {
                    let glyph_x = (column_left + metrics.left_inset) as f32
                        + (metrics.icon_size.saturating_sub(glyph_sz) as f32 * 0.5);
                    let glyph_y = top as f32 + (band_h.saturating_sub(glyph_sz) as f32 * 0.5);
                    let glyph_rgb = provider_glyph_rgb(segment.provider, theme);
                    d2d.draw_provider_glyph(
                        rt,
                        segment.provider,
                        glyph_x,
                        glyph_y,
                        glyph_sz,
                        glyph_rgb,
                        glyph_alpha,
                    )?;
                }

                let (text_rgb, text_alpha) = row_text_style(theme, segment.is_stale);
                let brush = d2d.solid_brush(rt, text_rgb, text_alpha)?;
                let text_rect = D2D_RECT_F {
                    left: (column_left + metrics.text_offset()) as f32,
                    top: top as f32,
                    right: column_right as f32,
                    bottom: bottom as f32,
                };
                d2d.draw_text(
                    rt,
                    &segment.text,
                    formats.for_segment(segment),
                    text_rect,
                    &brush,
                );
            }
            column_left = column_right;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_keep_their_full_size_at_the_natural_height() {
        assert_eq!(natural_height(2, 96), 44);
        assert_eq!(fit_rows(2, 44, 96), (4, 11.0));
        assert_eq!(fit_rows(1, 32, 96), (4, 12.0));
    }

    #[test]
    fn a_column_never_has_more_than_two_rows() {
        assert_eq!([0, 1, 2, 3, 4].map(row_count), [0, 1, 2, 2, 2]);
    }

    #[test]
    fn the_text_starts_after_the_mark_at_every_scale() {
        assert_eq!(ColumnMetrics::for_dpi(96).text_offset(), 26);
        assert_eq!(ColumnMetrics::for_dpi(192).text_offset(), 52);
    }

    #[test]
    fn a_column_is_as_wide_as_its_widest_text() {
        let renderer = D2dRenderer::new().expect("init D2D");
        let formats = RowFormats::new(&renderer, 11.0).expect("formats");
        let metrics = ColumnMetrics::for_dpi(96);
        let segment = |text: &str| LabelSegment {
            provider: ProviderId::Claude,
            text: text.to_string(),
            is_stale: false,
            color: claudemonitor_core::models::IconColor::Green,
        };
        let width = |column: &[LabelSegment]| {
            column_width(&renderer, column, &formats, &metrics).expect("measure")
        };
        let (short, long) = (segment("8%"), segment("94% (4h 31m)"));
        assert!(width(std::slice::from_ref(&short)) < width(std::slice::from_ref(&long)));
        assert_eq!(width(&[short, long.clone()]), width(&[long]));
    }

    #[test]
    fn a_short_bar_takes_padding_first_and_font_size_last() {
        assert_eq!(fit_rows(2, 40, 96), (4, 11.0));
        assert_eq!(fit_rows(2, 32, 96), (1, 11.0));

        let (padding, font) = fit_rows(2, 24, 96);
        assert_eq!(padding, 0);
        assert!(
            font * TEXT_LINE_RATIO <= 12.01,
            "font {font} is taller than its row"
        );
    }
}
