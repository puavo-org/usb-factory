// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

//! Physical USB disks. Only open paths obtained from the live device inventory.

use crate::{
    monitor::{DiskId, Medium},
    protocol::Error,
    slot::SlotPath,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io,
    mem::{offset_of, size_of},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::PathBuf,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Devices::{
            DeviceAndDriverInstallation::{
                CM_Get_DevNode_PropertyW, CM_Get_Device_Interface_List_SizeW,
                CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_PropertyW, CM_Get_Parent,
                CM_Locate_DevNodeW, CR_SUCCESS,
            },
            Properties::{
                DEVPKEY_Device_InstanceId, DEVPKEY_Device_LastArrivalDate,
                DEVPKEY_Device_LocationPaths, DEVPKEY_Device_Service, DEVPROP_TYPE_FILETIME,
                DEVPROP_TYPE_STRING, DEVPROP_TYPE_STRING_LIST,
            },
        },
        Foundation::{DEVPROPKEY, ERROR_NO_MEDIA_IN_DRIVE, ERROR_SHARING_VIOLATION},
        Storage::FileSystem::{
            BusTypeUsb, FILE_DEVICE_DISK, FILE_FLAG_NO_BUFFERING, FILE_FLAG_WRITE_THROUGH,
            FILE_SHARE_READ, FILE_SHARE_WRITE, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
        },
        System::{
            IO::DeviceIoControl,
            Ioctl::{
                DISK_GEOMETRY, DISK_GEOMETRY_EX, FSCTL_LOCK_VOLUME, GUID_DEVINTERFACE_DISK,
                GUID_DEVINTERFACE_VOLUME, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
                IOCTL_DISK_GET_LENGTH_INFO, IOCTL_STORAGE_GET_DEVICE_NUMBER,
                IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_DEVICE_DESCRIPTOR, STORAGE_DEVICE_NUMBER,
                STORAGE_PROPERTY_QUERY, VOLUME_DISK_EXTENTS,
            },
            Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW},
            SystemInformation::GetSystemWindowsDirectoryW,
        },
    },
    core::{GUID, w},
};

pub(crate) struct Target {
    pub(crate) file: File,
    pub(crate) alignment: u32,
    // Closing a volume handle releases its lock. Drop these after the disk.
    _volumes: Vec<File>,
}

impl Target {
    pub(crate) fn sync(&self) -> io::Result<()> {
        self.file.sync_all()
    }
}

fn cm(status: u32) -> Result<()> {
    ensure!(
        status == CR_SUCCESS,
        "Configuration Manager error {status:#x}"
    );
    Ok(())
}

