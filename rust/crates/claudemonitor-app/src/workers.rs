//! Pure-ish worker helpers executed on short-lived threads by `LiveEffectExecutor`
//! and synchronously in tests.

use std::any::Any;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use claudemonitor_core::allowance::build_allowance_report;
use claudemonitor_core::cli_command::{cli_arguments, parse_cli_reply};
use claudemonitor_core::config::Config;
use claudemonitor_core::gemini_log::merge_gemini_records;
use claudemonitor_core::models::{
    AllowanceFilter, AllowancePeriod, CliReply, EffortLevel, FetchError, NudgeReason, ProviderId,
    Reading,
};
use claudemonitor_core::projects::build_local_usage_report;
use claudemonitor_core::session_logs::{
    merge_claude_records, merge_codex_records, parse_claude_log, parse_codex_log,
};
use claudemonitor_core::state::Msg;
use claudemonitor_core::time::{Clock, ObservedAt};
use claudemonitor_sources::{
    AllowanceHistoryStore, CliProcessOutput, CliRunner, SessionHistoryStore, claude_log_roots,
    codex::configured_mcp_servers_from_config, codex_log_roots, gemini_conversation_roots,
};

use crate::inbox::Inbox;

/// Default timeout for a single CLI nudge process.
pub const DEFAULT_NUDGE_TIMEOUT: Duration = Duration::from_secs(120);

/// The work of one thread.
pub type ThreadBody = Box<dyn FnOnce() + Send + 'static>;

/// Start `body` on a new named thread.
pub fn spawn_thread(name: String, body: ThreadBody) -> io::Result<()> {
    thread::Builder::new().name(name).spawn(body).map(drop)
}

/// Run `job` through `spawn` and always send exactly one message for it.
///
/// `failure` makes that message when the thread cannot start or the job panics. Without one,
/// the reducer would wait for the job for ever.
pub fn spawn_reporting(
    spawn: impl FnOnce(ThreadBody) -> io::Result<()>,
    inbox: &Inbox,
    job: impl FnOnce() -> Msg + Send + 'static,
    failure: impl Fn(String) -> Msg + Send + Clone + 'static,
) {
    let worker_inbox = inbox.clone();
    let worker_failure = failure.clone();
    let body = Box::new(move || {
        let msg = catch_unwind(AssertUnwindSafe(job))
            .unwrap_or_else(|panic| worker_failure(panic_message(panic.as_ref())));
        worker_inbox.send(msg);
    });
    if let Err(err) = spawn(body) {
        tracing::error!(error = %err, "failed to start a worker thread");
        inbox.send(failure(format!("could not start a worker thread: {err}")));
    }
}

/// Read the text of a caught panic.
fn panic_message(panic: &(dyn Any + Send)) -> String {
    let text = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no details");
    format!("internal error: {text}")
}

/// The result of a fetch that ended without a reading.
pub fn failed_fetch(provider: ProviderId, now: DateTime<Utc>) -> Msg {
    Msg::Fetched(Reading {
        provider,
        observed_at: ObservedAt(now),
        five_hour: None,
        seven_day: None,
        error: Some(FetchError::Unknown),
        status_code: None,
        retry_after_seconds: None,
    })
}

/// The result of a CLI run that ended without a reply.
pub fn failed_nudge(
    provider: ProviderId,
    reason: Option<NudgeReason>,
    manual: bool,
    detail: String,
    finished_at: DateTime<Utc>,
) -> Msg {
    let reply = failed_reply(detail, None);
    crate::logging::log_nudge_result(provider, reason, manual, &reply);
    Msg::NudgeFinished {
        provider,
        manual,
        reply,
        finished_at,
    }
}

/// Counts running jobs, so that shutdown can wait for them.
#[derive(Clone, Default)]
pub struct ActiveJobs {
    shared: Arc<(Mutex<usize>, Condvar)>,
}

/// One running job. Dropping it ends the job, also when the job panics.
pub struct JobTicket {
    jobs: ActiveJobs,
}

impl ActiveJobs {
    /// Count one more job until the returned ticket is dropped.
    pub fn begin(&self) -> JobTicket {
        *self.shared.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        JobTicket { jobs: self.clone() }
    }

