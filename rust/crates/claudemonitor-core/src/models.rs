//! Shared domain types exchanged across core, sources, Windows surfaces, and UI.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::time::{ObservedAt, ResetsAt};

/// Closed set of supported usage providers, ordered for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    Claude,
    Codex,
    Gemini,
}

impl ProviderId {
    /// Every supported provider in canonical display order.
    pub const ALL: [ProviderId; 3] = [ProviderId::Claude, ProviderId::Codex, ProviderId::Gemini];

    /// Config and storage key for this provider.
    pub const fn key(self) -> &'static str {
        match self {
            ProviderId::Claude => "claude",
            ProviderId::Codex => "codex",
            ProviderId::Gemini => "gemini",
        }
    }

    /// Human-readable display label for this provider.
    pub const fn label(self) -> &'static str {
        match self {
            ProviderId::Claude => "Claude",
            ProviderId::Codex => "Codex",
            ProviderId::Gemini => "Gemini",
        }
    }

    /// Online usage dashboard URL for this provider.
    pub const fn usage_url(self) -> &'static str {
        match self {
            ProviderId::Claude => "https://claude.ai/settings/usage",
            ProviderId::Codex => "https://chatgpt.com/codex/settings/usage",
            // Google has no usage page for this plan; this page explains its limits.
            ProviderId::Gemini => "https://antigravity.google/docs/plans",
        }
    }

    /// CLI executable name used to nudge this provider.
    pub const fn cli_executable(self) -> &'static str {
        match self {
            ProviderId::Claude => "claude",
            ProviderId::Codex => "codex",
            ProviderId::Gemini => "agy",
        }
    }

    /// Brand/chart RGB accent color.
    pub const fn chart_color_rgb(self) -> (u8, u8, u8) {
        match self {
            ProviderId::Claude => (0xdb, 0x82, 0x59),
            ProviderId::Codex => (0x8d, 0x9b, 0xd4),
            ProviderId::Gemini => (0x42, 0x85, 0xf4),
        }
    }

    /// Parse a provider key string.
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "claude" => Some(ProviderId::Claude),
            "codex" => Some(ProviderId::Codex),
            "gemini" => Some(ProviderId::Gemini),
            _ => None,
        }
    }
}

/// How the usage card shows the limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CardDesign {
    /// One box for each provider, with everything that is known about it.
    Boxes,
    /// Two thin bars side by side for each provider.
    #[default]
    SlimBars,
    /// A table with large percentages and no bars.
    Numbers,
}

impl CardDesign {
    /// Every design in the order of the Settings window.
    pub const ALL: [CardDesign; 3] = [CardDesign::Boxes, CardDesign::SlimBars, CardDesign::Numbers];

    /// Name of this design in the Settings window.
    pub const fn label(self) -> &'static str {
        match self {
            CardDesign::Boxes => "Boxes",
            CardDesign::SlimBars => "Slim bars",
            CardDesign::Numbers => "Numbers",
        }
    }

    /// One short sentence about this design for the Settings window.
    pub const fn description(self) -> &'static str {
        match self {
            CardDesign::Boxes => "All the data, in a high card",
            CardDesign::SlimBars => "All limits, half the height",
            CardDesign::Numbers => "A table, no bars",
        }
    }
}

/// Reasoning effort choices accepted by the CLIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum EffortLevel {
    #[default]
    #[serde(rename = "")]
    Default,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl EffortLevel {
    /// All supported effort choices in UI dropdown order.
    pub const ALL: [EffortLevel; 6] = [
        EffortLevel::Default,
        EffortLevel::Low,
        EffortLevel::Medium,
        EffortLevel::High,
        EffortLevel::XHigh,
        EffortLevel::Max,
    ];

    /// Serialized string representation matching config.toml.
    pub const fn as_str(self) -> &'static str {
        match self {
            EffortLevel::Default => "",
            EffortLevel::Low => "low",
            EffortLevel::Medium => "medium",
            EffortLevel::High => "high",
            EffortLevel::XHigh => "xhigh",
            EffortLevel::Max => "max",
        }
    }

    /// Parse a string into an effort level, falling back to Default.
    pub fn from_str_lossy(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" => EffortLevel::Low,
            "medium" => EffortLevel::Medium,
            "high" => EffortLevel::High,
            "xhigh" => EffortLevel::XHigh,
            "max" => EffortLevel::Max,
            _ => EffortLevel::Default,
        }
    }
}

