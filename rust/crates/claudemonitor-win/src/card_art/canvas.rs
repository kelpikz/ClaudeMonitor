//! Colors and drawing helpers that all designs of the usage card share.

use chrono::{DateTime, Local, Utc};
use claudemonitor_core::models::{Forecast, IconColor, ProviderId, ProviderView, ThemeMode};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{D2D1_ROUNDED_RECT, ID2D1RenderTarget};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_WORD_WRAPPING_WRAP, IDWriteTextFormat,
};

use crate::d2d::D2dRenderer;
use crate::dpi::{scale_f32_for_dpi, scale_for_dpi};
use crate::error::WinError;
use crate::label_art::provider_glyph_rgb;
use crate::tray_icon_art::status_tile_rgb;

/// Card width at 96 DPI. It is the same for every design.
pub(super) const BASE_CARD_WIDTH: i32 = 344;
/// Space between the card edge and the content at 96 DPI.
pub(super) const BASE_OUTER_PAD: i32 = 14;
const BASE_BANNER_TEXT_INSET: i32 = 6;
const BASE_BANNER_FONT_SIZE: f32 = 10.5;
/// Height of a banner with one line of text, and of each line after it.
const BASE_BANNER_HEIGHT: i32 = 22;
const BASE_BANNER_LINE_HEIGHT: i32 = 14;
/// How many characters surely fit on one banner line, with room left for a word break.
const BANNER_CHARS_PER_LINE: usize = 38;
/// Space between the provider mark and the provider name.
const NAME_GAP: f32 = 6.0;
/// Space that a provider name gets.
const NAME_WIDTH: f32 = 90.0;

pub(super) type Rgb = (u8, u8, u8);

/// Theme color palette for the usage card flyout.
pub(super) struct CardPalette {
    pub(super) card_bg: Rgb,
    pub(super) card_border: Rgb,
    pub(super) block_bg: Rgb,
    pub(super) block_border: Rgb,
    pub(super) fg: Rgb,
    pub(super) muted: Rgb,
    pub(super) track_bg: Rgb,
    pub(super) limiting_bg: Rgb,
    pub(super) limiting_fg: Rgb,
    pub(super) banner_bg: Rgb,
    pub(super) banner_fg: Rgb,
    good_text: Rgb,
    warning_text: Rgb,
    bad_text: Rgb,
}

/// Return the card colors for this theme.
pub(super) const fn palette_for(theme: ThemeMode) -> CardPalette {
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
            good_text: (95, 212, 122),
            warning_text: (255, 198, 92),
            bad_text: (255, 138, 128),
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
            good_text: (28, 124, 51),
            warning_text: (138, 90, 0),
            bad_text: (179, 38, 30),
        },
    }
}

impl CardPalette {
    /// Return the text color for a limit with this percentage left.
    pub(super) const fn remaining_text(&self, remaining_pct: u8) -> Rgb {
        match bar_color_for_remaining(remaining_pct) {
            IconColor::Red => self.bad_text,
            IconColor::Amber => self.warning_text,
            _ => self.good_text,
        }
    }
}

/// Font size, weight, and alignment of one line of text. The size is at 96 DPI.
#[derive(Clone, Copy)]
pub(super) struct TextStyle {
    pub(super) size: f32,
    pub(super) weight: DWRITE_FONT_WEIGHT,
    pub(super) align: DWRITE_TEXT_ALIGNMENT,
}

impl TextStyle {
    /// Return a style with the normal weight.
    pub(super) const fn regular(size: f32, align: DWRITE_TEXT_ALIGNMENT) -> Self {
        Self {
            size,
            weight: DWRITE_FONT_WEIGHT_REGULAR,
            align,
        }
    }

    /// Return a style with the semi-bold weight.
    pub(super) const fn semi_bold(size: f32, align: DWRITE_TEXT_ALIGNMENT) -> Self {
        Self {
            size,
            weight: DWRITE_FONT_WEIGHT_SEMI_BOLD,
            align,
        }
    }

    /// Create the text format for this style. The text is in the middle of its row.
    pub(super) fn format(self, d2d: &D2dRenderer, dpi: u32) -> Result<IDWriteTextFormat, WinError> {
        d2d.ui_text_format(
            scale_f32_for_dpi(self.size, dpi),
            self.weight,
            self.align,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        )
    }
}

/// Build a rectangle from its four edges.
pub(super) const fn edges(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}

/// The surface that a card design draws on, with the scale and the colors to use.
pub(super) struct CardCanvas<'a> {
    pub(super) rt: &'a ID2D1RenderTarget,
    pub(super) d2d: &'a D2dRenderer,
    pub(super) dpi: u32,
    pub(super) theme: ThemeMode,
    pub(super) palette: CardPalette,
}

