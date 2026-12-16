//! The end-to-end tests the guest runs, `e2e-guest TEST`: a check for each
//! class of device, told what the device should present, which the chips
//! and the VMM's own devices share; `fabric` and `p2p` for the VMM's PCI
//! Express hierarchy; and `virtio` for its virtio devices. Each check prints a
//! `e2e_protocol` line. `topology` checks the CPU topology and NUMA nodes.

mod accel;
mod check;
mod disk;
mod dpu;
mod fabric;
mod mem;
mod nvidia;
mod nvme;
mod p2p;
mod pci;
mod sys;
mod topology;
mod virtio_blk;
mod virtio_net;
mod vsock;

use clap::{Parser, Subcommand};
use disk::Disk;
use e2e_protocol::{Line, step};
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
    /// dpu0, from the host's side or the DPU's.
    Dpu {
        #[arg(value_enum)]
        function: dpu::Function,
    },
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
    /// A GPU through NVIDIA's driver and nvidia-smi.
    Nvidia {
        /// Its PCI vendor and device IDs, as sysfs gives them.
        #[arg(long)]
        vendor: String,
        #[arg(long)]
        device: String,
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
    /// Peer-to-peer DMA between two NVM Express controllers' namespaces and
    /// Controller Memory Buffers.
    P2p {
        /// The controllers have ATS on: an IOMMU translates for them.
        #[arg(long)]
        ats: bool,
    },
    /// The CPU topology, a NUMA node per socket, and virtio-blk on the
    /// last node.
    Topology {
        #[command(flatten)]
        shape: topology::Shape,
        /// From each node to each other.
        #[arg(long)]
        distance: u8,
    },
    /// The VMM's virtio-blk, virtio-net and virtio-vsock, then step
    /// `pairs`.
    Virtio {
        #[command(flatten)]
        disk: Disk,
    },
}

fn main() -> ExitCode {
    let result = match Args::parse().test {
        Test::Accel => accel::run(),
        Test::Dpu { function } => dpu::run(function),
        Test::Nvme { model, vfs, disk } => nvme::run(&model, &disk, vfs),
        Test::Nvidia { vendor, device } => nvidia::run(&vendor, &device),
        Test::VirtioBlk { disk } => virtio_blk::run(&disk),
        Test::VirtioNet => virtio_net::run(),
        Test::Fabric => fabric::run(),
        Test::P2p { ats } => p2p::run(ats),
        Test::Topology { shape, distance } => topology::run(&shape, distance),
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
    vsock::run()?;
    check::step(step::PAIRS);
    sleep(Duration::from_secs(2));
    Ok(())
}