    /// Wait up to `timeout` until no job runs. Returns whether that happened.
    pub fn wait_until_idle(&self, timeout: Duration) -> bool {
        let (count, ended) = &*self.shared;
        let guard = count.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = ended
            .wait_timeout_while(guard, timeout, |running| *running > 0)
            .unwrap_or_else(|e| e.into_inner());
        *guard == 0
    }
}

impl Drop for JobTicket {
    fn drop(&mut self) {
        let (count, ended) = &*self.jobs.shared;
        *count.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        ended.notify_all();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum GatePhase {
    #[default]
    Idle,
    Running,
    RunningWithOneMoreWanted,
}

/// Lets one run happen at a time and remembers at most one more request.
#[derive(Default)]
pub struct RunGate {
    phase: Mutex<GatePhase>,
}

impl RunGate {
    /// Ask for a run. Returns whether the caller must start one now.
    pub fn request(&self) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        let start = *phase == GatePhase::Idle;
        *phase = if start {
            GatePhase::Running
        } else {
            GatePhase::RunningWithOneMoreWanted
        };
        start
    }

    /// End a run. Returns whether another one was asked for meanwhile and must run now.
    fn finish(&self) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        let again = *phase == GatePhase::RunningWithOneMoreWanted;
        *phase = if again {
            GatePhase::Running
        } else {
            GatePhase::Idle
        };
        again
    }

    /// Call `run` for the current request and for one that arrives meanwhile.
    ///
    /// A run that panics still ends, so the next request can start.
    pub fn run_requested(&self, run: impl Fn()) {
        loop {
            let _ = catch_unwind(AssertUnwindSafe(&run));
            if !self.finish() {
                return;
            }
        }
    }

    /// Forget every request, because the run could not be started.
    pub fn reset(&self) {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) = GatePhase::Idle;
    }
}

/// Return the MCP servers that `provider`'s command has to switch off.
///
/// Only Codex needs their names. Both Copy command and every CLI run read them here, so the
/// copied command is the command that runs.
pub fn mcp_servers_for(provider: ProviderId, codex_config: &Path) -> Vec<String> {
    match provider {
        ProviderId::Codex => configured_mcp_servers_from_config(codex_config),
        ProviderId::Claude | ProviderId::Gemini => Vec::new(),
    }
}

/// Parameters for one provider CLI nudge invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NudgeRequest {
    pub provider: ProviderId,
    pub reason: Option<NudgeReason>,
    pub manual: bool,
    pub model: String,
    pub effort: EffortLevel,
}

/// Abstract process runner so nudge execution is unit-testable without spawning real CLIs.
pub trait CliProcess: Send + Sync {
    /// Run `program` with `args` under `provider`'s exclusive lock and `timeout`.
    fn run(
        &self,
        provider: ProviderId,
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> CliProcessOutput;
}

/// Production [`CliProcess`] backed by [`CliRunner`] (Job Object tree kill + per-provider mutex).
pub struct LiveCliProcess<'a> {
    runner: &'a CliRunner,
}

impl<'a> LiveCliProcess<'a> {
    /// Wrap a shared [`CliRunner`].
    pub fn new(runner: &'a CliRunner) -> Self {
        Self { runner }
    }
}

impl CliProcess for LiveCliProcess<'_> {
    fn run(
        &self,
        provider: ProviderId,
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> CliProcessOutput {
        self.runner.run_exclusive(provider, program, args, timeout)
    }
}

/// Local CLI log folders for each provider.
#[derive(Debug, Clone)]
pub struct LogRoots {
    pub claude: Vec<PathBuf>,
    pub codex: Vec<PathBuf>,
    pub gemini: Vec<PathBuf>,
}

impl LogRoots {
    /// Discover the standard log folders of every CLI on this machine.
    pub fn discover_default() -> Self {
        Self {
            claude: claude_log_roots(),
            codex: codex_log_roots(),
            gemini: gemini_conversation_roots(),
        }
    }
}

/// Return all providers currently enabled in `config`, in canonical display order.
pub fn enabled_providers(config: &Config) -> Vec<ProviderId> {
    ProviderId::ALL
        .into_iter()
        .filter(|&p| config.provider(p).enabled)
        .collect()
}

