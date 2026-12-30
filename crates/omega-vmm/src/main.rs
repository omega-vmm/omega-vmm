use anyhow::{Context, Result};
use clap::Parser;
use clap::builder::BoolishValueParser;
use log::{info, warn};
use omega_vmm::{OnReset, Options, StopReason, Vm};
use seccomp::Seccomp;
use std::path::PathBuf;
use std::process::ExitCode;
use vm_config::flags::{self, Devices};
use vm_config::{
    self, ConsoleOutput, Cpus, DEFAULT_CMDLINE, DEFAULT_CPUS, DEFAULT_MEMORY, Iommu, Node, Size,
};

/// Boot Linux with a PCI Express hierarchy: devices on links, over vfio-user
/// or bound to vfio-pci on this host, and the VMM's own virtio-net,
/// virtio-blk, virtio-rng and virtio-vsock. The guest is of this machine's
/// architecture, x86-64 or arm64, and runs on KVM, or on macOS 15's
/// Hypervisor.framework.
///
/// Every root port and switch downstream port is a hot-plug slot, which
/// omega-remote can plug a device into or unplug one from.
///
///   omega-vmm --kernel bzImage --initramfs root.cpio \
///       --cpus sockets=2,cores=2,threads=2 \
///       --numa cpus=0-3,memory=1G --numa cpus=4-7,memory=1G \
///       --root-port id=rp0 --root-port id=rp1,numa=1 \
///       --switch id=sw0,bus=rp0,ports=2 \
///       --pcie-link addr=unix:nvme.sock,bus=sw0.0 \
///       --vfio-user socket=pf.sock,bus=sw0.1,vfs=vf0.sock:vf1.sock \
///       --net tap=tap0 --disk path=disk.img --vsock cid=3,socket=vsock.sock \
///       --api-socket vmm.sock
///
///   omega-remote --api-socket vmm.sock plug rp1 --pcie-link addr=tcp:host:5000
///
/// In a terminal, Ctrl-A x quits, as SIGTERM and SIGINT do anywhere: the guest
/// loses power. omega-vmm then exits 0, as when the guest powers off.
#[derive(Parser, Debug)]
#[command(verbatim_doc_comment)]
struct Args {
    /// The VM as JSON, as `omega-remote info` gives it, instead of the
    /// flags that describe it.
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["kernel", "initramfs", "cmdline", "memory", "shared_memory", "cpus",
                              "nested", "numa", "iommu", "root_ports", "switches", "pcie_link", "vfio_user", "vfio"]
    )]
    config: Option<PathBuf>,
    /// A bzImage, or the vmlinux in one, which starts sooner, as it has
    /// nothing to decompress, but without KASLR; or for arm64 an Image, as it
    /// is, which starts soonest, gzip compressed, or in the EFI program
    /// vmlinuz.efi.
    #[arg(long, value_name = "PATH", required_unless_present = "config")]
    kernel: Option<PathBuf>,
    /// A cpio archive; give more to add or replace files.
    #[arg(long, value_name = "PATH")]
    initramfs: Vec<PathBuf>,
    #[arg(long, value_name = "TEXT", default_value = DEFAULT_CMDLINE)]
    cmdline: String,
    /// With an optional K, M or G suffix; with --numa, the nodes' memory
    /// instead.
    #[arg(long, value_name = "SIZE", default_value_t = DEFAULT_MEMORY, conflicts_with = "numa")]
    memory: Size,
    /// On Linux, let omega-remote plug in vfio-user and VFIO devices, which
    /// map the guest's memory. The host's kernel by default gives such memory no
    /// huge pages; a VM that starts with such a device has it anyway.
    #[arg(long)]
    shared_memory: bool,
    /// N cores, or a topology: vCPU n is thread n % threads of its core,
    /// the next vCPU the next thread or core. An x86-64 guest's APIC IDs
    /// number each level in a power of 2 and stop at 254. An arm64 guest has
    /// no dies, and on a Mac at most 64 vCPUs.
    #[arg(
        long,
        value_name = "N|[sockets=N,][dies=N,][cores=N,][threads=N]",
        default_value_t = DEFAULT_CPUS
    )]
    cpus: Cpus,
    /// Let the guest run KVM guests of its own, or keep it from them. If not
    /// given, an x86-64 guest can where the host allows it, and an arm64
    /// guest cannot. On macOS, turn it on only for a guest you trust: a
    /// fault in Hypervisor.framework lets its kernel end the VMM.
    #[arg(long, value_name = "on|off", value_parser = BoolishValueParser::new())]
    nested: Option<bool>,
    /// A NUMA node, node n the nth: its vCPUs, as in cpus=0-3:8-11, its
    /// memory, and its distance to each node, 10 to itself; 20 to others
    /// if not given. A root port with numa=N puts what is below it on
    /// node N.
    #[arg(
        long,
        value_name = "[cpus=LIST,]memory=SIZE[,distances=D:...]",
        value_parser = flags::numa_node
    )]
    numa: Vec<Node>,
    /// The IOMMU behind root ports with iommu=on.
    #[arg(long, value_name = "virtio|intel", default_value = "virtio")]
    iommu: Iommu,
    #[command(flatten)]
    devices: Devices,
    /// The serial port, ttyS0: stdin and stdout, a file it writes to, or none.
    #[arg(long, value_name = "tty|file=PATH|off", default_value = "tty")]
    serial: ConsoleOutput,
    /// The virtio console, hvc0.
    #[arg(long, value_name = "tty|file=PATH|off", default_value = "off")]
    console: ConsoleOutput,
    /// Serve the REST API here, for omega-remote.
    #[arg(long, value_name = "PATH")]
    api_socket: Option<PathBuf>,
    /// Exit with status 1 when the guest resets, instead of booting it again
    /// with the devices it then has.
    #[arg(long)]
    no_reboot: bool,
    /// Hold each thread to the system calls it needs once the guest runs,
    /// or only log others to the kernel's log; on by default. macOS has only
    /// off.
    #[arg(
        long,
        value_enum,
        value_name = "on|log|off",
        default_value_t,
        hide_possible_values = true
    )]
    seccomp: Seccomp,
}

impl Args {
    fn vm(self) -> Result<vm_config::Vm> {
        if let Some(path) = &self.config {
            return Ok(vm_config::Vm::load(path)?);
        }
        let memory = if self.numa.is_empty() {
            self.memory
        } else {
            Size(self.numa.iter().map(|n| n.memory.0).sum())
        };
        Ok(vm_config::Vm {
            kernel: self.kernel.context("--kernel is required")?,
            initramfs: self.initramfs,
            cmdline: self.cmdline,
            memory,
            shared_memory: self.shared_memory,
            cpus: self.cpus,
            nested: self.nested,
            numa: self.numa,
            iommu: self.iommu,
            pci: self.devices.assemble()?,
        })
    }
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    match run(Args::parse()) {
        Ok(StopReason::Shutdown) => {
            info!("the guest powered off");
            ExitCode::SUCCESS
        }
        Ok(StopReason::Stopped) => {
            info!("stopped");
            ExitCode::SUCCESS
        }
        Ok(StopReason::Reset) => {
            warn!("the guest reset");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<StopReason> {
    let options = Options {
        serial: args.serial.clone(),
        console: args.console.clone(),
        api_socket: args.api_socket.clone(),
        on_reset: if args.no_reboot {
            OnReset::Exit
        } else {
            OnReset::Reboot
        },
        seccomp: args.seccomp,
    };
    Vm::new(args.vm()?, options)?.run()
}