/// Closed set of ways a provider usage fetch can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchError {
    NoCredentials,
    TokenExpired,
    RateLimited,
    Timeout,
    Offline,
    BadResponse,
    NoData,
    Unknown,
}

/// Named allowance windows reported by providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowanceKind {
    FiveHour,
    SevenDay,
}

/// One value that a provider's row in the taskbar label can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskbarItem {
    FiveHourLeft,
    FiveHourReset,
    WeekLeft,
    WeekReset,
}

impl TaskbarItem {
    /// Every value in the default order.
    pub const ALL: [TaskbarItem; 4] = [
        TaskbarItem::FiveHourLeft,
        TaskbarItem::FiveHourReset,
        TaskbarItem::WeekLeft,
        TaskbarItem::WeekReset,
    ];

    /// Name of this value in `config.toml`.
    pub const fn key(self) -> &'static str {
        match self {
            TaskbarItem::FiveHourLeft => "five_hour_left",
            TaskbarItem::FiveHourReset => "five_hour_reset",
            TaskbarItem::WeekLeft => "week_left",
            TaskbarItem::WeekReset => "week_reset",
        }
    }

    /// Name of this value in the settings window.
    pub const fn label(self) -> &'static str {
        match self {
            TaskbarItem::FiveHourLeft => "5h left",
            TaskbarItem::FiveHourReset => "5h reset",
            TaskbarItem::WeekLeft => "Week left",
            TaskbarItem::WeekReset => "Week reset",
        }
    }

    /// Return the value with this `config.toml` name.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|item| item.key() == key)
    }
}

/// One allowance window reading from a provider API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// Percentage used in [0.0, 100.0] once normalized.
    pub utilization_pct: f64,
    /// When this window resets, if known/started.
    pub resets_at: Option<ResetsAt>,
}

/// One normalized observation produced by a provider adapter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    pub provider: ProviderId,
    pub observed_at: ObservedAt,
    pub five_hour: Option<UsageWindow>,
    pub seven_day: Option<UsageWindow>,
    pub error: Option<FetchError>,
    pub status_code: Option<u16>,
    pub retry_after_seconds: Option<u64>,
}

/// Tray/status severity color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IconColor {
    Green,
    Amber,
    Red,
    Grey,
}

impl IconColor {
    /// Severity rank used to pick the worst color across providers:
    /// `Red > Amber > Grey > Green`.
    pub const fn severity_rank(self) -> u8 {
        match self {
            IconColor::Green => 0,
            IconColor::Grey => 1,
            IconColor::Amber => 2,
            IconColor::Red => 3,
        }
    }

    /// Return the more severe of two status colors.
    pub const fn worst(self, other: Self) -> Self {
        if self.severity_rank() >= other.severity_rank() {
            self
        } else {
            other
        }
    }
}

/// Screen or client rectangle in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    /// Create a rectangle from edges.
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    /// Rectangle width in pixels.
    pub const fn width(self) -> i32 {
        self.right - self.left
    }

    /// Rectangle height in pixels.
    pub const fn height(self) -> i32 {
        self.bottom - self.top
    }

    /// Return true if two rectangles have a non-empty area of overlap.
    pub const fn intersects(self, other: Self) -> bool {
        self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top
    }
}

/// Windows light or dark system theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ThemeMode {
    Light,
    Dark,
}

/// Forecast of when a provider's active allowance will run out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Forecast {
    EmptyAt { at: DateTime<Utc>, label: String },
    LastsUntilReset,
    Unavailable,
}

