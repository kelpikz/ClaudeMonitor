//! Production Windows [`EffectExecutor`] wiring Win32 surfaces, Slint settings,
//! SQLite stores, HTTP/CLI worker threads, and the dedicated schedule timer.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use claudemonitor_core::models::{
    AllowanceFilter, AllowanceObservation, AllowanceReport, ProviderId, SurfaceFailureReason,
    SurfaceId, TaskbarLabelView, ThemeMode, TrayView, UsageCardView,
};
use claudemonitor_core::placement::place_taskbar_label;
use claudemonitor_core::state::{AppState, Effect, Msg};
use claudemonitor_core::time::Clock;
use claudemonitor_sources::{
    AllowanceHistoryStore, CliRunner, ConfigStore, ProviderRegistry, SessionHistoryStore,
    codex_home,
};
use claudemonitor_win::bridge::Win32WindowHandle;
use claudemonitor_win::chart_art::render_allowance_chart;
use claudemonitor_win::d2d::{D2dRenderer, RgbaBitmap};
use claudemonitor_win::dpi::{detect_apps_theme, detect_system_theme, system_dpi};
use claudemonitor_win::error::WinError;
use claudemonitor_win::platform::{AutostartManager, copy_text_to_clipboard};
use claudemonitor_win::pointer::PointerEvent;
use claudemonitor_win::taskbar::TaskbarLabelSurface;
use claudemonitor_win::tray::{TrayAction, TrayMenuState, TraySurface, request_tray_menu};
use claudemonitor_win::usage_card::{UsageCardSurface, top_center};

use crate::inbox::Inbox;
use crate::runtime::EffectExecutor;
use crate::settings_bridge::{TAB_USAGE, chart_canvas_size};
use crate::settings_dialog::{SettingsDialog, SettingsDialogDeps};
use crate::surfaces::{CardRender, CardToggle, SurfaceHealth};
use crate::timer::{ScheduleTimer, TimerHandle};
use crate::workers::{
    self, ActiveJobs, LiveCliProcess, LogRoots, NudgeRequest, RunGate, spawn_reporting,
    spawn_thread,
};
use crate::writer::{AllowanceReload, OrderedWriter, WriteJob, WriteTargets};

/// How long after a card was dismissed a tray click still belongs to that dismissal.
const DISMISSING_CLICK: Duration = Duration::from_millis(250);

/// Windows sends theme and display changes in bursts. The surfaces are drawn after the last.
const DISPLAY_CHANGE_DELAY: Duration = Duration::from_millis(200);

/// How long shutdown waits for a running CLI. A killed Codex can lose its renewed token.
const NUDGE_SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// How long shutdown waits for the last writes to disk.
const WRITER_SHUTDOWN_WAIT: Duration = Duration::from_secs(3);

/// The usage card window, shared with the tray callback that toggles it.
type SharedCard = Rc<RefCell<Option<UsageCardSurface>>>;

/// Production [`EffectExecutor`] executing every reducer [`Effect`] on Windows.
pub struct LiveEffectExecutor {
    clock: Arc<dyn Clock>,
    registry: Arc<ProviderRegistry>,
    cli_runner: Arc<CliRunner>,
    allowance_store: Arc<AllowanceHistoryStore>,
    session_store: Arc<SessionHistoryStore>,
    log_roots: LogRoots,
    codex_config: PathBuf,
    write_targets: Arc<WriteTargets>,
    writer: Option<OrderedWriter<WriteJob>>,
    running_nudges: ActiveJobs,
    log_scans: Arc<RunGate>,
    tray: Option<TraySurface>,
    taskbar: Option<TaskbarLabelSurface>,
    taskbar_health: Rc<SurfaceHealth>,
    label_pointer: LabelPointer,
    usage_card: SharedCard,
    card_toggle: Rc<CardToggle>,
    settings_deps: Rc<SettingsDialogDeps>,
    settings_dialog: Option<SettingsDialog>,
    timer: Option<ScheduleTimer>,
    chart: ChartCache,
}

