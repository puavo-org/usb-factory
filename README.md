<!-- SPDX-License-Identifier: GPL-2.0-or-later -->

# USB Factory

USB Factory writes disk images to USB mass storage devices on Linux, macOS
and Windows. Calibration gives each USB port a slot number. Assign an image
to slot 1 and insert a USB stick. The daemon writes the image, reads it back
and checks its SHA-256 digest. Replace the stick to write another copy. Other
slots can write different images at the same time.

**Every disk inserted into an assigned slot can be overwritten without
confirmation.** This includes external hard disks and SSDs. Use dedicated
ports and disposable media. USB Factory is experimental.

Clients use the [org.puavo.UsbFactory] interface over [Varlink]. There is no
separate USB Factory client. The Linux examples below use `varlinkctl` from
systemd 258 or later. See [usb-factory(8)] for the interface, disk selection
rules and failure reports.

## Install on Linux

Build with Rust 1.95, `pkg-config` and the development files for libudev and
OpenSSL. Writing disks requires Linux 5.15 or later with `io_uring` enabled.

```sh
make release
sudo make install
sudo systemd-sysusers
sudo systemctl daemon-reload
sudo systemctl enable --now usb-factory.socket
```

The first connection to `/run/usb-factory.sock` starts the daemon. Root and
members of the `usb-factory` group can call **all** methods, including those
that select which disks to overwrite. To grant this access to the current
user, run the following command and log in again:

```sh
sudo usermod -aG usb-factory "$USER"
```

## Make a copy

### Number the ports

Disconnect the disks from the ports you intend to use. In one terminal,
start calibration and wait for the first reply. It contains a `session` ID.
Leave the command running.

```sh
varlinkctl --more --timeout=infinity call /run/usb-factory.sock \
  org.puavo.UsbFactory.Calibrate '{}'
```

Insert a USB stick into the first port. Wait for a reply with `slot` set to
`1`, then remove the stick. Repeat for the other ports in the order you want
to number them. The daemon does not write to the stick during calibration.

In a second terminal, replace `SESSION-ID` with the value of `session` and
save the map. Use this terminal for the remaining commands.

```sh
sock=/run/usb-factory.sock
api=org.puavo.UsbFactory
varlinkctl call "$sock" "$api.FinishCalibration" '{"session":"SESSION-ID"}'
varlinkctl call "$sock" "$api.ListSlots" '{}'
```

Saving replaces the entire map and clears all image assignments. To cancel
instead, interrupt `Calibrate` before saving. The old map and any existing
assignments remain in effect. Check the map again after moving a hub.

### Assign an image

Check that slot 1 reports `mediaStatus` of `noMedia`. Choose a nonempty disk
image named `disk.img`. Do not change the file while it is assigned.

```sh
sum=$(sha256sum <disk.img) &&
  varlinkctl --push-fd=3 call "$sock" "$api.SetImage" - 3<disk.img <<EOF
{"slot":1, "image":0, "path":"disk.img", "checksum":"${sum%% *}"}
EOF
```

The shell opens `disk.img` on file descriptor 3. `image` is 0 because this
is the first descriptor passed with the call. The daemon keeps the file
open. It displays `path` in `ListSlots` but never opens that pathname.
`SetImage` does not write a disk or check the contents of the image.

### Check the result

Before inserting the disk, list the jobs and note any existing IDs for slot 1:

```sh
varlinkctl call "$sock" "$api.ListJobs" '{}'
```

Insert the disk into slot 1. Repeat `ListJobs` and follow the **new** `id`
for that slot. Wait for `state.status` to become `completed` before removing
the disk. Check `state.outcome.status`:

- `success`: the bytes read back from the disk matched the supplied digest.
- `failure`: `state.outcome.details.kind` gives the reason. The disk may be
  partially written.

A slot can report `ready` after either result. If no new job appears, check
`ListSlots` and `journalctl -u usb-factory.service`. An older result does
not describe the disk you just inserted.

### Stop making copies

