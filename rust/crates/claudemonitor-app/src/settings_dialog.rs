//! Controller of the Slint settings window: its callbacks, its pending edits, and what it shows.
//!
//! It talks to the application only through the [`Inbox`], so tests run it without a desktop.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use chrono::Utc;
use claudemonitor_core::config::{Config, TaskbarConfig};
use claudemonitor_core::models::{EffortLevel, ProviderId, Reading};
use claudemonitor_core::state::{AppState, Msg};
use claudemonitor_core::time::{Clock, SystemClock};
use claudemonitor_sources::ProviderRegistry;
use claudemonitor_win::d2d::RgbaBitmap;
use claudemonitor_win::dpi::detect_apps_theme;
use claudemonitor_win::platform::{AutostartManager, open_folder_in_explorer};
use slint::{CloseRequestResponse, ComponentHandle, PlatformError, SharedString};

use crate::SettingsWindow;
use crate::card_picker::CardPicker;
use crate::inbox::Inbox;
use crate::label_editor::{EditorInput, LabelEditor};
use crate::logging::default_log_dir;
use crate::settings_bridge::{
    PendingSettings, ProjectFilter, SettingsCommit, TAB_CARD, TAB_USAGE,
    allowance_filter_from_indices, apply_form_to_window, dpi_from_scale_factor, effort_from_index,
    provider_from_index, read_window_into_pending, sync_live_views_to_window, tab_reads_saved_data,
};
use crate::workers::mcp_servers_for;

/// What the settings window needs from the application.
pub struct SettingsDialogDeps {
    pub inbox: Inbox,
    pub registry: Arc<ProviderRegistry>,
    pub autostart: AutostartManager,
    pub executable_path: PathBuf,
    /// Codex's `config.toml`, which names the MCP servers a nudge switches off.
    pub codex_config: PathBuf,
}

impl SettingsDialogDeps {
    /// Return whether the application starts at sign-in.
    fn autostart_enabled(&self) -> bool {
        self.autostart
            .is_enabled(&self.executable_path)
            .unwrap_or(false)
    }

    /// Return the model that `provider`'s CLI uses when the model box is empty.
    fn default_model(&self, provider: ProviderId) -> String {
        self.registry
            .get(provider)
            .map(|source| source.default_model())
            .unwrap_or_default()
    }

    /// Write the sign-in entry. Returns a sentence for the user when that fails.
    fn save_autostart(&self, commit: &SettingsCommit) -> Result<(), String> {
        if !commit.autostart_changed {
            return Ok(());
        }
        self.autostart
            .set_enabled(commit.start_with_windows, &self.executable_path)
            .map_err(|err| {
                tracing::warn!(error = %err, "failed to update autostart entry");
                format!("Could not change \"Start with Windows\": {err}")
            })
    }
}

/// What changes while the window is in use.
struct DialogState {
    pending: PendingSettings,
    selected_provider: ProviderId,
    project_filter: ProjectFilter,
    visible: bool,
    /// The running configuration, which Apply puts the edits into.
    last_config: Config,
    /// The last usable readings, for the label editor.
    readings: BTreeMap<ProviderId, Reading>,
    label_editor: LabelEditor,
    card_picker: CardPicker,
    /// The taskbar switch as the application last had it.
    seen_taskbar_enabled: bool,
}

/// The settings window together with its state. Copies share both.
#[derive(Clone)]
pub struct SettingsDialog {
    window: Rc<SettingsWindow>,
    state: Rc<RefCell<DialogState>>,
    deps: Rc<SettingsDialogDeps>,
}

impl SettingsDialog {
    /// Create the hidden window and connect its callbacks.
    pub fn new(deps: Rc<SettingsDialogDeps>, config: &Config) -> Result<Self, PlatformError> {
        let window = SettingsWindow::new()?;
        if let Some(icon) = crate::app_icon::application_slint_icon() {
            window.set_app_icon(icon);
        }
        let dpi = dpi_from_scale_factor(window.window().scale_factor());
        let label_editor = LabelEditor::new(&window, dpi);
        let card_picker = CardPicker::new(&window);
        let dialog = Self {
            window: Rc::new(window),
            state: Rc::new(RefCell::new(DialogState {
                pending: PendingSettings::from_config(config, deps.autostart_enabled()),
                selected_provider: ProviderId::Claude,
                project_filter: ProjectFilter::All,
                visible: false,
                last_config: config.clone(),
                readings: BTreeMap::new(),
                label_editor,
                card_picker,
                seen_taskbar_enabled: config.taskbar.enabled,
            })),
            deps,
        };
        dialog.connect_form_callbacks();
        dialog.connect_taskbar_callbacks();
        dialog.connect_provider_callbacks();
        dialog.connect_live_tab_callbacks();
        dialog.connect_closing_callbacks();
        Ok(dialog)
    }