impl LiveEffectExecutor {
    /// Construct the production executor and create the native Win32 surfaces on the main thread.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        clock: Arc<dyn Clock>,
        registry: Arc<ProviderRegistry>,
        cli_runner: Arc<CliRunner>,
        config_store: ConfigStore,
        allowance_store: Arc<AllowanceHistoryStore>,
        session_store: Arc<SessionHistoryStore>,
        autostart: AutostartManager,
        executable_path: PathBuf,
        inbox: Inbox,
        timer: ScheduleTimer,
    ) -> Self {
        let codex_config = codex_home().join("config.toml");
        let card_toggle = Rc::new(CardToggle::default());
        let usage_card = create_usage_card(&inbox, &card_toggle);
        let tray = create_tray(&inbox, &card_toggle, &usage_card, timer.handle());

        let taskbar_health = Rc::new(SurfaceHealth::new(SurfaceId::TaskbarLabel));
        let label_pointer = LabelPointer {
            inbox: inbox.clone(),
            card_toggle: Rc::clone(&card_toggle),
            tray: tray.as_ref().map(TraySurface::window_handle),
        };
        let taskbar = create_taskbar(&inbox, &taskbar_health, &label_pointer);

        let write_targets = Arc::new(WriteTargets {
            config_store,
            allowance_store: Arc::clone(&allowance_store),
            clock: Arc::clone(&clock),
            inbox: inbox.clone(),
        });

        Self {
            clock,
            registry: Arc::clone(&registry),
            cli_runner,
            allowance_store,
            session_store,
            log_roots: LogRoots::discover_default(),
            codex_config: codex_config.clone(),
            writer: start_writer(&write_targets),
            write_targets,
            running_nudges: ActiveJobs::default(),
            log_scans: Arc::default(),
            tray,
            taskbar,
            taskbar_health,
            label_pointer,
            usage_card,
            card_toggle,
            settings_deps: Rc::new(SettingsDialogDeps {
                inbox,
                registry,
                autostart,
                executable_path,
                codex_config,
            }),
            settings_dialog: None,
            timer: Some(timer),
            chart: ChartCache::new(),
        }
    }

    /// Fetch one provider on a thread of its own.
    fn start_fetch(&self, provider: ProviderId, inbox: &Inbox) {
        let clock = Arc::clone(&self.clock);
        let failure = move |_reason: String| workers::failed_fetch(provider, clock.now_utc());
        let Some(source) = self.registry.get(provider) else {
            tracing::error!(?provider, "no source is registered for this provider");
            inbox.send(failure(String::new()));
            return;
        };
        let ticket = self.running_nudges.begin();
        let name = format!("fetch-{}", provider.key());
        spawn_reporting(
            |body| spawn_thread(name, body),
            inbox,
            move || {
                let _ticket = ticket;
                Msg::Fetched(source.fetch())
            },
            failure,
        );
    }

    /// Run one provider's CLI on a thread of its own.
    fn start_nudge(&self, request: NudgeRequest, inbox: &Inbox) {
        let (provider, reason, manual) = (request.provider, request.reason, request.manual);
        let failure_clock = Arc::clone(&self.clock);
        let clock = Arc::clone(&self.clock);
        let runner = Arc::clone(&self.cli_runner);
        let codex_config = self.codex_config.clone();
        let ticket = self.running_nudges.begin();
        let name = format!("nudge-{}", provider.key());
        spawn_reporting(
            |body| spawn_thread(name, body),
            inbox,
            move || {
                let _ticket = ticket;
                let mcp_servers = workers::mcp_servers_for(provider, &codex_config);
                let process = LiveCliProcess::new(&runner);
                workers::run_nudge(&request, &mcp_servers, &process, clock.as_ref())
            },
            move |detail| {
                workers::failed_nudge(provider, reason, manual, detail, failure_clock.now_utc())
            },
        );
    }

    /// Give one write to the writer thread, or do it here when there is no such thread.
    fn write(&self, job: WriteJob) {
        let refused = match &self.writer {
            Some(writer) => writer.submit(job).err(),
            None => Some(job),
        };
        if let Some(job) = refused {
            self.write_targets.perform(job);
        }
    }

    /// Save one poll. An open Usage tab gets a new report after that.
    fn save_history(&self, observation: AllowanceObservation, state: &AppState) {
        let usage_tab_visible = self
            .settings_dialog
            .as_ref()
            .is_some_and(SettingsDialog::is_usage_tab_visible);
        self.write(WriteJob::SaveHistory {
            observation,
            reload: usage_tab_visible.then(|| AllowanceReload {
                filter: state.allowance_filter,
                enabled: workers::enabled_providers(&state.config),
            }),
        });
    }

    /// Read the saved polls on a thread of its own.
    fn load_allowance_history(&self, filter: AllowanceFilter, state: &AppState, inbox: &Inbox) {
        let store = Arc::clone(&self.allowance_store);
        let now = self.clock.now_utc();
        let enabled = workers::enabled_providers(&state.config);
        let tx = inbox.clone();
        let body = Box::new(move || {
            tx.send(workers::load_allowance_report(
                &store, filter, now, &enabled,
            ));
        });
        log_spawn_error(spawn_thread("load-allowance-history".to_string(), body));
    }

    /// Scan the CLI logs. One scan runs at a time, and at most one more waits for it.
    fn start_log_scan(&self, inbox: &Inbox) {
        if !self.log_scans.request() {
            return;
        }
        let gate = Arc::clone(&self.log_scans);
        let store = Arc::clone(&self.session_store);
        let roots = self.log_roots.clone();
        let clock = Arc::clone(&self.clock);
        let tx = inbox.clone();
        let body = Box::new(move || {
            gate.run_requested(|| {
                tx.send(workers::scan_local_usage(&store, &roots, clock.now_utc()));
            });
        });
        if log_spawn_error(spawn_thread("scan-session-logs".to_string(), body)) {
            self.log_scans.reset();
        }
    }

    /// Draw the tray icon, its tooltip, and its menu lines.
    fn render_tray(&mut self, view: &TrayView, state: &AppState) {
        let Some(tray) = self.tray.as_mut() else {
            return;
        };
        let menu_state = TrayMenuState {
            taskbar_visible: state.config.taskbar.enabled,
            taskbar_available: state.taskbar_healthy(),
            taskbar_unavailable_reason: state
                .surface_failures
                .get(&SurfaceId::TaskbarLabel)
                .map(|reason| reason.display_reason()),
        };
        if let Err(err) = tray.update(view, menu_state) {
            tracing::warn!(error = %err, "tray update failed");
        }
    }

    /// Draw the taskbar label and report when it fails or works again.
    fn render_taskbar(&mut self, view: &TaskbarLabelView, state: &AppState, inbox: &Inbox) {
        if self.taskbar.is_none() {
            // It could not be created before. A failure is reported again by this call.
            self.taskbar = create_taskbar(inbox, &self.taskbar_health, &self.label_pointer);
        }
        let Some(taskbar) = self.taskbar.as_mut() else {
            return;
        };
        let theme: ThemeMode = detect_system_theme();
        match taskbar.apply(view, state.config.taskbar.enabled, theme) {
            Ok(()) => {
                if let Some(msg) = self.taskbar_health.on_drawn(!state.taskbar_healthy()) {
                    inbox.send(msg);
                }
            }
            Err(reason) => {
                tracing::warn!(?reason, "taskbar label surface failed");
                inbox.send(self.taskbar_health.on_failed(reason));
            }
        }
    }

    /// Open the usage card, or draw into it when it is open already.
    fn render_usage_card(&mut self, view: &UsageCardView, inbox: &Inbox) {
        let mut slot = self.usage_card.borrow_mut();
        let Some(card) = slot.as_mut() else {
            return;
        };
        let theme = detect_apps_theme();
        let label_top = self
            .taskbar
            .as_ref()
            .and_then(TaskbarLabelSurface::screen_rect)
            .map(top_center);
        let opened = match (self.card_toggle.on_render(card.is_visible()), label_top) {
            (CardRender::Skip, _) => Ok(()),
            (CardRender::Update, _) => {
                if let Err(err) = card.update_if_visible(view, theme) {
                    tracing::warn!(error = %err, "usage card update failed");
                }
                Ok(())
            }
            (CardRender::Preview, Some(anchor)) => card.preview(view, anchor, theme),
            (CardRender::ShowAboveLabel, Some(anchor)) => card.show(view, Some(anchor), theme),
            (CardRender::Preview | CardRender::ShowAboveLabel, None) => Err(
                SurfaceFailureReason::WindowUnavailable("the taskbar label is hidden".to_string()),
            ),
            (CardRender::Show, _) => card.show(view, None, theme),
        };
        if let Err(reason) = opened {
            tracing::warn!(?reason, "usage card could not be shown");
            self.card_toggle.on_closed();
            inbox.send(Msg::CloseCard);
        }
    }

    /// Open the settings window, which is created the first time.
    fn open_settings(&mut self, state: &AppState, initial_tab: Option<usize>, inbox: &Inbox) {
        if self.settings_dialog.is_none() {
            match SettingsDialog::new(Rc::clone(&self.settings_deps), &state.config) {
                Ok(dialog) => self.settings_dialog = Some(dialog),
                Err(err) => tracing::error!(error = %err, "failed to create the settings window"),
            }
        }
        let Some(dialog) = &self.settings_dialog else {
            return;
        };
        let dpi = dialog.dpi().unwrap_or_else(system_dpi);
        let size = chart_size(dialog, dpi);
        let chart = self
            .chart
            .bitmap(state.allowance_report.as_ref(), size, dpi);
        dialog.open(state, initial_tab, chart);
        inbox.send(Msg::TabOpened);
    }

    /// Remove every surface at once, let running work end, and then stop the event loop.
    fn shut_down(&mut self) {
        if let Some(mut timer) = self.timer.take() {
            timer.stop();
        }
        if let Some(dialog) = self.settings_dialog.take() {
            dialog.close();
        }
        if let Some(mut card) = self.usage_card.borrow_mut().take() {
            card.hide();
        }
        if let Some(mut taskbar) = self.taskbar.take() {
            taskbar.hide();
        }
        self.tray.take();

        if !self.running_nudges.wait_until_idle(NUDGE_SHUTDOWN_WAIT) {
            tracing::warn!("a CLI run did not end before shutdown");
        }
        if let Some(mut writer) = self.writer.take()
            && !writer.finish(WRITER_SHUTDOWN_WAIT)
        {
            tracing::warn!("some writes did not end before shutdown");
        }
        let _ = slint::quit_event_loop();
    }
}

