// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! Imaging jobs: writing an image to a device and verifying it.

mod progress;
#[cfg(not(target_os = "linux"))]
mod synchronous;
#[cfg(target_os = "linux")]
mod target;
#[cfg(target_os = "linux")]
mod uring;

use self::progress::Progress;
use super::image::ImageFile;
use crate::monitor::Medium;
use crate::protocol::{Error, JobInfo, JobOutcome, JobPhase, JobState, SlotId, UnixTimestamp};
use openssl::{
    error::ErrorStack,
    hash::{Hasher, MessageDigest},
};
use parking_lot::Mutex;
use std::{
    collections::{BTreeMap, VecDeque, btree_map::Entry},
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{Arc, OnceLock},
    thread::{self, JoinHandle},
};
use tracing::{error, info, instrument, warn};
use uuid::Uuid;

/// The number of completed jobs kept in the history.
const HISTORY_LEN: usize = 1000;

/// Why a job was interrupted.
#[derive(Debug, Clone, Copy)]
pub enum InterruptReason {
    /// A client stopped the job.
    Command,
    /// The device was removed.
    DeviceRemoval,
    /// The daemon is shutting down.
    Shutdown,
}

impl From<InterruptReason> for Error {
    fn from(reason: InterruptReason) -> Self {
        match reason {
            InterruptReason::Command => Self::InterruptedByCommand,
            InterruptReason::DeviceRemoval => Self::DeviceDetached,
            InterruptReason::Shutdown => Self::InterruptedByShutdown,
        }
    }
}

/// Writes an image to a device and verifies it.
pub struct Job {
    id: Uuid,
    slot: SlotId,
    image: Arc<ImageFile>,
    medium: Arc<Medium>,
    interrupt: OnceLock<InterruptReason>,
    progress: Progress,
}

impl Job {
    pub fn new(id: Uuid, slot: SlotId, image: Arc<ImageFile>, medium: Arc<Medium>) -> Self {
        Self {
            id,
            slot,
            progress: Progress::new(image.info.size),
            image,
            medium,
            interrupt: OnceLock::new(),
        }
    }

    pub fn id(&self) -> Uuid {
        self.id
    }

    /// Stops the job. The first reason given is reported.
    pub fn interrupt(&self, reason: InterruptReason) {
        let _ = self.interrupt.set(reason);
    }

    fn info(&self, state: JobState) -> JobInfo {
        JobInfo {
            id: self.id,
            slot: self.slot,
            devnode: self.medium.devnode.clone(),
            state,
        }
    }

    #[instrument(skip(self), fields(job_id = %self.id, slot = %self.slot))]
    fn run(&self) -> JobOutcome {
        info!(image = ?self.image.info.path, device = %self.medium.devnode.display(), "Job started");
        match self.write_and_verify() {
            Ok(()) => {
                info!("Job succeeded");
                JobOutcome::Success
            }
            Err(e) => {
                error!(error = %e, "Job failed");
                JobOutcome::Failure(e)
            }
        }
    }

    fn check_interrupt(&self) -> Result<(), Error> {
        match self.interrupt.get() {
            Some(&reason) => Err(reason.into()),
            None => Ok(()),
        }
    }

    fn disk_error(&self, e: &io::Error) -> Error {
        if let Some(&reason) = self.interrupt.get() {
            return reason.into();
        }
        #[cfg(target_os = "linux")]
        if e.raw_os_error() == Some(nix::libc::ENODEV) {
            return Error::DeviceDetached;
        }
        Error::DeviceIoFailed {
            context: format!("{}: {e}", self.medium.devnode.display()),
        }
    }

    fn image_error(&self, e: &io::Error) -> Error {
        Error::ImageAccessFailed {
            path: Arc::clone(&self.image.info.path),
            reason: e.to_string(),
        }
    }

    fn hash_error(e: &ErrorStack) -> Error {
        Error::Internal {
            reason: format!("SHA-256: {e}"),
        }
    }

