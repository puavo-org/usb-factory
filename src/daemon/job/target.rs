// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! The device an image is written to and verified from.

use super::uring::BUFFER_ALIGNMENT;
use crate::{
    monitor::{DiskId, Medium},
    protocol::Error,
};
use anyhow::{Result, ensure};
use nix::libc::{BLKSSZGET, EBUSY, O_DIRECT, O_EXCL, O_NOFOLLOW, c_int};
#[cfg(feature = "selftest")]
use std::os::unix::fs::MetadataExt;
use std::{
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::{FileTypeExt, OpenOptionsExt},
    },
};

// <linux/fs.h>: BLKGETDISKSEQ and BLKGETSIZE64 on 64-bit Linux.
nix::ioctl_read!(blkgetdiskseq, 0x12, 128, u64);
nix::ioctl_read!(blkgetsize64, 0x12, 114, u64);
nix::ioctl_read_bad!(blksszget, BLKSSZGET, c_int);

/// A device opened exclusively for direct I/O, bypassing the page cache.
pub struct Target {
    file: File,
    alignment: u32,
}

impl Target {
    pub fn open(medium: &Medium) -> Result<Self, Error> {
        let devnode = &medium.devnode;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_DIRECT | O_EXCL | O_NOFOLLOW)
            .open(devnode)
            .map_err(|e| match e.raw_os_error() {
                Some(EBUSY) => Error::DeviceBusy {
                    devnode: devnode.clone(),
                },
                _ => Error::DeviceIoFailed {
                    context: format!("opening device {}: {e}", devnode.display()),
                },
            })?;
        let alignment = Self::validate(&file, medium)
            .map_err(|e| Error::DeviceIoFailed {
                context: format!("validating {}: {e:#}", devnode.display()),
            })?
            .ok_or(Error::DeviceDetached)?;
        Ok(Self { file, alignment })
    }

    /// Check the open descriptor against the insertion, not just its name.
    fn validate(file: &File, medium: &Medium) -> Result<Option<u32>> {
        let metadata = file.metadata()?;
        let expected = match medium.id {
            DiskId::Linux { diskseq, .. } => diskseq.get(),
            #[cfg(feature = "selftest")]
            DiskId::Synthetic => {
                ensure!(metadata.is_file(), "Expected a regular selftest target");
                return Self::alignment_of(u32::try_from(metadata.blksize())?).map(Some);
            }
        };
        if !metadata.file_type().is_block_device() || !medium.is_current()? {
            return Ok(None);
        }
        let fd = file.as_raw_fd();
        let mut size = 0;
        let mut capacity = 0;
        let mut sequence = 0;
        // SAFETY: Each ioctl writes its declared integer to a live local.
        unsafe {
            blksszget(fd, &raw mut size)?;
            blkgetsize64(fd, &raw mut capacity)?;
            blkgetdiskseq(fd, &raw mut sequence)?;
        }
        let alignment = Self::alignment_of(u32::try_from(size)?)?;
        Ok((sequence == expected
            && capacity == medium.size
            && capacity.is_multiple_of(u64::from(alignment)))
        .then_some(alignment))
    }

    fn alignment_of(size: u32) -> Result<u32> {
        ensure!(
            size.is_power_of_two() && size as usize <= BUFFER_ALIGNMENT,
            "unsupported block size {size}"
        );
        Ok(size)
    }

    pub fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    pub fn align(&self, len: u64) -> u64 {
        len.next_multiple_of(u64::from(self.alignment))
    }

    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_all()
    }
}
