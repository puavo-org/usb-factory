// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! Exercise the real service and imaging engine without starting udev or
//! using the system socket, slot map or block devices.

#[cfg(windows)]
use super::pipe::Server;
#[cfg(unix)]
use super::server::Server;
use super::{handle_event, state::State};
use crate::{
    monitor::{DiskId, Event, Medium},
    slot::{SlotMap, SlotPath},
};
use anyhow::{Context, Result, ensure};
#[cfg(unix)]
use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};
use openssl::hash::{MessageDigest, hash};
use serde_json::{Value, json};
#[cfg(windows)]
use std::{fs::File as Stream, os::windows::io::AsRawHandle};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    path::Path,
    sync::Arc,
};
#[cfg(unix)]
use std::{
    io::IoSlice,
    os::{
        fd::AsRawFd,
        unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream as Stream},
        },
    },
    time::Duration,
};

struct Peer(BufReader<Stream>);

impl Peer {
    fn connect(socket: &Path) -> Result<Self> {
        #[cfg(unix)]
        let stream = {
            let stream = Stream::connect(socket)?;
            stream.set_read_timeout(Some(Duration::from_secs(10)))?;
            stream.set_write_timeout(Some(Duration::from_secs(10)))?;
            stream
        };
        #[cfg(windows)]
        let stream = super::pipe::connect(socket.to_str().context("invalid pipe name")?)?;
        Ok(Self(BufReader::new(stream)))
    }

    fn send(&self, request: &Value, file: Option<&File>) -> Result<()> {
        #[cfg(windows)]
        let request = &{
            let mut call = request.clone();
            if let Some(file) = file {
                call["parameters"]["image"] = json!(file.as_raw_handle() as usize);
            }
            call
        };
        let mut bytes = serde_json::to_vec(request)?;
        bytes.push(0);
        let mut stream = self.0.get_ref();
        #[cfg(windows)]
        let sent = 0;
        #[cfg(unix)]
        let sent = if let Some(file) = file {
            sendmsg::<()>(
                stream.as_raw_fd(),
                &[IoSlice::new(&bytes)],
                &[ControlMessage::ScmRights(&[file.as_raw_fd()])],
                MsgFlags::empty(),
                None,
            )?
        } else {
            0
        };
        stream.write_all(&bytes[sent..])?;
        Ok(())
    }

