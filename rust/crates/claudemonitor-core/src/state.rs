//! Single-owner application state and pure message reducer emitting typed effects.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Timelike, Utc};

use crate::cli_command::format_command_line;
use crate::config::Config;
use crate::models::{
    AllowanceFilter, AllowanceObservation, AllowanceReport, CliReply, EffortLevel,
    LocalUsageReport, NotificationEvent, NudgeReason, ProviderId, ProviderView, Reading,
    SurfaceFailureReason, SurfaceId, TaskbarLabelView, TrayView, UsageCardView,
};
use crate::notifications::NotificationTracker;
use crate::nudge::NudgeStateMachine;
use crate::scheduler::PollScheduler;
use crate::time::RunEndedAt;
use crate::view::{
    ProviderViewContext, build_loading_provider_view, build_provider_view,
    build_taskbar_label_view, build_tray_view, build_usage_card_view, clean_reading,
    headline_window,
};
use crate::wording::NO_PROVIDER_TOOLTIP;
pub use crate::wording::{ManualRunPhase, ManualRunState, format_manual_run_text};

/// Every input event handled by the pure application reducer.
#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Tick,
    Due(ProviderId),
    StaleCheck,
    Fetched(Reading),
    NudgeFinished {
        provider: ProviderId,
        manual: bool,
        reply: CliReply,
        finished_at: DateTime<Utc>,
    },
    UserRefresh,
    ManualRunRequested {
        provider: ProviderId,
        model: String,
        effort: EffortLevel,
        /// MCP servers in the user's Codex config, which the command switches off.
        /// Ignored for Claude.
        mcp_servers: Vec<String>,
    },
    CopyCommandRequested {
        provider: ProviderId,
        model: String,
        effort: EffortLevel,
        /// MCP servers in the user's Codex config, which the command switches off.
        /// Ignored for Claude.
        mcp_servers: Vec<String>,
    },
    OpenCard,
    CloseCard,
    OpenSettings {
        initial_tab: Option<usize>,
    },
    SettingsApplied(Box<Config>),
    ToggleTaskbar,
    SurfaceFailed {
        surface: SurfaceId,
        reason: SurfaceFailureReason,
    },
    /// A surface was drawn without an error. Safe to send after every successful draw:
    /// it does nothing unless that surface had failed.
    SurfaceRecovered(SurfaceId),
    TaskbarChanged,
    AllowanceLoaded(AllowanceReport),
    AllowanceFilterChanged(AllowanceFilter),
    TabOpened,
    LocalUsageLoaded(LocalUsageReport),
    Quit,
}

/// Every side effect emitted by the pure reducer for the shell/runtime to execute.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    StartFetch(ProviderId),
    StartNudge {
        provider: ProviderId,
        reason: Option<NudgeReason>,
        manual: bool,
        model: String,
        effort: EffortLevel,
    },
    SaveHistory(AllowanceObservation),
    SaveConfig(Box<Config>),
    CopyToClipboard(String),
    RenderTray(TrayView),
    RenderTaskbar(TaskbarLabelView),
    RenderUsageCard(UsageCardView),
    OpenSettingsDialog(Option<usize>),
    Notify(NotificationEvent),
    LoadAllowanceHistory(AllowanceFilter),
    StartLogScan,
    Shutdown,
}

/// Complete, single-owner application state.
#[derive(Debug, Clone)]
pub struct AppState {
    pub config: Config,
    pub scheduler: PollScheduler,
    pub nudgers: BTreeMap<ProviderId, NudgeStateMachine>,
    pub notifications: NotificationTracker,
    pub latest_readings: BTreeMap<ProviderId, Reading>,
    pub last_good_readings: BTreeMap<ProviderId, Reading>,
    pub manual_runs: BTreeMap<ProviderId, ManualRunState>,
    /// Providers that need a fresh fetch as soon as their running nudge or fetch ends.
    pub refetch_pending: BTreeSet<ProviderId>,
    pub card_open: bool,
    pub surface_failures: HashMap<SurfaceId, SurfaceFailureReason>,
    pub allowance_filter: AllowanceFilter,
    pub allowance_report: Option<AllowanceReport>,
    pub local_usage_report: Option<LocalUsageReport>,
    pub shutting_down: bool,
}

