//! Pure `PendingSettings` validation/buffer logic and Slint `SettingsWindow` property binders.

use std::rc::Rc;

use claudemonitor_core::config::{Config, ProviderConfig, TaskbarConfig};
use claudemonitor_core::models::{
    AllowanceFilter, AllowanceKind, AllowancePeriod, AllowanceReport, CardDesign, EffortLevel,
    LocalUsageReport, ProviderId, ProviderLocalSummary, SurfaceId,
};
use claudemonitor_core::notifications::parse_hhmm;
use claudemonitor_core::state::AppState;
use claudemonitor_core::wording::{ManualRunPhase, format_money, format_tokens_with_commas};
use claudemonitor_win::d2d::RgbaBitmap;
use claudemonitor_win::dpi::{DEFAULT_DPI, scale_for_dpi};
use slint::{Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::{ProjectRowItem, SettingsWindow, UsageSummaryItem};

/// Editable settings for one provider inside [`SettingsForm`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderForm {
    pub enabled: bool,
    pub renew_token: bool,
    pub wake_session: bool,
    pub cooldown_seconds: i32,
    pub model: String,
    pub effort: EffortLevel,
}

impl ProviderForm {
    /// Build a form snapshot from a persisted [`ProviderConfig`].
    pub fn from_config(cfg: &ProviderConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            renew_token: cfg.renew_token,
            wake_session: cfg.wake_session,
            cooldown_seconds: cfg.cooldown_seconds.clamp(60, 86_400) as i32,
            model: cfg.model.clone(),
            effort: cfg.effort,
        }
    }

    /// Apply this form's values into a [`ProviderConfig`].
    pub fn to_config(&self) -> ProviderConfig {
        ProviderConfig {
            enabled: self.enabled,
            renew_token: self.renew_token,
            wake_session: self.wake_session,
            cooldown_seconds: self.cooldown_seconds.clamp(60, 86_400) as u64,
            model: self.model.trim().to_string(),
            effort: self.effort,
        }
    }
}

/// Complete buffered form state for the Settings tabs (General, Providers, Alerts, Taskbar).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsForm {
    pub start_with_windows: bool,
    pub poll_interval_seconds: i32,
    pub amber_below: i32,
    pub red_below: i32,
    pub claude: ProviderForm,
    pub codex: ProviderForm,
    pub gemini: ProviderForm,
    pub low_thresholds_text: String,
    pub reset_alerts: bool,
    pub quiet_hours_enabled: bool,
    pub quiet_hours_start: String,
    pub quiet_hours_end: String,
    pub taskbar: TaskbarConfig,
    pub card_design: CardDesign,
}

impl SettingsForm {
    /// Construct a form snapshot from the running [`Config`] and autostart flag.
    pub fn from_config(config: &Config, start_with_windows: bool) -> Self {
        Self {
            start_with_windows,
            poll_interval_seconds: config.polling.interval_seconds.clamp(10, 3600) as i32,
            amber_below: (config.thresholds.amber_below.round() as i32).clamp(1, 99),
            red_below: (config.thresholds.red_below.round() as i32).clamp(1, 99),
            claude: ProviderForm::from_config(&config.claude),
            codex: ProviderForm::from_config(&config.codex),
            gemini: ProviderForm::from_config(&config.gemini),
            low_thresholds_text: format_low_thresholds(&config.alerts.low_thresholds),
            reset_alerts: config.alerts.reset_alerts,
            quiet_hours_enabled: config.alerts.quiet_hours_enabled,
            quiet_hours_start: config.alerts.quiet_hours_start.clone(),
            quiet_hours_end: config.alerts.quiet_hours_end.clone(),
            taskbar: config.taskbar.clone(),
            card_design: config.card.design,
        }
    }

    /// Access one provider's form fields.
    pub fn provider(&self, provider: ProviderId) -> &ProviderForm {
        match provider {
            ProviderId::Claude => &self.claude,
            ProviderId::Codex => &self.codex,
            ProviderId::Gemini => &self.gemini,
        }
    }

    /// Mutably access one provider's form fields.
    pub fn provider_mut(&mut self, provider: ProviderId) -> &mut ProviderForm {
        match provider {
            ProviderId::Claude => &mut self.claude,
            ProviderId::Codex => &mut self.codex,
            ProviderId::Gemini => &mut self.gemini,
        }
    }
}

/// Validation failure returned by [`PendingSettings::commit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsError {
    PollInterval,
    ThresholdsRange,
    ThresholdsOrder,
    ProviderCooldown(ProviderId),
    LowThresholds,
    QuietHoursStart,
    QuietHoursEnd,
}