/// Log a thread that could not start. Returns whether there was such an error.
fn log_spawn_error(spawned: io::Result<()>) -> bool {
    if let Err(err) = &spawned {
        tracing::error!(error = %err, "failed to start a worker thread");
    }
    spawned.is_err()
}

/// Start the thread that does every write to disk.
fn start_writer(targets: &Arc<WriteTargets>) -> Option<OrderedWriter<WriteJob>> {
    let targets = Arc::clone(targets);
    OrderedWriter::start("disk-writer", move |job| targets.perform(job))
        .inspect_err(|err| tracing::error!(error = %err, "failed to start the writer thread"))
        .ok()
}

/// Everything that the pointer on the taskbar label can act on.
#[derive(Clone)]
struct LabelPointer {
    inbox: Inbox,
    card_toggle: Rc<CardToggle>,
    /// The window that owns the menu of the tray icon.
    tray: Option<Win32WindowHandle>,
}

impl LabelPointer {
    /// Show or close the usage card, or open the menu of the tray icon.
    fn handle(&self, event: PointerEvent) {
        let msg = match event {
            PointerEvent::Rest => self.card_toggle.on_hover_start(),
            PointerEvent::Leave => self.card_toggle.on_hover_end(),
            PointerEvent::LeftClick => self.card_toggle.on_label_click(),
            PointerEvent::RightClick => {
                self.open_menu();
                None
            }
        };
        if let Some(msg) = msg {
            self.inbox.send(msg);
        }
    }

