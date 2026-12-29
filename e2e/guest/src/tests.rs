//! A check for each class of device, which the chips and the VMM's own
//! devices share, and what a test on the host has the guest run.

use clap::{Parser, Subcommand};
use e2e_guest::disk::Disk;
use e2e_guest::{bench, nested, nvme, tap, virtio_blk, virtio_net, vsock};
use e2e_protocol::Line;
use std::process::ExitCode;

#[derive(Parser, Debug)]
struct Args {
    #[command(subcommand)]
    test: Test,
}

#[derive(Subcommand, Debug)]
enum Test {
    /// A controller the nvme driver takes, and its namespace.
    Nvme {
        #[arg(long)]
        model: String,
        /// Secondary controllers to bring online, one per VF.
        #[arg(long, default_value_t = 0)]
        vfs: u16,
        #[command(flatten)]
        disk: Disk,
    },
    /// Guests of this guest, in omega-vmm, the second with this guest's
    /// virtio-blk; then step `nested`.
    Nested {
        #[command(flatten)]
        disk: Disk,
    },
    /// virtio-blk, also through VFIO and the IOMMU.
    VirtioBlk {
        #[command(flatten)]
        disk: Disk,
    },
    /// virtio-net, against the host end of its tap.
    VirtioNet,
    /// How fast the VMM's virtio devices are.
    Bench {
        /// The disk alone.
        #[arg(long)]
        disk: bool,
        /// Not virtio-net, for a host without taps.
        #[arg(long)]
        no_net: bool,
    },
    /// Makes this guest the host of a multi-queue tap, as
    /// tools/tap-pair.sh does a machine, for the guests it runs.
    Tap { name: String },
    /// Sends to the host's vsock `port`, which must echo it.
    VsockSend { port: u32 },
    /// Echoes what the first to connect to the guest's vsock `port` sends.
    VsockEcho { port: u32 },
}

pub(crate) fn main() -> ExitCode {
    let result = match Args::parse().test {
        Test::Nvme { model, vfs, disk } => nvme::run(&model, &disk, vfs),
        Test::Nested { disk } => nested::run(&disk),
        Test::VirtioBlk { disk } => virtio_blk::run(&disk),
        Test::VirtioNet => virtio_net::run(),
        Test::Bench { disk: true, .. } => bench::disk(),
        Test::Bench { no_net, .. } => bench::run(!no_net),
        Test::Tap { name } => tap::run(&name),
        Test::VsockSend { port } => vsock::send(port),
        Test::VsockEcho { port } => vsock::echo(port),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            println!("{}", Line::Fail(format_args!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}