The image stays assigned after the disk is removed. To prevent the next
insertion from starting a write, remove the assignment:

```sh
varlinkctl call "$sock" "$api.Reset" '{"slot":1}'
```

`Reset` also asks an active job to stop. Use `Stop` instead to keep the
assignment. Neither call waits for the job to finish. Check `ListJobs`
before removing the disk. Only the slot map survives a daemon restart.

## macOS and Windows

Run the daemon in the foreground. Neither platform installs a service. Use
Ctrl+C to stop it. Keep the shared libraries from a release archive beside
the executable. To build from source, use Rust 1.95 and `cargo build --release`.

### macOS

Source builds require the Xcode Command Line Tools and Homebrew `openssl@3`.
Run `sudo ./usb-factory` from the directory containing the executable. Only
root can connect to `/var/run/usb-factory.sock`. A mounted disk can cause a
job to fail with `DeviceBusy`; the daemon does not unmount it.

### Windows

For a source build, set `OPENSSL_DIR` to the OpenSSL 3 installation for the
Rust target. Run `usb-factory.exe` from an elevated console. Administrators
and LocalSystem can connect to `\\.\pipe\org.puavo.UsbFactory`.

Pass a readable file handle from the client process as `SetImage.image`.
Allow shared read access and keep the handle open until the reply. If USB 2
and USB 3 devices use different paths on the same connector, calibrate both.
Each path gets its own slot number and needs a separate assignment.

## Development

`make test` runs the daemon selftest with temporary files and simulated
insertions. It needs no USB hardware or special privileges. On Linux the
temporary filesystem must support direct I/O. `make ci` checks formatting,
runs the selftest and Clippy, and builds the daemon. On macOS it repeats
these checks on Linux using Apple `container`.

### Packages

Run `make package` in a clean checkout. It builds from `HEAD` and writes the
packages, SHA-256 checksums and commit IDs to `target/artifacts/`. To build
only the Linux ARM64 and Windows x64 packages, run:

```sh
make package PLATFORMS="linux-arm64 win32-x64"
```

- `darwin-arm64`: tar archive with an ad hoc signed executable. Building it
  requires Apple Silicon.
- `linux-arm64` and `linux-x64`: AppImages. On hosts without FUSE, set
  `APPIMAGE_EXTRACT_AND_RUN=1` when running the AppImage.
- `win32-x64`: ZIP archive built with MinGW.

All packages include shared copies of libssl and libcrypto. Linux and Windows
builds use Docker on Linux and Apple `container` on macOS. Set `CONTAINER`
to select another runtime.

### Releases

Start on a clean branch with full history and all release tags. The first
release uses the version in `Cargo.toml`:

```sh
./scripts/release.sh 0.1.0
```

The script runs `make ci` and signs a tag named `X.Y.Z`. It takes the release
notes from nonmerge commits on the first-parent history since the preceding
release, or from the entire history for the first release. For subsequent
releases, pass a higher version. The script commits any required changes to
`Cargo.toml` and `Cargo.lock` before tagging.

Push the commit and signed tag to the [GitHub repository]. From the tagged
commit on Apple Silicon, build all four packages and publish them with `jq`
and an authenticated GitHub CLI (`gh`):

```sh
make package
make publish
```

`make publish` verifies the tag, commit IDs and checksums, uploads the files
to a draft release and checks the uploaded digests before publishing. To
resume an interrupted upload, rerun the command with the same files. It does
not replace assets or change a published release. Set `VERSION=X.Y.Z` to
require a specific version, or `GH_REPO=OWNER/REPO` to publish to another
repository.

## License

Copyright (c) Opinsys Oy 2025-2026

USB Factory is distributed under the [GNU General Public License](LICENSE),
version 2 or later. The slot, monitor and macOS platform modules carry a
choice of the [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE) license.

[org.puavo.UsbFactory]: varlink/org.puavo.UsbFactory.varlink
[GitHub repository]: https://github.com/puavo-org/usb-factory
[Varlink]: https://varlink.org/
[usb-factory(8)]: man/man8/usb-factory.8
