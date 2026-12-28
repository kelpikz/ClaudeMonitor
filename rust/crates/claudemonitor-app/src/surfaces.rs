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

/// Where the usage card is between closed and shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardPhase {
    Closed,
    /// The user asked for the card and its first drawing has not come yet.
    Opening,
    Open,
}

/// What to do with a new drawing of the usage card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardRender {
    /// Open the card at the cursor and give it the focus.
    Show,
    /// Draw into the open card and leave its place and the focus alone.
    Update,
    /// The card was closed after this drawing was asked for.
    Skip,
}

/// Decides what a click on the tray icon and a new drawing do to the usage card.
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
                self.phase.set(CardPhase::Opening);
                Some(Msg::OpenCard)
            }
            CardPhase::Opening | CardPhase::Open => {
                self.phase.set(CardPhase::Closed);
                Some(Msg::CloseCard)
            }
        }
    }

    /// Decide what a new drawing does. A first drawing counts as shown from now on.
    pub fn on_render(&self) -> CardRender {
        match self.phase.get() {
            CardPhase::Closed => CardRender::Skip,
            CardPhase::Opening => {
                self.phase.set(CardPhase::Open);
                CardRender::Show
            }
            CardPhase::Open => CardRender::Update,
        }
    }

    /// The card was dismissed or could not be shown.
    pub fn on_closed(&self) {
        self.phase.set(CardPhase::Closed);
    }

    /// Return whether the card is on the screen.
    pub fn is_open(&self) -> bool {
        self.phase.get() == CardPhase::Open
    }
}