    /// Return the Slint window.
    pub fn window(&self) -> &SettingsWindow {
        &self.window
    }

    /// Return whether the window is open.
    pub fn is_visible(&self) -> bool {
        self.state.borrow().visible
    }

    /// Return whether the user can see the Usage tab now.
    pub fn is_usage_tab_visible(&self) -> bool {
        self.is_visible() && self.window.get_active_tab() == TAB_USAGE
    }

    /// Return the DPI of the monitor that shows the open window.
    pub fn dpi(&self) -> Option<u32> {
        self.is_visible()
            .then(|| dpi_from_scale_factor(self.window.window().scale_factor()))
    }

    /// Return the physical pixels the Usage chart has, once the window has a layout.
    pub fn chart_pixel_size(&self) -> Option<(u32, u32)> {
        let size = |pixels: i32| u32::try_from(pixels).ok().filter(|&size| size > 0);
        Some((
            size(self.window.get_usage_chart_pixel_width())?,
            size(self.window.get_usage_chart_pixel_height())?,
        ))
    }

    /// Show the window, at `initial_tab` if one is given, and restore it when minimized.
    ///
    /// A window that is already open keeps its pending edits.
    pub fn open(&self, state: &AppState, initial_tab: Option<usize>, chart: Option<&RgbaBitmap>) {
        self.follow_taskbar_switch(state);
        {
            let mut d = self.state.borrow_mut();
            if !d.visible {
                d.pending
                    .reset(&state.config, self.deps.autostart_enabled());
                d.last_config = state.config.clone();
            }
            d.visible = true;
        }
        if let Some(tab) = initial_tab {
            self.window.set_active_tab(tab as i32);
        }
        self.window.set_validation_error(SharedString::new());
        self.show_pending_form();
        self.sync_live_views(state, chart);

        self.window.window().set_minimized(false);
        if let Err(err) = self.window.show() {
            tracing::error!(error = %err, "failed to show the settings window");
        }
    }

    /// Bring an open window up to date after the application state changed.
    pub fn on_state_changed(&self, state: &AppState, chart: Option<&RgbaBitmap>) {
        self.follow_taskbar_switch(state);
        if self.is_visible() {
            self.sync_live_views(state, chart);
        }
    }

    /// Drop the pending edits and hide the window.
    pub fn close(&self) {
        {
            let mut d = self.state.borrow_mut();
            d.pending.discard();
            d.label_editor.reset();
            d.visible = false;
        }
        self.window.set_validation_error(SharedString::new());
        let _ = self.window.hide();
    }

    /// Take over a taskbar switch that the tray menu changed, so that Apply keeps it.
    fn follow_taskbar_switch(&self, state: &AppState) {
        let enabled = state.config.taskbar.enabled;
        let (shown, dirty) = {
            let mut d = self.state.borrow_mut();
            if d.seen_taskbar_enabled == enabled {
                return;
            }
            d.seen_taskbar_enabled = enabled;
            d.last_config.taskbar.enabled = enabled;
            d.pending.rebase_taskbar(enabled);
            (d.pending.draft().taskbar.enabled, d.pending.is_dirty())
        };
        self.window.set_taskbar_enabled(shown);
        self.window.set_dirty(dirty);
    }

    /// Put everything that is not a pending edit into the window.
    fn sync_live_views(&self, state: &AppState, chart: Option<&RgbaBitmap>) {
        self.state.borrow_mut().readings = state.last_good_readings.clone();
        self.show_label_editor();
        self.show_card_designs(state);
        let d = self.state.borrow();
        sync_live_views_to_window(
            &self.window,
            state,
            d.selected_provider,
            d.project_filter,
            chart,
        );
    }

    /// Draw the usage card in every design while the user can see the Card tab.
    fn show_card_designs(&self, state: &AppState) {
        if self.window.get_active_tab() != TAB_CARD {
            return;
        }
        let view = state.usage_card_view(SystemClock.now_utc(), SystemClock.now_local_hm());
        let dpi = dpi_from_scale_factor(self.window.window().scale_factor());
        let picker = &mut self.state.borrow_mut().card_picker;
        picker.show_pictures(&view, dpi, detect_apps_theme());
    }

    /// Show the pending layout of the taskbar label, with icons for the current monitor.
    fn show_label_editor(&self) {
        let dpi = dpi_from_scale_factor(self.window.window().scale_factor());
        self.use_label_editor(|editor, window, input| {
            editor.follow_dpi(dpi);
            editor.show(window, input);
        });
    }

