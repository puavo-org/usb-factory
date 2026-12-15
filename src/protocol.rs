// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! Slot and job data returned by `org.puavo.UsbFactory`.

pub use crate::slot::{SlotId, SlotPaths};
use serde::Serialize;
use std::{path::PathBuf, sync::Arc, time::SystemTime};
use thiserror::Error;
use uuid::Uuid;

/// Whether a slot holds a stick, and whether it is being imaged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MediaStatus {
    #[default]
    NoMedia,
    Ready,
    Busy,
}

/// A SHA-256 checksum, hex-encoded on the wire.
pub type Checksum = [u8; 32];

/// An image assigned to a slot.
#[derive(Debug, Clone, Serialize)]
pub struct Image {
    /// Display label shared by the assignment, slot snapshots and job history.
    pub path: Arc<str>,
    #[serde(with = "hex::serde")]
    pub checksum: Checksum,
    pub size: u64,
}

/// The phase of an active job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum JobPhase {
    #[default]
    Writing,
    Verifying,
}

/// The progress of an active job.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobProgress {
    pub phase: JobPhase,
    /// The bytes transferred in the current phase.
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// The estimated time to finish the current phase, once known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta_seconds: Option<u64>,
}

/// Seconds since the Unix epoch.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct UnixTimestamp(pub u64);

impl UnixTimestamp {
    /// Returns the current time.
    #[must_use]
    pub fn now() -> Self {
        Self(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs()),
        )
    }
}

/// How a job ended.
#[derive(Debug, Serialize, Clone)]
#[serde(tag = "status", content = "details", rename_all = "camelCase")]
pub enum JobOutcome {
    Success,
    Failure(Error),
}

/// Whether a job is running or has ended.
#[derive(Debug, Serialize, Clone)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum JobState {
    Active(JobProgress),
    Completed {
        outcome: JobOutcome,
        finished: UnixTimestamp,
    },
}

/// A job writing an image to a stick and verifying it.
#[derive(Debug, Serialize, Clone)]
pub struct JobInfo {
    pub id: Uuid,
    pub slot: SlotId,
    pub devnode: PathBuf,
    pub state: JobState,
}

/// The state of a calibrated slot.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlotStatus {
    pub slot: SlotId,
    /// The ports of the slot, one for each USB speed.
    pub paths: SlotPaths,
    /// The block device of the stick in the slot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devnode: Option<PathBuf>,
    pub media_status: MediaStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<Image>,
}

/// An error returned by a command or recorded as a job failure.
#[derive(Debug, Error, Serialize, Clone)]
#[serde(tag = "kind", content = "details", rename_all = "PascalCase")]
pub enum Error {
    #[error("Verification failed: checksum mismatch")]
    ChecksumMismatch,
    #[error("Verification failed: unexpected end of file")]
    VerificationUnexpectedEof,
    #[error("Device was detached during operation")]
    DeviceDetached,
    #[error("Device {devnode:?} is mounted or in use")]
    DeviceBusy { devnode: PathBuf },
    #[error("Slot not found: {slot}")]
    SlotNotFound { slot: SlotId },
    #[error("Slot is not empty: {slot}")]
    SlotInUse { slot: SlotId },
    #[error("Slot {slot} already has an active job")]
    SlotBusy { slot: SlotId },
    #[error("Calibration is not in progress")]
    NotCalibrating,
    #[error("Calibration is already in progress")]
    CalibrationInProgress,
    #[error("Calibration is not possible while jobs are active")]
    JobsActive,
    #[error("No slots were calibrated")]
    NoSlotsCalibrated,
    #[error("Failed to save the slot map: {reason}")]
    SlotMapFailed { reason: String },
    #[error("The device holds {device_size} bytes, but the image is {image_size} bytes")]
    InsufficientStorage { device_size: u64, image_size: u64 },
    #[error("Operation was interrupted by command")]
    InterruptedByCommand,
    #[error("Job was interrupted by daemon shutdown")]
    InterruptedByShutdown,
    #[error("The image file was not passed with the request")]
    MissingImageFile,
    #[error("Failed to access image file {path:?}: {reason}")]
    ImageAccessFailed { path: Arc<str>, reason: String },
    #[error("A device I/O error occurred: {context}")]
    DeviceIoFailed { context: String },
    #[error("Internal error: {reason}")]
    Internal { reason: String },
}