/// Formatted projection of one allowance window for UI surfaces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowView {
    pub kind: AllowanceKind,
    pub used_pct: Option<f64>,
    pub remaining_pct: Option<u8>,
    pub resets_at: Option<ResetsAt>,
    pub reset_label: String,
    pub is_limiting: bool,
}

/// Words that a reset label has before the time.
pub const RESET_LABEL_PREFIX: &str = "Resets in ";

impl WindowView {
    /// Return the reset label for a narrow place: `3h 41m`, not `Resets in 3h 41m`.
    pub fn short_reset_label(&self) -> &str {
        self.reset_label
            .strip_prefix(RESET_LABEL_PREFIX)
            .unwrap_or(&self.reset_label)
    }
}

/// Single cleaned projection for one provider, shared by all surfaces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderView {
    pub provider: ProviderId,
    pub icon_color: IconColor,
    pub five_hour: WindowView,
    pub seven_day: WindowView,
    pub is_stale: bool,
    pub limiting_window: Option<AllowanceKind>,
    pub limiting_remaining_pct: Option<u8>,
    pub forecast: Forecast,
    pub taskbar_text: String,
    pub tray_line: String,
    pub tooltip: String,
    pub menu_status_line: String,
    pub error_summary: Option<String>,
    pub retry_after_at: Option<DateTime<Utc>>,
    pub last_updated_label: String,
    pub observed_at: Option<ObservedAt>,
}

/// Combined state rendered by the single system tray icon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrayView {
    pub icon_color: IconColor,
    /// Remaining % on the limit that will run out first across all tracked providers.
    pub badge_remaining_pct: Option<u8>,
    /// Clamped to Windows' 127-character NOTIFYICONDATA tooltip limit.
    pub tooltip: String,
    pub status_lines: Vec<String>,
}

/// One stacked row in the taskbar usage label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelSegment {
    pub provider: ProviderId,
    pub text: String,
    pub is_stale: bool,
    pub color: IconColor,
}

/// Combined state rendered by the taskbar usage label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskbarLabelView {
    pub segments: Vec<LabelSegment>,
    pub tooltip: String,
}

/// Combined state rendered by the left-click usage card popup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageCardView {
    pub design: CardDesign,
    pub providers: Vec<ProviderView>,
    pub generated_at: ObservedAt,
}

/// Surfaces managed on the main thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SurfaceId {
    Tray,
    TaskbarLabel,
    UsageCard,
    Settings,
}

/// Typed failure reported by an isolated surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SurfaceFailureReason {
    NoRoom,
    WindowUnavailable(String),
    RenderFailed(String),
}

impl SurfaceFailureReason {
    /// User-facing explanation shown in the Taskbar tab and tray tooltip.
    pub fn display_reason(&self) -> String {
        match self {
            SurfaceFailureReason::NoRoom => {
                "No free room on the taskbar (next to another widget)".to_string()
            }
            SurfaceFailureReason::WindowUnavailable(msg) => {
                format!("Taskbar unavailable: {msg}")
            }
            SurfaceFailureReason::RenderFailed(msg) => format!("Render failed: {msg}"),
        }
    }
}

/// Reason an automatic CLI nudge was triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NudgeReason {
    RenewToken,
    WakeSession,
}

/// Parsed outcome of one provider CLI execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CliReply {
    pub succeeded: bool,
    pub detail: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub reply_text: String,
    pub cost_usd: Option<f64>,
    pub duration_seconds: Option<f64>,
}

/// One desktop notification emitted by the reducer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationEvent {
    pub provider: ProviderId,
    pub title: String,
    pub body: String,
}

/// Persisted allowance poll row in SQLite.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllowanceObservation {
    pub provider: ProviderId,
    pub observed_at: ObservedAt,
    pub poll_interval_seconds: u64,
    pub five_hour: Option<UsageWindow>,
    pub seven_day: Option<UsageWindow>,
    pub fetch_error: Option<FetchError>,
}

/// Time range filter on the Usage tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AllowancePeriod {
    Hours24,
    Days7,
}

