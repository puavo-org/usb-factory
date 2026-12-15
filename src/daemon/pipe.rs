// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! Local byte-mode Varlink pipes, with one worker per connection.

use super::{service, state::State};
use anyhow::Result;
use flume::{Receiver, RecvTimeoutError};
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::Arc,
    time::Duration,
};
use windows_sys::{
    Wdk::Foundation::{NtQueryObject, ObjectBasicInformation},
    Win32::{
        Foundation::{
            DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_NO_DATA, ERROR_PIPE_CONNECTED,
            ERROR_PIPE_LISTENING, HANDLE, INVALID_HANDLE_VALUE, LocalFree, RtlNtStatusToDosError,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorA, SDDL_REVISION_1,
            },
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FILE_TYPE_DISK, GetFileType, PIPE_ACCESS_DUPLEX, ReOpenFile,
        },
        System::{
            IO::CancelIoEx,
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                GetNamedPipeClientProcessId, PIPE_NOWAIT, PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, PeekNamedPipe,
                SetNamedPipeHandleState,
            },
            Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE},
            WindowsProgramming::PUBLIC_OBJECT_BASIC_INFORMATION,
        },
    },
};

const MAX_FRAME: u32 = 65_536;

fn pipe_name(name: &str) -> io::Result<Vec<u16>> {
    let leaf = name.strip_prefix(r"\\.\pipe\").unwrap_or(name);
    if leaf.is_empty() || leaf.contains(['\\', '/', '\0']) {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok(format!(r"\\.\pipe\{leaf}")
        .encode_utf16()
        .chain([0])
        .collect())
}

// SAFETY: the caller transfers a fresh file or pipe handle, or INVALID_HANDLE_VALUE.
unsafe fn owned_file(raw: HANDLE) -> io::Result<File> {
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(File::from(unsafe { OwnedHandle::from_raw_handle(raw) }))
}

struct Factory {
    name: Vec<u16>,
    selftest: bool,
}

impl Factory {
    fn instance(&self, flags: u32) -> io::Result<File> {
        // OW grants the object owner access even for an unelevated test run.
        let dacl = if self.selftest {
            c"D:P(A;;GA;;;BA)(A;;GA;;;OW)"
        } else {
            c"D:P(A;;GA;;;BA)(A;;GA;;;SY)"
        };
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).map_err(io::Error::other)?,
            ..Default::default()
        };
        // SAFETY: both strings are terminated. The descriptor is needed only
        // during creation; capture the creation result before freeing it.
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorA(
                dacl.as_ptr().cast(),
                SDDL_REVISION_1,
                &raw mut attributes.lpSecurityDescriptor,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let pipe = owned_file(CreateNamedPipeW(
                self.name.as_ptr(),
                PIPE_ACCESS_DUPLEX | flags,
                PIPE_TYPE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                MAX_FRAME,
                MAX_FRAME,
                0,
                &raw const attributes,
            ));
            LocalFree(attributes.lpSecurityDescriptor);
            pipe
        }
    }
}

pub(super) struct Server {
    factory: Factory,
    listener: File,
    state: Arc<State>,
}

impl Server {
    pub(super) fn bind(name: &str, state: Arc<State>, selftest: bool) -> Result<Self> {
        let factory = Factory {
            name: pipe_name(name)?,
            selftest,
        };
        let listener = factory.instance(FILE_FLAG_FIRST_PIPE_INSTANCE)?;
        Ok(Self {
            factory,
            listener,
            state,
        })
    }

    pub(super) fn accept(
        mut self,
        shutdown: &Receiver<()>,
        peers: &mut service::Connections,
    ) -> Result<()> {
        let mut delay = Duration::ZERO;
        while matches!(shutdown.recv_timeout(delay), Err(RecvTimeoutError::Timeout)) {
            let raw = self.listener.as_raw_handle();
            // SAFETY: this is a synchronous server handle. In NOWAIT mode
            // success means listening; PIPE_CONNECTED means a client arrived.
            let listening = unsafe { ConnectNamedPipe(raw, null_mut()) } != 0;
            let error = io::Error::last_os_error();
            delay = Duration::from_millis(10);
            if listening || error.raw_os_error() == Some(ERROR_PIPE_LISTENING.cast_signed()) {
                continue;
            }
            // Create the successor before releasing the name, even if the
            // client closed before we observed its connection.
            if error.raw_os_error() == Some(ERROR_NO_DATA.cast_signed()) {
                self.listener = self.factory.instance(0)?;
                continue;
            }
            if error.raw_os_error() != Some(ERROR_PIPE_CONNECTED.cast_signed()) {
                return Err(error.into());
            }
            let stream = std::mem::replace(&mut self.listener, self.factory.instance(0)?);
            let mode = PIPE_WAIT;
            // SAFETY: stream owns raw and mode lives through the call.
            if unsafe { SetNamedPipeHandleState(raw, &raw const mode, null(), null()) } == 0 {
                tracing::debug!(error = %io::Error::last_os_error(), "Client pipe setup failed");
                continue;
            }
            peers.spawn(stream, &self.state);
            delay = Duration::ZERO;
        }
        Ok(())
    }
}

