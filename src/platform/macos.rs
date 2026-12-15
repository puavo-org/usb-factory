// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) Opinsys Oy 2025-2026

//! Physical USB media in the `IOService` plane and exclusive Darwin raw I/O.

mod registry;

use self::registry::{Entries, Entry};
use crate::{
    monitor::{DiskId, Medium},
    protocol::Error,
    slot::SlotPath,
};
use anyhow::{Context, Result, ensure};
use nix::libc;
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::PathBuf,
};

// <sys/disk.h>. Raw character devices bypass the block buffer cache.
nix::ioctl_read!(block_size, b'd', 24, u32);
nix::ioctl_read!(block_count, b'd', 25, u64);
nix::ioctl_none!(synchronize_cache, b'd', 22);

pub(crate) struct Target {
    pub(crate) file: File,
    pub(crate) alignment: u32,
}

impl Target {
    pub(crate) fn sync(&self) -> io::Result<()> {
        unsafe { synchronize_cache(self.file.as_raw_fd()) }?;
        Ok(())
    }
}

fn connector(port: &Entry) -> Result<(SlotPath, Option<SlotPath>)> {
    ensure!(port.is(c"AppleUSBHostPort"), "Missing physical USB port");
    // Stop at the port, not the device: names below here depend on the stick.
    let path = port.path()?;
    ensure!(path.starts_with("IOService:/"), "Invalid USB port path");
    let props = port.properties()?;
    let mut peer = None;
    for key in [c"UsbProtocolCompanion (2.0)", c"UsbProtocolCompanion (3.x)"] {
        if let Some(value) = props.value().find(key)? {
            let other = value.string()?;
            if other != path {
                ensure!(
                    other.starts_with("IOService:/") && peer.is_none(),
                    "Ambiguous USB companion"
                );
                peer = Some(SlotPath(other));
            }
        }
    }
    Ok((SlotPath(path), peer))
}

fn usb_port(storage: &Entry) -> Result<Entry> {
    let mut parent = storage.parent()?;
    while !parent.is(c"IOUSBHostInterface") {
        ensure!(
            !parent.is(c"IOMedia") && !parent.is(c"IOUSBHostDevice"),
            "Missing USB storage interface"
        );
        parent = parent.parent()?;
    }
    ensure!(
        parent
            .properties()?
            .value()
            .get(c"bInterfaceClass")?
            .number()?
            == 8,
        "Not USB mass storage"
    );
    let device = parent.parent()?;
    ensure!(device.is(c"IOUSBHostDevice"), "Missing USB host device");
    device.parent()
}

struct Disk {
    medium: Medium,
    minor: i32,
}

fn probe(media: &Entry) -> Result<Option<Disk>> {
    let properties = media.properties()?;
    let props = properties.value();
    if !props.get(c"Whole")?.boolean()? {
        return Ok(None);
    }
    // Do not follow synthesized media through their backing stores to a USB disk.
    let driver = media.parent()?;
    if !driver.is(c"IOBlockStorageDriver") {
        return Ok(None);
    }
    let storage = driver.parent()?;
    let characteristics = storage.properties()?;
    let Some(protocol) = characteristics.value().find(c"Protocol Characteristics")? else {
        return Ok(None);
    };
    if protocol.get(c"Physical Interconnect")?.string()? != "USB"
        || protocol.get(c"Physical Interconnect Location")?.string()? != "External"
    {
        return Ok(None);
    }
    let size = props.get(c"Size")?.number()?;
    if size == 0 {
        return Ok(None);
    }
    let (path, peer) = connector(&usb_port(&storage)?)?;
    let name = props.get(c"BSD Name")?.string()?;
    let unit = props.get(c"BSD Unit")?.number()?;
    ensure!(name == format!("disk{unit}"), "Invalid whole-disk BSD name");
    Ok(Some(Disk {
        medium: Medium {
            path,
            peer,
            devnode: PathBuf::from(format!("/dev/r{name}")),
            id: DiskId::Registry(media.id()?),
            size,
        },
        minor: props.get(c"BSD Minor")?.number()?.try_into()?,
    }))
}

// Never publish a partial snapshot: an omitted entry would look like removal
// followed by a fresh insertion. Multiple LUNs on one port are ambiguous too.
fn disks() -> Result<Vec<Disk>> {
    let entries = Entries::media()?;
    let mut disks = Vec::new();
    let mut ports = HashSet::new();
    let mut nodes = HashSet::new();
    while let Some(entry) = entries.next()? {
        if let Some(disk) = probe(&entry)? {
            let medium = &disk.medium;
            ensure!(nodes.insert(medium.devnode.clone()), "Duplicate BSD node");
            for path in std::iter::once(&medium.path).chain(&medium.peer) {
                ensure!(ports.insert(path.clone()), "Ambiguous USB port {path}");
            }
            disks.push(disk);
        }
    }
    Ok(disks)
}

pub(crate) fn scan() -> Result<Vec<Medium>> {
    Ok(disks()?.into_iter().map(|disk| disk.medium).collect())
}

fn identify(medium: &Medium) -> Result<i32> {
    disks()?
        .into_iter()
        .find(|disk| {
            let current = &disk.medium;
            current.devnode.as_os_str() == medium.devnode.as_os_str()
                && current.id == medium.id
                && current.path == medium.path
                && current.peer == medium.peer
                && current.size == medium.size
        })
        .map(|disk| disk.minor)
        .context(Error::DeviceDetached)
}

fn acquire(medium: &Medium) -> Result<Target> {
    let minor = identify(medium)?;
    let node = fs::symlink_metadata(&medium.devnode)?;
    ensure!(
        node.file_type().is_char_device() && libc::minor(node.rdev().try_into()?) == minor,
        Error::DeviceDetached
    );

    // IOMediaBSDClient translates O_EXLOCK into kIOStorageAccessExclusiveLock
    // across raw and block opens. Never unmount; the descriptor owns the lock.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_EXLOCK | libc::O_NONBLOCK | libc::O_SYNC)
        .open(&medium.devnode)?;
    let opened = file.metadata()?;
    ensure!(
        opened.file_type().is_char_device()
            && opened.rdev() == node.rdev()
            && opened.ino() == node.ino(),
        Error::DeviceDetached
    );
    let fd = file.as_raw_fd();
    let mut alignment = 0;
    let mut count = 0;
    unsafe {
        block_size(fd, &raw mut alignment)?;
        block_count(fd, &raw mut count)?;
    }
    ensure!(
        alignment.is_power_of_two() && count.checked_mul(u64::from(alignment)) == Some(medium.size),
        Error::DeviceDetached
    );
    ensure!(identify(medium)? == minor, Error::DeviceDetached);
    Ok(Target { file, alignment })
}

pub(crate) fn open(medium: &Medium) -> Result<Target, Error> {
    acquire(medium).map_err(|error| {
        if error.is::<Error>() {
            return Error::DeviceDetached;
        }
        match error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error)
        {
            Some(libc::EBUSY | libc::EWOULDBLOCK) => Error::DeviceBusy {
                devnode: medium.devnode.clone(),
            },
            Some(libc::ENOENT | libc::ENXIO | libc::ENODEV) => Error::DeviceDetached,
            _ => Error::DeviceIoFailed {
                context: format!("Opening {}: {error:#}", medium.devnode.display()),
            },
        }
    })
}
