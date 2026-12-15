// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! The org.puavo.UsbFactory Varlink interface.

use super::{
    server,
    state::{Assignment, State},
};
use crate::protocol::{Checksum, Error, SlotId};
use flume::{Receiver, RecvTimeoutError};
use hex::FromHex;
#[cfg(unix)]
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
#[cfg(unix)]
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(windows)]
use std::fs::File as Stream;
#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::os::{fd::AsFd, unix::net::UnixStream as Stream};
use std::{
    io::BufRead,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use varlink::{Call, CallTrait, ConnectionHandler, Interface, Reply, VarlinkService};

const INTERFACE: &str = "org.puavo.UsbFactory";
const DESCRIPTION: &str = include_str!("../../varlink/org.puavo.UsbFactory.varlink");

const MAX_CONNECTIONS: usize = 64;

pub(super) struct Control {
    pub stopped: Receiver<()>,
    thread: JoinHandle<anyhow::Result<()>>,
}

impl Control {
    pub fn join(self) -> anyhow::Result<()> {
        self.thread
            .join()
            .map_err(|_| anyhow::anyhow!("Control server panicked"))?
    }
}

impl server::Server {
    pub(super) fn start(self, shutdown: Receiver<()>) -> anyhow::Result<Control> {
        let (notify, stopped) = flume::bounded(0);
        let thread = thread::Builder::new()
            .name("control".into())
            .spawn(move || {
                let mut peers = Connections::default();
                // Drop before peers to wake the main loop even on unwind.
                let _notify = notify;
                self.accept(&shutdown, &mut peers)
            })?;
        Ok(Control { stopped, thread })
    }
}

pub(super) struct Connection {
    pub stream: Stream,
    closed: AtomicBool,
}

impl Connection {
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

#[derive(Default)]
pub(super) struct Connections {
    workers: Vec<(Weak<Connection>, JoinHandle<()>)>,
}

impl Connections {
    pub fn spawn(&mut self, stream: Stream, state: &Arc<State>) {
        let finished = self
            .workers
            .extract_if(.., |(_, worker)| worker.is_finished());
        for (_, worker) in finished {
            Self::join(worker);
        }
        if self.workers.len() >= MAX_CONNECTIONS {
            tracing::warn!("Control connection limit reached");
            return;
        }
        let peer = Arc::new(Connection {
            stream,
            closed: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&peer);
        let state = Arc::clone(state);
        let worker = thread::Builder::new()
            .name("control-client".into())
            .spawn(move || {
                if let Err(error) = server::serve(&state, &peer) {
                    tracing::debug!(?error, "Client connection closed");
                }
            });
        match worker {
            Ok(worker) => self.workers.push((weak, worker)),
            Err(error) => tracing::warn!(%error, "Cannot start control worker"),
        }
    }

    fn join(worker: JoinHandle<()>) {
        if worker.join().is_err() {
            tracing::error!("Control worker panicked");
        }
    }
}

impl Drop for Connections {
    fn drop(&mut self) {
        for (weak, _) in &self.workers {
            if let Some(peer) = weak.upgrade() {
                peer.closed.store(true, Ordering::Release);
                server::disconnect(&peer.stream);
            }
        }
        for (_, worker) in self.workers.drain(..) {
            Self::join(worker);
        }
    }
}

/// Attachments belong to this call only, never to the shared daemon state.
struct Factory {
    state: Arc<State>,
    peer: Arc<Connection>,
    #[cfg(unix)]
    fds: Mutex<Vec<File>>,
}

pub(super) fn dispatch(
    state: &Arc<State>,
    peer: &Arc<Connection>,
    frame: &[u8],
    #[cfg(unix)] files: Vec<File>,
) -> anyhow::Result<()> {
    let factory = Factory {
        state: state.clone(),
        peer: Arc::clone(peer),
        #[cfg(unix)]
        fds: Mutex::new(files),
    };
    let service = VarlinkService::new(
        "Opinsys Oy",
        "usb-factory",
        env!("CARGO_PKG_VERSION"),
        "https://puavo.org/",
        vec![Box::new(factory)],
    );
    let mut request = frame;
    service.handle(&mut request, &mut &peer.stream, None)?;
    Ok(())
}

fn failure(error: &Error) -> Reply {
    let mut fields = json!(error);
    let name = fields["kind"].as_str().unwrap_or("Internal");
    let name = format!("{INTERFACE}.{name}");
    Reply::error(
        name,
        Some(fields["details"].take()).filter(Value::is_object),
    )
}

fn invalid(parameter: &str) -> Reply {
    Reply::error(
        "org.varlink.service.InvalidParameter",
        Some(json!({"parameter": parameter})),
    )
}

impl Factory {
    #[cfg(unix)]
    fn connected(&self) -> bool {
        let mut peer = [PollFd::new(self.peer.stream.as_fd(), PollFlags::empty())];
        matches!(
            poll(&mut peer, PollTimeout::ZERO),
            Ok(0) | Err(nix::errno::Errno::EINTR)
        )
    }

    #[cfg(windows)]
    fn connected(&self) -> bool {
        super::pipe::connected(&self.peer.stream)
    }

    fn execute(&self, method: &str, params: &Value) -> Result<Value, Reply> {
        let slot = || SlotId::deserialize(&params["slot"]).map_err(|_| invalid("slot"));
        match method {
            "ListSlots" => return Ok(json!({"slots": self.state.list_slots()})),
            "ListJobs" => return Ok(json!({"jobs": self.state.scheduler.jobs()})),
            "ClearJobs" => self.state.scheduler.clear_history(),
            "Stop" => self
                .state
                .stop(slot()?, Assignment::Keep)
                .map_err(|e| failure(&e))?,
            "Reset" => self
                .state
                .stop(slot()?, Assignment::Clear)
                .map_err(|e| failure(&e))?,
            "SetImage" => {
                let slot = slot()?;
                let path = params["path"]
                    .as_str()
                    .filter(|s| s.len() <= 4096)
                    .ok_or_else(|| invalid("path"))?;
                let checksum = params["checksum"]
                    .as_str()
                    .and_then(|s| Checksum::from_hex(s).ok())
                    .ok_or_else(|| invalid("checksum"))?;
                let index = params["image"]
                    .as_u64()
                    .and_then(|i| usize::try_from(i).ok())
                    .ok_or_else(|| invalid("image"))?;
                #[cfg(unix)]
                let fd = self
                    .fds
                    .lock()
                    .drain(..)
                    .nth(index)
                    .ok_or_else(|| failure(&Error::MissingImageFile))?;
                #[cfg(windows)]
                let fd = if index == 0 {
                    return Err(failure(&Error::MissingImageFile));
                } else {
                    super::pipe::image_file(&self.peer.stream, index).map_err(|e| {
                        failure(&Error::ImageAccessFailed {
                            path: path.into(),
                            reason: e.to_string(),
                        })
                    })?
                };
                self.state
                    .set_image(slot, path.into(), checksum, fd)
                    .map_err(|e| failure(&e))?;
            }
            "FinishCalibration" => {
                let id =
                    uuid::Uuid::deserialize(&params["session"]).map_err(|_| invalid("session"))?;
                self.state.finish_calibration(id).map_err(|e| failure(&e))?;
            }
            _ => {
                return Err(Reply::error(
                    "org.varlink.service.MethodNotFound",
                    Some(json!({"method": format!("{INTERFACE}.{method}")})),
                ));
            }
        }
        Ok(json!({}))
    }

    fn calibrate(&self, call: &mut Call) -> varlink::Result<()> {
        if !call.wants_more() {
            return call.reply_struct(Reply::error(
                "org.puavo.UsbFactory.CalibrationRequiresMore",
                None,
            ));
        }
        let session = match self.state.calibrate() {
            Ok(session) => session,
            Err(e) => return call.reply_struct(failure(&e)),
        };
        let marker = Reply::parameters(Some(json!({"session": session.id})));
        call.set_continues(true);
        call.reply_struct(marker.clone())?;
        loop {
            match session.updates.recv_timeout(Duration::from_millis(250)) {
                Ok(Ok((slot, paths))) => call.reply_struct(Reply::parameters(Some(json!({
                    "session": session.id, "slot": slot, "paths": paths,
                }))))?,
                Ok(Err(error)) => {
                    call.set_continues(false);
                    return call.reply_struct(failure(&error));
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) if !self.peer.closed() && self.connected() => (),
                Err(RecvTimeoutError::Timeout) => return Ok(()),
            }
        }
        call.set_continues(false);
        call.reply_struct(marker)
    }
}

impl Interface for Factory {
    fn get_description(&self) -> &'static str {
        DESCRIPTION
    }
    fn get_name(&self) -> &'static str {
        INTERFACE
    }
    fn call_upgraded(
        &self,
        _call: &mut Call,
        _reader: &mut dyn BufRead,
    ) -> varlink::Result<Vec<u8>> {
        Ok(Vec::new())
    }

    fn call(&self, call: &mut Call) -> varlink::Result<()> {
        let Some(request) = call.get_request() else {
            return Ok(());
        };
        let method = request.method.rsplit('.').next().unwrap_or_default();
        let known: &[&str] = match method {
            "SetImage" => &["slot", "image", "path", "checksum"],
            "Reset" | "Stop" => &["slot"],
            "FinishCalibration" => &["session"],
            _ => &[],
        };
        let empty = json!({});
        let params = request.parameters.as_ref().unwrap_or(&empty);
        let reply = if request.upgrade == Some(true) {
            invalid("upgrade")
        } else if let Some(fields) = params.as_object() {
            if let Some(key) = fields.keys().find(|k| !known.contains(&k.as_str())) {
                invalid(key)
            } else if method == "Calibrate" {
                if call.is_oneway() {
                    return Ok(());
                }
                return self.calibrate(call);
            } else {
                match self.execute(method, params) {
                    Ok(result) => Reply::parameters(Some(result)),
                    Err(reply) => reply,
                }
            }
        } else {
            invalid("parameters")
        };
        if call.is_oneway() {
            return Ok(());
        }
        call.reply_struct(reply)
    }
}
