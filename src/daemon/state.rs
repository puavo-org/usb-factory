// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! Shared slot state and calibration sessions.

use super::{
    image::ImageFile,
    job::{InterruptReason, Scheduler},
};
use crate::monitor::{Medium, Monitor};
use crate::protocol::{Checksum, Error, MediaStatus, SlotId, SlotPaths, SlotStatus};
use crate::slot::SlotMap;
use flume::{Receiver, Sender};
use parking_lot::RwLock;
use std::{collections::BTreeMap, fs::File, iter, path::PathBuf, sync::Arc};
use tracing::info;
use uuid::Uuid;

type Update = Result<(SlotId, SlotPaths), Error>;

pub struct Calibration {
    session: Uuid,
    slots: SlotMap,
    updates: Sender<Update>,
}

impl Calibration {
    pub fn claim(&mut self, medium: &Medium) {
        let paths = iter::once(medium.path.clone())
            .chain(medium.peer.clone())
            .collect();
        if let Some((slot, paths)) = self.slots.claim(paths) {
            info!(%slot, path = %medium.path, "Slot calibrated");
            // A disconnected receiver drops its draft under the same lock.
            let _ = self.updates.send(Ok((slot, paths)));
        }
    }
}

/// The streaming connection owns the draft until another call commits it.
pub struct Session<'a> {
    state: &'a State,
    pub id: Uuid,
    pub updates: Receiver<Update>,
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        let mut slots = self.state.slots.write();
        if slots.draft.as_ref().is_some_and(|d| d.session == self.id) {
            slots.draft = None;
            self.state.monitor.invalidate_attachments();
            info!("Calibration cancelled");
        }
    }
}

/// Changes to the map, assignments and draft must be atomic with respect
/// to insertion, so a job never starts with an image from an old map.
pub(super) struct Slots {
    pub map: SlotMap,
    pub images: BTreeMap<SlotId, Arc<ImageFile>>,
    pub draft: Option<Calibration>,
}

#[derive(Clone, Copy)]
pub enum Assignment {
    Keep,
    Clear,
}

pub struct State {
    pub slots: RwLock<Slots>,
    slot_map_path: PathBuf,
    pub monitor: Arc<Monitor>,
    pub scheduler: Arc<Scheduler>,
}

impl State {
    pub fn load(slot_map_path: PathBuf) -> anyhow::Result<Self> {
        Ok(Self {
            slots: RwLock::new(Slots {
                map: SlotMap::load(&slot_map_path)?,
                images: BTreeMap::new(),
                draft: None,
            }),
            slot_map_path,
            monitor: Arc::default(),
            scheduler: Arc::default(),
        })
    }

    pub fn list_slots(&self) -> Vec<SlotStatus> {
        let slots = self.slots.read();
        let media = self.monitor.media();
        slots
            .map
            .iter()
            .map(|(slot, paths)| {
                let medium = paths.as_slice().iter().find_map(|path| media.get(path));
                let media_status = match medium {
                    None => MediaStatus::NoMedia,
                    Some(_) if self.scheduler.active(slot).is_some() => MediaStatus::Busy,
                    Some(_) => MediaStatus::Ready,
                };
                SlotStatus {
                    slot,
                    paths: paths.clone(),
                    devnode: medium.map(|medium| medium.devnode.clone()),
                    media_status,
                    image: slots.images.get(&slot).map(|image| image.info.clone()),
                }
            })
            .collect()
    }

    pub fn set_image(
        &self,
        slot: SlotId,
        path: Arc<str>,
        checksum: Checksum,
        file: File,
    ) -> Result<(), Error> {
        // Enumeration and file metadata can block. Do not hold up Stop or
        // the event loop, and reject a recalibration while we were away.
        let paths = self
            .slots
            .read()
            .map
            .paths(slot)
            .cloned()
            .ok_or(Error::SlotNotFound { slot })?;
        let occupied =
            self.monitor
                .occupied(paths.as_slice())
                .map_err(|e| Error::DeviceIoFailed {
                    context: format!("Checking slot {slot}: {e:#}"),
                })?;
        if occupied {
            return Err(Error::SlotInUse { slot });
        }
        let image = Arc::new(ImageFile::new(file, path, checksum)?);
        let mut slots = self.slots.write();
        if !slots
            .map
            .paths(slot)
            .is_some_and(|current| current.same_calibration(&paths))
        {
            return Err(Error::SlotNotFound { slot });
        }
        let media = self.monitor.media();
        if paths.as_slice().iter().any(|path| media.contains_key(path)) {
            return Err(Error::SlotInUse { slot });
        }
        let previous = slots.images.insert(slot, image);
        drop(media);
        drop(slots);
        drop(previous);
        Ok(())
    }

    pub fn stop(&self, slot: SlotId, assignment: Assignment) -> Result<(), Error> {
        let mut slots = self.slots.write();
        if slots.map.paths(slot).is_none() {
            return Err(Error::SlotNotFound { slot });
        }
        if let Some(job) = self.scheduler.active(slot) {
            info!(%slot, job_id = %job.id(), "Stopping active job via command");
            job.interrupt(InterruptReason::Command);
        }
        if matches!(assignment, Assignment::Clear) {
            let previous = slots.images.remove(&slot);
            drop(slots);
            drop(previous);
        }
        Ok(())
    }

    pub fn calibrate(&self) -> Result<Session<'_>, Error> {
        let mut slots = self.slots.write();
        if slots.draft.is_some() {
            return Err(Error::CalibrationInProgress);
        }
        if !self.scheduler.is_idle() {
            return Err(Error::JobsActive);
        }
        let id = super::random_uuid()?;
        let (tx, updates) = flume::unbounded();
        self.monitor.invalidate_attachments();
        slots.draft = Some(Calibration {
            session: id,
            slots: SlotMap::default(),
            updates: tx,
        });
        info!("Calibration started");
        Ok(Session {
            state: self,
            id,
            updates,
        })
    }

    pub fn finish_calibration(&self, session: Uuid) -> Result<(), Error> {
        let mut slots = self.slots.write();
        let Slots { map, images, draft } = &mut *slots;
        let calibration = draft
            .as_mut()
            .filter(|d| d.session == session)
            .ok_or(Error::NotCalibrating)?;
        if calibration.slots.is_empty() {
            return Err(Error::NoSlotsCalibrated);
        }
        let map_error = |e: anyhow::Error| Error::SlotMapFailed {
            reason: format!("{e:#}"),
        };
        calibration
            .slots
            .save(&self.slot_map_path, map)
            .map_err(map_error)?;
        // The rename is visible even if syncing its directory fails. Report
        // that failure to both callers before closing the stream.
        let previous = std::mem::take(images);
        *map = std::mem::take(&mut calibration.slots);
        #[cfg(unix)]
        let result = SlotMap::sync_directory(&self.slot_map_path).map_err(map_error);
        #[cfg(windows)]
        let result: Result<(), Error> = Ok(());
        if let Err(error) = &result {
            let _ = calibration.updates.send(Err(error.clone()));
        }
        *draft = None;
        self.monitor.invalidate_attachments();
        drop(slots);
        drop(previous);
        result?;
        info!(path = %self.slot_map_path.display(), "Calibration saved");
        Ok(())
    }
}
