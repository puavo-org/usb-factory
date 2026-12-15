// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! Image files passed by clients.
//!
//! The client opens the image and passes the descriptor, so that the daemon
//! reads only files the client can read and never resolves client paths.

use crate::protocol::{Checksum, Error, Image};
#[cfg(unix)]
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use std::{fs::File, sync::Arc};

/// An image assigned to a slot.
pub struct ImageFile {
    pub info: Image,
    pub file: File,
}

impl ImageFile {
    /// Retains a readable regular file for subsequent insertions.
    pub fn new(file: File, path: Arc<str>, checksum: Checksum) -> Result<Self, Error> {
        let access_error = |reason: String| Error::ImageAccessFailed {
            path: Arc::clone(&path),
            reason,
        };
        let metadata = file.metadata().map_err(|e| access_error(e.to_string()))?;
        if !metadata.is_file() {
            return Err(access_error("not a regular file".to_owned()));
        }
        if metadata.len() == 0 {
            return Err(access_error("empty image".to_owned()));
        }
        #[cfg(unix)]
        {
            let flags = fcntl(&file, FcntlArg::F_GETFL).map_err(|e| access_error(e.to_string()))?;
            #[cfg(target_os = "macos")]
            if flags & nix::libc::O_EVTONLY != 0 {
                return Err(access_error("event-only descriptor".to_owned()));
            }
            let flags = OFlag::from_bits_truncate(flags);
            #[cfg(target_os = "linux")]
            if flags.intersects(OFlag::O_PATH | OFlag::O_DIRECT) {
                return Err(access_error(
                    "expected a buffered image descriptor".to_owned(),
                ));
            }
            if !matches!(flags & OFlag::O_ACCMODE, OFlag::O_RDONLY | OFlag::O_RDWR) {
                return Err(access_error("not open for reading".to_owned()));
            }
        }
        Ok(Self {
            info: Image {
                path,
                checksum,
                size: metadata.len(),
            },
            file,
        })
    }
}
