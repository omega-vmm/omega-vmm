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

/// Why the guest has the machine stop, or who else does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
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
