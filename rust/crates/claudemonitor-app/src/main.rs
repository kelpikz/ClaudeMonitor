//! ClaudeMonitor Windows desktop application entry point and composition root.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use claudemonitor_app::SINGLE_INSTANCE_MUTEX;
use claudemonitor_app::inbox::{Inbox, event_loop_waker};
use claudemonitor_app::live::LiveEffectExecutor;
use claudemonitor_app::logging::{default_log_path, init_logging, install_panic_hook};
use claudemonitor_app::poll_cmd::run_poll_command;
use claudemonitor_app::runtime::AppRuntime;
use claudemonitor_app::timer::{DEFAULT_STALE_TICK, ScheduleTimer};
use claudemonitor_core::state::Msg;
use claudemonitor_core::time::{Clock, SystemClock};
use claudemonitor_sources::allowance_store::default_allowance_db_path;
use claudemonitor_sources::session_store::default_session_db_path;
use claudemonitor_sources::{
    AllowanceHistoryStore, CliRunner, ConfigStore, ProviderRegistry, SessionHistoryStore,
};
use claudemonitor_win::dpi::enable_per_monitor_dpi_awareness;
use claudemonitor_win::platform::{AutostartManager, SingleInstanceGuard, set_app_user_model_id};

const APP_USER_MODEL_ID: &str = "ClaudeMonitor.Desktop";

thread_local! {
    static MAIN_RUNTIME: RefCell<Option<AppRuntime<LiveEffectExecutor>>> = const { RefCell::new(None) };
}

/// Give the runtime to `action`. Does nothing before startup, after shutdown, and while an
/// outer call holds the runtime. That outer call drains the inbox to its end.
fn with_main_runtime(action: impl FnOnce(&mut AppRuntime<LiveEffectExecutor>)) {
    MAIN_RUNTIME.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut()
            && let Some(runtime) = guard.as_mut()
        {
            action(runtime);
        }
    });
}

/// Handle every message that waits in the inbox.
fn drain_main_inbox() {
    with_main_runtime(|runtime| {
        runtime.drain_inbox();
    });
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("poll") {
        std::process::exit(run_poll_command());
    }

    // Must run before any Win32 or Slint window is created.
    let _ = enable_per_monitor_dpi_awareness();
    let _ = set_app_user_model_id(APP_USER_MODEL_ID);
    let _ = init_logging(default_log_path());
    install_panic_hook();

    let _instance_guard = match SingleInstanceGuard::acquire(SINGLE_INSTANCE_MUTEX) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            tracing::info!("another ClaudeMonitor instance is already running; exiting");
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "failed to acquire single-instance mutex");
            return;
        }
    };

    let autostart = AutostartManager::default_for_app();
    let exe_path = std::env::current_exe().unwrap_or_default();
    if let Err(err) = autostart.repair_if_enabled(&exe_path) {
        tracing::warn!(error = %err, "failed to repair autostart entry");
    }

    let config_store = ConfigStore::default();
    let config = config_store.load_or_seed();
    let allowance_store = Arc::new(AllowanceHistoryStore::new(default_allowance_db_path()));
    let session_store = Arc::new(SessionHistoryStore::new(default_session_db_path()));
    let cli_runner = Arc::new(CliRunner::new());
    let registry = Arc::new(ProviderRegistry::with_cli_runner(Arc::clone(&cli_runner)));
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);

    // `invoke_from_event_loop` refuses every call until a backend exists.
    if let Err(err) = slint::BackendSelector::new().select() {
        tracing::error!(error = %err, "failed to start the Slint backend");
        return;
    }

    let (inbox, receiver) = Inbox::channel(event_loop_waker(drain_main_inbox));
    let timer = ScheduleTimer::start(inbox.clone(), Arc::clone(&clock), DEFAULT_STALE_TICK);
    let executor = LiveEffectExecutor::new(
        Arc::clone(&clock),
        registry,
        cli_runner,
        config_store,
        allowance_store,
        session_store,
        autostart,
        exe_path,
        inbox.clone(),
        timer,
    );

    let runtime = AppRuntime::with_inbox(config, executor, clock, inbox, receiver);
    MAIN_RUNTIME.with(|slot| {
        *slot.borrow_mut() = Some(runtime);
    });

    // The first tick runs inside the event loop. Its drain also takes every message that was
    // sent while the surfaces were created.
    slint::Timer::single_shot(Duration::ZERO, || {
        with_main_runtime(|runtime| {
            runtime.dispatch(Msg::Tick);
        });
        drain_main_inbox();
    });

    if let Err(err) = slint::run_event_loop_until_quit() {
        tracing::error!(error = %err, "Slint event loop exited with error");
    }

    MAIN_RUNTIME.with(|slot| {
        slot.borrow_mut().take();
    });
}