    fn reply(&mut self) -> Result<Value> {
        let mut bytes = Vec::new();
        self.0.read_until(0, &mut bytes)?;
        ensure!(bytes.pop() == Some(0), "missing or truncated reply");
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn call(&mut self, method: &str, params: &Value) -> Result<Value> {
        self.send(
            &json!({"method": format!("org.puavo.UsbFactory.{method}"), "parameters": params}),
            None,
        )?;
        let mut reply = self.reply()?;
        ensure!(
            reply["parameters"].is_object() && reply.get("error").is_none(),
            "{method}: {reply}"
        );
        Ok(reply["parameters"].take())
    }
}

fn calibrate(socket: &Path, peer: &mut Peer, state: &State, medium: &Arc<Medium>) -> Result<()> {
    let mut stream = Peer::connect(socket)?;
    stream.send(
        &json!({"method": "org.puavo.UsbFactory.Calibrate", "more": true}),
        None,
    )?;
    let start = stream.reply()?;
    ensure!(start["continues"] == true, "Calibrate: {start}");
    let session = &start["parameters"]["session"];
    peer.send(
        &json!({
            "method": "org.puavo.UsbFactory.FinishCalibration",
            "parameters": {"session": session},
        }),
        None,
    )?;
    ensure!(
        peer.reply()?["error"] == "org.puavo.UsbFactory.NoSlotsCalibrated",
        "accepted an empty calibration"
    );
    handle_event(
        state,
        Event::Attached(Arc::clone(medium), state.monitor.generation()),
    );
    let claim = stream.reply()?;
    ensure!(
        claim["continues"] == true
            && claim["parameters"]["slot"] == 1
            && claim["parameters"]["paths"] == json!(["port2", "port3"]),
        "unexpected claim: {claim}"
    );
    peer.call("FinishCalibration", &json!({"session": session}))?;
    let end = stream.reply()?;
    ensure!(
        end["continues"] != true && end["parameters"]["session"] == *session,
        "unexpected final reply: {end}"
    );
    Ok(())
}

fn check_cancelled_calibration(state: &State, medium: &Arc<Medium>) -> Result<()> {
    let attachment = || Event::Attached(Arc::clone(medium), state.monitor.generation());
    let session = state.calibrate()?;
    let pending = attachment();
    drop(session);
    handle_event(state, pending);
    ensure!(
        state.scheduler.jobs().is_empty(),
        "cancelled calibration started a job"
    );
    println!("ok: cancelled calibration discards queued attachments");

    handle_event(state, attachment());
    state.scheduler.join();
    Ok(())
}

fn exercise(dir: &Path, socket: &Path, state: &State) -> Result<(Peer, Peer)> {
    let mut peer = Peer::connect(socket)?;
    peer.send(
        &json!({
            "method": "org.varlink.service.GetInterfaceDescription",
            "parameters": {"interface": "org.puavo.UsbFactory"},
        }),
        None,
    )?;
    let description = peer.reply()?;
    ensure!(
        description["parameters"]["description"]
            == include_str!("../../varlink/org.puavo.UsbFactory.varlink"),
        "wrong interface description"
    );
    ensure!(
        peer.call("ListSlots", &json!({}))?["slots"] == json!([]),
        "expected no initial slots"
    );
    println!("ok: Varlink introspection and empty slot list");

    let target = dir.join("stick");
    fs::write(&target, vec![0xa5; 4 * 1024 * 1024])?;
    let medium = Arc::new(Medium {
        path: SlotPath("port2".into()),
        peer: Some(SlotPath("port3".into())),
        devnode: target.clone(),
        id: DiskId::Synthetic,
        size: target.metadata()?.len(),
    });
    calibrate(socket, &mut peer, state, &medium)?;
    let slots = SlotMap::load(&dir.join("slots.json"))?;
    let slot = slots.find(&medium.path).context("slot was not persisted")?;
    ensure!(
        medium.peer.as_ref().and_then(|path| slots.find(path)) == Some(slot),
        "missing companion port"
    );
    println!("ok: streaming calibration and persistent paired ports");

    let mut bytes = vec![0x5a_u8; 2 * 1024 * 1024 + 17];
    bytes[..1024 * 1024].fill(0x11);
    bytes[2 * 1024 * 1024..].fill(0x22);
    let mut image = File::create_new(dir.join("image"))?;
    image.write_all(&bytes)?;
    let request = json!({"method": "org.puavo.UsbFactory.SetImage", "parameters": {
        "slot": slot, "path": "display-only.img", "image": 0,
        "checksum": hex::encode(hash(MessageDigest::sha256(), &bytes)?),
    }});
    peer.send(&request, None)?;
    peer.send(&request, Some(&image))?;
    ensure!(
        peer.reply()?["error"] == "org.puavo.UsbFactory.MissingImageFile",
        "accepted a missing descriptor"
    );
    ensure!(
        peer.reply()? == json!({"parameters": {}}),
        "image assignment failed"
    );
    drop(image);
    peer.call("Stop", &json!({"slot": slot}))?;
    ensure!(
        peer.call("ListSlots", &json!({}))?["slots"][0]["image"]["size"] == bytes.len(),
        "lost image after Stop"
    );
    println!("ok: descriptor ownership and Stop");

    check_cancelled_calibration(state, &medium)?;
    let jobs = peer.call("ListJobs", &json!({}))?;
    ensure!(
        jobs["jobs"][0]["state"]["outcome"]["status"] == "success",
        "write and verify: {jobs}"
    );
    let written = fs::read(&target)?;
    ensure!(written.starts_with(&bytes), "target contents differ");
    ensure!(
        written.get(bytes.len()) == Some(&0) && written.last() == Some(&0xa5),
        "incorrect block padding"
    );
    check_resized_image(state, &mut peer, &medium, &dir.join("image"))?;
    peer.call("ClearJobs", &json!({}))?;
    ensure!(
        peer.call("ListJobs", &json!({}))?["jobs"] == json!([]),
        "history not cleared"
    );
    peer.call("Reset", &json!({"slot": slot}))?;
    ensure!(
        peer.call("ListSlots", &json!({}))?["slots"][0]
            .get("image")
            .is_none(),
        "Reset retained image"
    );
    println!("ok: unaligned image write, verification, history and Reset");

    // Leave an idle connection and a streaming call open across shutdown.
    let mut stream = Peer::connect(socket)?;
    stream.send(
        &json!({"method": "org.puavo.UsbFactory.Calibrate", "more": true}),
        None,
    )?;
    ensure!(stream.reply()?["continues"] == true, "stream not started");
    Ok((peer, stream))
}

fn check_resized_image(
    state: &State,
    peer: &mut Peer,
    medium: &Arc<Medium>,
    path: &Path,
) -> Result<()> {
    use std::io::Read;
    File::options()
        .write(true)
        .open(path)?
        .set_len(1024 * 1024)?;
    let target = &medium.devnode;
    File::options()
        .write(true)
        .open(target)?
        .write_all(&[0x33])?;
    handle_event(
        state,
        Event::Attached(Arc::clone(medium), state.monitor.generation()),
    );
    state.scheduler.join();
    let jobs = peer.call("ListJobs", &json!({}))?;
    ensure!(
        jobs["jobs"][0]["state"]["outcome"]["details"]["kind"] == "ImageAccessFailed",
        "accepted a resized image: {jobs}"
    );
    let mut first = [0];
    File::open(target)?.read_exact(&mut first)?;
    ensure!(first == [0x33], "resized image modified the disk");
    println!("ok: resized image rejected before writing");
    Ok(())
}

fn run_in(dir: &Path) -> Result<()> {
    let map = dir.join("slots.json");
    for invalid in [
        r#"{"slots":{"0":["port"]}}"#,
        r#"{"slots":{"1":[]}}"#,
        r#"{"slots":{"1":["port"],"1":["other"]}}"#,
        r#"{"slots":{"1":["port"],"2":["port"]}}"#,
    ] {
        fs::write(&map, invalid)?;
        ensure!(
            SlotMap::load(&map).is_err(),
            "accepted invalid map: {invalid}"
        );
    }
    fs::remove_file(&map)?;
    println!("ok: invalid and ambiguous slot maps rejected");
    #[cfg(unix)]
    let socket = dir.join("factory.sock");
    #[cfg(windows)]
    let socket = format!(r"\\.\pipe\usb-factory-{}", super::random_uuid()?);
    let mut state = State::load(map)?;
    Arc::get_mut(&mut state.monitor)
        .context("shared test monitor")?
        .synthetic = true;
    let state = Arc::new(state);
    let (shutdown, rx) = flume::bounded(1);
    #[cfg(unix)]
    let server = Server::new(UnixListener::bind(&socket)?, state.clone());
    #[cfg(windows)]
    let server = Server::bind(&socket, state.clone(), true)?;
    let server = server.start(rx)?;
    let result = exercise(dir, Path::new(&socket), &state);
    drop(shutdown);
    state.scheduler.shutdown();
    server.join()?;
    let _clients = result?;
    ensure!(
        state.slots.read().draft.is_none(),
        "calibration survived shutdown"
    );
    ensure!(
        Arc::strong_count(&state) == 1,
        "worker retained daemon state"
    );
    println!("ok: shutdown with idle and streaming clients");
    Ok(())
}

pub(crate) fn run() -> Result<()> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("usb-factory-");
    #[cfg(unix)]
    builder.permissions(fs::Permissions::from_mode(0o700));
    let dir = builder.tempdir()?;
    run_in(dir.path())?;
    dir.close()?;
    println!("usb-factory selftest passed");
    Ok(())
}