impl SettingsError {
    /// Human-readable validation message shown above the dialog footer.
    pub fn message(&self) -> &'static str {
        match self {
            SettingsError::PollInterval => "Poll interval must be between 10 and 3600 seconds.",
            SettingsError::ThresholdsRange => {
                "Amber and Red thresholds must be between 1% and 99%."
            }
            SettingsError::ThresholdsOrder => {
                "Red threshold must be strictly below Amber threshold."
            }
            SettingsError::ProviderCooldown(ProviderId::Claude) => {
                "Claude cooldown must be between 60 and 86400 seconds."
            }
            SettingsError::ProviderCooldown(ProviderId::Codex) => {
                "Codex cooldown must be between 60 and 86400 seconds."
            }
            SettingsError::ProviderCooldown(ProviderId::Gemini) => {
                "Gemini cooldown must be between 60 and 86400 seconds."
            }
            SettingsError::LowThresholds => {
                "Low-limit levels must be comma-separated integers between 1 and 99."
            }
            SettingsError::QuietHoursStart => {
                "Quiet hours start must be in HH:MM (24-hour) format."
            }
            SettingsError::QuietHoursEnd => "Quiet hours end must be in HH:MM (24-hour) format.",
        }
    }
}

/// Result of committing validated edits from [`PendingSettings`].
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsCommit {
    pub config: Config,
    pub config_changed: bool,
    pub start_with_windows: bool,
    pub autostart_changed: bool,
}

/// Buffered editor holding uncommitted settings changes until OK or Apply.
#[derive(Debug, Clone)]
pub struct PendingSettings {
    baseline: SettingsForm,
    draft: SettingsForm,
}

impl PendingSettings {
    /// Create a clean buffer initialized from the running [`Config`] and autostart flag.
    pub fn from_config(config: &Config, start_with_windows: bool) -> Self {
        let form = SettingsForm::from_config(config, start_with_windows);
        Self {
            baseline: form.clone(),
            draft: form,
        }
    }

    /// Return the current uncommitted draft form.
    pub fn draft(&self) -> &SettingsForm {
        &self.draft
    }

    /// Mutate the draft form.
    pub fn edit(&mut self, f: impl FnOnce(&mut SettingsForm)) {
        f(&mut self.draft);
    }

    /// Return whether the draft differs from the last committed baseline.
    pub fn is_dirty(&self) -> bool {
        self.draft != self.baseline
    }

    /// Discard all uncommitted edits, restoring the baseline and returning it.
    pub fn discard(&mut self) -> &SettingsForm {
        self.draft = self.baseline.clone();
        &self.draft
    }

    /// Reset both baseline and draft when the window opens or config changes externally.
    pub fn reset(&mut self, config: &Config, start_with_windows: bool) {
        let form = SettingsForm::from_config(config, start_with_windows);
        self.baseline = form.clone();
        self.draft = form;
    }

    /// Take over a taskbar switch that was changed from the tray menu.
    ///
    /// The draft follows it, unless the user has already changed that switch in the dialog.
    pub fn rebase_taskbar(&mut self, enabled: bool) {
        if self.draft.taskbar.enabled == self.baseline.taskbar.enabled {
            self.draft.taskbar.enabled = enabled;
        }
        self.baseline.taskbar.enabled = enabled;
    }

    /// Mark the committed "Start with Windows" value as not saved, so that Apply tries it again.
    pub fn restore_autostart_baseline(&mut self) {
        self.baseline.start_with_windows = !self.draft.start_with_windows;
    }

