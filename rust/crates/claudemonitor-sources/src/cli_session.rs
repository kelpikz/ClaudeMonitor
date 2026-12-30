//! Interactive NDJSON stdio subprocess session shared by Claude control protocol
//! and Codex app-server usage probes.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

#[cfg(windows)]
use crate::cli_runner::{
    CLEANUP_LIMIT, CREATE_NO_WINDOW, CREATE_SUSPENDED, JobObjectGuard, kill_process_tree,
    resume_process_threads, wait_for_child_with_timeout,
};
use crate::cli_runner::{quiet_nudge_dir, resolve_executable};

/// Maximum consecutive non-JSON stdout lines tolerated before failing the session.
pub const MAX_CONSECUTIVE_STRAY_LINES: usize = 100;

/// Maximum stderr bytes kept in memory for failure diagnostics.
const MAX_STDERR_TAIL_BYTES: usize = 8 * 1024;

/// How long `close` waits for a CLI to exit after closing stdin before killing its process tree.
const GRACEFUL_SHUTDOWN_WAIT: Duration = Duration::from_millis(500);

/// Bounded wait for a child's exit code and stderr pipe to drain after an early EOF or broken pipe.
const EARLY_EXIT_DRAIN_WAIT: Duration = Duration::from_millis(250);

/// Environment variable modification applied to a spawned CLI probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvChange {
    Set(String, String),
    Remove(String),
}

/// Line event delivered by the background stdout reader thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdoutEvent {
    Line(String),
    Eof,
}

/// Failures produced by [`JsonLineSession`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("failed to start CLI process: {0}")]
    SpawnFailed(String),
    #[error("failed to write request to CLI stdin: {0}")]
    WriteFailed(String),
    #[error("CLI session timed out waiting for a response")]
    Timeout,
    #[error("CLI process exited before answering (code={exit_code:?}): {stderr_tail}")]
    ProcessExited {
        exit_code: Option<i32>,
        stderr_tail: String,
    },
    #[error("CLI emitted too many consecutive non-JSON lines on stdout")]
    TooManyStrayLines,
}

/// Read lines from `events` until `deadline`, returning the first JSON value matching `predicate`.
///
/// Blank lines and non-JSON banner lines (up to [`MAX_CONSECUTIVE_STRAY_LINES`] in a row)
/// are skipped; unrelated JSON messages reset the stray-line counter and are ignored.
pub fn read_matching_json_from_channel<F>(
    events: &Receiver<StdoutEvent>,
    deadline: Instant,
    mut predicate: F,
) -> Result<Value, SessionError>
where
    F: FnMut(&Value) -> bool,
{
    let mut consecutive_stray = 0usize;

    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(SessionError::Timeout);
        }
        let remaining = deadline.saturating_duration_since(now);
        match events.recv_timeout(remaining) {
            Ok(StdoutEvent::Line(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(value) => {
                        consecutive_stray = 0;
                        if predicate(&value) {
                            return Ok(value);
                        }
                    }
                    Err(_) => {
                        consecutive_stray += 1;
                        if consecutive_stray > MAX_CONSECUTIVE_STRAY_LINES {
                            return Err(SessionError::TooManyStrayLines);
                        }
                    }
                }
            }
            Ok(StdoutEvent::Eof) | Err(RecvTimeoutError::Disconnected) => {
                return Err(SessionError::ProcessExited {
                    exit_code: None,
                    stderr_tail: String::new(),
                });
            }
            Err(RecvTimeoutError::Timeout) => return Err(SessionError::Timeout),
        }
    }
}

/// Spawn a reader thread that emits every stdout line over a channel until EOF.
fn spawn_line_reader<R: Read + Send + 'static>(pipe: Option<R>) -> Receiver<StdoutEvent> {
    let (tx, rx) = mpsc::channel();
    if let Some(reader) = pipe {
        thread::spawn(move || {
            let mut buf = BufReader::new(reader);
            let mut line = String::new();
            loop {
                line.clear();
                match buf.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(StdoutEvent::Eof);
                        break;
                    }
                    Ok(_) => {
                        if tx.send(StdoutEvent::Line(line.clone())).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = tx.send(StdoutEvent::Eof);
                        break;
                    }
                }
            }
        });
    } else {
        let _ = tx.send(StdoutEvent::Eof);
    }
    rx
}