fn interfaces(class: &GUID) -> Result<BTreeSet<String>> {
    let mut len = 0;
    // SAFETY: null selects all present instances; len receives the UTF-16 capacity.
    cm(unsafe { CM_Get_Device_Interface_List_SizeW(&raw mut len, class, null(), 0) })?;
    ensure!(
        (1..=1_048_576).contains(&len),
        "Invalid interface list size"
    );
    let mut list = vec![0; len as usize];
    // SAFETY: list holds len code units. A racing insertion fails the snapshot.
    cm(unsafe { CM_Get_Device_Interface_ListW(class, null(), list.as_mut_ptr(), len, 0) })?;
    let mut names = BTreeSet::new();
    for item in list.split(|&c| c == 0).take_while(|s| !s.is_empty()) {
        let name = String::from_utf16(item)?;
        ensure!(
            name.starts_with(r"\\?\") && names.insert(name),
            "Invalid device interface"
        );
    }
    Ok(names)
}

fn node(interface: &str) -> Result<u32> {
    let name: Vec<_> = interface.encode_utf16().chain([0]).collect();
    let mut id = [0_u16; 200];
    let mut bytes = 400;
    let mut kind = 0;
    let mut device = 0;
    // SAFETY: name is terminated and id holds 400 bytes.
    cm(unsafe {
        CM_Get_Device_Interface_PropertyW(
            name.as_ptr(),
            &DEVPKEY_Device_InstanceId,
            &raw mut kind,
            id.as_mut_ptr().cast(),
            &raw mut bytes,
            0,
        )
    })?;
    ensure!(
        kind == DEVPROP_TYPE_STRING && id[0] != 0 && id.contains(&0),
        "Invalid disk instance"
    );
    // SAFETY: checked the instance ID terminator above.
    cm(unsafe { CM_Locate_DevNodeW(&raw mut device, id.as_ptr(), 0) })?;
    Ok(device)
}

fn property<'a>(
    device: u32,
    key: &DEVPROPKEY,
    expected: u32,
    data: &'a mut [u16],
) -> Result<&'a [u16]> {
    let mut bytes = u32::try_from(std::mem::size_of_val(data))?;
    let mut kind = 0;
    // SAFETY: data holds the advertised byte capacity, including for FILETIME.
    cm(unsafe {
        CM_Get_DevNode_PropertyW(
            device,
            key,
            &raw mut kind,
            data.as_mut_ptr().cast(),
            &raw mut bytes,
            0,
        )
    })?;
    ensure!(
        kind == expected && bytes.is_multiple_of(2),
        "Invalid device property"
    );
    data.get(..bytes as usize / 2)
        .context("Oversized device property")
}

fn usb_slot(disk: u32) -> Result<SlotPath> {
    let mut parent = 0;
    // SAFETY: parent is a writable DEVINST.
    cm(unsafe { CM_Get_Parent(&raw mut parent, disk, 0) })?;
    let mut data = vec![0_u16; 8192];
    let service = String::from_utf16(property(
        parent,
        &DEVPKEY_Device_Service,
        DEVPROP_TYPE_STRING,
        &mut data,
    )?)?;
    ensure!(
        matches!(
            service.to_ascii_uppercase().as_str(),
            "USBSTOR\0" | "UASPSTOR\0"
        ),
        "Unsupported USB transport"
    );
    let locations = property(
        parent,
        &DEVPKEY_Device_LocationPaths,
        DEVPROP_TYPE_STRING_LIST,
        &mut data,
    )?;
    let mut slot = None;
    for location in locations.split(|&c| c == 0) {
        let path = String::from_utf16(location)?.to_ascii_uppercase();
        // Use the PCI route, not alternate ACPI aliases or a composite function.
        if !path.starts_with("PCIROOT(") || !path.contains("#USBROOT(") {
            continue;
        }
        let path = path.split("#USBMI(").next().context("Missing USB path")?;
        ensure!(
            path.contains("#USB(") && slot.is_none(),
            "Ambiguous USB path"
        );
        slot = Some(SlotPath(path.to_owned()));
    }
    slot.context("Missing physical USB port")
}

// Read fields by SDK offsets: variable-length replies may end before trailing
// structure padding, and arbitrary driver bytes are not valid Rust booleans.
fn control<'a>(file: &File, code: u32, output: &'a mut [u8]) -> io::Result<&'a [u8]> {
    // StorageDeviceProperty and PropertyStandardQuery are both zero.
    let query = [0_u8; size_of::<STORAGE_PROPERTY_QUERY>()];
    let (input, len) = if code == IOCTL_STORAGE_QUERY_PROPERTY {
        (
            query.as_ptr().cast(),
            u32::try_from(query.len()).map_err(io::Error::other)?,
        )
    } else {
        (null(), 0)
    };
    let capacity = u32::try_from(output.len()).map_err(io::Error::other)?;
    let mut used = 0;
    // SAFETY: synchronous handle; buffers and byte count live through the call.
    if unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            input,
            len,
            output.as_mut_ptr().cast(),
            capacity,
            &raw mut used,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    output
        .get(..used as usize)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn word(data: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_ne_bytes(
        *data
            .get(offset..)
            .and_then(<[_]>::first_chunk)
            .context("Short device response")?,
    ))
}