    /// Validate the draft and, if valid, commit it into a new [`Config`] and advance the baseline.
    pub fn commit(&mut self, base_config: &Config) -> Result<SettingsCommit, Vec<SettingsError>> {
        let mut errors = Vec::new();

        if !(10..=3600).contains(&self.draft.poll_interval_seconds) {
            errors.push(SettingsError::PollInterval);
        }
        if !(1..=99).contains(&self.draft.amber_below) || !(1..=99).contains(&self.draft.red_below)
        {
            errors.push(SettingsError::ThresholdsRange);
        } else if self.draft.red_below >= self.draft.amber_below {
            errors.push(SettingsError::ThresholdsOrder);
        }

        for provider in ProviderId::ALL {
            if !(60..=86_400).contains(&self.draft.provider(provider).cooldown_seconds) {
                errors.push(SettingsError::ProviderCooldown(provider));
            }
        }

        let parsed_levels = match parse_low_thresholds(&self.draft.low_thresholds_text) {
            Ok(levels) => levels,
            Err(_) => {
                errors.push(SettingsError::LowThresholds);
                Vec::new()
            }
        };

        if parse_hhmm(&self.draft.quiet_hours_start).is_none() {
            errors.push(SettingsError::QuietHoursStart);
        }
        if parse_hhmm(&self.draft.quiet_hours_end).is_none() {
            errors.push(SettingsError::QuietHoursEnd);
        }

        if !errors.is_empty() {
            return Err(errors);
        }

        let mut next = base_config.clone();
        next.polling.interval_seconds = self.draft.poll_interval_seconds as u64;
        next.thresholds.amber_below = f64::from(self.draft.amber_below);
        next.thresholds.red_below = f64::from(self.draft.red_below);
        next.claude = self.draft.claude.to_config();
        next.codex = self.draft.codex.to_config();
        next.gemini = self.draft.gemini.to_config();
        next.alerts.low_thresholds = parsed_levels;
        next.alerts.reset_alerts = self.draft.reset_alerts;
        next.alerts.quiet_hours_enabled = self.draft.quiet_hours_enabled;
        next.alerts.quiet_hours_start = self.draft.quiet_hours_start.trim().to_string();
        next.alerts.quiet_hours_end = self.draft.quiet_hours_end.trim().to_string();
        next.taskbar = self.draft.taskbar.clone();
        next.card.design = self.draft.card_design;
        next.sanitize();

        let config_changed = &next != base_config;
        let autostart_changed = self.draft.start_with_windows != self.baseline.start_with_windows;
        let start_with_windows = self.draft.start_with_windows;

        self.baseline = SettingsForm::from_config(&next, start_with_windows);
        self.draft = self.baseline.clone();

        Ok(SettingsCommit {
            config: next,
            config_changed,
            start_with_windows,
            autostart_changed,
        })
    }
}

/// Parse a comma-separated list of low-limit thresholds (`1..=99`), sorted descending and deduplicated.
pub fn parse_low_thresholds(input: &str) -> Result<Vec<u8>, &'static str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut values = Vec::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        let num: u8 = token
            .parse()
            .map_err(|_| "Low thresholds must be integers between 1 and 99")?;
        if !(1..=99).contains(&num) {
            return Err("Low thresholds must be integers between 1 and 99");
        }
        values.push(num);
    }
    values.sort_by(|a, b| b.cmp(a));
    values.dedup();
    Ok(values)
}

/// Format low-limit thresholds for display in the Alerts LineEdit.
pub fn format_low_thresholds(levels: &[u8]) -> String {
    levels
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Live taskbar status line displayed on the Taskbar tab.
pub fn taskbar_status_text(state: &AppState) -> String {
    if !state.config.taskbar.enabled {
        return "Hidden: turned off".to_string();
    }
    if state.taskbar_providers().is_empty() {
        return "Hidden: no provider to show".to_string();
    }
    if let Some(reason) = state.surface_failures.get(&SurfaceId::TaskbarLabel) {
        return format!("Hidden: {}", reason.display_reason());
    }
    "Shown".to_string()
}

/// Provider filter for the Projects tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectFilter {
    All,
    Only(ProviderId),
}

impl ProjectFilter {
    /// Convert a Slint ComboBox index into a [`ProjectFilter`]. Index 0 is "All"; the providers
    /// follow in the order of [`ProviderId::ALL`].
    pub fn from_index(index: i32) -> Self {
        usize::try_from(index - 1)
            .ok()
            .and_then(|position| ProviderId::ALL.get(position))
            .map_or(ProjectFilter::All, |&provider| {
                ProjectFilter::Only(provider)
            })
    }
}

/// Formatted row for the Projects tab table (pure Rust struct for unit tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTableRow {
    pub project: String,
    pub provider: String,
    pub sessions: String,
    pub tokens: String,
    pub cost: String,
}

/// Filter and format [`LocalUsageReport::projects`] for the Projects tab.
pub fn project_rows(report: &LocalUsageReport, filter: ProjectFilter) -> Vec<ProjectTableRow> {
    report
        .projects
        .iter()
        .filter(|row| match filter {
            ProjectFilter::All => true,
            ProjectFilter::Only(provider) => row.provider == provider,
        })
        .map(|row| ProjectTableRow {
            project: row.project_name.clone(),
            provider: row.provider.label().to_string(),
            sessions: row.sessions.to_string(),
            tokens: format_tokens_with_commas(row.total_tokens),
            cost: format_money(row.estimated_cost_usd),
        })
        .collect()
}