    /// Call `action` with the label editor and the data that it shows.
    fn use_label_editor<T>(
        &self,
        action: impl FnOnce(&mut LabelEditor, &SettingsWindow, &EditorInput) -> T,
    ) -> T {
        let d = &mut *self.state.borrow_mut();
        let form = d.pending.draft();
        let mut tracked = ProviderId::ALL.to_vec();
        tracked.retain(|&provider| form.provider(provider).enabled);
        let input = EditorInput {
            taskbar: &form.taskbar,
            tracked,
            readings: &d.readings,
            now: Utc::now(),
        };
        action(&mut d.label_editor, &self.window, &input)
    }

    /// Put the pending edits into the window's controls.
    fn show_pending_form(&self) {
        let d = self.state.borrow();
        let default_model = self.deps.default_model(d.selected_provider);
        apply_form_to_window(
            &self.window,
            &d.pending,
            d.selected_provider,
            &default_model,
        );
    }

    /// Read the window's controls into the pending edits.
    fn read_form(&self) {
        let mut d = self.state.borrow_mut();
        let selected = d.selected_provider;
        read_window_into_pending(&self.window, &mut d.pending, selected);
    }

    /// Return the provider, model, effort, and MCP servers a CLI command is made from.
    ///
    /// These are the values on the screen, applied or not.
    fn command_inputs(&self) -> (ProviderId, String, EffortLevel, Vec<String>) {
        let provider = self.state.borrow().selected_provider;
        (
            provider,
            self.window.get_provider_model().to_string(),
            effort_from_index(self.window.get_provider_effort_index()),
            mcp_servers_for(provider, &self.deps.codex_config),
        )
    }

    /// Apply the pending edits. The window stays open when something could not be saved.
    fn commit(&self, close_on_success: bool) {
        self.read_form();
        let outcome = {
            let mut d = self.state.borrow_mut();
            let base = d.last_config.clone();
            match d.pending.commit(&base) {
                Ok(commit) => {
                    let saved = self.deps.save_autostart(&commit);
                    if saved.is_err() {
                        d.pending.restore_autostart_baseline();
                    }
                    d.last_config = commit.config.clone();
                    if commit.config_changed {
                        self.deps
                            .inbox
                            .send(Msg::SettingsApplied(Box::new(commit.config)));
                    }
                    saved
                }
                Err(errors) => Err(errors
                    .first()
                    .map(|error| error.message().to_string())
                    .unwrap_or_default()),
            }
        };

        self.window
            .set_dirty(self.state.borrow().pending.is_dirty());
        match outcome {
            Ok(()) if close_on_success => self.close(),
            Ok(()) => self.window.set_validation_error(SharedString::new()),
            Err(message) => self.window.set_validation_error(message.into()),
        }
    }

    /// Connect edits, tab changes, and the log folder button.
    fn connect_form_callbacks(&self) {
        let dialog = self.clone();
        self.window.on_form_edited(move || {
            dialog.read_form();
            dialog.show_label_editor();
            dialog.window.set_validation_error(SharedString::new());
        });

        let inbox = self.deps.inbox.clone();
        self.window.on_tab_changed(move |tab| {
            if tab_reads_saved_data(tab) {
                inbox.send(Msg::TabOpened);
            } else if tab == TAB_CARD {
                // The next state update brings the pictures of the designs.
                inbox.send(Msg::StaleCheck);
            }
        });

        self.window.on_open_log_folder(|| {
            let dir = default_log_dir();
            let _ = std::fs::create_dir_all(&dir);
            open_in_shell(&dir);
        });
    }

    /// Connect the label editor of the Taskbar tab.
    fn connect_taskbar_callbacks(&self) {
        let dialog = self.clone();
        self.window.on_label_pointer_pressed(move |x, y| {
            dialog.use_label_editor(|editor, window, input| editor.press(window, input, (x, y)));
        });
        let dialog = self.clone();
        self.window.on_label_pointer_moved(move |x, y| {
            dialog.use_label_editor(|editor, window, input| editor.move_to(window, input, (x, y)));
        });
        let dialog = self.clone();
        self.window.on_label_pointer_released(move |x, y| {
            let changed = dialog
                .use_label_editor(|editor, window, input| editor.release(window, input, (x, y)));
            if let Some(taskbar) = changed {
                dialog.edit_taskbar(taskbar);
            }
            dialog.show_label_editor();
            // The part below the pointer is another one now.
            dialog.use_label_editor(|editor, window, input| editor.move_to(window, input, (x, y)));
        });
        let dialog = self.clone();
        self.window.on_label_pointer_cancelled(move || {
            dialog.use_label_editor(|editor, _, _| editor.cancel());
            dialog.show_label_editor();
        });
        let dialog = self.clone();
        self.window.on_label_key_used(move |key| {
            let result =
                dialog.use_label_editor(|editor, window, input| editor.key(window, input, key));
            if let Some(taskbar) = result.changed {
                dialog.edit_taskbar(taskbar);
            }
            dialog.show_label_editor();
            result.is_used
        });
        let dialog = self.clone();
        self.window.on_label_reset_clicked(move || {
            let enabled = dialog.window.get_taskbar_enabled();
            dialog.edit_taskbar(TaskbarConfig {
                enabled,
                ..TaskbarConfig::default()
            });
            dialog.show_label_editor();
        });
        let dialog = self.clone();
        self.window
            .on_label_editor_resized(move || dialog.show_label_editor());
    }