pub(super) fn disconnect(stream: &File) {
    // SAFETY: the borrowed server end stays open through both calls.
    unsafe {
        CancelIoEx(stream.as_raw_handle(), null());
        if DisconnectNamedPipe(stream.as_raw_handle()) == 0 {
            tracing::debug!(error = %io::Error::last_os_error(), "Closing client pipe");
        }
    }
}

pub(super) fn serve(state: &Arc<State>, peer: &Arc<service::Connection>) -> Result<()> {
    let mut reader = BufReader::new(&peer.stream);
    let mut frame = Vec::new();
    loop {
        frame.clear();
        if reader
            .by_ref()
            .take(u64::from(MAX_FRAME))
            .read_until(0, &mut frame)?
            == 0
        {
            return Ok(());
        }
        anyhow::ensure!(frame.last() == Some(&0), "oversized or truncated call");
        if peer.closed() {
            return Ok(());
        }
        service::dispatch(state, peer, &frame)?;
    }
}

pub(super) fn connected(pipe: &File) -> bool {
    // SAFETY: only query the borrowed pipe's status, without consuming data.
    unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
        ) != 0
    }
}

pub(super) fn image_file(pipe: &File, handle: usize) -> io::Result<File> {
    let mut pid = 0;
    let mut duplicate = null_mut();
    // SAFETY: obtain the source process only from the connected server end.
    // Adopt each successful handle immediately; never own the client's value.
    let owned = unsafe {
        if GetNamedPipeClientProcessId(pipe.as_raw_handle(), &raw mut pid) == 0 {
            return Err(io::Error::last_os_error());
        }
        let process = OpenProcess(PROCESS_DUP_HANDLE, 0, pid);
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = OwnedHandle::from_raw_handle(process);
        if DuplicateHandle(
            process.as_raw_handle(),
            handle as HANDLE,
            GetCurrentProcess(),
            &raw mut duplicate,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        OwnedHandle::from_raw_handle(duplicate)
    };
    // SAFETY: query the owned duplicate's granted access without reading
    // from or changing the shared file position.
    let mut info = PUBLIC_OBJECT_BASIC_INFORMATION::default();
    let status = unsafe {
        NtQueryObject(
            duplicate,
            ObjectBasicInformation,
            (&raw mut info).cast(),
            u32::try_from(size_of::<PUBLIC_OBJECT_BASIC_INFORMATION>())
                .map_err(io::Error::other)?,
            null_mut(),
        )
    };
    if status < 0 {
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) }.cast_signed(),
        ));
    }
    if unsafe { GetFileType(duplicate) } != FILE_TYPE_DISK
        || info.GrantedAccess & FILE_READ_DATA == 0
    {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let file = File::from(owned);
    if !file.metadata()?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    // A duplicate shares the client's offset and may require overlapped or
    // unbuffered I/O. Reopen the same object, never the client's path.
    // SAFETY: file owns the validated, readable handle throughout ReOpenFile.
    unsafe {
        owned_file(ReOpenFile(
            file.as_raw_handle(),
            windows_sys::Win32::Foundation::GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        ))
    }
}

#[cfg(feature = "selftest")]
pub(super) fn connect(name: &str) -> io::Result<File> {
    use std::time::Instant;
    use windows_sys::Win32::{
        Foundation::{ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE},
        Storage::FileSystem::{
            CreateFileW, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::Pipes::WaitNamedPipeW,
    };

    let name = pipe_name(name)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // SAFETY: name is a terminated local pipe path; do not allow impersonation.
        let result = unsafe {
            owned_file(CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            ))
        };
        match result {
            Err(ref error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY.cast_signed()) => {}
            _ => return result,
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        // SAFETY: name remains live and the timeout is bounded by five seconds.
        let timeout = u32::try_from(remaining.as_millis())
            .map_err(io::Error::other)?
            .max(1);
        if unsafe { WaitNamedPipeW(name.as_ptr(), timeout) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
}