impl AppState {
    /// Initialize application state from a loaded configuration.
    pub fn new(mut config: Config) -> Self {
        config.sanitize();
        let scheduler = PollScheduler::new(config.polling.interval_seconds);
        let mut nudgers = BTreeMap::new();
        let mut manual_runs = BTreeMap::new();
        for provider in ProviderId::ALL {
            nudgers.insert(provider, NudgeStateMachine::new());
            manual_runs.insert(provider, ManualRunState::default());
        }
        Self {
            config,
            scheduler,
            nudgers,
            notifications: NotificationTracker::new(),
            latest_readings: BTreeMap::new(),
            last_good_readings: BTreeMap::new(),
            manual_runs,
            refetch_pending: BTreeSet::new(),
            card_open: false,
            surface_failures: HashMap::new(),
            allowance_filter: AllowanceFilter::default(),
            allowance_report: None,
            local_usage_report: None,
            shutting_down: false,
        }
    }

    /// Return the current formatted manual-run output box text for `provider` (empty when idle).
    pub fn manual_run_text(&self, provider: ProviderId) -> String {
        self.manual_runs
            .get(&provider)
            .map(|state| format_manual_run_text(provider, state))
            .unwrap_or_default()
    }

    /// Return whether the taskbar surface has no active failure.
    pub fn taskbar_healthy(&self) -> bool {
        !self.surface_failures.contains_key(&SurfaceId::TaskbarLabel)
    }

    /// Return whether a CLI run, automatic or manual, is in flight for `provider`.
    fn nudge_in_flight(&self, provider: ProviderId) -> bool {
        self.nudgers
            .get(&provider)
            .is_some_and(NudgeStateMachine::is_in_flight)
    }

    /// Build the [`ProviderView`] for one provider at `(now, local_hm)`.
    pub fn provider_view(
        &self,
        provider: ProviderId,
        now: DateTime<Utc>,
        local_hm: (u8, u8),
    ) -> ProviderView {
        let Some(latest) = self.latest_readings.get(&provider) else {
            return build_loading_provider_view(provider, now);
        };
        let nudger = self
            .nudgers
            .get(&provider)
            .expect("all providers initialized");
        let retry_after_at = self.scheduler.get(provider).retry_after_until();
        build_provider_view(
            latest,
            ProviderViewContext {
                config: &self.config,
                last_good: self.last_good_readings.get(&provider),
                refresh_exhausted: nudger.is_exhausted(),
                retry_after_at,
                now,
                local_offset_minutes: infer_local_offset_minutes(now, local_hm),
            },
        )
    }

    /// Build [`ProviderView`]s for all currently enabled providers.
    pub fn enabled_views(&self, now: DateTime<Utc>, local_hm: (u8, u8)) -> Vec<ProviderView> {
        ProviderId::ALL
            .into_iter()
            .filter(|&p| self.config.provider(p).enabled)
            .map(|p| self.provider_view(p, now, local_hm))
            .collect()
    }

    /// Return the tracked providers that the taskbar label shows, in the user's order.
    ///
    /// A provider without values is not in the label.
    pub fn taskbar_providers(&self) -> Vec<ProviderId> {
        let mut providers = self.config.taskbar.visible_providers();
        providers.retain(|&provider| self.config.provider(provider).enabled);
        providers
    }

    /// Build the current [`TrayView`].
    pub fn tray_view(&self, now: DateTime<Utc>, local_hm: (u8, u8)) -> TrayView {
        let views = self.enabled_views(now, local_hm);
        build_tray_view(&views, &self.surface_failures)
    }

