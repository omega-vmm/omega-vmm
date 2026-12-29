use crate::{PlatformDevice, Region, SerialDevice, StopReason};
use acpi_tables::fadt::FADTBuilder;
use anyhow::Result;
use std::fmt::Debug;
use std::ops::{Range, RangeInclusive};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use vm_config::Cpus;
use vm_memory::GuestMemoryMmap;

/// A guest's architecture.
pub trait Arch: Debug + Sized + 'static {
    const MAP: Map;

    type Topology: Topology;

    /// What the hypervisor has ACPI say.
    type Firmware: Copy + Debug;

    /// Where `size` bytes of RAM go, in order.
    fn ram(size: u64) -> Vec<Range<u64>>;

    /// Loads `vm`'s kernel, initramfs and command line, with what else Linux
    /// is told as it starts, such as of ACPI's `rsdp`; returns where the boot
    /// CPU is to enter it.
    fn load(mem: &GuestMemoryMmap, vm: &vm_config::Vm, rsdp: u64) -> Result<u64>;

    /// Whether a device that does DMA must say it is coherent.
    const SAY_COHERENT: bool;

    /// How the guest powers off, and what else the FADT has of its own.
    fn fadt(fadt: &mut FADTBuilder, firmware: Self::Firmware);

    /// The tables of this architecture alone.
    fn tables(topology: Self::Topology, firmware: Self::Firmware) -> Vec<Vec<u8>>;

    /// The SRAT's structure that has vCPU `cpu` in `domain`.
    fn cpu_affinity(topology: Self::Topology, cpu: u8, domain: u32) -> Vec<u8>;

    /// The CPUs in the DSDT, if they are to be.
    fn cpus(topology: Self::Topology) -> Vec<u8>;

    /// Where the serial port is.
    fn serial(serial: Option<Arc<Mutex<SerialDevice>>>) -> Region;

    /// The devices of this architecture alone, one of which may tell `exit`
    /// that the guest powers off or resets.
    fn devices(exit: Sender<Result<StopReason>>) -> Vec<PlatformDevice>;
}

/// Where a machine's devices are, and the interrupts they have.
#[derive(Clone, Debug)]
pub struct Map {
    /// ACPI's tables, in RAM.
    pub acpi: Range<u64>,
    pub mmio32: Range<u64>,
    pub ecam: Range<u64>,
    /// Where a device's memory write is a message signalled interrupt.
    pub msi: RangeInclusive<u64>,
    /// The registers of a VT-d remapping unit, for an architecture that has
    /// them.
    pub vtd: Option<Range<u64>>,
    /// The I/O ports of PCI configuration, where there are any.
    pub pci_config_io: Option<Range<u16>>,
    pub serial_irq: u32,
    pub power_button_irq: u32,
}

/// Where each vCPU is among sockets, dies, cores and threads.
pub trait Topology: Copy + Debug + Send + Sync {
    /// What has a last-level cache of its own, as `die` counts them.
    const LLC: &'static str;

    /// Whether a guest can be told of dies. If not, `new` takes one to a
    /// socket.
    const DIES: bool;

    fn new(cpus: Cpus) -> Result<Self>;

    fn count(self) -> u8;

    /// The die vCPU `n` is on, counting across sockets.
    fn die(self, n: u8) -> u8;
}