/// Drain stderr on a background thread so a full pipe never stalls the child,
/// retaining the last [`MAX_STDERR_TAIL_BYTES`] bytes for diagnostics and signaling EOF.
fn spawn_stderr_tail_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
) -> (Arc<Mutex<Vec<u8>>>, Receiver<()>) {
    let tail = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done_rx) = mpsc::channel();
    if let Some(mut reader) = pipe {
        let tail_clone = Arc::clone(&tail);
        thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(count) = reader.read(&mut chunk) {
                if count == 0 {
                    break;
                }
                let mut guard = tail_clone.lock().unwrap_or_else(|e| e.into_inner());
                guard.extend_from_slice(&chunk[..count]);
                if guard.len() > MAX_STDERR_TAIL_BYTES {
                    let excess = guard.len() - MAX_STDERR_TAIL_BYTES;
                    guard.drain(..excess);
                }
            }
            let _ = done_tx.send(());
        });
    } else {
        let _ = done_tx.send(());
    }
    (tail, done_rx)
}

/// Apply environment changes to a command before it starts.
pub(crate) fn apply_env_changes(command: &mut Command, env_changes: &[EnvChange]) {
    for change in env_changes {
        match change {
            EnvChange::Set(key, value) => {
                command.env(key, value);
            }
            EnvChange::Remove(key) => {
                command.env_remove(key);
            }
        }
    }
}