    /// Put a new layout of the taskbar label into the pending edits.
    fn edit_taskbar(&self, taskbar: TaskbarConfig) {
        let dirty = {
            let pending = &mut self.state.borrow_mut().pending;
            pending.edit(|form| form.taskbar = taskbar);
            pending.is_dirty()
        };
        self.window.set_dirty(dirty);
        self.window.set_validation_error(SharedString::new());
    }

    /// Connect the controls of the Providers tab.
    fn connect_provider_callbacks(&self) {
        let dialog = self.clone();
        self.window.on_provider_selected(move |index| {
            dialog.read_form();
            dialog.state.borrow_mut().selected_provider = provider_from_index(index);
            dialog.show_pending_form();
            // The next state update brings the summary, Last run, and Run now of this provider.
            dialog.deps.inbox.send(Msg::StaleCheck);
        });

        let dialog = self.clone();
        self.window.on_open_usage_online(move || {
            let provider = dialog.state.borrow().selected_provider;
            open_in_shell(Path::new(provider.usage_url()));
        });

        let dialog = self.clone();
        self.window.on_copy_command(move || {
            let (provider, model, effort, mcp_servers) = dialog.command_inputs();
            dialog.deps.inbox.send(Msg::CopyCommandRequested {
                provider,
                model,
                effort,
                mcp_servers,
            });
        });

        let dialog = self.clone();
        self.window.on_run_now(move || {
            let (provider, model, effort, mcp_servers) = dialog.command_inputs();
            dialog.deps.inbox.send(Msg::ManualRunRequested {
                provider,
                model,
                effort,
                mcp_servers,
            });
        });

        let inbox = self.deps.inbox.clone();
        self.window
            .on_refresh_local_usage(move || inbox.send(Msg::TabOpened));
    }

    /// Connect the filters and Refresh buttons of the Usage and Projects tabs.
    fn connect_live_tab_callbacks(&self) {
        let inbox = self.deps.inbox.clone();
        self.window.on_usage_filter_changed(move |window, period| {
            let filter = allowance_filter_from_indices(window, period);
            inbox.send(Msg::AllowanceFilterChanged(filter));
        });

        let dialog = self.clone();
        self.window.on_refresh_usage_history(move || {
            let filter = allowance_filter_from_indices(
                dialog.window.get_usage_window_index(),
                dialog.window.get_usage_period_index(),
            );
            dialog.deps.inbox.send(Msg::AllowanceFilterChanged(filter));
        });

        let inbox = self.deps.inbox.clone();
        self.window
            .on_usage_chart_resized(move || inbox.send(Msg::StaleCheck));

        let dialog = self.clone();
        self.window.on_project_filter_changed(move |index| {
            dialog.state.borrow_mut().project_filter = ProjectFilter::from_index(index);
            dialog.deps.inbox.send(Msg::StaleCheck);
        });

        let inbox = self.deps.inbox.clone();
        self.window
            .on_refresh_projects(move || inbox.send(Msg::TabOpened));
    }

    /// Connect OK, Cancel, Apply, and the close button of the title bar.
    fn connect_closing_callbacks(&self) {
        let dialog = self.clone();
        self.window.on_apply_clicked(move || dialog.commit(false));

        let dialog = self.clone();
        self.window.on_ok_clicked(move || dialog.commit(true));

        let dialog = self.clone();
        self.window.on_cancel_clicked(move || dialog.close());

        // The close button hides the window and leaves the application running.
        let dialog = self.clone();
        self.window.window().on_close_requested(move || {
            dialog.close();
            CloseRequestResponse::KeepWindowShown
        });
    }
}

/// Open a folder or a web page with the program Windows has for it.
fn open_in_shell(target: &Path) {
    if let Err(err) = open_folder_in_explorer(target) {
        tracing::warn!(error = %err, "failed to open {}", target.display());
    }
}
