// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) Opinsys Oy 2025-2026

//! USB mass-storage media indexed by physical port.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(target_os = "linux"))]
mod snapshot;

#[cfg(not(target_os = "linux"))]
use crate::platform::scan;
use crate::slot::SlotPath;
#[cfg(target_os = "linux")]
use linux::scan;
use parking_lot::{RwLock, RwLockReadGuard};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

/// The platform identity of one insertion, independent of the reusable device node.
#[derive(Debug, PartialEq, Eq)]
pub enum DiskId {
    #[cfg(target_os = "linux")]
    Linux {
        syspath: PathBuf,
        diskseq: std::num::NonZeroU64,
    },
    #[cfg(target_os = "macos")]
    Registry(u64),
    #[cfg(windows)]
    Arrival([u16; 4]),
    #[cfg(feature = "selftest")]
    Synthetic,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Medium {
    pub path: SlotPath,
    pub peer: Option<SlotPath>,
    pub devnode: PathBuf,
    pub id: DiskId,
    pub size: u64,
}

#[derive(Debug)]
pub enum Event {
    Attached(Arc<Medium>, u64),
    Detached(Arc<Medium>),
}

#[derive(Debug, Default)]
pub struct Monitor {
    media: RwLock<BTreeMap<SlotPath, Arc<Medium>>>,
    generation: AtomicU64,
    #[cfg(feature = "selftest")]
    pub(crate) synthetic: bool,
}

impl Monitor {
    /// Tag observations before probing so a slow scan or queued attachment
    /// cannot cross a transition into or out of calibration.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn invalidate_attachments(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Check the gap between the last monitor update and an assignment.
    pub(crate) fn occupied(&self, paths: &[SlotPath]) -> anyhow::Result<bool> {
        {
            let media = self.media();
            if paths.iter().any(|path| media.contains_key(path)) {
                return Ok(true);
            }
        }
        #[cfg(feature = "selftest")]
        if self.synthetic {
            return Ok(false);
        }
        Ok(scan()?.iter().any(|disk| {
            paths.contains(&disk.path)
                || disk.peer.as_ref().is_some_and(|peer| paths.contains(peer))
        }))
    }

    pub(crate) fn media(&self) -> RwLockReadGuard<'_, BTreeMap<SlotPath, Arc<Medium>>> {
        self.media.read()
    }
}