    /// Build the current [`TaskbarLabelView`] (empty when taskbar disabled or no provider shown).
    pub fn taskbar_label_view(&self, now: DateTime<Utc>, local_hm: (u8, u8)) -> TaskbarLabelView {
        if !self.config.taskbar.enabled {
            return TaskbarLabelView {
                segments: Vec::new(),
                tooltip: NO_PROVIDER_TOOLTIP.to_string(),
            };
        }
        let views: Vec<ProviderView> = self
            .taskbar_providers()
            .into_iter()
            .map(|provider| self.provider_view(provider, now, local_hm))
            .collect();
        build_taskbar_label_view(&views)
    }

    /// Build the current [`UsageCardView`].
    pub fn usage_card_view(&self, now: DateTime<Utc>, local_hm: (u8, u8)) -> UsageCardView {
        let views = self.enabled_views(now, local_hm);
        build_usage_card_view(views, self.config.card.design, now)
    }
}

/// Pure reducer advancing [`AppState`] on one [`Msg`] and returning typed [`Effect`]s.
pub fn reduce(
    state: &mut AppState,
    msg: Msg,
    now: DateTime<Utc>,
    local_hm: (u8, u8),
) -> Vec<Effect> {
    if state.shutting_down && !matches!(msg, Msg::Quit) {
        return Vec::new();
    }

    let mut effects = Vec::new();

    match msg {
        Msg::Tick => {
            let due = state
                .scheduler
                .due_providers(|p| state.config.provider(p).enabled, now);
            for provider in due {
                start_scheduled_fetch(state, provider, &mut effects);
            }
            push_surface_renders(state, now, local_hm, &mut effects);
        }

        Msg::Due(provider) => {
            if state.config.provider(provider).enabled {
                start_scheduled_fetch(state, provider, &mut effects);
            }
        }

        Msg::StaleCheck => {
            push_surface_renders(state, now, local_hm, &mut effects);
        }

        Msg::Fetched(raw_reading) => {
            let cleaned = clean_reading(&raw_reading);
            let provider = cleaned.provider;

            state.latest_readings.insert(provider, cleaned.clone());
            if cleaned.error.is_none() && headline_window(&cleaned).is_some() {
                state.last_good_readings.insert(provider, cleaned.clone());
            }

            let waited_seconds = state.scheduler.get_mut(provider).on_reading(&cleaned, now);
            effects.push(Effect::SaveHistory(AllowanceObservation {
                provider,
                observed_at: cleaned.observed_at,
                poll_interval_seconds: waited_seconds,
                five_hour: cleaned.five_hour.clone(),
                seven_day: cleaned.seven_day.clone(),
                fetch_error: cleaned.error,
            }));

            // A fetch that started before the last CLI run ended says nothing about that run.
            let is_outdated = state.refetch_pending.contains(&provider);
            let provider_cfg = state.config.provider(provider).clone();
            if provider_cfg.enabled {
                let notifications =
                    state
                        .notifications
                        .check(&cleaned, &state.config.alerts, local_hm);
                effects.extend(notifications.into_iter().map(Effect::Notify));
            }
            if provider_cfg.enabled && !is_outdated {
                let nudger = state
                    .nudgers
                    .get_mut(&provider)
                    .expect("all providers initialized");
                if let Some(reason) = nudger.evaluate(&cleaned, &provider_cfg, now) {
                    effects.push(Effect::StartNudge {
                        provider,
                        reason: Some(reason),
                        manual: false,
                        model: provider_cfg.model.trim().to_string(),
                        effort: provider_cfg.effort,
                    });
                }
            }
            if is_outdated && !state.nudge_in_flight(provider) {
                start_requested_fetch(state, provider, now, &mut effects);
            }

            push_surface_renders(state, now, local_hm, &mut effects);
        }

        Msg::NudgeFinished {
            provider,
            manual,
            reply,
            finished_at,
        } => {
            let nudger = state
                .nudgers
                .get_mut(&provider)
                .expect("all providers initialized");
            nudger.on_nudge_finished(manual, reply.succeeded, RunEndedAt(finished_at));

            if manual && let Some(run_state) = state.manual_runs.get_mut(&provider) {
                run_state.phase = ManualRunPhase::Finished;
                run_state.reply = Some(reply.clone());
            }

            fetch_after_nudge(state, provider, reply.succeeded, now, &mut effects);

            push_surface_renders(state, now, local_hm, &mut effects);
        }

        Msg::UserRefresh => {
            for provider in ProviderId::ALL {
                start_requested_fetch(state, provider, now, &mut effects);
            }
        }

        Msg::ManualRunRequested {
            provider,
            model,
            effort,
            mcp_servers,
        } => {
            let already_running = state
                .manual_runs
                .get(&provider)
                .is_some_and(|s| s.phase == ManualRunPhase::Running);
            if already_running {
                return effects;
            }
            let nudger = state
                .nudgers
                .get_mut(&provider)
                .expect("all providers initialized");
            if !nudger.try_start_manual() {
                return effects;
            }

            let trimmed_model = model.trim().to_string();
            let command = format_command_line(provider, &trimmed_model, effort, &mcp_servers);
            state.manual_runs.insert(
                provider,
                ManualRunState {
                    phase: ManualRunPhase::Running,
                    command,
                    reply: None,
                },
            );
            effects.push(Effect::StartNudge {
                provider,
                reason: None,
                manual: true,
                model: trimmed_model,
                effort,
            });
        }

        Msg::CopyCommandRequested {
            provider,
            model,
            effort,
            mcp_servers,
        } => {
            let trimmed_model = model.trim();
            let command = format_command_line(provider, trimmed_model, effort, &mcp_servers);
            if let Some(run_state) = state.manual_runs.get_mut(&provider)
                && run_state.phase != ManualRunPhase::Running
            {
                *run_state = ManualRunState {
                    phase: ManualRunPhase::Copied,
                    command: command.clone(),
                    reply: None,
                };
            }
            effects.push(Effect::CopyToClipboard(command));
        }

        Msg::OpenCard => {
            state.card_open = true;
            effects.push(Effect::RenderUsageCard(
                state.usage_card_view(now, local_hm),
            ));
        }

        Msg::CloseCard => {
            state.card_open = false;
        }

        Msg::OpenSettings { initial_tab } => {
            effects.push(Effect::OpenSettingsDialog(initial_tab));
        }

        Msg::SettingsApplied(mut new_config) => {
            new_config.sanitize();
            let old_interval = state.config.polling.interval_seconds;
            let newly_enabled: Vec<ProviderId> = ProviderId::ALL
                .into_iter()
                .filter(|&p| !state.config.provider(p).enabled && new_config.provider(p).enabled)
                .collect();

            if new_config.polling.interval_seconds != old_interval {
                state
                    .scheduler
                    .set_baseline(new_config.polling.interval_seconds, now);
            }
            for provider in ProviderId::ALL {
                if !new_config.provider(provider).enabled {
                    state.refetch_pending.remove(&provider);
                    state.notifications.forget(provider);
                }
            }
            state.surface_failures.remove(&SurfaceId::TaskbarLabel);
            state.config = Config::clone(&new_config);
            effects.push(Effect::SaveConfig(new_config));

            for provider in newly_enabled {
                start_requested_fetch(state, provider, now, &mut effects);
            }

            push_surface_renders(state, now, local_hm, &mut effects);
        }

        Msg::ToggleTaskbar => {
            state.config.taskbar.enabled = !state.config.taskbar.enabled;
            state.surface_failures.remove(&SurfaceId::TaskbarLabel);
            effects.push(Effect::SaveConfig(Box::new(state.config.clone())));
            effects.push(Effect::RenderTaskbar(
                state.taskbar_label_view(now, local_hm),
            ));
            effects.push(Effect::RenderTray(state.tray_view(now, local_hm)));
        }

        Msg::SurfaceFailed { surface, reason } => {
            state.surface_failures.insert(surface, reason);
            effects.push(Effect::RenderTray(state.tray_view(now, local_hm)));
        }

        Msg::SurfaceRecovered(surface) => {
            if state.surface_failures.remove(&surface).is_some() {
                push_surface_renders(state, now, local_hm, &mut effects);
            }
        }

        Msg::TaskbarChanged => {
            state.surface_failures.remove(&SurfaceId::TaskbarLabel);
            effects.push(Effect::RenderTaskbar(
                state.taskbar_label_view(now, local_hm),
            ));
            effects.push(Effect::RenderTray(state.tray_view(now, local_hm)));
        }

        Msg::AllowanceLoaded(report) => {
            // A slow load for a filter the user has left must not replace the chart.
            if report.filter == state.allowance_filter {
                state.allowance_report = Some(report);
            }
        }

        Msg::AllowanceFilterChanged(filter) => {
            state.allowance_filter = filter;
            effects.push(Effect::LoadAllowanceHistory(filter));
        }

        Msg::TabOpened => {
            effects.push(Effect::LoadAllowanceHistory(state.allowance_filter));
            effects.push(Effect::StartLogScan);
        }

        Msg::LocalUsageLoaded(report) => {
            state.local_usage_report = Some(report);
        }

        Msg::Quit => {
            state.shutting_down = true;
            effects.push(Effect::Shutdown);
        }
    }

    effects
}

