// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! Linux direct I/O. Each buffer holds one image chunk through its read and
//! write. Verification reads may finish out of order, but hashing may not.

use super::{Job, JobPhase, target::Target};
use crate::protocol::Error;
use aligned_box::AlignedBox;
use io_uring::{IoUring, opcode, types};
use nix::{
    errno::Errno,
    libc::{EINTR, ETIME},
    poll::{PollFd, PollFlags, PollTimeout, poll},
};
use openssl::hash::Hasher;
use std::{
    collections::VecDeque,
    io, mem,
    os::fd::{AsFd, AsRawFd},
};

pub(super) const BUFFER_ALIGNMENT: usize = 4096;
// Each active slot owns a private ring. Bound its transfer buffers to 2 MiB.
const DEPTH: u32 = 8;
const CHUNK: u32 = 256 * 1024;

#[derive(Clone, Copy)]
enum Operation {
    ReadImage,
    WriteDisk,
    Verify,
}

#[derive(Clone, Copy)]
struct Transfer {
    operation: Operation,
    offset: u64,
    image_bytes: u32,
    len: u32,
    done: u32,
}

enum State {
    Free,
    Pending(Transfer),
    Ready(Transfer),
}

struct Buffer {
    bytes: AlignedBox<[u8]>,
    state: State,
}

struct Engine<'a> {
    job: &'a Job,
    target: &'a Target,
    ring: IoUring,
    buffers: Vec<Buffer>,
    order: VecDeque<usize>,
    // Buffer indices in SQ order, including a partially submitted batch.
    queued: VecDeque<usize>,
}

impl Job {
    pub(super) fn transfer(&self, hash: &mut Hasher) -> Result<(), Error> {
        let target = Target::open(&self.medium)?;
        let mut engine = Engine::new(self, &target).map_err(|e| Error::Internal {
            reason: format!("initializing io_uring: {e}"),
        })?;
        engine.run(JobPhase::Writing, hash)?;
        target.sync().map_err(|e| self.disk_error(&e))?;
        engine.run(JobPhase::Verifying, hash)
    }
}

impl<'a> Engine<'a> {
    fn new(job: &'a Job, target: &'a Target) -> io::Result<Self> {
        let size = job.image.info.size;
        let chunks = size.div_ceil(u64::from(CHUNK));
        let tail = size % u64::from(CHUNK);
        let depth = u32::try_from(chunks).unwrap_or(DEPTH).clamp(1, DEPTH);
        let ring = IoUring::new(depth.next_power_of_two())?;
        let mut buffers = Vec::with_capacity(depth as usize);
        for slot in 1..=depth {
            // Both phases fill slots in order. Only a tail in the first batch
            // has a dedicated slot that never needs to hold a full chunk.
            let capacity = if u64::from(slot) == chunks && tail != 0 {
                usize::try_from(target.align(tail)).map_err(io::Error::other)?
            } else {
                CHUNK as usize
            };
            let bytes = AlignedBox::slice_from_default(BUFFER_ALIGNMENT, capacity)
                .map_err(|e| io::Error::other(e.to_string()))?;
            buffers.push(Buffer {
                bytes,
                state: State::Free,
            });
        }
        Ok(Self {
            job,
            target,
            ring,
            buffers,
            order: VecDeque::with_capacity(depth as usize),
            queued: VecDeque::with_capacity(depth as usize),
        })
    }

    fn queue(&mut self, index: usize, transfer: Transfer) -> Result<(), Error> {
        let slot = &mut self.buffers[index];
        let data = &mut slot.bytes[transfer.done as usize..transfer.len as usize];
        let len = transfer.len - transfer.done;
        let offset = transfer.offset + u64::from(transfer.done);
        let disk = types::Fd(self.target.fd());
        let entry = match transfer.operation {
            Operation::ReadImage => opcode::Read::new(
                types::Fd(self.job.image.file.as_raw_fd()),
                data.as_mut_ptr(),
                len,
            )
            .offset(offset)
            .build(),
            Operation::WriteDisk => opcode::Write::new(disk, data.as_ptr(), len)
                .offset(offset)
                .build(),
            Operation::Verify => opcode::Read::new(disk, data.as_mut_ptr(), len)
                .offset(offset)
                .build(),
        }
        .user_data(index as u64);
        // SAFETY: Each pending slot owns a separate, stable allocation. Only
        // its CQE permits reuse. Drop waits for submitted requests on all exits.
        unsafe { self.ring.submission().push(&entry) }.map_err(|e| Error::Internal {
            reason: e.to_string(),
        })?;
        slot.state = State::Pending(transfer);
        if self.queued.len() == self.buffers.len() {
            self.queued.pop_front();
        }
        self.queued.push_back(index);
        Ok(())
    }

    fn submit(&self) -> Result<(), Error> {
        let timeout = types::Timespec::new().nsec(250_000_000);
        let args = types::SubmitArgs::new().timespec(&timeout);
        loop {
            self.job.check_interrupt()?;
            match self.ring.submitter().submit_with_args(1, &args) {
                Ok(_) => return Ok(()),
                Err(e) if matches!(e.raw_os_error(), Some(EINTR | ETIME)) => {}
                Err(e) => return Err(self.job.disk_error(&e)),
            }
        }
    }