    /// Open the menu of the tray icon at the pointer.
    fn open_menu(&self) {
        if let Some(tray) = self.tray
            && let Err(err) = request_tray_menu(tray)
        {
            tracing::warn!(error = %err, "the tray menu could not be opened");
        }
    }
}

/// Create the tray icon and connect its clicks and menu to the inbox.
fn create_tray(
    inbox: &Inbox,
    card_toggle: &Rc<CardToggle>,
    usage_card: &SharedCard,
    timer: TimerHandle,
) -> Option<TraySurface> {
    let inbox = inbox.clone();
    let card_toggle = Rc::clone(card_toggle);
    let usage_card = Rc::clone(usage_card);
    let on_action = move |action| match action {
        TrayAction::LeftClick => {
            let dismissed_by_click = usage_card.try_borrow().is_ok_and(|card| {
                card.as_ref()
                    .is_some_and(|card| card.recently_dismissed(DISMISSING_CLICK))
            });
            if let Some(msg) = card_toggle.on_click(dismissed_by_click) {
                inbox.send(msg);
            }
        }
        TrayAction::RefreshNow => inbox.send(Msg::UserRefresh),
        TrayAction::ToggleTaskbar => inbox.send(Msg::ToggleTaskbar),
        TrayAction::OpenUsage => inbox.send(Msg::OpenSettings {
            initial_tab: Some(TAB_USAGE as usize),
        }),
        TrayAction::OpenSettings => inbox.send(Msg::OpenSettings { initial_tab: None }),
        TrayAction::Quit => inbox.send(Msg::Quit),
        TrayAction::TaskbarCreated => inbox.send(Msg::TaskbarChanged),
        // A stale check draws the tray, the label, and an open card again.
        TrayAction::DisplayOrThemeChanged => timer.request_stale_check(DISPLAY_CHANGE_DELAY),
    };
    TraySurface::new(on_action)
        .inspect_err(|err| tracing::error!(error = %err, "failed to create tray surface"))
        .ok()
}

