//! The machines that guests find themselves in: for each architecture its
//! address map, how its CPUs are numbered and firmware describes them, and
//! how Linux starts. All of it is of the guest's architecture alone, and
//! builds and is tested on a host of any; what runs a guest is not here.

pub mod aarch64;
pub mod acpi;
#[cfg(test)]
mod golden;
mod initramfs;
pub mod numa;
mod vtd;
pub mod x86_64;

pub use aarch64::Aarch64;
pub use vtd::Vtd;
pub use x86_64::X86_64;

use acpi::Platform;
use acpi_tables::Aml;
use acpi_tables::fadt::FADTBuilder;
use anyhow::Result;
use std::fmt::Debug;
use std::ops::{Range, RangeInclusive};
use vm_memory::GuestMemoryMmap;
use vmm_api::config::{Cpus, Vm};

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
    fn load(mem: &GuestMemoryMmap, vm: &Vm, rsdp: u64) -> Result<u64>;

    /// Whether a device that does DMA must say it is coherent.
    const SAY_COHERENT: bool;

    /// How the guest powers off, and what else the FADT has of its own.
    fn fadt(fadt: &mut FADTBuilder, p: &Platform<'_, Self>);

    /// The tables of this architecture alone.
    fn tables(p: &Platform<'_, Self>) -> Vec<Vec<u8>>;

    /// The SRAT's structure that has vCPU `cpu` in `domain`.
    fn cpu_affinity(topology: Self::Topology, cpu: u8, domain: u32) -> Vec<u8>;

    /// The first host bridge's I/O ports, for PCI configuration.
    fn host_bridge_ports() -> Option<Box<dyn Aml>>;

    fn serial_registers() -> Box<dyn Aml>;

    /// What the DSDT has of this architecture alone.
    fn devices(topology: Self::Topology) -> Vec<u8>;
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
    pub com1_irq: u32,
    pub power_button_irq: u32,
}

/// Where each vCPU is among sockets, dies, cores and threads.
pub trait Topology: Copy + Debug + Send + Sync {
    /// What has a last-level cache of its own, as `die` counts them.
    const LLC: &'static str;

    fn new(cpus: Cpus) -> Result<Self>;

    fn count(self) -> u8;

    /// The die vCPU `n` is on, counting across sockets.
    fn die(self, n: u8) -> u8;
}

/// Why the guest has the machine stop, or who else does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Shutdown,
    Reset,
    /// By the user: a signal, or Ctrl-A x.
    Stopped,
}

/// The 64-bit MMIO window: the upper half of what `bits` of physical address
/// reach, but no higher than 8 TiB.
///
/// Linux with KASLR may leave room to map only 10 TiB above RAM, which
/// peer-to-peer DMA needs a BAR to be in.
pub fn mmio64(bits: u32) -> Range<u64> {
    let end = 1 << bits.min(43);
    end / 2..end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_64_bit_window_is_within_reach() {
        const GIB: u64 = 1 << 30;
        assert_eq!(mmio64(39), 256 * GIB..512 * GIB);
        assert_eq!(mmio64(48), 4096 * GIB..8192 * GIB);
        assert_eq!(mmio64(52), mmio64(48));
    }
}