/// Build the lean CLI argv, run the provider CLI, parse its JSON reply, and return `Msg::NudgeFinished`.
pub fn run_nudge(
    request: &NudgeRequest,
    codex_mcp_servers: &[String],
    process: &dyn CliProcess,
    clock: &dyn Clock,
) -> Msg {
    let args = cli_arguments(
        request.provider,
        &request.model,
        request.effort,
        codex_mcp_servers,
    );
    let output = process.run(
        request.provider,
        request.provider.cli_executable(),
        &args,
        DEFAULT_NUDGE_TIMEOUT,
    );
    let finished_at = clock.now_utc();
    let reply = process_output_to_reply(request.provider, &output);
    crate::logging::log_nudge_result(request.provider, request.reason, request.manual, &reply);
    Msg::NudgeFinished {
        provider: request.provider,
        manual: request.manual,
        reply,
        finished_at,
    }
}

/// A reply that holds only the reason of the failure.
fn failed_reply(detail: String, duration_seconds: Option<f64>) -> CliReply {
    CliReply {
        succeeded: false,
        detail,
        input_tokens: None,
        output_tokens: None,
        reply_text: String::new(),
        cost_usd: None,
        duration_seconds,
    }
}

/// Convert a [`CliProcessOutput`] into a parsed [`CliReply`].
fn process_output_to_reply(provider: ProviderId, output: &CliProcessOutput) -> CliReply {
    if let Some(ref spawn_err) = output.spawn_error {
        return failed_reply(
            format!("Could not start {}: {spawn_err}", provider.cli_executable()),
            Some(output.duration_seconds),
        );
    }
    if output.timed_out {
        return failed_reply(
            format!("{} CLI timed out", provider.label()),
            Some(output.duration_seconds),
        );
    }

    let exit_code = output.exit_code.unwrap_or(-1);
    let mut reply = parse_cli_reply(provider, exit_code, &output.stdout, &output.stderr);
    reply.duration_seconds = Some(output.duration_seconds);
    reply
}

/// Read persisted allowance observations for `filter` and produce `Msg::AllowanceLoaded`.
pub fn load_allowance_report(
    store: &AllowanceHistoryStore,
    filter: AllowanceFilter,
    now: DateTime<Utc>,
    enabled: &[ProviderId],
) -> Msg {
    let since = match filter.period {
        AllowancePeriod::Hours24 => now - ChronoDuration::hours(24),
        AllowancePeriod::Days7 => now - ChronoDuration::days(7),
    };
    let snapshot = match store.read_snapshot(since, now) {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(error = %err, "failed to read allowance history");
            Default::default()
        }
    };
    let report = build_allowance_report(
        &snapshot.observations,
        &snapshot.latest,
        &snapshot.last_good,
        filter,
        now,
        enabled,
    );
    Msg::AllowanceLoaded(report)
}

/// Incrementally scan the local logs of every CLI and produce `Msg::LocalUsageLoaded`.
pub fn scan_local_usage(store: &SessionHistoryStore, roots: &LogRoots, now: DateTime<Utc>) -> Msg {
    let mut all_records = Vec::new();
    let mut warnings = Vec::new();

    match store.scan_roots_detailed(ProviderId::Claude, &roots.claude, |content, fallback| {
        parse_claude_log(content.lines(), fallback)
    }) {
        Ok(res) => {
            all_records.extend(merge_claude_records(res.records));
            warnings.extend(res.warnings);
        }
        Err(err) => {
            warnings.push(format!("Claude log scan failed: {err}"));
        }
    }

    match store.scan_roots_detailed(ProviderId::Codex, &roots.codex, |content, fallback| {
        parse_codex_log(content.lines(), fallback)
    }) {
        Ok(res) => {
            let merged = merge_codex_records(&res.records);
            all_records.extend(merged);
            warnings.extend(res.warnings);
        }
        Err(err) => {
            warnings.push(format!("Codex log scan failed: {err}"));
        }
    }

    match store.scan_gemini_conversations(&roots.gemini) {
        Ok(res) => {
            all_records.extend(merge_gemini_records(res.records));
            warnings.extend(res.warnings);
        }
        Err(err) => {
            warnings.push(format!("Gemini log scan failed: {err}"));
        }
    }

    let report = build_local_usage_report(&all_records, &warnings, now);
    Msg::LocalUsageLoaded(report)
}