/// Start a scheduled poll, or hold it until the provider's running nudge ends.
fn start_scheduled_fetch(state: &mut AppState, provider: ProviderId, effects: &mut Vec<Effect>) {
    if hold_for_nudge(state, provider) {
        return;
    }
    if state.scheduler.get_mut(provider).mark_started() {
        effects.push(Effect::StartFetch(provider));
    }
}

/// Start a fetch now for an enabled provider, or hold it until its running nudge ends.
/// An active `Retry-After` wait refuses it.
fn start_requested_fetch(
    state: &mut AppState,
    provider: ProviderId,
    now: DateTime<Utc>,
    effects: &mut Vec<Effect>,
) {
    if !state.config.provider(provider).enabled || hold_for_nudge(state, provider) {
        return;
    }
    state.refetch_pending.remove(&provider);
    if state.scheduler.get_mut(provider).request_user_refresh(now) {
        effects.push(Effect::StartFetch(provider));
    }
}

/// While a nudge runs, note that a fetch is wanted and return `true`: the CLI can replace
/// the token that the fetch would use.
fn hold_for_nudge(state: &mut AppState, provider: ProviderId) -> bool {
    if !state.nudge_in_flight(provider) {
        return false;
    }
    state.refetch_pending.insert(provider);
    true
}

