//! Typed application configuration matching `%APPDATA%\claudemonitor\config.toml`.

use serde::{Deserialize, Serialize};

use crate::models::{CardDesign, EffortLevel, ProviderId, TaskbarItem};
use crate::notifications::parse_hhmm;

/// Starter TOML seeded on first launch.
pub const DEFAULT_TOML: &str = r#"# ClaudeMonitor config. Everything here is also in the settings window
# (tray icon -> Settings...), which writes this file and takes effect at once.
# Edited by hand, these values are read at the next launch.

[polling]
# How often to check providers for usage updates, in seconds.
interval_seconds = 60

[thresholds]
# % remaining at which the icon turns amber and red, on the lower of the 5h and 7d windows.
amber_below = 50
red_below = 20

[alerts]
# Remaining % levels that trigger a desktop alert on downward crossing.
low_thresholds = [50, 30, 10]
# Notify when an active window resets back to full allowance.
reset_alerts = true
# Suppress desktop alerts during quiet hours (local 24-hour HH:MM).
quiet_hours_enabled = false
quiet_hours_start = "22:00"
quiet_hours_end = "08:00"

[taskbar]
# Show the compact usage summary in the Windows taskbar.
enabled = true
# Order of the providers in the summary.
providers = ["claude", "codex", "gemini"]
# Values of each provider, in order: five_hour_left, five_hour_reset, week_left, week_reset.
# A provider without values ([]) is not in the summary.
claude_items = ["five_hour_left", "five_hour_reset"]
codex_items = ["five_hour_left", "five_hour_reset"]
gemini_items = ["five_hour_left", "five_hour_reset"]

[card]
# Design of the usage card: boxes, slim_bars, numbers.
design = "slim_bars"

[claude]
enabled = true
renew_token = true
wake_session = true
cooldown_seconds = 900
model = "haiku"
effort = ""

[codex]
enabled = false
renew_token = true
wake_session = true
cooldown_seconds = 900
model = ""
effort = "low"

[gemini]
# Gemini runs through the Antigravity CLI (agy). A wake message uses some of your allowance.
enabled = false
renew_token = true
wake_session = false
cooldown_seconds = 900
model = ""
effort = ""
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollingConfig {
    #[serde(default = "default_poll_interval")]
    pub interval_seconds: u64,
}

fn default_poll_interval() -> u64 {
    60
}

