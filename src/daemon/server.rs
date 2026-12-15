// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! One thread per Varlink connection. Never read past a frame boundary:
//! descriptors on a pipelined call must not attach to the previous call.

use super::{service, state::State};
use anyhow::{Context, Result, ensure};
use flume::Receiver;
use nix::{
    cmsg_space,
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::socket::{ControlMessageOwned, MsgFlags, recv, recvmsg},
};
use std::{
    fs::File,
    io::{self, IoSliceMut},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            io::AsFd,
            net::{UnixListener, UnixStream},
        },
    },
    sync::Arc,
    time::Duration,
};
use tracing::debug;

const MAX_REQUEST_LEN: usize = 64 * 1024;
const MAX_FDS: usize = 4;
// Linux SCM_MAX_FD. Receive all descriptors so we can close any excess.
const SCM_MAX_FD: usize = 253;

fn receive(stream: &UnixStream) -> io::Result<Option<(Vec<u8>, Vec<File>)>> {
    let mut frame = Vec::new();
    let mut fds = Vec::new();
    let mut chunk = [0; 4096];
    let mut control = cmsg_space!([RawFd; SCM_MAX_FD]);
    loop {
        let n = match recv(stream.as_raw_fd(), &mut chunk, MsgFlags::MSG_PEEK) {
            Err(Errno::EINTR) => continue,
            result => result?,
        };
        if n == 0 {
            return if frame.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated call",
                ))
            };
        }
        let len = chunk[..n].iter().position(|&b| b == 0).map_or(n, |i| i + 1);
        if frame.len() + len > MAX_REQUEST_LEN {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "call too long"));
        }
        let mut iov = [IoSliceMut::new(&mut chunk[..len])];
        let msg = match recvmsg::<()>(
            stream.as_raw_fd(),
            &mut iov,
            Some(&mut control),
            #[cfg(target_os = "linux")]
            MsgFlags::MSG_CMSG_CLOEXEC,
            #[cfg(target_os = "macos")]
            MsgFlags::empty(),
        ) {
            Err(Errno::EINTR) => continue,
            result => result?,
        };
        #[cfg(target_os = "macos")]
        let previous = fds.len();
        for cmsg in msg.cmsgs()? {
            if let ControlMessageOwned::ScmRights(raw) = cmsg {
                // SAFETY: recvmsg installed fresh descriptors owned by this process.
                fds.extend(
                    raw.into_iter()
                        .map(|fd| File::from(unsafe { OwnedFd::from_raw_fd(fd) })),
                );
            }
        }
        // Own every descriptor before any fallible operation.
        #[cfg(target_os = "macos")]
        for fd in &fds[previous..] {
            use nix::fcntl::{FcntlArg, FdFlag, fcntl};
            fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        }
        if fds.len() > MAX_FDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many descriptors",
            ));
        }
        let bytes = msg.bytes;
        frame.extend_from_slice(&chunk[..bytes]);
        if frame.last() == Some(&0) {
            return Ok(Some((frame, fds)));
        }
    }
}

pub struct Server {
    listener: UnixListener,
    state: Arc<State>,
}

impl Server {
    pub fn new(listener: UnixListener, state: Arc<State>) -> Self {
        Self { listener, state }
    }

    pub(super) fn accept(
        self,
        shutdown: &Receiver<()>,
        peers: &mut service::Connections,
    ) -> Result<()> {
        self.listener
            .set_nonblocking(true)
            .context("Setting listener nonblocking")?;
        let mut fds = [PollFd::new(self.listener.as_fd(), PollFlags::POLLIN)];
        while !shutdown.is_disconnected() {
            match poll(&mut fds, PollTimeout::from(250_u16)) {
                Err(Errno::EINTR) | Ok(0) => continue,
                Err(e) => return Err(e).context("Socket poll failed"),
                Ok(_) => ensure!(
                    fds[0].revents() == Some(PollFlags::POLLIN),
                    "Control socket disconnected"
                ),
            }
            match self.listener.accept() {
                Ok((stream, _)) => peers.spawn(stream, &self.state),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                    ) => {}
                Err(e) => return Err(e).context("Accepting control connection"),
            }
        }
        Ok(())
    }
}

pub(super) fn disconnect(stream: &UnixStream) {
    if let Err(e) = stream.shutdown(std::net::Shutdown::Both) {
        debug!(error = %e, "Closing control connection");
    }
}

pub(super) fn serve(state: &Arc<State>, peer: &Arc<service::Connection>) -> Result<()> {
    let stream = &peer.stream;
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    while let Some((frame, fds)) = receive(stream)? {
        if peer.closed() {
            break;
        }
        service::dispatch(state, peer, &frame, fds)?;
    }
    Ok(())
}
