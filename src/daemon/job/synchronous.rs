// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! One synchronous transfer at a time per slot. The native target owns the
//! disk claim until both the write and the read-back have completed.

use super::{Job, JobPhase};
use crate::{platform, protocol::Error};
use aligned_box::AlignedBox;
use openssl::hash::Hasher;
#[cfg(target_os = "macos")]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;
use std::{
    fs::File,
    io::{self, Read, Seek, Write},
};

const CHUNK: usize = 1 << 20;

impl Job {
    pub(super) fn transfer(&self, hash: &mut Hasher) -> Result<(), Error> {
        #[cfg(feature = "selftest")]
        if self.medium.id == crate::monitor::DiskId::Synthetic {
            let file = File::options()
                .read(true)
                .write(true)
                .open(&self.medium.devnode)
                .map_err(|e| self.disk_error(&e))?;
            if !file.metadata().map_err(|e| self.disk_error(&e))?.is_file() {
                return Err(Error::DeviceDetached);
            }
            return self.copy_and_hash(&file, 4096, hash, || file.sync_all());
        }
        let target = platform::open(&self.medium)?;
        self.copy_and_hash(&target.file, target.alignment as usize, hash, || {
            target.sync()
        })
    }

    fn copy_and_hash(
        &self,
        mut disk: &File,
        alignment: usize,
        hash: &mut Hasher,
        sync: impl Fn() -> io::Result<()>,
    ) -> Result<(), Error> {
        if !alignment.is_power_of_two() || alignment > CHUNK {
            return Err(Error::DeviceIoFailed {
                context: format!("unsupported alignment {alignment}"),
            });
        }
        let size = self.image.info.size;
        if size > self.medium.size / alignment as u64 * alignment as u64 {
            return Err(Error::InsufficientStorage {
                device_size: self.medium.size,
                image_size: size,
            });
        }
        let chunk_len = |remaining: u64| usize::try_from(remaining).unwrap_or(CHUNK).min(CHUNK);
        let capacity = chunk_len(size).next_multiple_of(alignment);
        let mut buffer =
            AlignedBox::slice_from_default(alignment.max(4096), capacity).map_err(|e| {
                Error::Internal {
                    reason: format!("allocating I/O buffer: {e}"),
                }
            })?;
        for phase in [JobPhase::Writing, JobPhase::Verifying] {
            self.progress.start(phase);
            disk.rewind().map_err(|e| self.disk_error(&e))?;
            for offset in (0..size).step_by(CHUNK) {
                self.check_interrupt()?;
                let len = chunk_len(size - offset);
                let block = &mut buffer[..len.next_multiple_of(alignment)];
                match phase {
                    JobPhase::Writing => {
                        self.read_image(&mut block[..len], offset)
                            .map_err(|e| self.image_error(&e))?;
                        self.check_interrupt()?;
                        block[len..].fill(0);
                        disk.write_all(block).map_err(|e| self.disk_error(&e))?;
                    }
                    JobPhase::Verifying => {
                        disk.read_exact(block).map_err(|e| match e.kind() {
                            io::ErrorKind::UnexpectedEof => Error::VerificationUnexpectedEof,
                            _ => self.disk_error(&e),
                        })?;
                        hash.update(&block[..len])
                            .map_err(|e| Self::hash_error(&e))?;
                    }
                }
                self.progress.advance(len as u64);
            }
            if phase == JobPhase::Writing {
                sync().map_err(|e| self.disk_error(&e))?;
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn read_image(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        self.image.file.read_exact_at(buffer, offset)
    }

    #[cfg(windows)]
    fn read_image(&self, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !buffer.is_empty() {
            let bytes = self.image.file.seek_read(buffer, offset)?;
            if bytes == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buffer = &mut buffer[bytes..];
            offset += bytes as u64;
        }
        Ok(())
    }
}