fn metadata(name: &str) -> io::Result<File> {
    OpenOptions::new().access_mode(0).open(name)
}

fn usb(file: &File) -> Result<bool> {
    let mut buffer = [0; 4096];
    let info = control(file, IOCTL_STORAGE_QUERY_PROPERTY, &mut buffer)?;
    let bus = word(info, offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType))?;
    Ok(bus == BusTypeUsb.cast_unsigned()
        && info[offset_of!(STORAGE_DEVICE_DESCRIPTOR, DeviceType)] == 0)
}

fn number(file: &File) -> Result<u32> {
    let mut buffer = [0; size_of::<STORAGE_DEVICE_NUMBER>()];
    let info = control(file, IOCTL_STORAGE_GET_DEVICE_NUMBER, &mut buffer)?;
    ensure!(
        word(info, 0)? == FILE_DEVICE_DISK
            && word(info, offset_of!(STORAGE_DEVICE_NUMBER, PartitionNumber))? == 0,
        "Not a whole disk"
    );
    let disk = word(info, offset_of!(STORAGE_DEVICE_NUMBER, DeviceNumber))?;
    ensure!(disk != u32::MAX, "Invalid disk number");
    Ok(disk)
}

fn geometry(file: &File) -> Result<(u64, u32)> {
    let mut buffer = [0; 1024];
    let info = control(file, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &mut buffer)?;
    let sector = word(info, offset_of!(DISK_GEOMETRY, BytesPerSector))?;
    let bytes = info
        .get(offset_of!(DISK_GEOMETRY_EX, DiskSize)..)
        .and_then(<[_]>::first_chunk)
        .context("Missing disk size")?;
    let size = u64::try_from(i64::from_ne_bytes(*bytes))?;
    ensure!(
        sector.is_power_of_two()
            && (512..=65536).contains(&sector)
            && size > 0
            && size.is_multiple_of(u64::from(sector)),
        "Invalid disk geometry"
    );
    Ok((size, sector))
}

fn volume_disk(file: &File) -> Result<u32> {
    // Reject spanned volumes, including ERROR_MORE_DATA, rather than locking
    // only the first member or assuming the other members are unrelated.
    let mut buffer = [0; size_of::<VOLUME_DISK_EXTENTS>()];
    let info = control(file, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &mut buffer)?;
    ensure!(
        info.len() == size_of::<VOLUME_DISK_EXTENTS>() && word(info, 0)? == 1,
        "Ambiguous volume extents"
    );
    word(info, offset_of!(VOLUME_DISK_EXTENTS, Extents))
}

fn system_disks() -> Result<[u32; 2]> {
    let mut path = [0_u16; 512];
    // SAFETY: path holds 512 UTF-16 code units.
    let len = unsafe { GetSystemWindowsDirectoryW(path.as_mut_ptr(), 512) };
    ensure!((3..512).contains(&len), "Unknown Windows directory");
    let windows = String::from_utf16(&path[..len as usize])?;
    let (drive, _) = windows
        .split_once(r":\")
        .context("Unknown Windows volume")?;
    ensure!(drive.len() == 1, "Invalid Windows drive");
    let os = metadata(&format!(r"\\.\{drive}:"))?;

    // Boot files can live on a different disk from the Windows installation.
    let mut bytes = 1024;
    // SAFETY: both registry names are terminated and path holds 1024 bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\Setup"),
            w!("SystemPartition"),
            RRF_RT_REG_SZ,
            null_mut(),
            path.as_mut_ptr().cast(),
            &raw mut bytes,
        )
    };
    ensure!(status == 0, "Cannot resolve system partition: {status}");
    let partition = String::from_utf16(&path[..bytes as usize / 2])?;
    let partition = partition.trim_end_matches('\0');
    ensure!(
        partition.starts_with(r"\Device\HarddiskVolume"),
        "Unknown system partition"
    );
    let boot = metadata(&format!(r"\\?\GLOBALROOT{partition}"))?;
    Ok([volume_disk(&os)?, volume_disk(&boot)?])
}

