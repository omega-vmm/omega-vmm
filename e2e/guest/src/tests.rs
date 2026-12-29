//! A check for each class of device, which the chips and the VMM's own
//! devices share; `topology` for the CPU topology and NUMA nodes; and
//! `virtio` for the VMM's virtio devices.

use clap::{Parser, Subcommand};
use e2e_guest::disk::Disk;
use e2e_guest::{
    bench, check, clock, nested, nvidia, nvme, power_button, reboot, tap, topology, virtio_blk,
    virtio_net, vsock,
};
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
    /// The CPU topology, a NUMA node per socket, and virtio-blk on the
    /// last node.
    Topology {
        #[command(flatten)]
        shape: topology::Shape,
        /// From each node to each other.
        #[arg(long)]
        distance: u8,
    },
    /// Marks /dev/vda and reboots, or checks that it is marked.
    Reboot,
    /// The date, against the host's.
    Clock {
        /// The host's, in seconds since 1970.
        #[arg(long)]
        host: u64,
    },
    /// Step `power`, then the power button's key.
    PowerButton,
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
    /// The VMM's virtio-blk, virtio-net and virtio-vsock, then step
    /// `pairs`.
    Virtio {
        #[command(flatten)]
        disk: Disk,
    },
}

pub(crate) fn main() -> ExitCode {
    let result = match Args::parse().test {
        Test::Nvme { model, vfs, disk } => nvme::run(&model, &disk, vfs),
        Test::Nvidia { vendor, device } => nvidia::run(&vendor, &device),
        Test::Nested { disk } => nested::run(&disk),
        Test::VirtioBlk { disk } => virtio_blk::run(&disk),
        Test::VirtioNet => virtio_net::run(),
        Test::Topology { shape, distance } => topology::run(&shape, distance),
        Test::Reboot => reboot::run(),
        Test::Clock { host } => clock::run(host),
        Test::PowerButton => power_button::run(),
        Test::Bench { disk: true, .. } => bench::disk(),
        Test::Bench { no_net, .. } => bench::run(!no_net),
        Test::Tap { name } => tap::run(&name),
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

/// The host reads the metrics, and counts the tap queues virtio-net attached,
/// while this holds them, for a while: it cannot say when it is done.
fn virtio(disk: &Disk) -> anyhow::Result<()> {
    virtio_blk::run(disk)?;
    virtio_net::run()?;
    vsock::run()?;
    check::step(step::PAIRS);
    sleep(Duration::from_secs(2));
    Ok(())
}