/// Create the usage card and report when the user dismisses it.
fn create_usage_card(inbox: &Inbox, card_toggle: &Rc<CardToggle>) -> SharedCard {
    let inbox = inbox.clone();
    let card_toggle = Rc::clone(card_toggle);
    let card = UsageCardSurface::new(move || {
        card_toggle.on_closed();
        inbox.send(Msg::CloseCard);
    });
    Rc::new(RefCell::new(
        card.inspect_err(|err| tracing::warn!(error = %err, "failed to create usage card surface"))
            .ok(),
    ))
}

/// Create the taskbar label and connect the pointer on it to the card and the menu.
///
/// A failure, now or at a later reposition, goes to the inbox.
fn create_taskbar(
    inbox: &Inbox,
    health: &Rc<SurfaceHealth>,
    pointer: &LabelPointer,
) -> Option<TaskbarLabelSurface> {
    // Both sides of this callback use screen coordinates. The surface converts them itself.
    match TaskbarLabelSurface::new(Box::new(place_taskbar_label)) {
        Ok(mut surface) => {
            let pointer = pointer.clone();
            surface.set_on_pointer(move |event| pointer.handle(event));
            let inbox = inbox.clone();
            let health = Rc::clone(health);
            surface.set_on_reposition_failed(move |reason| inbox.send(health.on_failed(reason)));
            Some(surface)
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to create taskbar label surface");
            inbox.send(health.on_failed(WinError::into_window_unavailable(err)));
            None
        }
    }
}

/// Everything the Usage chart is drawn from. An equal key means an equal bitmap.
#[derive(PartialEq)]
struct ChartKey {
    report: AllowanceReport,
    size: (u32, u32),
    dpi: u32,
    theme: ThemeMode,
}

