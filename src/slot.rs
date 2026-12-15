// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) Opinsys Oy 2025-2026

//! Slot identity and the calibrated slot map.

#[cfg(target_os = "linux")]
use anyhow::bail;
use anyhow::{Context, Result, ensure};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, Visitor},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Write},
    num::NonZeroU16,
    path::Path,
    sync::Arc,
};
#[cfg(target_os = "linux")]
use udev::Device;

/// Operator-facing number of a calibrated slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SlotId(NonZeroU16);

impl fmt::Display for SlotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Stable identity of a physical USB port.
///
/// On Linux this consists of the controller path, the USB revision of the
/// root hub and the port chain, e.g. `pci0000:00/0000:00:14.0-usbv3-4.1`.
/// Unlike sysfs names, it does not depend on bus numbering, following the
/// scheme of the udev `ID_PATH` property.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SlotPath(pub(crate) String);

impl fmt::Display for SlotPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(target_os = "linux")]
impl SlotPath {
    /// Returns the path of the port `device` is attached to.
    pub(crate) fn of_device(device: &Device) -> Result<Self> {
        let hub = Self::hub_of(device)?;
        Self::with_hub(&hub, Self::attribute(device, "devpath")?)
    }

    /// Returns the path of the port that shares the connector of `device`'s
    /// port on the other USB generation, if the hardware reports one.
    pub(crate) fn peer_of_device(device: &Device) -> Result<Option<Self>> {
        let hub = Self::hub_of(device)?;
        let devpath = Self::attribute(device, "devpath")?;
        let port_number = devpath.rsplit('.').next().unwrap_or(devpath);
        let port_name = format!("{}-port{port_number}", hub.sysname().to_string_lossy());

        for entry in fs::read_dir(hub.syspath())? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let peer = entry.path().join(&port_name).join("peer");
            match fs::canonicalize(&peer) {
                Ok(peer) => return Self::of_port(&Device::from_syspath(&peer)?).map(Some),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).context(format!("Failed to resolve {}", peer.display())),
            }
        }
        Ok(None)
    }

    fn of_port(port: &Device) -> Result<Self> {
        let hub = Self::hub_of(port)?;
        let name = port.sysname().to_string_lossy();
        let Some((_, port_number)) = name.rsplit_once("-port") else {
            bail!("{name} is not a USB port");
        };
        let chain = match Self::attribute(&hub, "devpath")? {
            "0" => port_number.to_owned(),
            hub_devpath => format!("{hub_devpath}.{port_number}"),
        };
        Self::with_hub(&hub, &chain)
    }

    fn with_hub(hub: &Device, chain: &str) -> Result<Self> {
        let mut root = hub.clone();
        while let Some(parent) = root.parent_with_subsystem_devtype("usb", "usb_device")? {
            root = parent;
        }
        let controller = root.parent().context("USB root hub has no controller")?;
        let controller = controller.devpath().to_string_lossy();
        let controller = controller.trim_start_matches("/devices/");
        let revision = Self::revision(&root)?;
        Ok(Self(format!("{controller}-usbv{revision}-{chain}")))
    }

    fn hub_of(device: &Device) -> Result<Device> {
        device
            .parent_with_subsystem_devtype("usb", "usb_device")?
            .with_context(|| format!("{} has no parent hub", device.syspath().display()))
    }

    fn revision(root: &Device) -> Result<u8> {
        const USB_HUB_PR_HS_NO_TT: u8 = 0;
        const USB_HUB_PR_HS_SINGLE_TT: u8 = 1;
        const USB_HUB_PR_HS_MULTI_TT: u8 = 2;
        const USB_HUB_PR_SS: u8 = 3;
        let protocol = u8::from_str_radix(Self::attribute(root, "bDeviceProtocol")?, 16)?;
        match protocol {
            USB_HUB_PR_HS_NO_TT if Self::attribute(root, "speed")? == "480" => Ok(2),
            USB_HUB_PR_HS_NO_TT => Ok(1),
            USB_HUB_PR_HS_SINGLE_TT | USB_HUB_PR_HS_MULTI_TT => Ok(2),
            USB_HUB_PR_SS => Ok(3),
            _ => bail!("Unknown USB hub protocol {protocol}"),
        }
    }

    fn attribute<'a>(device: &'a Device, name: &str) -> Result<&'a str> {
        device
            .attribute_value(name)
            .and_then(|value| value.to_str())
            .map(str::trim)
            .with_context(|| format!("{} has no {name}", device.syspath().display()))
    }
}

/// Sorted, distinct ports shared by the map, calibration stream and snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct SlotPaths(Arc<[SlotPath]>);

