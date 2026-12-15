// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! Daemon: slot calibration, media monitoring, imaging jobs and the socket
//! server.

mod image;
mod job;
#[cfg(windows)]
mod pipe;
#[cfg(windows)]
use pipe as server;
#[cfg(feature = "selftest")]
pub(crate) mod selftest;
#[cfg(unix)]
mod server;
mod service;
mod state;

use self::{
    job::{InterruptReason, Job},
    state::State,
};
use crate::{monitor::Event, protocol::Error};
#[cfg(unix)]
use anyhow::bail;
use anyhow::{Context, Result, anyhow};
use flume::Receiver;
#[cfg(target_os = "linux")]
use listenfd::ListenFd;
#[cfg(unix)]
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    iterator::Signals,
};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::{
    fs, io,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::Path,
};
use std::{path::PathBuf, sync::Arc};
use tracing::{debug, info, instrument, warn};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};
use uuid::Uuid;

#[cfg(target_os = "linux")]
const SOCKET: &str = "/run/usb-factory.sock";
#[cfg(target_os = "macos")]
const SOCKET: &str = "/var/run/usb-factory.sock";
#[cfg(windows)]
const SOCKET: &str = r"\\.\pipe\org.puavo.UsbFactory";

fn random_uuid() -> Result<Uuid, Error> {
    let mut bytes = [0; 16];
    openssl::rand::rand_bytes(&mut bytes).map_err(|e| Error::Internal {
        reason: format!("generating a UUID with OpenSSL: {e}"),
    })?;
    Ok(uuid::Builder::from_random_bytes(bytes).into_uuid())
}

#[instrument(skip_all)]
fn handle_event(state: &State, event: Event) {
    match event {
        Event::Attached(medium, generation) => {
            let mut slots = state.slots.write();
            if generation != state.monitor.generation() {
                debug!(path = %medium.path, "Ignoring attachment across calibration boundary");
                return;
            }
            if let Some(draft) = slots.draft.as_mut() {
                draft.claim(&medium);
                return;
            }

            let Some(slot) = slots.map.find(&medium.path) else {
                debug!(path = %medium.path, "Ignoring medium on an uncalibrated port");
                return;
            };
            let Some(image) = slots.images.get(&slot) else {
                info!(%slot, "Media inserted; no image configured");
                return;
            };
            let id = match random_uuid() {
                Ok(id) => id,
                Err(e) => {
                    tracing::error!(%slot, error = %e, "Cannot start imaging job");
                    return;
                }
            };
            if medium.size < image.info.size {
                state.scheduler.record_failure(
                    id,
                    slot,
                    medium.devnode.clone(),
                    Error::InsufficientStorage {
                        device_size: medium.size,
                        image_size: image.info.size,
                    },
                );
                return;
            }

            info!(%slot, device = %medium.devnode.display(), "Media inserted, starting imaging job");
            let job = Job::new(id, slot, Arc::clone(image), Arc::clone(&medium));
            if let Err(e) = state.scheduler.start(job) {
                state
                    .scheduler
                    .record_failure(id, slot, medium.devnode.clone(), e);
            }
        }
        Event::Detached(medium) => {
            let Some(slot) = state.slots.read().map.find(&medium.path) else {
                return;
            };
            if let Some(job) = state.scheduler.active(slot) {
                info!(%slot, job_id = %job.id(), "Device removed, interrupting active job");
                job.interrupt(InterruptReason::DeviceRemoval);
            }
        }
    }
}

fn main_loop(
    state: &State,
    events: &Receiver<Event>,
    signal: &Receiver<()>,
    stopped: &Receiver<()>,
) {
    while !stopped.is_disconnected() && !events.is_disconnected() && signal.is_empty() {
        let event = flume::Selector::new()
            .recv(signal, |_| None)
            .recv(stopped, |_| None)
            .recv(events, Result::ok)
            .wait();
        let Some(event) = event else { break };
        handle_event(state, event);
    }
}

fn setup_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let subscriber = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr));

    #[cfg(target_os = "linux")]
    let subscriber = subscriber.with(tracing_journald::layer().ok());
    subscriber.init();
}

struct ExitSignal {
    rx: Receiver<()>,
    #[cfg(unix)]
    handle: signal_hook::iterator::Handle,
    #[cfg(unix)]
    thread: Option<thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl Drop for ExitSignal {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(worker) = self.thread.take()
            && worker.join().is_err()
        {
            warn!("Signal handler panicked");
        }
    }
}