/// Return the physical pixels to draw the Usage chart with.
fn chart_size(dialog: &SettingsDialog, dpi: u32) -> (u32, u32) {
    dialog
        .chart_pixel_size()
        .unwrap_or_else(|| chart_canvas_size(dpi))
}

/// The Usage chart, drawn again only when something in it changed.
struct ChartCache {
    renderer: Option<D2dRenderer>,
    drawn: Option<(ChartKey, Option<RgbaBitmap>)>,
}

impl ChartCache {
    /// Start with no chart.
    fn new() -> Self {
        Self {
            renderer: D2dRenderer::new().ok(),
            drawn: None,
        }
    }

    /// Return the chart of `report` with `size` pixels at `dpi` in the current theme.
    fn bitmap(
        &mut self,
        report: Option<&AllowanceReport>,
        size: (u32, u32),
        dpi: u32,
    ) -> Option<&RgbaBitmap> {
        let renderer = self.renderer.as_ref()?;
        let key = ChartKey {
            report: report?.clone(),
            size,
            dpi,
            theme: detect_apps_theme(),
        };
        if self.drawn.as_ref().is_none_or(|(drawn, _)| *drawn != key) {
            let (width, height) = size;
            let bitmap =
                render_allowance_chart(renderer, &key.report, width, height, dpi, key.theme)
                    .inspect_err(
                        |err| tracing::warn!(error = %err, "failed to render allowance chart"),
                    )
                    .ok();
            self.drawn = Some((key, bitmap));
        }
        self.drawn.as_ref()?.1.as_ref()
    }
}

impl EffectExecutor for LiveEffectExecutor {
    fn execute(&mut self, effect: Effect, state: &AppState, inbox: &Inbox) {
        match effect {
            Effect::StartFetch(provider) => self.start_fetch(provider, inbox),
            Effect::StartNudge {
                provider,
                reason,
                manual,
                model,
                effort,
            } => self.start_nudge(
                NudgeRequest {
                    provider,
                    reason,
                    manual,
                    model,
                    effort,
                },
                inbox,
            ),
            Effect::SaveHistory(observation) => self.save_history(observation, state),
            Effect::SaveConfig(config) => self.write(WriteJob::SaveConfig(config)),
            Effect::CopyToClipboard(text) => {
                if let Err(err) = copy_text_to_clipboard(&text) {
                    tracing::warn!(error = %err, "failed to copy command to clipboard");
                }
            }
            Effect::RenderTray(view) => self.render_tray(&view, state),
            Effect::RenderTaskbar(view) => self.render_taskbar(&view, state, inbox),
            Effect::RenderUsageCard(view) => self.render_usage_card(&view, inbox),
            Effect::Notify(event) => {
                if let Some(tray) = self.tray.as_mut()
                    && let Err(err) = tray.show_notification(&event)
                {
                    tracing::warn!(error = %err, "desktop notification failed");
                }
            }
            Effect::LoadAllowanceHistory(filter) => {
                self.load_allowance_history(filter, state, inbox);
            }
            Effect::StartLogScan => self.start_log_scan(inbox),
            Effect::OpenSettingsDialog(initial_tab) => {
                self.open_settings(state, initial_tab, inbox);
            }
            Effect::Shutdown => self.shut_down(),
        }
    }

    fn sync_deadlines(&mut self, deadlines: &BTreeMap<ProviderId, DateTime<Utc>>) {
        if let Some(timer) = &self.timer {
            timer.set_deadlines(deadlines.clone());
        }
    }

    fn after_msg(&mut self, state: &AppState, _inbox: &Inbox) {
        if let Some(dialog) = &self.settings_dialog {
            let chart = dialog.dpi().and_then(|dpi| {
                let size = chart_size(dialog, dpi);
                self.chart
                    .bitmap(state.allowance_report.as_ref(), size, dpi)
            });
            dialog.on_state_changed(state, chart);
        }
        if !state.card_open
            && let Some(card) = self.usage_card.borrow_mut().as_mut()
        {
            card.hide();
        }
    }
}