impl SlotPaths {
    fn new(mut paths: Vec<SlotPath>) -> Option<Self> {
        paths.sort_unstable();
        if paths.is_empty()
            || paths.windows(2).any(|p| p[0] == p[1])
            || !paths.iter().all(SlotPath::valid)
        {
            return None;
        }
        Some(Self(paths.into()))
    }

    pub fn as_slice(&self) -> &[SlotPath] {
        &self.0
    }

    pub fn same_calibration(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Calibrated slots, each one a physical connector reachable through one or
/// more ports.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotMap {
    #[serde(deserialize_with = "read_slots")]
    slots: BTreeMap<SlotId, SlotPaths>,
}

// Collecting straight into a map or set would silently discard duplicates.
fn read_slots<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<SlotId, SlotPaths>, D::Error> {
    struct Slots;

    impl<'de> Visitor<'de> for Slots {
        type Value = BTreeMap<SlotId, SlotPaths>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("slot numbers mapped to unique USB ports")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut slots = Self::Value::new();
            while let Some((id, paths)) = map.next_entry::<SlotId, Vec<SlotPath>>()? {
                let paths = SlotPaths::new(paths)
                    .ok_or_else(|| de::Error::custom(format!("invalid ports in slot {id}")))?;
                if slots.insert(id, paths).is_some() {
                    return Err(de::Error::custom(format!("duplicate slot {id}")));
                }
            }
            let mut seen = BTreeSet::new();
            for path in slots.values().flat_map(SlotPaths::as_slice) {
                if !seen.insert(path) {
                    return Err(de::Error::custom(format!("multiple slots for port {path}")));
                }
            }
            Ok(slots)
        }
    }

    deserializer.deserialize_map(Slots)
}

impl SlotPath {
    fn valid(&self) -> bool {
        !self.0.trim().is_empty() && !self.0.contains('\0')
    }
}

impl SlotMap {
    /// Reads the map from `path`, or returns an empty map if there is none.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or parsed.
    pub fn load(path: &Path) -> Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => ensure!(
                metadata.is_file(),
                "Not a regular slot map: {}",
                path.display()
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to inspect {}", path.display()));
            }
        }
        let file =
            File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
        serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("Failed to parse {}", path.display()))
    }

    /// Atomically replaces the map at `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be written.
    pub fn save(&self, path: &Path, previous: &Self) -> Result<()> {
        let dir = Self::directory(path);
        fs::create_dir_all(dir).with_context(|| format!("Failed to create {}", dir.display()))?;
        let mut staging = tempfile::NamedTempFile::new_in(dir)?;
        {
            let mut writer = BufWriter::new(staging.as_file_mut());
            serde_json::to_writer_pretty(&mut writer, self)?;
            writer.flush()?;
        }
        staging.as_file().sync_all()?;
        ensure!(
            Self::load(path)? == *previous,
            "Slot map changed: {}",
            path.display()
        );
        staging
            .persist(path)
            .with_context(|| format!("Failed to replace {}", path.display()))?;
        Ok(())
    }

    fn directory(path: &Path) -> &Path {
        path.parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    }

    /// The rename is visible even if persisting its directory entry fails.
    #[cfg(unix)]
    pub fn sync_directory(path: &Path) -> Result<()> {
        let dir = Self::directory(path);
        File::open(dir)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("Failed to sync {}", dir.display()))?;
        Ok(())
    }

    /// Returns the slot a port belongs to.
    #[must_use]
    pub fn find(&self, path: &SlotPath) -> Option<SlotId> {
        self.slots
            .iter()
            .find_map(|(id, paths)| paths.as_slice().contains(path).then_some(*id))
    }

    /// Returns the ports of a slot.
    #[must_use]
    pub fn paths(&self, id: SlotId) -> Option<&SlotPaths> {
        self.slots.get(&id)
    }

    /// Iterates over the slots in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = (SlotId, &SlotPaths)> {
        self.slots.iter().map(|(id, paths)| (*id, paths))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Assigns the next slot number to a connector reachable through `paths`.
    ///
    /// Reject invalid or already assigned ports and exhausted slot numbers.
    pub fn claim(&mut self, paths: Vec<SlotPath>) -> Option<(SlotId, SlotPaths)> {
        let paths = SlotPaths::new(paths)?;
        if paths
            .as_slice()
            .iter()
            .any(|path| self.find(path).is_some())
        {
            return None;
        }
        let id = match self.slots.last_key_value() {
            Some((last, _)) => SlotId(last.0.checked_add(1)?),
            None => SlotId(NonZeroU16::MIN),
        };
        self.slots.insert(id, paths.clone());
        Some((id, paths))
    }
}
