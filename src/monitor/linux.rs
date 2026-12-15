// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) Opinsys Oy 2025-2026

//! Hotplug monitoring of USB mass-storage media.

use super::{DiskId, Event, Medium, Monitor};
use crate::slot::SlotPath;
use anyhow::{Context, Result, anyhow, ensure};
use flume::{Receiver, Sender};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    num::NonZeroU64,
    os::fd::AsFd,
    path::Path,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
};
use tracing::{debug, info, trace, warn};
use udev::{Device, Enumerator, EventType, MonitorBuilder, MonitorSocket};

const MASS_STORAGE_INTERFACE_CLASS: &str = "08";
const SECTOR_SIZE: u64 = 512;

impl Medium {
    /// Describes the block device at `syspath`, or returns `None` if it is not
    /// a USB mass-storage disk with media present.
    fn probe(syspath: &Path) -> Result<Option<Self>> {
        let disk = Device::from_syspath(syspath)?;
        if disk.devtype() != Some(OsStr::new("disk")) {
            return Ok(None);
        }
        let Some(interface) = disk.parent_with_subsystem_devtype("usb", "usb_interface")? else {
            return Ok(None);
        };
        let class = interface
            .attribute_value("bInterfaceClass")
            .context("USB interface has no class")?;
        if class != OsStr::new(MASS_STORAGE_INTERFACE_CLASS) {
            return Ok(None);
        }
        let device = interface
            .parent_with_subsystem_devtype("usb", "usb_device")?
            .context("USB interface has no device")?;

        let sectors: u64 = disk
            .attribute_value("size")
            .and_then(OsStr::to_str)
            .context("Disk has no size")?
            .trim()
            .parse()?;
        if sectors == 0 {
            trace!("Ignoring disk without media");
            return Ok(None);
        }

        let peer = SlotPath::peer_of_device(&device)?;
        let diskseq = disk
            .attribute_value("diskseq")
            .and_then(OsStr::to_str)
            .context("Missing kernel disk sequence number")?
            .trim()
            .parse()?;

        Ok(Some(Self {
            path: SlotPath::of_device(&device)?,
            peer,
            devnode: disk
                .devnode()
                .context("Disk has no device node")?
                .to_path_buf(),
            id: DiskId::Linux {
                syspath: syspath.to_path_buf(),
                diskseq,
            },
            size: sectors
                .checked_mul(SECTOR_SIZE)
                .context("Disk size overflow")?,
        }))
    }

    pub(crate) fn is_current(&self) -> Result<bool> {
        Ok(scan()?.iter().any(|disk| disk == self))
    }
}

/// Never choose between multiple media on the same physical connector.
pub(super) fn scan() -> Result<Vec<Medium>> {
    let mut enumerator = Enumerator::new()?;
    enumerator.match_subsystem("block")?;
    enumerator.match_property("DEVTYPE", "disk")?;
    let mut disks = Vec::new();
    let mut ports = BTreeSet::new();
    for device in enumerator.scan_devices()? {
        if let Some(disk) = Medium::probe(device.syspath())? {
            for path in std::iter::once(&disk.path).chain(&disk.peer) {
                ensure!(ports.insert(path.clone()), "Ambiguous USB port {path}");
            }
            disks.push(disk);
        }
    }
    Ok(disks)
}

impl Monitor {
    /// Records the media that are already attached, without reporting them,
    /// and starts reporting changes to `event_tx` until `shutdown_rx`
    /// disconnects.
    ///
    /// # Errors
    ///
    /// Returns an error if the udev monitor cannot be created or the block
    /// devices cannot be enumerated.
    pub fn start(
        self: Arc<Self>,
        event_tx: Sender<Event>,
        shutdown_rx: Receiver<()>,
    ) -> Result<JoinHandle<Result<()>>> {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("usb-monitor".into())
            .spawn(move || {
                // Listen before scanning, so that no medium attached in between
                // is missed.
                let socket = self.listen()?;
                ready_tx.send(()).context("Monitor startup cancelled")?;
                self.run(&socket, &event_tx, &shutdown_rx)
            })?;
        if ready_rx.recv().is_err() {
            handle
                .join()
                .map_err(|_| anyhow!("Media monitor panicked during startup"))??;
            return Err(anyhow!("Media monitor exited during startup"));
        }
        Ok(handle)
    }

