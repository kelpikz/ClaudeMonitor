//! Direct2D/DirectWrite renderer for the usage card above the taskbar.
//!
//! The user chooses one of the designs in [`CardDesign`]. Each design has its own module
//! that measures and draws the content. This module draws the card itself.

mod boxes;
mod canvas;
mod numbers;
mod slim_bars;

use claudemonitor_core::models::{CardDesign, ThemeMode, UsageCardView};
use windows::Win32::Graphics::Direct2D::D2D1_ROUNDED_RECT;

use crate::card_art::canvas::{BASE_CARD_WIDTH, CardCanvas, edges, palette_for};
use crate::d2d::{BgraBitmap, D2dRenderer};
use crate::dpi::scale_for_dpi;
use crate::error::WinError;

/// Return the design to draw. All designs share the card that has no providers.
const fn design_to_draw(view: &UsageCardView) -> CardDesign {
    if view.providers.is_empty() {
        CardDesign::Boxes
    } else {
        view.design
    }
}

/// Measure the exact physical `(width, height)` required to render `view` at `dpi`.
pub fn measure_usage_card(view: &UsageCardView, dpi: u32) -> (u32, u32) {
    let width = scale_for_dpi(BASE_CARD_WIDTH, dpi).max(240) as u32;
    let height = match design_to_draw(view) {
        CardDesign::Boxes => boxes::height(&view.providers, dpi),
        CardDesign::SlimBars => scale_for_dpi(slim_bars::base_height(&view.providers), dpi),
        CardDesign::Numbers => scale_for_dpi(numbers::base_height(&view.providers), dpi),
    };
    (width, height as u32)
}

/// Render `view` into a premultiplied BGRA Fluent card bitmap at `dpi` and `theme`.
pub fn render_usage_card(
    renderer: &D2dRenderer,
    view: &UsageCardView,
    dpi: u32,
    theme: ThemeMode,
) -> Result<BgraBitmap, WinError> {
    let (width, height) = measure_usage_card(view, dpi);
    renderer.render_bgra(width, height, |rt, d2d| {
        let canvas = CardCanvas {
            rt,
            d2d,
            dpi,
            theme,
            palette: palette_for(theme),
        };
        draw_card_frame(&canvas, width as f32, height as f32)?;
        match design_to_draw(view) {
            CardDesign::Boxes => boxes::draw(&canvas, &view.providers, width as f32, height as f32),
            CardDesign::SlimBars => slim_bars::draw(&canvas, &view.providers, width as f32),
            CardDesign::Numbers => numbers::draw(&canvas, &view.providers, width as f32),
        }
    })
}

/// Draw the background and the border of the card.
fn draw_card_frame(canvas: &CardCanvas<'_>, width: f32, height: f32) -> Result<(), WinError> {
    let (rt, d2d) = (canvas.rt, canvas.d2d);
    let outline = D2D1_ROUNDED_RECT {
        rect: edges(0.5, 0.5, width - 0.5, height - 0.5),
        radiusX: canvas.px(10.0),
        radiusY: canvas.px(10.0),
    };
    let background = d2d.solid_brush(rt, canvas.palette.card_bg, 0.98)?;
    let border = d2d.solid_brush(rt, canvas.palette.card_border, 1.0)?;
    unsafe {
        rt.FillRoundedRectangle(&outline, &background);
        rt.DrawRoundedRectangle(&outline, &border, canvas.px(1.0).max(1.0), None);
    }
    Ok(())
}
