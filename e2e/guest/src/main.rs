//! The end-to-end tests the guest runs, `e2e-guest TEST`: a check for each
//! class of device, told what the device should present, which the chips
//! and the VMM's own devices share; `fabric` for the VMM's PCI Express
//! hierarchy; and `virtio` for its virtio devices. Each check prints a
//! `omega_e2e_protocol` line.

mod accel;
mod check;
mod disk;
mod fabric;
mod mem;
mod nvme;
mod pci;
mod sys;
mod vfio;
mod virtio_blk;
mod virtio_net;

use clap::{Parser, Subcommand};
use disk::Disk;
use omega_e2e_protocol::{Line, step};
use std::process::ExitCode;
use std::thread::sleep;
use std::time::Duration;

#[derive(Parser, Debug)]
struct Args {
    #[command(subcommand)]
    test: Test,
}

#[derive(Subcommand, Debug)]
enum Test {
    /// accel0 through the accel driver.
    Accel,
    /// A controller the nvme driver takes, and its namespace.
    Nvme {
        #[arg(long)]
        model: String,
        #[command(flatten)]
        disk: Disk,
    },
    /// virtio-blk, also through VFIO and the IOMMU.
    VirtioBlk {
        #[command(flatten)]
        disk: Disk,
    },
    /// virtio-net, against the host at 10.0.0.1.
    VirtioNet,
    /// SR-IOV and hot-plug on accel0s behind switches.
    Fabric,
    /// The VMM's virtio-blk and virtio-net, then step `pairs`.
    Virtio {
        #[command(flatten)]
        disk: Disk,
    },
}

fn main() -> ExitCode {
    let result = match Args::parse().test {
        Test::Accel => accel::run(),
        Test::Nvme { model, disk } => nvme::run(&model, &disk),
        Test::VirtioBlk { disk } => virtio_blk::run(&disk),
        Test::VirtioNet => virtio_net::run(),
        Test::Fabric => fabric::run(),
        Test::Virtio { disk } => virtio(&disk),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            println!("{}", Line::Fail(format_args!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}

/// The host counts the tap queues virtio-net attached while this holds
/// them, for a while: it cannot say when it is done.
fn virtio(disk: &Disk) -> anyhow::Result<()> {
    virtio_blk::run(disk)?;
    virtio_net::run()?;
    check::step(step::PAIRS);
    sleep(Duration::from_secs(2));
    Ok(())
}
