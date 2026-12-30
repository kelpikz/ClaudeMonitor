//! Provider CLI subprocess runner with per-provider mutual exclusion and Windows Job Object tree cleanup.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use claudemonitor_core::models::ProviderId;

use crate::cli_session::{EnvChange, apply_env_changes};

/// Quiet empty folder name under `%TEMP%` so CLIs do not load repo `CLAUDE.md`/`AGENTS.md`.
pub const QUIET_NUDGE_DIR_NAME: &str = "claudemonitor-nudge";

/// Win32 creation flag preventing a console window from flashing in windowed builds.
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Win32 creation flag starting the primary thread suspended so the child joins its Job Object
/// before executing a single instruction (prevents a `.cmd` shim from spawning descendants early).
#[cfg(windows)]
pub(crate) const CREATE_SUSPENDED: u32 = 0x0000_0004;

/// Toolhelp snapshot flag requesting all threads so we can resume a suspended child's primary thread.
#[cfg(windows)]
const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;

/// Thread access right required by `ResumeThread`.
#[cfg(windows)]
const THREAD_SUSPEND_RESUME: u32 = 0x0002;

/// `PATHEXT` used when the environment has none.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// The `PATHEXT` entries that `Command` can start. The others (`.JS`, `.VBS`) need a script host.
const RUNNABLE_EXTENSIONS: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];

/// Longest wait for a killed process to end, and for the last output after a process ended.
pub(crate) const CLEANUP_LIMIT: Duration = Duration::from_secs(5);

/// Result of running one provider CLI subprocess.
#[derive(Debug, Clone, PartialEq)]
pub struct CliProcessOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub duration_seconds: f64,
    pub spawn_error: Option<String>,
}

/// Return (and ensure) the empty quiet folder `%TEMP%\claudemonitor-nudge`.
pub fn quiet_nudge_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(QUIET_NUDGE_DIR_NAME);
    if let Err(err) = std::fs::create_dir_all(&dir) {
        tracing::warn!(path = %dir.display(), error = %err, "unable to create quiet nudge dir");
    }
    dir
}

/// Find the file that a bare program name such as `codex` starts, as a Windows shell does.
///
/// `Command` finds only `.exe` files by a bare name, but npm installs a CLI as `codex.cmd`.
/// A name that is not found is returned as it is, so the spawn reports the error.
pub fn resolve_executable(program: &str) -> PathBuf {
    let pathext = std::env::var("PATHEXT").ok();
    resolve_executable_in(
        program,
        std::env::var_os("PATH").as_deref(),
        pathext.as_deref(),
    )
}

/// [`resolve_executable`] with `PATH` and `PATHEXT` given by the caller.
///
/// The current folder is never searched, and neither are relative `PATH` entries, so a file
/// there cannot take the place of the real CLI.
pub fn resolve_executable_in(
    program: &str,
    path_env: Option<&OsStr>,
    pathext_env: Option<&str>,
) -> PathBuf {
    let as_given = PathBuf::from(program);
    let file_names = candidate_file_names(program, &runnable_extensions(pathext_env));
    let first_file = |to_path: &dyn Fn(&str) -> PathBuf| {
        file_names
            .iter()
            .map(|name| to_path(name))
            .find(|candidate| candidate.is_file())
    };

    if program.contains(['\\', '/']) {
        return first_file(&|name| PathBuf::from(name)).unwrap_or(as_given);
    }
    path_env
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| first_file(&|name| dir.join(name)))
        .unwrap_or(as_given)
}

/// Return the extensions of `PATHEXT` that `Command` can start, in order and in lower case.
fn runnable_extensions(pathext_env: Option<&str>) -> Vec<String> {
    let runnable_in = |list: &str| -> Vec<String> {
        list.split(';')
            .map(|extension| extension.trim().to_ascii_lowercase())
            .filter(|extension| RUNNABLE_EXTENSIONS.contains(&extension.as_str()))
            .collect()
    };
    let configured = runnable_in(pathext_env.unwrap_or(DEFAULT_PATHEXT));
    if configured.is_empty() {
        runnable_in(DEFAULT_PATHEXT)
    } else {
        configured
    }
}

/// Return the file names `program` can mean, best first.
///
/// A name with no runnable extension is never tried as it is: npm puts a shell script named
/// `codex` next to `codex.cmd`, and Windows cannot start it.
fn candidate_file_names(program: &str, extensions: &[String]) -> Vec<String> {
    let lower = program.to_ascii_lowercase();
    if RUNNABLE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) {
        return vec![program.to_string()];
    }
    extensions
        .iter()
        .map(|extension| format!("{program}{extension}"))
        .collect()
}

