//! Pictures of the usage card designs in the Card tab.
//!
//! The pictures are made by the same code as the real card, with the real readings.

use std::rc::Rc;

use claudemonitor_core::models::{CardDesign, ThemeMode, UsageCardView};
use claudemonitor_win::card_art::render_usage_card;
use claudemonitor_win::d2d::{BgraBitmap, D2dRenderer};
use claudemonitor_win::dpi::scale_for_dpi;
use claudemonitor_win::error::WinError;
use slint::{Image, Model, ModelRc, VecModel};

use crate::settings_bridge::bitmap_to_slint_image;
use crate::{CardDesignItem, SettingsWindow};

/// Space for a small picture in the list of designs, at 96 DPI.
const THUMBNAIL_SIZE: (i32, i32) = (92, 80);

/// The list of designs in the window. It keeps its rows, because a new row loses the pointer.
pub struct CardPicker {
    renderer: Option<D2dRenderer>,
    designs: Rc<VecModel<CardDesignItem>>,
}

impl CardPicker {
    /// Put the names of all designs into the window. The pictures come later.
    pub fn new(window: &SettingsWindow) -> Self {
        let items: Vec<CardDesignItem> = CardDesign::ALL.into_iter().map(item_of).collect();
        let designs = Rc::new(VecModel::from(items));
        window.set_card_designs(ModelRc::from(Rc::clone(&designs)));
        Self {
            renderer: None,
            designs,
        }
    }

    /// Draw every design with the data of `view`. A picture that cannot be drawn stays as it is.
    pub fn show_pictures(&mut self, view: &UsageCardView, dpi: u32, theme: ThemeMode) {
        if let Err(err) = self.draw_pictures(view, dpi, theme) {
            tracing::warn!(error = %err, "failed to draw the usage card designs");
        }
    }

    /// Draw every design and give its two pictures to the window.
    fn draw_pictures(
        &mut self,
        view: &UsageCardView,
        dpi: u32,
        theme: ThemeMode,
    ) -> Result<(), WinError> {
        let renderer = match self.renderer.take() {
            Some(renderer) => renderer,
            None => D2dRenderer::new()?,
        };
        let renderer = self.renderer.insert(renderer);
        for (row, design) in CardDesign::ALL.into_iter().enumerate() {
            let view = UsageCardView {
                design,
                ..view.clone()
            };
            let card = render_usage_card(renderer, &view, dpi, theme)?;
            let thumbnail = card.shrunk_to_fit(
                scale_for_dpi(THUMBNAIL_SIZE.0, dpi) as u32,
                scale_for_dpi(THUMBNAIL_SIZE.1, dpi) as u32,
            );
            let item = CardDesignItem {
                picture: to_image(&card),
                thumbnail: to_image(&thumbnail),
                ..item_of(design)
            };
            self.designs.set_row_data(row, item);
        }
        Ok(())
    }
}

/// Return the name and the description of a design, without pictures.
fn item_of(design: CardDesign) -> CardDesignItem {
    CardDesignItem {
        name: design.label().into(),
        description: design.description().into(),
        ..CardDesignItem::default()
    }
}

/// Convert a drawn card for the window.
fn to_image(bitmap: &BgraBitmap) -> Image {
    bitmap_to_slint_image(&bitmap.to_rgba_straight())
}
