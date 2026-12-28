//! Single-owner main-thread runtime driving `claudemonitor_core::state::reduce`.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use claudemonitor_core::config::Config;
use claudemonitor_core::models::ProviderId;
use claudemonitor_core::state::{AppState, Effect, Msg, reduce};
use claudemonitor_core::time::Clock;

use crate::inbox::{Inbox, InboxReceiver, Waker};
use crate::logging::log_reading;
use crate::timer::poll_deadlines;

/// Executes every [`Effect`] emitted by [`reduce`].
///
/// Production uses [`crate::live::LiveEffectExecutor`]; tests plug in a fake executor.
pub trait EffectExecutor {
    /// Execute one side effect emitted by the reducer.
    fn execute(&mut self, effect: Effect, state: &AppState, inbox: &Inbox);

    /// Notify the executor of the updated per-provider next-poll deadlines after a step.
    fn sync_deadlines(&mut self, _deadlines: &BTreeMap<ProviderId, DateTime<Utc>>) {}

    /// Notify the executor after a message has been reduced so live views (e.g. open Settings)
    /// can reflect state updates that don't emit a dedicated render effect.
    fn after_msg(&mut self, _state: &AppState, _inbox: &Inbox) {}
}

/// Main-thread application runtime owning [`AppState`], the [`EffectExecutor`], and the [`Inbox`].
pub struct AppRuntime<E: EffectExecutor> {
    state: AppState,
    executor: E,
    clock: Arc<dyn Clock>,
    inbox: Inbox,
    receiver: InboxReceiver,
    last_deadlines: BTreeMap<ProviderId, DateTime<Utc>>,
}

impl<E: EffectExecutor> AppRuntime<E> {
    /// Create a new runtime from initial `config`, `executor`, `clock`, and event-loop `waker`.
    pub fn new(config: Config, executor: E, clock: Arc<dyn Clock>, waker: Waker) -> Self {
        let (inbox, receiver) = Inbox::channel(waker);
        Self {
            state: AppState::new(config),
            executor,
            clock,
            inbox,
            receiver,
            last_deadlines: BTreeMap::new(),
        }
    }

    /// Create a runtime using a pre-constructed `(Inbox, InboxReceiver)` pair so callers
    /// can hand the [`Inbox`] to surfaces or timers before constructing `executor`.
    pub fn with_inbox(
        config: Config,
        executor: E,
        clock: Arc<dyn Clock>,
        inbox: Inbox,
        receiver: InboxReceiver,
    ) -> Self {
        Self {
            state: AppState::new(config),
            executor,
            clock,
            inbox,
            receiver,
            last_deadlines: BTreeMap::new(),
        }
    }

    /// Cloneable [`Inbox`] handle for posting messages from workers, timers, or UI callbacks.
    pub fn inbox(&self) -> Inbox {
        self.inbox.clone()
    }

    /// Borrow the current [`AppState`].
    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Borrow the [`EffectExecutor`].
    pub fn executor(&self) -> &E {
        &self.executor
    }

    /// Mutably borrow the [`EffectExecutor`].
    pub fn executor_mut(&mut self) -> &mut E {
        &mut self.executor
    }

    /// Return `(now_utc, local_hm)` from the runtime's clock.
    pub fn now(&self) -> (DateTime<Utc>, (u8, u8)) {
        (self.clock.now_utc(), self.clock.now_local_hm())
    }

    /// Return the most recently computed per-provider poll deadlines.
    pub fn last_deadlines(&self) -> &BTreeMap<ProviderId, DateTime<Utc>> {
        &self.last_deadlines
    }

    /// Reduce one [`Msg`], execute every emitted [`Effect`], and update poll deadlines.
    pub fn dispatch(&mut self, msg: Msg) -> Vec<Effect> {
        if let Msg::Fetched(ref reading) = msg {
            log_reading(reading);
        }

        let (now, local_hm) = self.now();
        let effects = reduce(&mut self.state, msg, now, local_hm);

        for effect in &effects {
            self.executor
                .execute(effect.clone(), &self.state, &self.inbox);
        }

        let deadlines = poll_deadlines(&self.state, now);
        if deadlines != self.last_deadlines {
            self.executor.sync_deadlines(&deadlines);
            self.last_deadlines = deadlines;
        }

        self.executor.after_msg(&self.state, &self.inbox);
        effects
    }

    /// Drain every queued message from the inbox and return all emitted effects in order.
    pub fn drain_inbox(&mut self) -> Vec<Effect> {
        let mut all_effects = Vec::new();
        while let Ok(msg) = self.receiver.try_recv() {
            all_effects.extend(self.dispatch(msg));
        }
        all_effects
    }
}
