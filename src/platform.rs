// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! Native disk discovery and exclusive access for the synchronous job engine.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
pub(crate) use macos::{open, scan};
#[cfg(windows)]
pub(crate) use windows::{open, scan};