impl CardCanvas<'_> {
    /// Convert a length at 96 DPI to physical pixels.
    pub(super) fn px(&self, length: f32) -> f32 {
        scale_f32_for_dpi(length, self.dpi)
    }

    /// Draw one line of text in the vertical middle of `rect`.
    pub(super) fn text(
        &self,
        text: &str,
        style: TextStyle,
        rect: D2D_RECT_F,
        color: Rgb,
    ) -> Result<(), WinError> {
        let format = style.format(self.d2d, self.dpi)?;
        let brush = self.d2d.solid_brush(self.rt, color, 1.0)?;
        self.d2d.draw_text(self.rt, text, &format, rect, &brush);
        Ok(())
    }

    /// Fill a rectangle that has round corners. `radius` is in physical pixels.
    pub(super) fn fill_rounded(
        &self,
        rect: D2D_RECT_F,
        radius: f32,
        color: Rgb,
    ) -> Result<(), WinError> {
        let brush = self.d2d.solid_brush(self.rt, color, 1.0)?;
        let rounded = D2D1_ROUNDED_RECT {
            rect,
            radiusX: radius,
            radiusY: radius,
        };
        unsafe { self.rt.FillRoundedRectangle(&rounded, &brush) };
        Ok(())
    }

    /// Draw a sharp horizontal line that is one pixel high at 96 DPI.
    pub(super) fn divider(&self, left: f32, right: f32, top: f32) -> Result<(), WinError> {
        let brush = self
            .d2d
            .solid_brush(self.rt, self.palette.block_border, 1.0)?;
        let top = top.round();
        let height = self.px(1.0).round().max(1.0);
        unsafe {
            self.rt
                .FillRectangle(&edges(left, top, right, top + height), &brush);
        }
        Ok(())
    }

    /// Draw the mark and the name of a provider in a row. Return the left edge of the name.
    pub(super) fn provider_name(
        &self,
        provider: ProviderId,
        left: f32,
        top: f32,
        row_height: f32,
    ) -> Result<f32, WinError> {
        let glyph_size = scale_for_dpi(14, self.dpi).max(12) as u32;
        self.d2d.draw_provider_glyph(
            self.rt,
            provider,
            left,
            top + (row_height - glyph_size as f32) * 0.5,
            glyph_size,
            provider_glyph_rgb(provider, self.theme),
            1.0,
        )?;
        let name_left = left + glyph_size as f32 + self.px(NAME_GAP);
        self.text(
            provider.label(),
            TextStyle::semi_bold(13.0, DWRITE_TEXT_ALIGNMENT_LEADING),
            edges(
                name_left,
                top,
                name_left + self.px(NAME_WIDTH),
                top + row_height,
            ),
            self.palette.fg,
        )?;
        Ok(name_left)
    }

    /// Draw a bar that is as long as the amount left. Without a value, only the track is shown.
    pub(super) fn bar(&self, remaining_pct: Option<u8>, track: D2D_RECT_F) -> Result<(), WinError> {
        let radius = (track.bottom - track.top) * 0.5;
        self.fill_rounded(track, radius, self.palette.track_bg)?;

        let remaining = remaining_pct.unwrap_or(0).min(100);
        let length = (track.right - track.left) * f32::from(remaining) / 100.0;
        if length < 1.0 {
            return Ok(());
        }
        let filled = D2D_RECT_F {
            right: (track.left + length).min(track.right),
            ..track
        };
        let color = status_tile_rgb(bar_color_for_remaining(remaining));
        self.fill_rounded(filled, radius, color)
    }

    /// Draw the red box with the error of a provider. Return its height in physical pixels.
    pub(super) fn banner(
        &self,
        text: &str,
        left: f32,
        right: f32,
        top: f32,
    ) -> Result<f32, WinError> {
        let height = self.px(banner_height(text) as f32);
        let inset = self.px(BASE_BANNER_TEXT_INSET as f32);
        self.fill_rounded(
            edges(left, top, right, top + height),
            self.px(4.0),
            self.palette.banner_bg,
        )?;
        let brush = self.d2d.solid_brush(self.rt, self.palette.banner_fg, 1.0)?;
        self.d2d.draw_text(
            self.rt,
            text,
            &banner_text_format(self.d2d, self.dpi)?,
            edges(left + inset, top, right - inset, top + height),
            &brush,
        );
        Ok(height)
    }
}

/// Return the forecast of a provider in words.
pub(super) fn forecast_text(forecast: &Forecast) -> &str {
    match forecast {
        Forecast::EmptyAt { label, .. } => label,
        Forecast::LastsUntilReset => "Lasts until reset",
        Forecast::Unavailable => "Forecast unavailable",
    }
}

/// Return the space at 96 DPI that the banner of a provider and its gap use, or 0.
pub(super) fn banner_space(provider: &ProviderView, gap: i32) -> i32 {
    banner_text(provider).map_or(0, |text| banner_height(&text) + gap)
}

/// Return the error or Retry-After sentence for a provider block, with the time in local time.
pub(super) fn banner_text(provider: &ProviderView) -> Option<String> {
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
pub(super) fn banner_height(text: &str) -> i32 {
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

/// Check that one line of text is not cut in a place with this width at 96 DPI.
#[cfg(test)]
pub(super) fn assert_text_fits(text: &str, style: TextStyle, width: f32) {
    let d2d = D2dRenderer::new().expect("init D2D");
    for dpi in [96u32, 120, 144, 192] {
        let format = style.format(&d2d, dpi).expect("text format");
        let (text_width, _) = d2d
            .measure_text(text, &format, 4096.0, 4096.0)
            .expect("measure text");
        let available = scale_f32_for_dpi(width, dpi);
        assert!(
            text_width <= available,
            "{text:?} needs {text_width} px, not {available}, at {dpi} DPI"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use claudemonitor_core::models::{AllowanceKind, WindowView};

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
        // The banner in the Boxes design is the narrowest one.
        let box_pad = crate::card_art::boxes::BASE_BLOCK_PAD;
        let inner_width = BASE_CARD_WIDTH - 2 * (BASE_OUTER_PAD + box_pad + BASE_BANNER_TEXT_INSET);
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