/// Send everything a child writes to `pipe` through a channel, from a thread of its own.
///
/// The channel closes when the last process that holds the pipe closes it.
fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    if let Some(mut reader) = pipe {
        thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while let Ok(count) = reader.read(&mut chunk) {
                if count == 0 || sender.send(chunk[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
    }
    receiver
}

/// Collect the output of a pipe as lossy UTF-8, until the pipe closes or `deadline` passes.
///
/// A process that outlives the CLI can hold the pipe open, so this must not wait for ever.
fn collect_output(chunks: &Receiver<Vec<u8>>, deadline: Instant) -> String {
    let mut bytes = Vec::new();
    while let Ok(chunk) = chunks.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        bytes.extend(chunk);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// RAII wrapper around a Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
#[cfg(windows)]
pub(crate) struct JobObjectGuard {
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
#[repr(C)]
struct ThreadEntry32 {
    dw_size: u32,
    cnt_usage: u32,
    th32_thread_id: u32,
    th32_owner_process_id: u32,
    tp_base_pri: i32,
    tp_delta_pri: i32,
    dw_flags: u32,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    /// Win32 `CreateJobObjectW` (called with null security attributes and anonymous name).
    fn CreateJobObjectW(
        lp_job_attributes: *const std::ffi::c_void,
        lp_name: *const u16,
    ) -> *mut std::ffi::c_void;
    fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut std::ffi::c_void;
    fn Thread32First(h_snapshot: *mut std::ffi::c_void, lpte: *mut ThreadEntry32) -> i32;
    fn Thread32Next(h_snapshot: *mut std::ffi::c_void, lpte: *mut ThreadEntry32) -> i32;
    fn OpenThread(
        dw_desired_access: u32,
        b_inherit_handle: i32,
        dw_thread_id: u32,
    ) -> *mut std::ffi::c_void;
    fn ResumeThread(h_thread: *mut std::ffi::c_void) -> u32;
}

/// Resume every suspended thread belonging to `pid` after it has been assigned to its Job Object.
#[cfg(windows)]
pub(crate) fn resume_process_threads(pid: u32) -> std::io::Result<()> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};

    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snap.is_null() || snap as isize == -1 {
        return Err(std::io::Error::last_os_error());
    }

    let mut resumed = 0usize;
    let mut last_err: Option<std::io::Error> = None;
    let mut entry = ThreadEntry32 {
        dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
        cnt_usage: 0,
        th32_thread_id: 0,
        th32_owner_process_id: 0,
        tp_base_pri: 0,
        tp_delta_pri: 0,
        dw_flags: 0,
    };

    if unsafe { Thread32First(snap, &mut entry) } != 0 {
        loop {
            if entry.th32_owner_process_id == pid {
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32_thread_id) };
                if thread.is_null() {
                    last_err = Some(std::io::Error::last_os_error());
                } else {
                    let prev = unsafe { ResumeThread(thread) };
                    unsafe {
                        let _ = CloseHandle(HANDLE(thread));
                    }
                    if prev == u32::MAX {
                        last_err = Some(std::io::Error::last_os_error());
                    } else if prev > 0 {
                        resumed += 1;
                    }
                }
            }
            entry.dw_size = std::mem::size_of::<ThreadEntry32>() as u32;
            if unsafe { Thread32Next(snap, &mut entry) } == 0 {
                break;
            }
        }
    } else {
        last_err = Some(std::io::Error::last_os_error());
    }

    unsafe {
        let _ = CloseHandle(HANDLE(snap));
    }

    if resumed > 0 {
        Ok(())
    } else {
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::other(format!("no suspended primary thread found for pid {pid}"))
        }))
    }
}