/// Build the configured [`Command`] for an interactive NDJSON CLI session.
fn build_session_command(program: &str, args: &[String], env_changes: &[EnvChange]) -> Command {
    let mut command = Command::new(resolve_executable(program));
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let quiet_dir = quiet_nudge_dir();
    if quiet_dir.is_dir() {
        command.current_dir(&quiet_dir);
    }
    apply_env_changes(&mut command, env_changes);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Managed interactive NDJSON subprocess session with guaranteed process-tree cleanup on drop.
pub struct JsonLineSession {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_events: Receiver<StdoutEvent>,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    stderr_done: Option<Receiver<()>>,
    #[cfg(windows)]
    job: Option<JobObjectGuard>,
    closed: bool,
}

impl JsonLineSession {
    /// Spawn `program` with `args` and `env_changes`, wired for line-delimited JSON I/O.
    pub fn spawn(
        program: &str,
        args: &[String],
        env_changes: &[EnvChange],
    ) -> Result<Self, SessionError> {
        let mut command = build_session_command(program, args, env_changes);
        #[cfg(windows)]
        let job = JobObjectGuard::create_kill_on_close();
        #[cfg(windows)]
        let start_suspended = job.is_some();
        #[cfg(windows)]
        if start_suspended {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        }

        let mut child = command
            .spawn()
            .map_err(|err| SessionError::SpawnFailed(err.to_string()))?;

        #[cfg(windows)]
        let job = job.filter(|guard| guard.assign_child(&child));

        #[cfg(windows)]
        if start_suspended && let Err(err) = resume_process_threads(child.id()) {
            if let Some(guard) = job.as_ref() {
                let _ = guard.terminate();
            }
            let _ = child.kill();
            let _ = wait_for_child_with_timeout(&child, CLEANUP_LIMIT);
            return Err(SessionError::SpawnFailed(err.to_string()));
        }

        let stdin = child.stdin.take();
        let stdout_events = spawn_line_reader(child.stdout.take());
        let (stderr_tail, stderr_done) = spawn_stderr_tail_reader(child.stderr.take());

        Ok(Self {
            child,
            stdin,
            stdout_events,
            stderr_tail,
            stderr_done: Some(stderr_done),
            #[cfg(windows)]
            job,
            closed: false,
        })
    }

    /// Wait up to `max_wait` for the child process to exit, returning `Some(exit_code)` if exited.
    fn wait_for_exit_status(&mut self, max_wait: Duration) -> Option<Option<i32>> {
        if let Ok(Some(status)) = self.child.try_wait() {
            return Some(status.code());
        }
        if max_wait.is_zero() {
            return None;
        }
        #[cfg(windows)]
        {
            if wait_for_child_with_timeout(&self.child, max_wait) {
                return self.child.try_wait().ok().flatten().map(|s| s.code());
            }
            None
        }
        #[cfg(not(windows))]
        {
            let deadline = Instant::now() + max_wait;
            while Instant::now() < deadline {
                if let Ok(Some(status)) = self.child.try_wait() {
                    return Some(status.code());
                }
                thread::sleep(Duration::from_millis(5));
            }
            self.child.try_wait().ok().flatten().map(|s| s.code())
        }
    }

    /// Wait until the background stderr reader observes EOF or `deadline` passes.
    fn drain_stderr_until(&mut self, deadline: Instant) {
        let Some(done_rx) = self.stderr_done.as_ref() else {
            return;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if done_rx.recv_timeout(remaining).is_ok() {
            self.stderr_done = None;
        }
    }

    /// Collect the child's exit code and drained stderr tail within a bounded window.
    fn collect_early_exit(&mut self, max_wait: Duration) -> SessionError {
        let budget = max_wait.min(EARLY_EXIT_DRAIN_WAIT);
        let wait_deadline = Instant::now() + budget;
        let exit_code = self.wait_for_exit_status(budget).flatten();
        self.drain_stderr_until(wait_deadline);
        SessionError::ProcessExited {
            exit_code,
            stderr_tail: self.stderr_snapshot(),
        }
    }

    /// Serialize `payload` as a single compact JSON line and flush it to the child's stdin.
    ///
    /// If writing fails because the child already exited (e.g., broken pipe), returns
    /// [`SessionError::ProcessExited`] with its drained stderr tail for error classification.
    pub fn send_json(&mut self, payload: &Value) -> Result<(), SessionError> {
        let mut line = serde_json::to_string(payload)
            .map_err(|err| SessionError::WriteFailed(err.to_string()))?;
        line.push('\n');

        let write_result = {
            let stdin = self
                .stdin
                .as_mut()
                .ok_or_else(|| SessionError::WriteFailed("stdin already closed".to_string()))?;
            stdin
                .write_all(line.as_bytes())
                .and_then(|()| stdin.flush())
        };

        if let Err(err) = write_result {
            let wait_deadline = Instant::now() + EARLY_EXIT_DRAIN_WAIT;
            if let Some(exit_code) = self.wait_for_exit_status(EARLY_EXIT_DRAIN_WAIT) {
                self.drain_stderr_until(wait_deadline);
                return Err(SessionError::ProcessExited {
                    exit_code,
                    stderr_tail: self.stderr_snapshot(),
                });
            }
            return Err(SessionError::WriteFailed(err.to_string()));
        }
        Ok(())
    }

    /// Read NDJSON stdout lines until `deadline` and return the first value matching `predicate`.
    pub fn recv_json_until<F>(
        &mut self,
        deadline: Instant,
        predicate: F,
    ) -> Result<Value, SessionError>
    where
        F: FnMut(&Value) -> bool,
    {
        match read_matching_json_from_channel(&self.stdout_events, deadline, predicate) {
            Ok(val) => Ok(val),
            Err(SessionError::ProcessExited { .. }) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                Err(self.collect_early_exit(remaining))
            }
            Err(other) => Err(other),
        }
    }

    /// Return the captured stderr tail trimmed as lossy UTF-8.
    pub fn stderr_snapshot(&self) -> String {
        let guard = self.stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&guard).trim().to_string()
    }

    /// Close stdin, allow brief graceful exit, then kill the entire process tree if still alive.
    pub fn close(mut self) {
        self.shutdown_inner();
    }

    /// Perform idempotent process shutdown.
    fn shutdown_inner(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        // Closing stdin signals EOF to both Claude stream-json and Codex app-server.
        self.stdin.take();

        #[cfg(windows)]
        {
            if wait_for_child_with_timeout(&self.child, GRACEFUL_SHUTDOWN_WAIT) {
                let _ = self.child.wait();
                // Terminate any lingering helpers/grandchildren still inside the job.
                if let Some(guard) = self.job.as_ref() {
                    let _ = guard.terminate();
                }
            } else {
                kill_process_tree(&mut self.child, self.job.as_ref());
            }
        }
        #[cfg(not(windows))]
        {
            let deadline = Instant::now() + GRACEFUL_SHUTDOWN_WAIT;
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    _ => {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        break;
                    }
                }
            }
        }
    }
}

impl Drop for JsonLineSession {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}