    fn listen(&self) -> Result<MonitorSocket> {
        let socket = MonitorBuilder::new()?
            .match_subsystem_devtype("block", "disk")?
            .listen()?;
        let disks = scan()?;
        info!(count = disks.len(), "Initial scan complete");
        let mut media = self.media.write();
        for disk in disks {
            media.insert(disk.path.clone(), Arc::new(disk));
        }
        Ok(socket)
    }

    fn run(
        &self,
        socket: &MonitorSocket,
        event_tx: &Sender<Event>,
        shutdown_rx: &Receiver<()>,
    ) -> Result<()> {
        let mut fds = [PollFd::new(socket.as_fd(), PollFlags::POLLIN)];
        'poll: while !shutdown_rx.is_disconnected() {
            match poll(&mut fds, PollTimeout::from(250_u16)) {
                Err(Errno::EINTR) | Ok(0) => continue,
                Err(e) => return Err(e.into()),
                Ok(_) => ensure!(
                    fds[0].revents() == Some(PollFlags::POLLIN),
                    "udev monitor disconnected"
                ),
            }
            for event in socket.iter() {
                if let Some(change) = self.handle(&event)
                    && event_tx.send(change).is_err()
                {
                    debug!("Event receiver disconnected");
                    break 'poll;
                }
            }
        }

        debug!("Media monitor stopped");
        Ok(())
    }

    fn handle(&self, event: &udev::Event) -> Option<Event> {
        match self.update(event) {
            Ok(change) => change,
            Err(e) => {
                warn!(error = %e, syspath = %event.syspath().display(), "Ignoring disk event");
                None
            }
        }
    }

    fn update(&self, event: &udev::Event) -> Result<Option<Event>> {
        let generation = self.generation();
        let syspath = event.syspath();
        let tracked = self
            .media()
            .values()
            .find(|disk| matches!(&disk.id, DiskId::Linux { syspath: path, .. } if path == syspath))
            .cloned();
        match event.event_type() {
            EventType::Remove => {
                if let Some(disk) = tracked {
                    if let Some(seq) = event.property_value("DISKSEQ") {
                        let sequence: NonZeroU64 =
                            seq.to_str().context("Invalid DISKSEQ")?.parse()?;
                        ensure!(
                            matches!(disk.id, DiskId::Linux { diskseq, .. } if sequence == diskseq),
                            "Stale disk removal"
                        );
                    }
                    return Ok(self.detach(&disk.path));
                }
                return Ok(None);
            }
            EventType::Add | EventType::Change => {}
            _ => return Ok(None),
        }
        // A failed probe is not a removal. In particular, do not replay a
        // write on the next change notification after a transient error.
        let Some(medium) = Medium::probe(syspath)? else {
            return Ok(tracked.and_then(|disk| self.detach(&disk.path)));
        };
        let sequence: NonZeroU64 = event
            .property_value("DISKSEQ")
            .and_then(OsStr::to_str)
            .context("Missing event disk sequence number")?
            .parse()?;
        ensure!(
            matches!(medium.id, DiskId::Linux { diskseq, .. } if sequence == diskseq),
            "Stale disk event"
        );
        if let Some(old) = tracked {
            // A change can update diskseq or capacity without unplugging the
            // device. Keep removal matching current, but never replay a write.
            if *old != medium {
                ensure!(
                    old.path == medium.path && medium.is_current()?,
                    "Disk identity changed"
                );
                self.media
                    .write()
                    .insert(medium.path.clone(), Arc::new(medium));
            }
            return Ok(None);
        }
        ensure!(
            !self.media().contains_key(&medium.path),
            "Ambiguous disk attachment"
        );
        ensure!(medium.is_current()?, "Stale disk attachment");
        let medium = Arc::new(medium);
        info!(path = %medium.path, device = %medium.devnode.display(), "Medium attached");
        self.media
            .write()
            .insert(medium.path.clone(), Arc::clone(&medium));
        Ok(Some(Event::Attached(medium, generation)))
    }

    fn detach(&self, path: &SlotPath) -> Option<Event> {
        let medium = self.media.write().remove(path)?;
        info!(path = %medium.path, device = %medium.devnode.display(), "Medium detached");
        Some(Event::Detached(medium))
    }
}