#[cfg(windows)]
fn setup_signal_handler() -> Result<ExitSignal> {
    let (tx, rx) = flume::bounded(1);
    ctrlc::set_handler(move || {
        let _ = tx.try_send(());
    })?;
    Ok(ExitSignal { rx })
}

#[cfg(unix)]
fn setup_signal_handler() -> Result<ExitSignal> {
    let (tx, rx) = flume::bounded(1);
    let mut signals =
        Signals::new([SIGINT, SIGTERM]).context("Failed to create Unix signal handler")?;

    let handle = signals.handle();
    let worker = thread::Builder::new()
        .name("signal".into())
        .spawn(move || {
            if signals.forever().next().is_some() {
                debug!("Caught exit signal");
                let _ = tx.send(());
            }
        })?;
    Ok(ExitSignal {
        rx,
        handle,
        thread: Some(worker),
    })
}

/// Remove only the socket we bound, never a replacement or systemd's socket.
#[cfg(unix)]
struct SocketPath<'a> {
    path: &'a Path,
    identity: fs::Metadata,
}

#[cfg(unix)]
impl Drop for SocketPath<'_> {
    fn drop(&mut self) {
        let current = fs::symlink_metadata(self.path);
        if let Ok(meta) = current
            && meta.dev() == self.identity.dev()
            && meta.ino() == self.identity.ino()
            && let Err(error) = fs::remove_file(self.path)
        {
            warn!(%error, path = %self.path.display(), "Cannot remove control socket");
        }
    }
}

#[cfg(unix)]
fn setup_socket(socket_path: &Path) -> Result<(UnixListener, Option<SocketPath<'_>>)> {
    #[cfg(target_os = "linux")]
    if let Some(listener) = ListenFd::from_env()
        .take_unix_listener(0)
        .context("Failed to take the socket passed by systemd")?
    {
        info!("Using the socket passed by systemd");
        return Ok((listener, None));
    }

    match fs::symlink_metadata(socket_path) {
        Ok(meta) if meta.file_type().is_socket() => match UnixStream::connect(socket_path) {
            Ok(_) => bail!("Another process is listening at {}", socket_path.display()),
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(socket_path)?,
            Err(e) => return Err(e).context("Checking existing control socket"),
        },
        Ok(_) => bail!("Not a socket: {}", socket_path.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("Checking control socket path"),
    }

    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("Failed to bind socket at {}", socket_path.display()))?;
    let guard = SocketPath {
        path: socket_path,
        identity: fs::symlink_metadata(socket_path)?,
    };
    fs::set_permissions(
        socket_path,
        fs::Permissions::from_mode(if cfg!(target_os = "macos") {
            0o600
        } else {
            0o660
        }),
    )?;

    Ok((listener, Some(guard)))
}

/// Run until the platform signals shutdown.
pub(crate) fn serve() -> Result<()> {
    setup_tracing();
    info!("Started");

    let signal = setup_signal_handler()?;
    let (shutdown_tx, shutdown_rx) = flume::bounded(0);
    let (event_tx, event_rx) = flume::bounded(64);

    #[cfg(target_os = "linux")]
    let map = PathBuf::from("/var/lib/usb-factory/slots.json");
    #[cfg(target_os = "macos")]
    let map = PathBuf::from("/var/db/usb-factory/slots.json");
    #[cfg(windows)]
    let map = PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?)
        .join(r"usb-factory\slots.json");
    let state = Arc::new(State::load(map)?);
    if state.slots.read().map.is_empty() {
        warn!("No slots are calibrated; call org.puavo.UsbFactory.Calibrate");
    }
    #[cfg(unix)]
    let (listener, _socket) = setup_socket(Path::new(SOCKET))?;
    #[cfg(unix)]
    let server = server::Server::new(listener, state.clone());
    #[cfg(windows)]
    let server = pipe::Server::bind(SOCKET, state.clone(), false)?;
    let monitor = state.monitor.clone().start(event_tx, shutdown_rx.clone())?;
    let control = server.start(shutdown_rx);
    if let Ok(handle) = &control {
        info!(endpoint = SOCKET, "Listening for connections");
        main_loop(&state, &event_rx, &signal.rx, &handle.stopped);
    }
    info!("Shutdown started");
    drop(shutdown_tx);
    drop(event_rx);
    state.scheduler.shutdown();
    let monitor_result = monitor
        .join()
        .map_err(|_| anyhow!("Media monitor panicked"));
    control?.join()?;
    monitor_result??;
    info!("Shutdown complete");

    Ok(())
}
