//! Native Windows integration: DPI, theme, Direct2D/DirectWrite surfaces, tray, taskbar label, usage card.

pub mod bridge;
pub mod card_art;
pub mod chart_art;
mod chart_axis;
pub mod d2d;
pub mod dpi;
pub mod error;
pub mod label_art;
pub mod platform;
pub mod pointer;
pub mod taskbar;
pub mod tray;
pub mod tray_icon_art;
pub mod usage_card;
