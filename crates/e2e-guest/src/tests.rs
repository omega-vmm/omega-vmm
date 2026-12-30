//! A check for each class of device, which the chips and the VMM's own
//! devices share, and what a test on the host has the guest run.

use clap::{Parser, Subcommand};
use e2e_guest::disk::Disk;
use e2e_guest::{disk, nvme, p2p, tap, virtio_blk, virtio_net, vsock};
use e2e_protocol::Line;
use std::path::PathBuf;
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
    /// virtio-blk, also through VFIO and the IOMMU.
    VirtioBlk {
        #[command(flatten)]
        disk: Disk,
    },
    /// Zeroes part of a block device, as its driver does best.
    Zero {
        dev: PathBuf,
        offset: i64,
        len: i64,
        /// Frees it too.
        #[arg(long)]
        free: bool,
    },
    /// Has the `NVMe` controller at `bdf` read into and write from the
    /// Controller Memory Buffer of the one at `peer`, by Linux's p2pmem.
    P2pmem { bdf: String, peer: String },
    /// Has a virtio-blk disk write into the Controller Memory Buffer of an
    /// `NVMe` controller, driving both from here.
    PeerDma {
        peer: String,
        #[arg(value_enum)]
        want: p2p::Want,
    },
    /// virtio-net, against the host end of its tap.
    VirtioNet,
    /// Makes this guest the host of a multi-queue tap, as
    /// tools/tap-pair.sh does a machine, for the guests it runs.
    Tap { name: String },
    /// Sends to the host's vsock `port`, which must echo it.
    VsockSend { port: u32 },
}

pub(crate) fn main() -> ExitCode {
    let result = match Args::parse().test {
        Test::Nvme { model, vfs, disk } => nvme::run(&model, &disk, vfs),
        Test::VirtioBlk { disk } => virtio_blk::run(&disk),
        Test::Zero {
            dev,
            offset,
            len,
            free,
        } => disk::zero(&dev, offset, len, free),
        Test::P2pmem { bdf, peer } => p2p::p2pmem(&bdf, &peer),
        Test::PeerDma { peer, want } => p2p::peer_dma(&peer, want),
        Test::VirtioNet => virtio_net::run(),
        Test::Tap { name } => tap::run(&name),
        Test::VsockSend { port } => vsock::send(port),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            println!("{}", Line::Fail(format_args!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}