/// Index of the tab with the 30-day totals of a provider.
const TAB_PROVIDERS: i32 = 1;

/// Index of the Usage tab.
pub const TAB_USAGE: i32 = 4;

/// Index of the Projects tab.
const TAB_PROJECTS: i32 = 5;

/// Return whether a tab shows data that is read from disk when the tab opens.
pub fn tab_reads_saved_data(tab: i32) -> bool {
    matches!(tab, TAB_PROVIDERS | TAB_USAGE | TAB_PROJECTS)
}

/// Size of the Usage chart in design pixels (96 DPI), used until the window has a layout.
const CHART_DESIGN_SIZE: (i32, i32) = (740, 260);

/// Return the chart's width and height in physical pixels at `dpi`.
pub fn chart_canvas_size(dpi: u32) -> (u32, u32) {
    let scale = |px| scale_for_dpi(px, dpi).max(1) as u32;
    (scale(CHART_DESIGN_SIZE.0), scale(CHART_DESIGN_SIZE.1))
}

/// Convert a window scale factor (`1.5` = 150%) into a DPI value.
pub fn dpi_from_scale_factor(scale_factor: f32) -> u32 {
    (scale_factor * DEFAULT_DPI as f32).round() as u32
}

/// Convert a straight-alpha [`RgbaBitmap`] from Direct2D into a [`slint::Image`].
pub fn bitmap_to_slint_image(bitmap: &RgbaBitmap) -> Image {
    if bitmap.width == 0 || bitmap.height == 0 || bitmap.pixels.is_empty() {
        return Image::default();
    }
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &bitmap.pixels,
        bitmap.width,
        bitmap.height,
    );
    Image::from_rgba8(buffer)
}

/// Map a Slint provider index (the order of [`ProviderId::ALL`]) to [`ProviderId`].
pub fn provider_from_index(index: i32) -> ProviderId {
    usize::try_from(index)
        .ok()
        .and_then(|position| ProviderId::ALL.get(position).copied())
        .unwrap_or(ProviderId::Claude)
}

/// Map a [`ProviderId`] to its Slint provider index.
pub fn provider_to_index(provider: ProviderId) -> i32 {
    ProviderId::ALL
        .iter()
        .position(|&listed| listed == provider)
        .unwrap_or(0) as i32
}

/// Return the names of the card designs for the Settings ComboBox.
pub fn card_design_names() -> ModelRc<SharedString> {
    let names: Vec<SharedString> = CardDesign::ALL
        .into_iter()
        .map(|design| design.label().into())
        .collect();
    ModelRc::from(Rc::new(VecModel::from(names)))
}

/// Map a [`CardDesign`] to its index in the Settings ComboBox.
pub fn card_design_to_index(design: CardDesign) -> i32 {
    CardDesign::ALL
        .iter()
        .position(|&listed| listed == design)
        .unwrap_or(0) as i32
}

/// Map a Slint ComboBox index to a [`CardDesign`].
pub fn card_design_from_index(index: i32) -> CardDesign {
    usize::try_from(index)
        .ok()
        .and_then(|position| CardDesign::ALL.get(position).copied())
        .unwrap_or_default()
}

/// Map an [`EffortLevel`] to its index in the Settings ComboBox.
pub fn effort_to_index(effort: EffortLevel) -> i32 {
    EffortLevel::ALL
        .iter()
        .position(|&e| e == effort)
        .unwrap_or(0) as i32
}

/// Name the default effort choice: Gemini runs leave the effort to the model, the others use low.
pub fn default_effort_text(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::Claude | ProviderId::Codex => "Default (low)",
        ProviderId::Gemini => "Default (model's own)",
    }
}

/// Map a Slint ComboBox index to an [`EffortLevel`].
pub fn effort_from_index(index: i32) -> EffortLevel {
    EffortLevel::ALL
        .get(index.max(0) as usize)
        .copied()
        .unwrap_or(EffortLevel::Default)
}

/// Build an [`AllowanceFilter`] from the Usage tab's two ComboBox indices.
pub fn allowance_filter_from_indices(window_index: i32, period_index: i32) -> AllowanceFilter {
    AllowanceFilter {
        window: if window_index == 0 {
            AllowanceKind::FiveHour
        } else {
            AllowanceKind::SevenDay
        },
        period: if period_index == 0 {
            AllowancePeriod::Hours24
        } else {
            AllowancePeriod::Days7
        },
    }
}

