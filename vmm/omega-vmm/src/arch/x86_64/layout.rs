//! The guest physical address map and I/O ports.

use std::ops::{Range, RangeInclusive};

pub(crate) const GDT: u64 = 0x500;
pub(crate) const ZERO_PAGE: u64 = 0x7000;
pub(crate) const BOOT_STACK: u64 = 0x8ff0;
pub(crate) const PML4: u64 = 0x9000;
pub(crate) const PDPT: u64 = 0xa000;
/// Four page directories map the first 4 GiB.
pub(crate) const PD: u64 = 0xb000;
pub(crate) const CMDLINE: u64 = 0x20000;
pub(crate) const CMDLINE_MAX: usize = 4096;
pub(crate) const EBDA: u64 = 0x9fc00;
pub(crate) const ACPI: Range<u64> = 0xe0000..RESET_VECTOR;
/// Where a guest jumps in real mode, at ffff:0000, for a BIOS to reboot it.
pub(crate) const RESET_VECTOR: u64 = 0xffff0;
pub(crate) const HIMEM: u64 = 0x0010_0000;

pub(crate) const MMIO32: Range<u64> = 0xc000_0000..0xe000_0000;
pub(crate) const ECAM: Range<u64> = 0xe000_0000..0xf000_0000;
pub(crate) const IOAPIC: u64 = 0xfec0_0000;
/// The VT-d remapping unit's registers.
pub(crate) const VTD: Range<u64> = 0xfed9_0000..0xfed9_0000 + vmm_vtd::SIZE;
pub(crate) const LAPIC: u64 = 0xfee0_0000;
/// Where a device's memory write is a message signalled interrupt.
pub(crate) const MSI: RangeInclusive<u64> = LAPIC..=0xfeef_ffff;
pub(crate) const RAM_HIGH: u64 = 1 << 32;

pub(crate) const PCI_CONFIG_IO: Range<u16> = 0xcf8..0xd00;
pub(crate) const COM1: Range<u16> = 0x3f8..0x400;
pub(crate) const COM1_IRQ: u32 = 4;
pub(crate) const POWER_BUTTON_IRQ: u32 = 5;
/// `SLP_CNT`, `SLP_STS` and `RESET_REG` of hardware-reduced ACPI.
pub(crate) const ACPI_SHUTDOWN: Range<u16> = 0x600..0x603;

/// RAM below the 32-bit MMIO hole, and above 4 GiB.
pub(crate) fn ram(size: u64) -> Vec<Range<u64>> {
    let low = size.min(MMIO32.start);
    let high = RAM_HIGH..RAM_HIGH + size - low;
    [0..low, high]
        .into_iter()
        .filter(|r| !r.is_empty())
        .collect()
}