fn inventory() -> Result<Vec<(Medium, u32)>> {
    let mut disks = Vec::new();
    let mut ports = BTreeSet::new();
    let mut numbers = BTreeSet::new();
    let system = system_disks()?;
    for name in interfaces(&GUID_DEVINTERFACE_DISK)? {
        let file = metadata(&name)?;
        if !usb(&file)? {
            continue;
        }
        let disk = number(&file)?;
        if system.contains(&disk) {
            continue;
        }
        let (size, _) = match geometry(&file) {
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    == Some(ERROR_NO_MEDIA_IN_DRIVE.cast_signed()) =>
            {
                continue;
            }
            result => result?,
        };
        let device = node(&name)?;
        let path = usb_slot(device)?;
        ensure!(
            ports.insert(path.clone()) && numbers.insert(disk),
            "Ambiguous USB disk"
        );
        let arrival: [u16; 4] = property(
            device,
            &DEVPKEY_Device_LastArrivalDate,
            DEVPROP_TYPE_FILETIME,
            &mut [0; 4],
        )?
        .try_into()?;
        ensure!(arrival != [0; 4], "Missing disk arrival time");
        let medium = Medium {
            path,
            peer: None,
            id: DiskId::Arrival(arrival),
            devnode: PathBuf::from(name),
            size,
        };
        disks.push((medium, disk));
    }
    Ok(disks)
}

pub(crate) fn scan() -> Result<Vec<Medium>> {
    Ok(inventory()?.into_iter().map(|(medium, _)| medium).collect())
}

fn current(medium: &Medium) -> Result<(Medium, u32)> {
    inventory()?
        .into_iter()
        .find(|(live, _)| live == medium)
        .context("USB attachment changed")
}

fn lock_volumes(disk: u32) -> Result<Vec<File>> {
    let names = interfaces(&GUID_DEVINTERFACE_VOLUME)?;
    let mut locks = Vec::new();
    for name in &names {
        if volume_disk(&metadata(name)?)? != disk {
            continue;
        }
        let volume = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(name)?;
        ensure!(volume_disk(&volume)? == disk, "Volume moved");
        control(&volume, FSCTL_LOCK_VOLUME, &mut [])?;
        locks.push(volume);
    }
    ensure!(
        interfaces(&GUID_DEVINTERFACE_VOLUME)? == names,
        "Volume inventory changed"
    );
    for volume in &locks {
        ensure!(volume_disk(volume)? == disk, "Locked volume moved");
    }
    Ok(locks)
}

fn acquire(medium: &Medium) -> Result<Target> {
    let (live, disk) = current(medium)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH)
        .open(&live.devnode)?;
    ensure!(usb(&file)? && number(&file)? == disk, "USB disk changed");
    let volumes = lock_volumes(disk)?;
    ensure!(
        current(medium)?.1 == disk && number(&file)? == disk && usb(&file)?,
        "USB disk changed"
    );
    let (size, alignment) = geometry(&file)?;
    let mut length = [0; 8];
    let reply = control(&file, IOCTL_DISK_GET_LENGTH_INFO, &mut length)?;
    ensure!(
        size == medium.size && u64::from_ne_bytes(reply.try_into()?) == size,
        "Disk size changed"
    );
    Ok(Target {
        file,
        alignment,
        _volumes: volumes,
    })
}

pub(crate) fn open(medium: &Medium) -> Result<Target, Error> {
    acquire(medium).map_err(|error| {
        if error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error)
            == Some(ERROR_SHARING_VIOLATION.cast_signed())
        {
            Error::DeviceBusy {
                devnode: medium.devnode.clone(),
            }
        } else {
            Error::DeviceIoFailed {
                context: format!("{}: {error:#}", medium.devnode.display()),
            }
        }
    })
}
