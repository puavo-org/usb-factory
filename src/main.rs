// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) Opinsys Oy 2025-2026

#![deny(clippy::all)]
#![deny(clippy::pedantic)]
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]
#![deny(clippy::todo, clippy::unimplemented, clippy::unreachable)]

//! USB stick imaging daemon controlled over Varlink.

mod daemon;
mod monitor;
#[cfg(any(target_os = "macos", windows))]
mod platform;
mod protocol;
mod slot;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
compile_error!("usb-factory supports Linux, macOS and Windows");

/// Write disk images to USB mass storage devices.
#[derive(argh::FromArgs)]
struct Args {
    /// print version information and exit
    #[argh(switch)]
    version: bool,
    #[cfg(feature = "selftest")]
    #[argh(subcommand)]
    command: Option<Command>,
}

#[cfg(feature = "selftest")]
#[derive(argh::FromArgs)]
#[argh(subcommand)]
enum Command {
    Selftest(Selftest),
}

/// Exercise the daemon using temporary files instead of USB devices.
#[cfg(feature = "selftest")]
#[derive(argh::FromArgs)]
#[argh(subcommand, name = "selftest")]
struct Selftest {}

fn main() -> anyhow::Result<()> {
    let args: Args = argh::from_env();
    if args.version {
        println!("usb-factory {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    #[cfg(feature = "selftest")]
    if let Some(Command::Selftest(Selftest {})) = args.command {
        return daemon::selftest::run();
    }
    daemon::serve()
}
