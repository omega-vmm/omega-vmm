use anyhow::{Context, Result};
use clap::Parser;
use std::num::NonZeroU8;
use std::path::PathBuf;
use std::process::ExitCode;
use vmm_api::config::{
    self, ConsoleTo, DEFAULT_CMDLINE, DEFAULT_CPUS, DEFAULT_MEMORY, Devices, Size,
};

/// Boot Linux on KVM with a PCI Express hierarchy of devices on TLP links,
/// over vfio-user or bound to vfio-pci on this host, and the VMM's own
/// virtio-net and virtio-blk.
///
/// Every root port and switch downstream port is a hot-plug slot, which
/// omega-remote can plug a device into or unplug one from.
///
///   omega-vmm --kernel bzImage --initramfs root.cpio \
///       --root-port id=rp0 --root-port id=rp1 \
///       --switch id=sw0,bus=rp0,ports=2 \
///       --tlp addr=unix:nvme.sock,bus=sw0.0 \
///       --vfio-user socket=pf.sock,bus=sw0.1,vfs=vf0.sock:vf1.sock \
///       --net tap=tap0 --disk path=disk.img \
///       --api-socket vmm.sock
///
///   omega-remote --api-socket vmm.sock plug rp1 --tlp addr=tcp:host:5000
///
/// In a terminal, Ctrl-A x quits. omega-vmm exits 0 when the guest powers off,
/// 1 when it resets, or with the byte the guest writes to I/O port 0x604.
#[derive(Parser, Debug)]
#[command(verbatim_doc_comment)]
struct Args {
    /// The VM as JSON, as `omega-remote info` gives it, instead of the
    /// flags that describe it.
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["kernel", "initramfs", "cmdline", "memory", "cpus", "root_ports",
                              "switches", "tlp", "vfio_user", "vfio"]
    )]
    config: Option<PathBuf>,
    /// A bzImage.
    #[arg(long, value_name = "PATH", required_unless_present = "config")]
    kernel: Option<PathBuf>,
    /// A cpio archive; give more to add or replace files.
    #[arg(long, value_name = "PATH")]
    initramfs: Vec<PathBuf>,
    #[arg(long, value_name = "TEXT", default_value = DEFAULT_CMDLINE)]
    cmdline: String,
    /// With an optional K, M or G suffix.
    #[arg(long, value_name = "SIZE", default_value_t = DEFAULT_MEMORY)]
    memory: Size,
    #[arg(long, value_name = "N", default_value_t = DEFAULT_CPUS)]
    cpus: NonZeroU8,
    #[command(flatten)]
    devices: Devices,
    /// The virtio console: stdin and stdout, a file it writes to, or none.
    #[arg(long, value_name = "tty|file=PATH|off", default_value = "tty")]
    console: ConsoleTo,
    /// Serve the REST API here, for omega-remote.
    #[arg(long, value_name = "PATH")]
    api_socket: Option<PathBuf>,
}

impl Args {
    fn vm(self) -> Result<config::Vm> {
        if let Some(path) = &self.config {
            return config::Vm::load(path);
        }
        Ok(config::Vm {
            kernel: self.kernel.context("--kernel is required")?,
            initramfs: self.initramfs,
            cmdline: self.cmdline,
            memory: self.memory,
            cpus: self.cpus,
            pci: self.devices.assemble()?,
        })
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => ExitCode::from(status),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<u8> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args = Args::parse();
    let (console, api_socket) = (args.console.clone(), args.api_socket.clone());
    omega_vmm::run(&args.vm()?, &console, api_socket.as_deref())
}