/// Push the buffered [`PendingSettings`] draft into the Slint [`SettingsWindow`] widgets.
pub fn apply_form_to_window(
    window: &SettingsWindow,
    pending: &PendingSettings,
    selected_provider: ProviderId,
    default_model: &str,
) {
    let draft = pending.draft();
    window.set_dirty(pending.is_dirty());
    window.set_start_with_windows(draft.start_with_windows);
    window.set_poll_interval_seconds(draft.poll_interval_seconds);
    window.set_amber_below(draft.amber_below);
    window.set_red_below(draft.red_below);
    window.set_card_design_index(card_design_to_index(draft.card_design));

    let p = draft.provider(selected_provider);
    window.set_selected_provider_index(provider_to_index(selected_provider));
    window.set_provider_enabled(p.enabled);
    window.set_provider_renew_token(p.renew_token);
    window.set_provider_wake_session(p.wake_session);
    window.set_provider_cooldown_seconds(p.cooldown_seconds);
    window.set_provider_model(SharedString::from(p.model.as_str()));
    let placeholder = if default_model.trim().is_empty() {
        format!("{} CLI default", selected_provider.label())
    } else {
        format!("{default_model} (CLI default)")
    };
    window.set_provider_model_placeholder(SharedString::from(placeholder));
    window.set_provider_default_effort_text(default_effort_text(selected_provider).into());
    window.set_provider_effort_index(effort_to_index(p.effort));

    window.set_low_thresholds_text(SharedString::from(draft.low_thresholds_text.as_str()));
    window.set_reset_alerts(draft.reset_alerts);
    window.set_quiet_hours_enabled(draft.quiet_hours_enabled);
    window.set_quiet_hours_start(SharedString::from(draft.quiet_hours_start.as_str()));
    window.set_quiet_hours_end(SharedString::from(draft.quiet_hours_end.as_str()));

    window.set_taskbar_enabled(draft.taskbar.enabled);
}

/// Read the current widget values from `window` into `pending`'s draft for `selected_provider`.
pub fn read_window_into_pending(
    window: &SettingsWindow,
    pending: &mut PendingSettings,
    selected_provider: ProviderId,
) {
    pending.edit(|draft| {
        draft.start_with_windows = window.get_start_with_windows();
        draft.poll_interval_seconds = window.get_poll_interval_seconds();
        draft.amber_below = window.get_amber_below();
        draft.red_below = window.get_red_below();
        draft.card_design = card_design_from_index(window.get_card_design_index());

        let p = draft.provider_mut(selected_provider);
        p.enabled = window.get_provider_enabled();
        p.renew_token = window.get_provider_renew_token();
        p.wake_session = window.get_provider_wake_session();
        p.cooldown_seconds = window.get_provider_cooldown_seconds();
        p.model = window.get_provider_model().to_string();
        p.effort = effort_from_index(window.get_provider_effort_index());

        draft.low_thresholds_text = window.get_low_thresholds_text().to_string();
        draft.reset_alerts = window.get_reset_alerts();
        draft.quiet_hours_enabled = window.get_quiet_hours_enabled();
        draft.quiet_hours_start = window.get_quiet_hours_start().to_string();
        draft.quiet_hours_end = window.get_quiet_hours_end().to_string();

        draft.taskbar.enabled = window.get_taskbar_enabled();
    });
    window.set_dirty(pending.is_dirty());
}

/// Sync live (non-buffered) state from [`AppState`] into `window`: taskbar status,
/// manual run output, 30-day local summary, Usage tab rows/chart, and Projects table.
pub fn sync_live_views_to_window(
    window: &SettingsWindow,
    state: &AppState,
    selected_provider: ProviderId,
    project_filter: ProjectFilter,
    chart_bitmap: Option<&RgbaBitmap>,
) {
    window.set_taskbar_status_text(SharedString::from(taskbar_status_text(state)));

    let run_text = state.manual_run_text(selected_provider);
    let busy = state
        .manual_runs
        .get(&selected_provider)
        .is_some_and(|s| s.phase == ManualRunPhase::Running);
    window.set_manual_run_text(SharedString::from(run_text));
    window.set_manual_run_busy(busy);

    sync_local_usage_to_window(
        window,
        state.local_usage_report.as_ref(),
        selected_provider,
        project_filter,
    );
    sync_allowance_filter_to_window(window, state.allowance_filter);
    sync_allowance_to_window(window, state.allowance_report.as_ref(), chart_bitmap);
}