    fn reap(&mut self) -> Result<(), Error> {
        loop {
            let Some(cqe) = self.ring.completion().next() else {
                return Ok(());
            };
            let index = usize::try_from(cqe.user_data()).map_err(|e| Error::Internal {
                reason: e.to_string(),
            })?;
            let slot = &mut self.buffers[index];
            let State::Pending(mut transfer) = mem::replace(&mut slot.state, State::Free) else {
                return Err(Error::Internal {
                    reason: "completion for an idle buffer".into(),
                });
            };
            self.job.check_interrupt()?;
            let result = cqe.result();
            if result <= 0 {
                let error = if result == 0 {
                    io::Error::from(io::ErrorKind::UnexpectedEof)
                } else {
                    io::Error::from_raw_os_error(-result)
                };
                return Err(match transfer.operation {
                    Operation::ReadImage => self.job.image_error(&error),
                    Operation::Verify if result == 0 => Error::VerificationUnexpectedEof,
                    _ => self.job.disk_error(&error),
                });
            }
            transfer.done += result.cast_unsigned();
            if transfer.done == transfer.len {
                slot.state = State::Ready(transfer);
            } else if transfer.done > transfer.len
                || (!matches!(transfer.operation, Operation::ReadImage)
                    && self.target.align(u64::from(transfer.done)) != u64::from(transfer.done))
            {
                return Err(self
                    .job
                    .disk_error(&io::Error::other("invalid direct I/O length")));
            } else {
                self.queue(index, transfer)?;
            }
        }
    }

    fn run(&mut self, phase: JobPhase, hash: &mut Hasher) -> Result<(), Error> {
        let size = self.job.image.info.size;
        self.job.progress.start(phase);
        let mut offset = 0;
        loop {
            self.job.check_interrupt()?;
            for index in 0..self.buffers.len() {
                if offset == size {
                    break;
                }
                if !matches!(self.buffers[index].state, State::Free) {
                    continue;
                }
                let image_bytes = u32::try_from(size - offset).unwrap_or(CHUNK).min(CHUNK);
                let (operation, len) = match phase {
                    JobPhase::Writing => (Operation::ReadImage, image_bytes),
                    JobPhase::Verifying => (Operation::Verify, self.block_len(image_bytes)?),
                };
                self.queue(
                    index,
                    Transfer {
                        operation,
                        offset,
                        image_bytes,
                        len,
                        done: 0,
                    },
                )?;
                self.order.push_back(index);
                offset += u64::from(image_bytes);
            }
            if self.order.is_empty() {
                return Ok(());
            }
            self.submit()?;
            self.reap()?;
            while let Some(&index) = self.order.front() {
                let State::Ready(transfer) = self.buffers[index].state else {
                    break;
                };
                self.job.check_interrupt()?;
                self.order.pop_front();
                let bytes = transfer.image_bytes as usize;
                match transfer.operation {
                    Operation::ReadImage => {
                        let len = self.block_len(transfer.image_bytes)?;
                        self.buffers[index].bytes[bytes..len as usize].fill(0);
                        self.queue(
                            index,
                            Transfer {
                                operation: Operation::WriteDisk,
                                len,
                                done: 0,
                                ..transfer
                            },
                        )?;
                        self.order.push_back(index);
                        continue;
                    }
                    Operation::Verify => hash
                        .update(&self.buffers[index].bytes[..bytes])
                        .map_err(|e| Job::hash_error(&e))?,
                    Operation::WriteDisk => {}
                }
                self.job.progress.advance(u64::from(transfer.image_bytes));
                self.buffers[index].state = State::Free;
            }
        }
    }

    fn block_len(&self, bytes: u32) -> Result<u32, Error> {
        u32::try_from(self.target.align(u64::from(bytes))).map_err(|e| Error::Internal {
            reason: e.to_string(),
        })
    }

    /// The private ring has no SQ polling and produces one CQE per request.
    /// Wait only for consumed entries: submitting here could start new writes.
    fn drain(&mut self) -> io::Result<()> {
        // Even a failed enter may consume part of the batch. Only the tail
        // still in the SQ is known never to have reached the kernel.
        let unsubmitted = self.ring.submission().len();
        for &index in self.queued.iter().rev().take(unsubmitted) {
            self.buffers[index].state = State::Free;
        }
        let mut outstanding = self
            .buffers
            .iter()
            .filter(|b| matches!(b.state, State::Pending(_)))
            .count();
        if outstanding == 0 {
            return Ok(());
        }
        // Synchronous cancellation is available since Linux 6.0. On older
        // kernels, or for uncancellable I/O, still wait for every CQE.
        if let Err(error) = self.ring.submitter().register_sync_cancel(
            Some(types::Timespec::new().nsec(250_000_000)),
            types::CancelBuilder::any(),
        ) && error.kind() != io::ErrorKind::NotFound
        {
            tracing::debug!(%error, "Waiting for outstanding I/O after cancellation request");
        }
        while outstanding > 0 {
            for cqe in self.ring.completion() {
                let index = usize::try_from(cqe.user_data()).map_err(io::Error::other)?;
                self.buffers[index].state = State::Free;
                outstanding -= 1;
            }
            if outstanding == 0 {
                break;
            }
            let mut fd = [PollFd::new(self.ring.as_fd(), PollFlags::POLLIN)];
            match poll(&mut fd, PollTimeout::NONE) {
                Err(Errno::EINTR) => {}
                Err(e) => return Err(e.into()),
                Ok(_) if fd[0].revents() == Some(PollFlags::POLLIN) => {}
                Ok(_) => return Err(io::Error::other("cannot poll io_uring")),
            }
        }
        Ok(())
    }
}

impl Drop for Engine<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.drain() {
            for buffer in self.buffers.drain(..) {
                if matches!(buffer.state, State::Pending(_)) {
                    mem::forget(buffer.bytes);
                }
            }
            tracing::error!(error = %e, "Cannot confirm I/O completion; retaining pending buffers");
        }
    }
}