    fn write_and_verify(&self) -> Result<(), Error> {
        self.check_interrupt()?;
        let size = self
            .image
            .file
            .metadata()
            .map_err(|e| self.image_error(&e))?
            .len();
        if size != self.image.info.size {
            return Err(self.image_error(&io::Error::other("image size changed since assignment")));
        }
        let mut hash = Hasher::new(MessageDigest::sha256()).map_err(|e| Self::hash_error(&e))?;
        self.transfer(&mut hash)?;
        self.check_interrupt()?;
        let checksum = hash.finish().map_err(|e| Self::hash_error(&e))?;
        if checksum.as_ref() != self.image.info.checksum {
            error!(
                expected = %hex::encode(self.image.info.checksum),
                calculated = %hex::encode(checksum.as_ref()),
                "Checksum mismatch"
            );
            return Err(Error::ChecksumMismatch);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Jobs {
    active: BTreeMap<SlotId, Arc<Job>>,
    history: VecDeque<Arc<JobInfo>>,
    threads: Vec<JoinHandle<()>>,
}

impl Jobs {
    fn record(&mut self, info: JobInfo) {
        if self.history.len() == HISTORY_LEN {
            self.history.pop_front();
        }
        self.history.push_back(Arc::new(info));
    }
}

/// `ListJobs` sees each job either active or completed, never both.
#[derive(Default)]
pub struct Scheduler(Mutex<Jobs>);

impl Scheduler {
    pub fn start(self: &Arc<Self>, job: Job) -> Result<(), Error> {
        let mut jobs = self.0.lock();
        let Entry::Vacant(entry) = jobs.active.entry(job.slot) else {
            return Err(Error::SlotBusy { slot: job.slot });
        };
        let scheduler = Arc::clone(self);
        let job = Arc::new(job);
        let worker = Arc::clone(&job);
        let thread = thread::Builder::new()
            .name(format!("job-slot-{}", job.slot))
            .spawn(move || {
                let outcome =
                    catch_unwind(AssertUnwindSafe(|| worker.run())).unwrap_or_else(|_| {
                        error!(job_id = %worker.id, "Job thread panicked");
                        JobOutcome::Failure(Error::Internal {
                            reason: "job thread panicked".into(),
                        })
                    });
                scheduler.finish(&worker, outcome);
            })
            .map_err(|e| Error::Internal {
                reason: format!("spawning a job thread: {e}"),
            })?;
        entry.insert(job);
        jobs.threads.retain(|thread| !thread.is_finished());
        jobs.threads.push(thread);
        Ok(())
    }

    /// Interrupts the active jobs and waits for them to finish. No jobs may
    /// be started after this.
    pub fn shutdown(&self) {
        for job in self.0.lock().active.values() {
            job.interrupt(InterruptReason::Shutdown);
        }
        self.join();
    }

    /// Wait for all scheduled workers after the event producer stops.
    pub fn join(&self) {
        let threads = std::mem::take(&mut self.0.lock().threads);
        for thread in threads {
            if thread.join().is_err() {
                warn!("Job thread panicked");
            }
        }
    }

    fn finish(&self, job: &Job, outcome: JobOutcome) {
        let info = job.info(JobState::Completed {
            outcome,
            finished: UnixTimestamp::now(),
        });
        let mut jobs = self.0.lock();
        jobs.active.remove(&job.slot);
        jobs.record(info);
    }

    /// Records a job that failed before it could start.
    pub fn record_failure(&self, id: Uuid, slot: SlotId, devnode: PathBuf, error: Error) {
        error!(%slot, error = %error, "Job failed to start");
        self.0.lock().record(JobInfo {
            id,
            slot,
            devnode,
            state: JobState::Completed {
                outcome: JobOutcome::Failure(error),
                finished: UnixTimestamp::now(),
            },
        });
    }

    /// Returns the active job on `slot`.
    pub fn active(&self, slot: SlotId) -> Option<Arc<Job>> {
        self.0.lock().active.get(&slot).cloned()
    }

    pub fn is_idle(&self) -> bool {
        self.0.lock().active.is_empty()
    }

    /// Returns the active jobs by slot, followed by the completed jobs from
    /// the newest.
    pub fn jobs(&self) -> Vec<Arc<JobInfo>> {
        let jobs = self.0.lock();
        let mut snapshot = Vec::with_capacity(jobs.active.len() + jobs.history.len());
        snapshot.extend(
            jobs.active
                .values()
                .map(|job| Arc::new(job.info(JobState::Active(job.progress.get())))),
        );
        snapshot.extend(jobs.history.iter().rev().cloned());
        snapshot
    }

    pub fn clear_history(&self) {
        self.0.lock().history.clear();
    }
}
