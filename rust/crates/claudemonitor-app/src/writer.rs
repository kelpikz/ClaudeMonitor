//! One long-lived thread that does every disk write in the order it was asked for.
//!
//! The main thread owns the tray, the settings window, and the taskbar label, whose input
//! queue is shared with Explorer. A slow disk must not stop it, so it never writes itself.

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use claudemonitor_core::config::Config;
use claudemonitor_core::models::{AllowanceFilter, AllowanceObservation, ProviderId};
use claudemonitor_core::time::Clock;
use claudemonitor_sources::{AllowanceHistoryStore, ConfigStore};

use crate::inbox::Inbox;
use crate::workers::load_allowance_report;

/// A thread that handles jobs one at a time, in the order they were submitted.
pub struct OrderedWriter<J> {
    jobs: Option<Sender<J>>,
    /// Never gets a message. It disconnects when the thread has ended.
    ended: Receiver<()>,
}

impl<J: Send + 'static> OrderedWriter<J> {
    /// Start the thread. A job that panics is dropped and the next one still runs.
    pub fn start(name: &str, mut write: impl FnMut(J) + Send + 'static) -> io::Result<Self> {
        let (jobs, queue) = mpsc::channel::<J>();
        let (end_signal, ended) = mpsc::channel::<()>();
        thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let _end_signal = end_signal;
                for job in queue {
                    let _ = catch_unwind(AssertUnwindSafe(|| write(job)));
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            ended,
        })
    }

    /// Queue `job`, or give it back when the writer has already finished.
    pub fn submit(&self, job: J) -> Result<(), J> {
        match &self.jobs {
            Some(jobs) => jobs.send(job).map_err(|err| err.0),
            None => Err(job),
        }
    }

    /// Take no more jobs and wait up to `timeout` for the queued ones.
    ///
    /// Returns `true` when every job was handled.
    pub fn finish(&mut self, timeout: Duration) -> bool {
        self.jobs = None;
        self.ended.recv_timeout(timeout) == Err(RecvTimeoutError::Disconnected)
    }
}

/// Which report the open Usage tab needs again after a new poll was saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowanceReload {
    pub filter: AllowanceFilter,
    pub enabled: Vec<ProviderId>,
}

/// One write to disk.
#[derive(Debug, Clone, PartialEq)]
pub enum WriteJob {
    SaveHistory {
        observation: AllowanceObservation,
        reload: Option<AllowanceReload>,
    },
    SaveConfig(Box<Config>),
}

/// Everything a [`WriteJob`] is written to.
pub struct WriteTargets {
    pub config_store: ConfigStore,
    pub allowance_store: Arc<AllowanceHistoryStore>,
    pub clock: Arc<dyn Clock>,
    pub inbox: Inbox,
}

impl WriteTargets {
    /// Do one write. A failure is logged, because nobody waits for the result.
    pub fn perform(&self, job: WriteJob) {
        match job {
            WriteJob::SaveHistory {
                observation,
                reload,
            } => {
                if let Err(err) = self.allowance_store.record(&observation) {
                    tracing::warn!(error = %err, "failed to save allowance history row");
                } else if let Some(reload) = reload {
                    self.reload_allowance(&reload);
                }
            }
            WriteJob::SaveConfig(config) => {
                if let Err(err) = self.config_store.save(&config) {
                    tracing::warn!(error = %err, "failed to save config.toml");
                }
            }
        }
    }

    /// Read the saved polls again and send the new report to the main thread.
    fn reload_allowance(&self, reload: &AllowanceReload) {
        self.inbox.send(load_allowance_report(
            &self.allowance_store,
            reload.filter,
            self.clock.now_utc(),
            &reload.enabled,
        ));
    }
}
