// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) Opinsys Oy 2025-2026

//! Derive attachment changes from complete native disk snapshots.

use super::{Event, Monitor};
use crate::platform;
use anyhow::{Result, ensure};
use flume::{Receiver, RecvTimeoutError, Sender};
use std::{
    collections::BTreeMap,
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};
use tracing::warn;

impl Monitor {
    pub fn start(
        self: Arc<Self>,
        tx: Sender<Event>,
        shutdown: Receiver<()>,
    ) -> Result<JoinHandle<Result<()>>> {
        self.refresh(None)?;
        Ok(thread::Builder::new()
            .name("usb-monitor".to_owned())
            .spawn(move || {
                while let Err(RecvTimeoutError::Timeout) =
                    shutdown.recv_timeout(Duration::from_millis(500))
                {
                    // A failed enumeration is not evidence that a disk was removed.
                    let result = self.refresh(Some(&tx));
                    if let Err(e) = result {
                        if tx.is_disconnected() {
                            break;
                        }
                        warn!(error = %e, "Cannot update USB disk snapshot");
                    }
                }
                Ok(())
            })?)
    }

    fn refresh(&self, tx: Option<&Sender<Event>>) -> Result<()> {
        let generation = self.generation();
        let disks = platform::scan()?;
        let mut next = BTreeMap::new();
        for disk in disks {
            ensure!(
                next.insert(disk.path.clone(), disk).is_none(),
                "multiple disks on one port"
            );
        }
        let mut changes = Vec::new();
        let mut media = self.media.write();
        media.retain(|path, old| {
            if let Some((key, disk)) = next.remove_entry(path) {
                if disk.id == old.id && disk.devnode == old.devnode {
                    if disk.size != old.size || disk.peer != old.peer {
                        *old = Arc::new(disk);
                    }
                    return true;
                }
                next.insert(key, disk);
            }
            changes.push(Event::Detached(Arc::clone(old)));
            false
        });
        for (path, disk) in next {
            let disk = Arc::new(disk);
            media.insert(path, Arc::clone(&disk));
            changes.push(Event::Attached(disk, generation));
        }
        // Never block on the event queue while holding the inventory lock.
        drop(media);
        if let Some(tx) = tx {
            for change in changes {
                tx.send(change)?;
            }
        }
        Ok(())
    }
}