impl Default for PollingConfig {
    fn default() -> Self {
        Self {
            interval_seconds: default_poll_interval(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThresholdsConfig {
    #[serde(default = "default_amber_below")]
    pub amber_below: f64,
    #[serde(default = "default_red_below")]
    pub red_below: f64,
}

fn default_amber_below() -> f64 {
    50.0
}

fn default_red_below() -> f64 {
    20.0
}

impl Default for ThresholdsConfig {
    fn default() -> Self {
        Self {
            amber_below: default_amber_below(),
            red_below: default_red_below(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertsConfig {
    #[serde(default = "default_low_thresholds")]
    pub low_thresholds: Vec<u8>,
    #[serde(default = "default_true")]
    pub reset_alerts: bool,
    #[serde(default)]
    pub quiet_hours_enabled: bool,
    #[serde(default = "default_quiet_start")]
    pub quiet_hours_start: String,
    #[serde(default = "default_quiet_end")]
    pub quiet_hours_end: String,
}

fn default_low_thresholds() -> Vec<u8> {
    vec![50, 30, 10]
}

fn default_true() -> bool {
    true
}

fn default_quiet_start() -> String {
    "22:00".to_string()
}

fn default_quiet_end() -> String {
    "08:00".to_string()
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self {
            low_thresholds: default_low_thresholds(),
            reset_alerts: true,
            quiet_hours_enabled: false,
            quiet_hours_start: default_quiet_start(),
            quiet_hours_end: default_quiet_end(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskbarConfig {
    pub enabled: bool,
    /// Every provider in the order of the label, the hidden ones too.
    pub providers: Vec<ProviderId>,
    /// The values that the label shows for each provider, in order. A provider without values
    /// is not in the label.
    pub claude_items: Vec<TaskbarItem>,
    pub codex_items: Vec<TaskbarItem>,
    pub gemini_items: Vec<TaskbarItem>,
}

impl Default for TaskbarConfig {
    fn default() -> Self {
        let items = vec![TaskbarItem::FiveHourLeft, TaskbarItem::FiveHourReset];
        Self {
            enabled: true,
            providers: ProviderId::ALL.to_vec(),
            claude_items: items.clone(),
            codex_items: items.clone(),
            gemini_items: items,
        }
    }
}

impl TaskbarConfig {
    /// Return the values that the label shows for one provider, in order.
    pub fn items(&self, provider: ProviderId) -> &[TaskbarItem] {
        match provider {
            ProviderId::Claude => &self.claude_items,
            ProviderId::Codex => &self.codex_items,
            ProviderId::Gemini => &self.gemini_items,
        }
    }

    /// Return the values of one provider to change them.
    fn items_mut(&mut self, provider: ProviderId) -> &mut Vec<TaskbarItem> {
        match provider {
            ProviderId::Claude => &mut self.claude_items,
            ProviderId::Codex => &mut self.codex_items,
            ProviderId::Gemini => &mut self.gemini_items,
        }
    }

    /// Return the providers that show at least one value, in order.
    pub fn visible_providers(&self) -> Vec<ProviderId> {
        let shown = |provider: &ProviderId| !self.items(*provider).is_empty();
        self.providers.iter().copied().filter(shown).collect()
    }

    /// Put a provider at `place` among the other ones.
    ///
    /// Only the providers in `listed` count for the place, because the user sees no others.
    pub fn move_provider(&mut self, provider: ProviderId, place: usize, listed: &[ProviderId]) {
        let Some(old_index) = self.providers.iter().position(|&other| other == provider) else {
            return;
        };
        self.providers.remove(old_index);
        let seen: Vec<usize> = (0..self.providers.len())
            .filter(|&index| listed.contains(&self.providers[index]))
            .collect();
        let new_index = match (seen.get(place), seen.last()) {
            (Some(&index), _) => index,
            (None, Some(&last)) => last + 1,
            (None, None) => old_index,
        };
        self.providers.insert(new_index, provider);
    }

    /// Remove all values of a provider, so that it is not in the label.
    pub fn hide_provider(&mut self, provider: ProviderId) {
        self.items_mut(provider).clear();
    }

    /// Put a value of one provider at `place` among its other values, or remove it with `None`.
    pub fn move_item(&mut self, provider: ProviderId, item: TaskbarItem, place: Option<usize>) {
        let items = self.items_mut(provider);
        items.retain(|&other| other != item);
        if let Some(place) = place {
            items.insert(place.min(items.len()), item);
        }
    }

    /// Name every provider once, and every value of a provider at most once.
    fn sanitize(&mut self) {
        keep_first_of_each(&mut self.providers);
        for provider in ProviderId::ALL {
            if !self.providers.contains(&provider) {
                self.providers.push(provider);
            }
            keep_first_of_each(self.items_mut(provider));
        }
    }
}

/// Drop the entries that are already earlier in the list.
fn keep_first_of_each<T: Copy + PartialEq>(entries: &mut Vec<T>) {
    let mut seen = Vec::with_capacity(entries.len());
    entries.retain(|&entry| {
        let is_new = !seen.contains(&entry);
        seen.push(entry);
        is_new
    });
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CardConfig {
    pub design: CardDesign,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub renew_token: bool,
    #[serde(default = "default_true")]
    pub wake_session: bool,
    #[serde(default = "default_cooldown")]
    pub cooldown_seconds: u64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: EffortLevel,
}

fn default_cooldown() -> u64 {
    900
}

impl ProviderConfig {
    /// Default configuration for Claude.
    pub fn claude_default() -> Self {
        Self {
            enabled: true,
            renew_token: true,
            wake_session: true,
            cooldown_seconds: 900,
            model: "haiku".to_string(),
            effort: EffortLevel::Default,
        }
    }

    /// Default configuration for Codex (disabled by default).
    pub fn codex_default() -> Self {
        Self {
            enabled: false,
            renew_token: true,
            wake_session: true,
            cooldown_seconds: 900,
            model: String::new(),
            effort: EffortLevel::Low,
        }
    }

    /// Default configuration for Gemini (disabled by default).
    ///
    /// `agy` has no lean mode, so an automatic wake is off until the user asks for it.
    pub fn gemini_default() -> Self {
        Self {
            enabled: false,
            renew_token: true,
            wake_session: false,
            cooldown_seconds: 900,
            model: String::new(),
            effort: EffortLevel::Default,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub polling: PollingConfig,
    #[serde(default)]
    pub thresholds: ThresholdsConfig,
    #[serde(default)]
    pub alerts: AlertsConfig,
    #[serde(default)]
    pub taskbar: TaskbarConfig,
    #[serde(default)]
    pub card: CardConfig,
    #[serde(default = "ProviderConfig::claude_default")]
    pub claude: ProviderConfig,
    #[serde(default = "ProviderConfig::codex_default")]
    pub codex: ProviderConfig,
    #[serde(default = "ProviderConfig::gemini_default")]
    pub gemini: ProviderConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            polling: PollingConfig::default(),
            thresholds: ThresholdsConfig::default(),
            alerts: AlertsConfig::default(),
            taskbar: TaskbarConfig::default(),
            card: CardConfig::default(),
            claude: ProviderConfig::claude_default(),
            codex: ProviderConfig::codex_default(),
            gemini: ProviderConfig::gemini_default(),
        }
    }
}

impl Config {
    /// Return the provider section for `provider`.
    pub fn provider(&self, provider: ProviderId) -> &ProviderConfig {
        match provider {
            ProviderId::Claude => &self.claude,
            ProviderId::Codex => &self.codex,
            ProviderId::Gemini => &self.gemini,
        }
    }

    /// Parse a TOML document leniently, falling back per section (per field for alerts and
    /// providers) on invalid values and honoring legacy `[session_refresh]` defaults.
    pub fn from_toml_lenient(input: &str) -> Self {
        let Ok(value) = input.parse::<toml::Value>() else {
            return Self::default();
        };
        let Some(table) = value.as_table() else {
            return Self::default();
        };

        let legacy_refresh = table.get("session_refresh").and_then(|v| v.as_table());

        let polling = parse_section(table, "polling").unwrap_or_default();
        let thresholds = parse_section(table, "thresholds").unwrap_or_default();
        let alerts = parse_alerts_section(table);
        let taskbar = parse_taskbar_section(table);
        let card = parse_section(table, "card").unwrap_or_default();
        let claude = parse_provider_section(
            table,
            "claude",
            legacy_refresh,
            ProviderConfig::claude_default(),
        );
        let codex = parse_provider_section(
            table,
            "codex",
            legacy_refresh,
            ProviderConfig::codex_default(),
        );
        // The legacy switch is older than Gemini, so it never applies to it.
        let gemini =
            parse_provider_section(table, "gemini", None, ProviderConfig::gemini_default());

        let mut cfg = Self {
            polling,
            thresholds,
            alerts,
            taskbar,
            card,
            claude,
            codex,
            gemini,
        };
        cfg.sanitize();
        cfg
    }

    /// Clamp out-of-range numeric settings into valid bounds.
    pub fn sanitize(&mut self) {
        self.polling.interval_seconds = self.polling.interval_seconds.clamp(10, 3600);
        self.thresholds.amber_below = self.thresholds.amber_below.clamp(1.0, 99.0);
        self.thresholds.red_below = self.thresholds.red_below.clamp(1.0, 99.0);
        self.claude.cooldown_seconds = self.claude.cooldown_seconds.clamp(60, 86_400);
        self.codex.cooldown_seconds = self.codex.cooldown_seconds.clamp(60, 86_400);
        self.gemini.cooldown_seconds = self.gemini.cooldown_seconds.clamp(60, 86_400);
        self.alerts
            .low_thresholds
            .retain(|&t| (1..=99).contains(&t));
        self.alerts.low_thresholds.sort_by(|a, b| b.cmp(a));
        self.alerts.low_thresholds.dedup();
        self.taskbar.sanitize();
    }
}

fn parse_section<T: for<'de> Deserialize<'de>>(
    root: &toml::map::Map<String, toml::Value>,
    name: &str,
) -> Option<T> {
    let section = root.get(name)?.clone();
    section.try_into::<T>().ok()
}

/// Read each `[alerts]` field on its own, so one invalid value keeps the other settings.
fn parse_alerts_section(root: &toml::map::Map<String, toml::Value>) -> AlertsConfig {
    let mut alerts = AlertsConfig::default();
    let Some(section) = root.get("alerts").and_then(|v| v.as_table()) else {
        return alerts;
    };
    let bool_field = |key: &str| section.get(key).and_then(|v| v.as_bool());
    let time_field = |key: &str| {
        section
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|value| parse_hhmm(value).is_some())
            .map(str::to_string)
    };

    if let Some(levels) = section.get("low_thresholds").and_then(parse_low_thresholds) {
        alerts.low_thresholds = levels;
    }
    if let Some(v) = bool_field("reset_alerts") {
        alerts.reset_alerts = v;
    }
    if let Some(v) = bool_field("quiet_hours_enabled") {
        alerts.quiet_hours_enabled = v;
    }
    if let Some(v) = time_field("quiet_hours_start") {
        alerts.quiet_hours_start = v;
    }
    if let Some(v) = time_field("quiet_hours_end") {
        alerts.quiet_hours_end = v;
    }
    alerts
}

/// Read each `[taskbar]` field on its own, so one invalid value keeps the other settings.
fn parse_taskbar_section(root: &toml::map::Map<String, toml::Value>) -> TaskbarConfig {
    let mut taskbar = TaskbarConfig::default();
    let Some(section) = root.get("taskbar").and_then(|v| v.as_table()) else {
        return taskbar;
    };
    if let Some(enabled) = section.get("enabled").and_then(|v| v.as_bool()) {
        taskbar.enabled = enabled;
    }
    if let Some(providers) = parse_names(section.get("providers"), ProviderId::from_key) {
        taskbar.providers = providers;
    }
    for provider in ProviderId::ALL {
        let value = section.get(&format!("{}_items", provider.key()));
        if let Some(items) = parse_names(value, TaskbarItem::from_key) {
            *taskbar.items_mut(provider) = items;
        }
    }
    taskbar
}

/// Read a list of names, leaving out the unknown ones.
///
/// An empty list is a choice. No list, or a list with only unknown names, gives `None`.
fn parse_names<T>(value: Option<&toml::Value>, parse: fn(&str) -> Option<T>) -> Option<Vec<T>> {
    let names = value?.as_array()?;
    let known: Vec<T> = names
        .iter()
        .filter_map(|name| parse(name.as_str()?))
        .collect();
    (names.is_empty() || !known.is_empty()).then_some(known)
}

/// Keep the valid levels of a threshold list. An empty list is a choice (no alerts); a list
/// with only invalid levels is a mistake and gives `None`.
fn parse_low_thresholds(value: &toml::Value) -> Option<Vec<u8>> {
    let items = value.as_array()?;
    let levels: Vec<u8> = items
        .iter()
        .filter_map(|item| u8::try_from(item.as_integer()?).ok())
        .filter(|level| (1..=99).contains(level))
        .collect();
    (items.is_empty() || !levels.is_empty()).then_some(levels)
}

fn parse_provider_section(
    root: &toml::map::Map<String, toml::Value>,
    name: &str,
    legacy: Option<&toml::map::Map<String, toml::Value>>,
    mut default_cfg: ProviderConfig,
) -> ProviderConfig {
    if let Some(leg) = legacy {
        if let Some(enabled) = leg.get("enabled").and_then(|v| v.as_bool()) {
            default_cfg.renew_token = enabled;
            default_cfg.wake_session = enabled;
        }
        if let Some(cooldown) = leg
            .get("cooldown_seconds")
            .and_then(|v| v.as_integer().map(|i| i as f64).or_else(|| v.as_float()))
            && cooldown >= 0.0
        {
            default_cfg.cooldown_seconds = cooldown as u64;
        }
    }

    let Some(section) = root.get(name).and_then(|v| v.as_table()) else {
        return default_cfg;
    };

    if let Some(v) = section.get("enabled").and_then(|v| v.as_bool()) {
        default_cfg.enabled = v;
    }
    if let Some(v) = section.get("renew_token").and_then(|v| v.as_bool()) {
        default_cfg.renew_token = v;
    }
    if let Some(v) = section.get("wake_session").and_then(|v| v.as_bool()) {
        default_cfg.wake_session = v;
    }
    if let Some(v) = section
        .get("cooldown_seconds")
        .and_then(|v| v.as_integer().map(|i| i as f64).or_else(|| v.as_float()))
        && v >= 0.0
    {
        default_cfg.cooldown_seconds = v as u64;
    }
    if let Some(v) = section.get("model").and_then(|v| v.as_str()) {
        default_cfg.model = v.to_string();
    }
    if let Some(v) = section.get("effort").and_then(|v| v.as_str()) {
        default_cfg.effort = EffortLevel::from_str_lossy(v);
    }

    default_cfg
}
