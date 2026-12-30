//! Small decisions about the native surfaces, kept apart from Win32 so tests can reach them.

use std::cell::Cell;

use claudemonitor_core::models::{SurfaceFailureReason, SurfaceId};
use claudemonitor_core::state::Msg;

/// Remembers whether a surface failed, so a later good draw can report that it recovered.
pub struct SurfaceHealth {
    surface: SurfaceId,
    failed: Cell<bool>,
}

impl SurfaceHealth {
    /// Start with a surface that has not failed.
    pub fn new(surface: SurfaceId) -> Self {
        Self {
            surface,
            failed: Cell::new(false),
        }
    }

    /// Record a failure and return the message that reports it.
    pub fn on_failed(&self, reason: SurfaceFailureReason) -> Msg {
        self.failed.set(true);
        Msg::SurfaceFailed {
            surface: self.surface,
            reason,
        }
    }

    /// Record a good draw. Returns a message only when the surface had failed before.
    ///
    /// `failure_shown` says whether the application state still holds a failure.
    pub fn on_drawn(&self, failure_shown: bool) -> Option<Msg> {
        (self.failed.replace(false) || failure_shown).then_some(Msg::SurfaceRecovered(self.surface))
    }
}

/// What the user did to open the usage card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardOpener {
    /// A click on the tray icon. The card stays open until it is dismissed.
    TrayClick,
    /// A click on the taskbar label. The card stays open until it is dismissed.
    LabelClick,
    /// The pointer rests on the taskbar label. The card closes when the pointer leaves.
    Hover,
}

/// Where the usage card is between closed and shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardPhase {
    Closed,
    /// The user asked for the card and its first drawing has not come yet.
    Opening(CardOpener),
    Open(CardOpener),
}

/// What to do with a new drawing of the usage card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardRender {
    /// Open the card at the cursor and give it the focus.
    Show,
    /// Open the card above the taskbar label and give it the focus.
    ShowAboveLabel,
    /// Open the card above the taskbar label and leave the focus where it is.
    Preview,
    /// Draw into the open card and leave its place and the focus alone.
    Update,
    /// The card was closed after this drawing was asked for.
    Skip,
}

/// Decides what a click on the tray icon, a click or a hover on the taskbar label, and a new
/// drawing do to the usage card.
pub struct CardToggle {
    phase: Cell<CardPhase>,
}

impl Default for CardToggle {
    fn default() -> Self {
        Self {
            phase: Cell::new(CardPhase::Closed),
        }
    }
}

impl CardToggle {
    /// Handle a left click on the tray icon.
    ///
    /// Pressing the mouse button already closes an open card, because the card loses the
    /// focus. `recently_dismissed` tells that this click did so, and then it must not open
    /// the card again.
    pub fn on_click(&self, recently_dismissed: bool) -> Option<Msg> {
        match self.phase.get() {
            CardPhase::Closed if recently_dismissed => None,
            CardPhase::Closed => {
                self.phase.set(CardPhase::Opening(CardOpener::TrayClick));
                Some(Msg::OpenCard)
            }
            CardPhase::Opening(_) | CardPhase::Open(_) => {
                self.phase.set(CardPhase::Closed);
                Some(Msg::CloseCard)
            }
        }
    }

    /// Handle a left click on the taskbar label.
    ///
    /// The hover has mostly opened the card already. Then the click keeps it open. Any other
    /// open card closes. A press on the label does not move the focus, so it does not dismiss
    /// the card as a press on the tray icon does.
    pub fn on_label_click(&self) -> Option<Msg> {
        match self.phase.get() {
            CardPhase::Closed
            | CardPhase::Opening(CardOpener::Hover)
            | CardPhase::Open(CardOpener::Hover) => {
                self.phase.set(CardPhase::Opening(CardOpener::LabelClick));
                Some(Msg::OpenCard)
            }
            CardPhase::Opening(_) | CardPhase::Open(_) => {
                self.phase.set(CardPhase::Closed);
                Some(Msg::CloseCard)
            }
        }
    }

    /// The pointer rests on the taskbar label. A card that is already open stays as it is.
    pub fn on_hover_start(&self) -> Option<Msg> {
        if self.phase.get() != CardPhase::Closed {
            return None;
        }
        self.phase.set(CardPhase::Opening(CardOpener::Hover));
        Some(Msg::OpenCard)
    }

    /// The pointer left the taskbar label. Only a card that the hover opened closes.
    pub fn on_hover_end(&self) -> Option<Msg> {
        match self.phase.get() {
            CardPhase::Opening(CardOpener::Hover) | CardPhase::Open(CardOpener::Hover) => {
                self.phase.set(CardPhase::Closed);
                Some(Msg::CloseCard)
            }
            _ => None,
        }
    }

    /// Decide what a new drawing does. A first drawing counts as shown from now on.
    ///
    /// The messages of several clicks and hovers can wait together. An older one then uses
    /// the newest phase, and a close between them hides the card again. So an open card that
    /// is not `card_visible` is shown once more.
    pub fn on_render(&self, card_visible: bool) -> CardRender {
        match self.phase.get() {
            CardPhase::Closed => CardRender::Skip,
            CardPhase::Open(_) if card_visible => CardRender::Update,
            CardPhase::Opening(opener) | CardPhase::Open(opener) => {
                self.phase.set(CardPhase::Open(opener));
                match opener {
                    CardOpener::TrayClick => CardRender::Show,
                    CardOpener::LabelClick => CardRender::ShowAboveLabel,
                    CardOpener::Hover => CardRender::Preview,
                }
            }
        }
    }

    /// The card was dismissed or could not be shown.
    pub fn on_closed(&self) {
        self.phase.set(CardPhase::Closed);
    }

    /// Return whether the card is on the screen.
    pub fn is_open(&self) -> bool {
        matches!(self.phase.get(), CardPhase::Open(_))
    }
}