impl AllowancePeriod {
    /// Return the start of the period that ends at `now`.
    pub fn start(self, now: DateTime<Utc>) -> DateTime<Utc> {
        match self {
            Self::Hours24 => now - Duration::hours(24),
            Self::Days7 => now - Duration::days(7),
        }
    }
}

/// Active filters on the Usage tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AllowanceFilter {
    pub window: AllowanceKind,
    pub period: AllowancePeriod,
}

impl Default for AllowanceFilter {
    fn default() -> Self {
        Self {
            window: AllowanceKind::SevenDay,
            period: AllowancePeriod::Days7,
        }
    }
}

/// One plotted point in an allowance history segment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllowancePoint {
    pub timestamp: DateTime<Utc>,
    pub used_pct: f64,
}

/// Continuous line segment between gaps/errors/resets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllowanceSegment {
    pub points: Vec<AllowancePoint>,
    /// The segment before it is the same limit window, so only readings are missing between them.
    pub continues_window: bool,
}

/// Marker of a planned or an early reset on the allowance history chart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllowanceResetMarker {
    pub timestamp: DateTime<Utc>,
}

/// Chart series for one provider on the Usage tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderAllowanceChart {
    pub provider: ProviderId,
    pub segments: Vec<AllowanceSegment>,
    pub resets: Vec<AllowanceResetMarker>,
    pub latest_used_pct: Option<f64>,
    pub five_hour_label: String,
    pub seven_day_label: String,
    pub reset_label: String,
    pub weekly_reset_label: String,
    pub freshness_label: String,
    pub detail_label: String,
}

/// Complete report shown on the Usage tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllowanceReport {
    pub filter: AllowanceFilter,
    pub range_start: DateTime<Utc>,
    pub range_end: DateTime<Utc>,
    pub providers: Vec<ProviderAllowanceChart>,
}

/// One deduplicated token usage event parsed from a provider's local JSONL logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub provider: ProviderId,
    pub session_id: String,
    pub response_id: String,
    pub timestamp: DateTime<Utc>,
    pub model: String,
    /// Working directory the CLI ran in (project key, stays local to this PC).
    pub project_path: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    /// Standard (5-minute) cache writes. One-hour writes are counted apart, below.
    pub cache_write_tokens: u64,
    /// One-hour cache writes, which cost more. Never part of `cache_write_tokens`.
    #[serde(default)]
    pub cache_write_long_tokens: u64,
    /// Service tier or speed named by the log; `None` means the standard tier.
    #[serde(default)]
    pub service_tier: Option<String>,
    /// Codex turn that made the request, used to match a ledger row to its counter.
    #[serde(default)]
    pub turn_id: Option<String>,
    /// Counter `response_id` already consumed by this Codex ledger record, if any.
    #[serde(default)]
    pub reconciled_mirror: Option<String>,
    pub is_main_copy: bool,
}

/// Result of parsing one local CLI log file.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ParsedLog {
    pub records: Vec<UsageRecord>,
    pub skipped_lines: usize,
    pub excluded_fork_replay: bool,
}

/// 30-day local session summary for one provider (Providers tab).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderLocalSummary {
    pub provider: ProviderId,
    pub estimated_cost_usd: Option<f64>,
    pub has_unpriced_usage: bool,
    pub sessions: usize,
    pub total_tokens: u64,
    pub uncached_input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    /// All cache writes, 5-minute and one-hour together.
    pub cache_write_tokens: u64,
    pub cache_savings_usd: Option<f64>,
    pub status_note: String,
}

/// Per-project 30-day aggregated token and estimated API cost row (Projects tab).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectUsageRow {
    pub project_path: String,
    pub project_name: String,
    pub provider: ProviderId,
    pub sessions: usize,
    pub total_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    /// All cache writes, 5-minute and one-hour together.
    pub cache_write_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
    pub has_unpriced_usage: bool,
}

/// Complete local log report covering Providers 30-day summaries and Projects breakdown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalUsageReport {
    pub generated_at: ObservedAt,
    pub provider_summaries: Vec<ProviderLocalSummary>,
    pub projects: Vec<ProjectUsageRow>,
}
