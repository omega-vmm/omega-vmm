use crate::numa::Node;
use crate::{Arch, Linux, Parts, PlatformDevice, acpi, device};
use anyhow::Result;
use std::fmt::Debug;
use std::ops::Range;
use vm_device::{DeviceMmio, DevicePio};
use vm_memory::GuestMemoryMmap;

/// A machine as its guest finds it, but for what is on its PCI Express
/// hierarchy.
#[derive(Debug)]
pub struct Machine<A: Arch> {
    pub topology: A::Topology,
    /// None for a VM without NUMA nodes.
    pub numa: Vec<Node>,
    /// The window of 64-bit MMIO.
    pub mmio64: Range<u64>,
    /// In the order that the DSDT has them.
    pub devices: Vec<PlatformDevice>,
}

impl<A: Arch> Machine<A> {
    pub fn new<P>(
        topology: A::Topology,
        numa: Vec<Node>,
        mmio64: Range<u64>,
        parts: Parts<P>,
    ) -> Self
    where
        P: DeviceMmio + DevicePio + Send + Sync + 'static,
    {
        Self {
            topology,
            numa,
            devices: device::devices::<A, P>(&mmio64, parts),
            mmio64,
        }
    }

    /// Writes ACPI's tables and loads `linux`, as each time it boots;
    /// returns where the boot CPU is to enter it.
    pub fn load(
        &self,
        mem: &GuestMemoryMmap,
        linux: Linux<'_>,
        boot: acpi::Boot<A>,
    ) -> Result<u64> {
        let rsdp = acpi::write(mem, self, boot)?;
        A::load(mem, linux, rsdp)
    }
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

/// Where `len` bytes may be plugged in to a machine with `ram`: above it, and
/// past the devices below 4 GiB.
///
/// It is aligned for Linux, which takes memory in and out in blocks of up to
/// 2 GiB. No memory map has it, so that a guest without a driver for what plugs
/// it in, or a crash kernel, does not take it for RAM.
pub fn hotplug_region(ram: &[Range<u64>], len: u64) -> Range<u64> {
    let end = ram.iter().map(|r| r.end).max().unwrap_or(0);
    let start = end.max(1 << 32).next_multiple_of(1 << 31);
    start..start.saturating_add(len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Aarch64, X86_64};

    #[test]
    fn memory_is_plugged_in_above_ram() {
        const GIB: u64 = 1 << 30;
        let region = |ram: &[Range<u64>]| hotplug_region(ram, 7 * GIB);
        assert_eq!(region(&X86_64::ram(GIB)), 4 * GIB..11 * GIB);
        assert_eq!(region(&X86_64::ram(4 * GIB)), 6 * GIB..13 * GIB);
        assert_eq!(region(&Aarch64::ram(GIB)), 4 * GIB..11 * GIB);
        assert_eq!(region(&Aarch64::ram(3 * GIB)), 6 * GIB..13 * GIB);
    }

    #[test]
    fn the_64_bit_window_is_within_reach() {
        const GIB: u64 = 1 << 30;
        assert_eq!(mmio64(39), 256 * GIB..512 * GIB);
        assert_eq!(mmio64(48), 4096 * GIB..8192 * GIB);
        assert_eq!(mmio64(52), mmio64(48));
    }
}