#[cfg(windows)]
impl JobObjectGuard {
    /// Create a Job Object whose entire process tree is killed when the handle closes.
    pub(crate) fn create_kill_on_close() -> Option<Self> {
        use std::ptr;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if raw.is_null() {
            tracing::warn!("CreateJobObjectW returned null");
            return None;
        }
        let guard = Self {
            handle: HANDLE(raw),
        };
        guard
            .set_limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)
            .then_some(guard)
    }

    /// Replace this job's limit flags, reporting whether Windows accepted them.
    fn set_limits(&self, limits: windows::Win32::System::JobObjects::JOB_OBJECT_LIMIT) -> bool {
        use std::ffi::c_void;
        use std::mem::size_of;
        use windows::Win32::System::JobObjects::{
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = limits;
        let result = unsafe {
            SetInformationJobObject(
                self.handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if let Err(err) = &result {
            tracing::warn!(error = %err, "failed to set Job Object limits");
        }
        result.is_ok()
    }

    /// Close this job without stopping the helpers (an updater, say) that are still in it.
    fn release(self) {
        self.set_limits(windows::Win32::System::JobObjects::JOB_OBJECT_LIMIT::default());
    }

    /// Assign a spawned child process to this Job Object so all descendants belong to it.
    pub(crate) fn assign_child(&self, child: &Child) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;

        let process_handle = HANDLE(child.as_raw_handle());
        match unsafe { AssignProcessToJobObject(self.handle, process_handle) } {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(error = %err, "failed to assign child process to Job Object");
                false
            }
        }
    }

    /// Immediately terminate every process in this Job Object (including `.cmd` grandchildren).
    ///
    /// Reports whether Windows did it.
    pub(crate) fn terminate(&self) -> bool {
        use windows::Win32::System::JobObjects::TerminateJobObject;
        let result = unsafe { TerminateJobObject(self.handle, 1) };
        if let Err(err) = &result {
            tracing::warn!(error = %err, "TerminateJobObject returned an error");
        }
        result.is_ok()
    }
}

#[cfg(windows)]
impl Drop for JobObjectGuard {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Wait for `child` up to `timeout`, returning `true` if the child exited before the deadline.
#[cfg(windows)]
pub(crate) fn wait_for_child_with_timeout(child: &Child, timeout: Duration) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::WaitForSingleObject;

    let process_handle = HANDLE(child.as_raw_handle());
    let timeout_ms = timeout.as_millis().min((u32::MAX - 1) as u128) as u32;
    let wait_event = unsafe { WaitForSingleObject(process_handle, timeout_ms) };
    wait_event != WAIT_TIMEOUT
}

#[cfg(not(windows))]
fn wait_for_child_with_timeout(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {
                if Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return true,
        }
    }
}