/// Fetch once a nudge has ended, if it succeeded or if a poll was held or came due meanwhile.
fn fetch_after_nudge(
    state: &mut AppState,
    provider: ProviderId,
    succeeded: bool,
    now: DateTime<Utc>,
    effects: &mut Vec<Effect>,
) {
    let schedule = state.scheduler.get(provider);
    if schedule.in_flight() {
        // That fetch started before the run ended, so its reading is already old.
        if succeeded {
            state.refetch_pending.insert(provider);
        }
        return;
    }
    if succeeded || schedule.is_due(now) || state.refetch_pending.contains(&provider) {
        start_requested_fetch(state, provider, now, effects);
    }
}

fn push_surface_renders(
    state: &AppState,
    now: DateTime<Utc>,
    local_hm: (u8, u8),
    effects: &mut Vec<Effect>,
) {
    effects.push(Effect::RenderTray(state.tray_view(now, local_hm)));
    effects.push(Effect::RenderTaskbar(
        state.taskbar_label_view(now, local_hm),
    ));
    if state.card_open {
        effects.push(Effect::RenderUsageCard(
            state.usage_card_view(now, local_hm),
        ));
    }
}

/// Infer the signed local UTC offset in minutes from a UTC timestamp and local `(hour, minute)`.
fn infer_local_offset_minutes(now: DateTime<Utc>, local_hm: (u8, u8)) -> i32 {
    let utc_min = (now.hour() as i32) * 60 + (now.minute() as i32);
    let local_min = i32::from(local_hm.0) * 60 + i32::from(local_hm.1);
    let mut diff = local_min - utc_min;
    if diff > 720 {
        diff -= 1440;
    } else if diff < -720 {
        diff += 1440;
    }
    diff
}