/// Update the Providers 30-day summary and Projects table from `report`.
fn sync_local_usage_to_window(
    window: &SettingsWindow,
    report: Option<&LocalUsageReport>,
    selected_provider: ProviderId,
    project_filter: ProjectFilter,
) {
    let Some(report) = report else {
        return;
    };

    if let Some(summary) = report
        .provider_summaries
        .iter()
        .find(|s| s.provider == selected_provider)
    {
        apply_provider_local_summary(window, summary);
    }

    let rows: Vec<ProjectRowItem> = project_rows(report, project_filter)
        .into_iter()
        .map(|row| ProjectRowItem {
            project: SharedString::from(row.project),
            provider: SharedString::from(row.provider),
            sessions: SharedString::from(row.sessions),
            tokens: SharedString::from(row.tokens),
            cost: SharedString::from(row.cost),
        })
        .collect();
    window.set_projects_status_text(SharedString::from(format!(
        "{} project(s) in last 30 days",
        rows.len()
    )));
    window.set_project_rows(ModelRc::from(Rc::new(VecModel::from(rows))));
}

/// Apply one provider's 30-day [`ProviderLocalSummary`] fields to `window`.
fn apply_provider_local_summary(window: &SettingsWindow, summary: &ProviderLocalSummary) {
    window.set_local_cost_usd(SharedString::from(format_money(summary.estimated_cost_usd)));
    window.set_local_sessions(SharedString::from(summary.sessions.to_string()));
    window.set_local_total_tokens(SharedString::from(format_tokens_with_commas(
        summary.total_tokens,
    )));
    window.set_local_uncached_input(SharedString::from(format_tokens_with_commas(
        summary.uncached_input_tokens,
    )));
    window.set_local_output_tokens(SharedString::from(format_tokens_with_commas(
        summary.output_tokens,
    )));
    window.set_local_cache_read(SharedString::from(format_tokens_with_commas(
        summary.cache_read_tokens,
    )));
    window.set_local_cache_write(SharedString::from(format_tokens_with_commas(
        summary.cache_write_tokens,
    )));
    window.set_local_cache_savings(SharedString::from(format_money(summary.cache_savings_usd)));
    window.set_local_status_note(SharedString::from(summary.status_note.as_str()));
}

/// Show the chosen filter in the two Usage drop-downs.
///
/// The report on the screen can still be the one of the filter before it.
fn sync_allowance_filter_to_window(window: &SettingsWindow, filter: AllowanceFilter) {
    window.set_usage_window_index(match filter.window {
        AllowanceKind::FiveHour => 0,
        AllowanceKind::SevenDay => 1,
    });
    window.set_usage_period_index(match filter.period {
        AllowancePeriod::Hours24 => 0,
        AllowancePeriod::Days7 => 1,
    });
}

/// Update the Usage tab summary rows, weekly footer, and Direct2D chart bitmap.
fn sync_allowance_to_window(
    window: &SettingsWindow,
    report: Option<&AllowanceReport>,
    chart_bitmap: Option<&RgbaBitmap>,
) {
    let Some(report) = report else {
        window.set_usage_chart_ready(false);
        return;
    };

    let summary_rows: Vec<UsageSummaryItem> = report
        .providers
        .iter()
        .map(|p| UsageSummaryItem {
            provider: SharedString::from(p.provider.label()),
            five_hour: SharedString::from(p.five_hour_label.as_str()),
            seven_day: SharedString::from(p.seven_day_label.as_str()),
            reset_label: SharedString::from(p.reset_label.as_str()),
            freshness: SharedString::from(p.freshness_label.as_str()),
            detail: SharedString::from(p.detail_label.as_str()),
        })
        .collect();
    window.set_usage_summary_rows(ModelRc::from(Rc::new(VecModel::from(summary_rows))));

    let footer = report
        .providers
        .iter()
        .filter(|p| !p.weekly_reset_label.is_empty())
        .map(|p| format!("{}: {}", p.provider.label(), p.weekly_reset_label))
        .collect::<Vec<_>>()
        .join("   •   ");
    window.set_usage_weekly_footer(SharedString::from(format!("Weekly limits:   {footer}")));

    if let Some(bmp) = chart_bitmap {
        window.set_usage_chart_image(bitmap_to_slint_image(bmp));
        window.set_usage_chart_ready(true);
    } else {
        window.set_usage_chart_ready(false);
    }
}