/// Stop `child` and every process it started with `taskkill`, for a child that is in no job.
///
/// `taskkill` finds the tree through its parent, so this must run while `child` is alive.
#[cfg(windows)]
fn taskkill_process_tree(child: &Child) {
    use std::os::windows::process::CommandExt;

    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let taskkill = Path::new(&system_root)
        .join("System32")
        .join("taskkill.exe");
    let spawned = Command::new(taskkill)
        .args(["/T", "/F", "/PID", &child.id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    match spawned {
        Ok(mut killer) => {
            if !wait_for_child_with_timeout(&killer, CLEANUP_LIMIT) {
                let _ = killer.kill();
            }
        }
        Err(err) => tracing::warn!(error = %err, "unable to run taskkill"),
    }
}

/// Stop a timed-out `child` and everything it started, waiting only a bounded time for its end.
#[cfg(windows)]
pub(crate) fn kill_process_tree(child: &mut Child, job: Option<&JobObjectGuard>) {
    if !job.is_some_and(JobObjectGuard::terminate) {
        taskkill_process_tree(child);
    }
    let _ = child.kill();
    if !wait_for_child_with_timeout(child, CLEANUP_LIMIT) {
        tracing::warn!(pid = child.id(), "timed-out CLI process did not end");
    }
}

/// Describe a run that ended before a process existed.
fn spawn_failure(started: Instant, err: &std::io::Error) -> CliProcessOutput {
    CliProcessOutput {
        exit_code: None,
        stdout: String::new(),
        stderr: String::new(),
        timed_out: false,
        duration_seconds: started.elapsed().as_secs_f64(),
        spawn_error: Some(err.to_string()),
    }
}

/// Build the command for a CLI run: resolved program, no stdin, piped output, no window.
fn build_command(program: &str, args: &[String]) -> Command {
    let mut command = Command::new(resolve_executable(program));
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let quiet_dir = quiet_nudge_dir();
    if quiet_dir.is_dir() {
        command.current_dir(&quiet_dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Run a provider CLI command with `stdin=null`, `CREATE_NO_WINDOW`, and a tree kill on timeout.
///
/// `program` can be a bare name: see [`resolve_executable`].
pub fn run_cli_process(program: &str, args: &[String], timeout: Duration) -> CliProcessOutput {
    run_cli_process_with_env(program, args, &[], timeout)
}

/// [`run_cli_process`] with changes to the environment of the CLI.
pub fn run_cli_process_with_env(
    program: &str,
    args: &[String],
    env_changes: &[EnvChange],
    timeout: Duration,
) -> CliProcessOutput {
    let mut command = build_command(program, args);
    apply_env_changes(&mut command, env_changes);
    #[cfg(windows)]
    return run_command(command, timeout, JobObjectGuard::create_kill_on_close());
    #[cfg(not(windows))]
    run_command(command, timeout)
}

/// Run `command` to its end or to `timeout`, and collect its output.
///
/// With no usable `job`, a timeout stops the process tree with `taskkill`.
fn run_command(
    mut command: Command,
    timeout: Duration,
    #[cfg(windows)] job: Option<JobObjectGuard>,
) -> CliProcessOutput {
    let started = Instant::now();
    #[cfg(windows)]
    let start_suspended = job.is_some();
    #[cfg(windows)]
    if start_suspended {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return spawn_failure(started, &err),
    };
    #[cfg(windows)]
    let job = job.filter(|guard| guard.assign_child(&child));

    #[cfg(windows)]
    if start_suspended && let Err(err) = resume_process_threads(child.id()) {
        if let Some(guard) = job.as_ref() {
            let _ = guard.terminate();
        }
        let _ = child.kill();
        let _ = wait_for_child_with_timeout(&child, CLEANUP_LIMIT);
        return spawn_failure(started, &err);
    }

    let stdout_chunks = spawn_pipe_reader(child.stdout.take());
    let stderr_chunks = spawn_pipe_reader(child.stderr.take());

    #[cfg(windows)]
    let exited_in_time = wait_for_child_with_timeout(&child, timeout);
    #[cfg(not(windows))]
    let exited_in_time = wait_for_child_with_timeout(&mut child, timeout);

    let exit_code = if exited_in_time {
        #[cfg(windows)]
        if let Some(guard) = job {
            guard.release();
        }
        child.wait().ok().and_then(|status| status.code())
    } else {
        #[cfg(windows)]
        kill_process_tree(&mut child, job.as_ref());
        #[cfg(not(windows))]
        let _ = child.kill().and_then(|()| child.wait());
        None
    };

    let deadline = Instant::now() + CLEANUP_LIMIT;
    CliProcessOutput {
        exit_code,
        stdout: collect_output(&stdout_chunks, deadline),
        stderr: collect_output(&stderr_chunks, deadline),
        timed_out: !exited_in_time,
        duration_seconds: started.elapsed().as_secs_f64(),
        spawn_error: None,
    }
}

/// Coordinates CLI runs so auto and manual runs never execute the same provider concurrently.
pub struct CliRunner {
    locks: Mutex<HashMap<ProviderId, Arc<Mutex<()>>>>,
}

impl Default for CliRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl CliRunner {
    /// Create a new runner with an independent mutex for each provider.
    pub fn new() -> Self {
        let mut map = HashMap::new();
        for provider in ProviderId::ALL {
            map.insert(provider, Arc::new(Mutex::new(())));
        }
        Self {
            locks: Mutex::new(map),
        }
    }

    /// Return the mutex guarding concurrent CLI executions for `provider`.
    pub fn lock_for(&self, provider: ProviderId) -> Arc<Mutex<()>> {
        let mut guard = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(provider)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Run `f` while exclusively holding `provider`'s CLI mutex (blocking).
    pub fn with_provider_lock<T, F: FnOnce() -> T>(&self, provider: ProviderId, f: F) -> T {
        let provider_lock = self.lock_for(provider);
        let _guard = provider_lock.lock().unwrap_or_else(|e| e.into_inner());
        f()
    }

    /// Try to run `f` while holding `provider`'s CLI mutex without blocking.
    ///
    /// Returns `None` if another run for `provider` is already active.
    pub fn try_with_provider_lock<T, F: FnOnce() -> T>(
        &self,
        provider: ProviderId,
        f: F,
    ) -> Option<T> {
        let provider_lock = self.lock_for(provider);
        let _guard = match provider_lock.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::WouldBlock) => return None,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        };
        Some(f())
    }

    /// Run a CLI process exclusively for `provider` (blocking until any active run completes).
    pub fn run_exclusive(
        &self,
        provider: ProviderId,
        program: &str,
        args: &[String],
        timeout: Duration,
    ) -> CliProcessOutput {
        self.with_provider_lock(provider, || run_cli_process(program, args, timeout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn normal_cmd_captures_stdout_and_exit_code_zero() {
        let args: Vec<String> = vec!["/c".into(), "echo hello from nudge".into()];
        let out = run_cli_process("cmd.exe", &args, Duration::from_secs(5));

        assert!(!out.timed_out);
        assert_eq!(out.spawn_error, None);
        assert_eq!(out.exit_code, Some(0));
        assert!(
            out.stdout.contains("hello from nudge"),
            "stdout={:?}",
            out.stdout
        );
        assert!(out.duration_seconds >= 0.0);
    }

    #[test]
    fn cli_process_runs_inside_quiet_nudge_dir() {
        let args: Vec<String> = vec!["/c".into(), "cd".into()];
        let out = run_cli_process("cmd.exe", &args, Duration::from_secs(5));

        assert!(!out.timed_out);
        assert_eq!(out.exit_code, Some(0));
        assert!(
            out.stdout
                .to_ascii_lowercase()
                .contains(QUIET_NUDGE_DIR_NAME),
            "expected cwd to contain {QUIET_NUDGE_DIR_NAME}, got {:?}",
            out.stdout
        );
    }

    #[test]
    fn non_zero_exit_captures_stderr_and_code() {
        let args: Vec<String> = vec!["/c".into(), "echo bad stuff 1>&2 & exit /b 42".into()];
        let out = run_cli_process("cmd.exe", &args, Duration::from_secs(5));

        assert!(!out.timed_out);
        assert_eq!(out.spawn_error, None);
        assert_eq!(out.exit_code, Some(42));
        assert!(out.stderr.contains("bad stuff"), "stderr={:?}", out.stderr);
    }

    #[test]
    fn missing_program_reports_spawn_error_without_panicking() {
        let out = run_cli_process(
            "definitely-nonexistent-claudemonitor-binary-xyz",
            &[],
            Duration::from_secs(2),
        );

        assert!(!out.timed_out);
        assert_eq!(out.exit_code, None);
        assert!(out.spawn_error.is_some());
    }

    #[test]
    fn timeout_kills_entire_process_tree_including_grandchild() {
        // Run a `.cmd` shim (like `codex.cmd`) that spawns a grandchild `cmd.exe` running
        // an infinite loop holding the inherited stdout/stderr pipes. Without a Windows Job
        // Object tree kill, killing only the parent leaves the grandchild alive holding pipes.
        let tmp = tempfile::tempdir().unwrap();
        let shim = tmp.path().join("fake-codex.cmd");
        std::fs::write(
            &shim,
            "@echo off\r\ncmd.exe /c for /L %%i in (1,0,2) do @rem\r\n",
        )
        .unwrap();

        let started = Instant::now();
        let args: Vec<String> = vec!["/c".into(), shim.to_string_lossy().into_owned()];
        let out = run_cli_process("cmd.exe", &args, Duration::from_millis(300));
        let elapsed = started.elapsed();

        assert!(out.timed_out, "expected timeout, got {out:?}");
        assert_eq!(out.spawn_error, None);
        assert!(
            elapsed < Duration::from_secs(4),
            "grandchild held pipe open; elapsed={elapsed:?}"
        );
    }

    #[test]
    fn timeout_without_a_job_kills_the_tree_with_taskkill() {
        let tmp = tempfile::tempdir().unwrap();
        let shim = tmp.path().join("fake-codex.cmd");
        std::fs::write(
            &shim,
            "@echo off\r\necho started\r\ncmd.exe /c for /L %%i in (1,0,2) do @rem\r\n",
        )
        .unwrap();

        let command = build_command(&shim.to_string_lossy(), &[]);
        let started = Instant::now();
        let out = run_command(command, Duration::from_millis(700), None);

        assert!(out.timed_out);
        assert_eq!(out.exit_code, None);
        assert!(out.stdout.contains("started"), "stdout={:?}", out.stdout);
        // A grandchild that lives would hold the pipes for the whole cleanup limit.
        assert!(
            started.elapsed() < CLEANUP_LIMIT,
            "grandchild survived; elapsed={:?}",
            started.elapsed()
        );
    }

    /// A pipe that gives one chunk and is then held open by another process.
    struct HeldPipe {
        chunk: Option<&'static [u8]>,
        release: Receiver<()>,
    }

    impl Read for HeldPipe {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some(chunk) = self.chunk.take() else {
                let _ = self.release.recv();
                return Ok(0);
            };
            buf[..chunk.len()].copy_from_slice(chunk);
            Ok(chunk.len())
        }
    }

    #[test]
    fn a_pipe_held_open_gives_its_partial_output_at_the_deadline() {
        let (_still_open, release) = mpsc::channel();
        let chunks = spawn_pipe_reader(Some(HeldPipe {
            chunk: Some(b"partial"),
            release,
        }));
        let started = Instant::now();
        let output = collect_output(&chunks, started + Duration::from_millis(300));

        assert_eq!(output, "partial");
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_missing_pipe_gives_no_output_at_once() {
        let chunks = spawn_pipe_reader(None::<std::io::Empty>);
        let started = Instant::now();
        assert_eq!(collect_output(&chunks, started + CLEANUP_LIMIT), "");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// Create empty files in a new folder and return the folder.
    fn folder_with(names: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in names {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        dir
    }

    #[test]
    fn resolve_finds_an_npm_shim_and_not_the_shell_script_next_to_it() {
        let npm = folder_with(&["codex", "codex.ps1", "codex.cmd"]);
        let path = npm.path().as_os_str();
        let expected = npm.path().join("codex.cmd");

        assert_eq!(resolve_executable_in("codex", Some(path), None), expected);
        assert_eq!(
            resolve_executable_in("codex.cmd", Some(path), None),
            expected
        );
        // An explicit path is completed in the same way.
        let explicit = npm.path().join("codex");
        assert_eq!(
            resolve_executable_in(&explicit.to_string_lossy(), None, None),
            expected
        );
    }

    #[test]
    fn resolve_follows_path_order_and_then_pathext_order() {
        let first = folder_with(&["tool.bat", "tool.cmd"]);
        let second = folder_with(&["tool.exe", "tool.js"]);
        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        let resolve = |pathext| resolve_executable_in("tool", Some(&path), Some(pathext));

        assert_eq!(resolve(".EXE;.CMD;.BAT"), first.path().join("tool.cmd"));
        assert_eq!(resolve(".EXE;.BAT;.CMD"), first.path().join("tool.bat"));
        assert_eq!(resolve(".JS; .exe"), second.path().join("tool.exe"));
        // With nothing usable in it, PATHEXT falls back to the Windows default.
        assert_eq!(resolve(".JS"), first.path().join("tool.bat"));
        assert_eq!(resolve(""), first.path().join("tool.bat"));
    }

    #[test]
    fn resolve_returns_an_unknown_name_unchanged_and_skips_relative_folders() {
        let dir = folder_with(&["other.exe"]);
        let path = Some(dir.path().as_os_str());
        for name in ["tool", "tool.exe", "C:\\nowhere\\tool", "python3.11", ""] {
            assert_eq!(resolve_executable_in(name, path, None), PathBuf::from(name));
        }
        let here = tempfile::tempdir_in(".").unwrap();
        std::fs::write(here.path().join("tool.exe"), "").unwrap();
        let relative = here.path().file_name().unwrap();
        assert!(Path::new(relative).join("tool.exe").is_file());
        for entry in [relative, OsStr::new("")] {
            let found = resolve_executable_in("tool", Some(entry), None);
            assert_eq!(found, PathBuf::from("tool"));
        }
        assert_eq!(
            resolve_executable_in("tool", None, None),
            PathBuf::from("tool")
        );
    }

    #[test]
    fn resolve_uses_the_real_environment() {
        let found = resolve_executable("cmd");
        assert!(found.is_absolute(), "{found:?}");
        assert!(found.ends_with("cmd.exe"), "{found:?}");
    }

    #[test]
    fn cli_runner_serializes_same_provider_and_allows_other_provider_concurrently() {
        let runner = Arc::new(CliRunner::new());
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));

        let r1 = Arc::clone(&runner);
        let e1 = Arc::clone(&entered);
        let rel1 = Arc::clone(&release);
        let handle = thread::spawn(move || {
            r1.with_provider_lock(ProviderId::Claude, || {
                e1.store(true, Ordering::SeqCst);
                while !rel1.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(10));
                }
            });
        });

        while !entered.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(5));
        }

        // Non-blocking try on the same provider must fail while held.
        assert!(
            runner
                .try_with_provider_lock(ProviderId::Claude, || 1)
                .is_none()
        );

        // Different provider is completely independent.
        assert_eq!(
            runner.try_with_provider_lock(ProviderId::Codex, || 99),
            Some(99)
        );

        release.store(true, Ordering::SeqCst);
        handle.join().unwrap();

        // After release, Claude lock is available again.
        assert_eq!(
            runner.try_with_provider_lock(ProviderId::Claude, || 7),
            Some(7)
        );
    }
}
