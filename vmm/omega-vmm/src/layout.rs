//! The guest physical address map.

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
pub(crate) const ACPI: Range<u64> = 0xe0000..0x0010_0000;
pub(crate) const HIMEM: u64 = 0x0010_0000;

/// `CONFIG_ADDRESS` and `CONFIG_DATA`.
pub(crate) const PCI_CONFIG_IO: RangeInclusive<u16> = 0xcf8..=0xcff;

pub(crate) const MMIO32: Range<u64> = 0xc000_0000..0xe000_0000;
pub(crate) const ECAM: Range<u64> = 0xe000_0000..0xf000_0000;
pub(crate) const IOAPIC: u64 = 0xfec0_0000;
pub(crate) const LAPIC: u64 = 0xfee0_0000;
/// Where a device's memory write is a message signalled interrupt.
pub(crate) const MSI: RangeInclusive<u64> = LAPIC..=0xfeef_ffff;
pub(crate) const RAM_HIGH: u64 = 1 << 32;
pub(crate) const MMIO64: Range<u64> = 0x10_0000_0000..0x20_0000_0000;

/// `SLP_CNT`, `SLP_STS` and `RESET_REG`, the ACPI hardware-reduced sleep and
/// reset registers.
pub(crate) const SLEEP_CONTROL: u16 = 0x600;
pub(crate) const SLEEP_STATUS: u16 = 0x601;
pub(crate) const RESET: u16 = 0x602;
pub(crate) const RESET_VALUE: u8 = 1;
pub(crate) const S5: u8 = 5;
/// A byte written here stops the VM, and omega-vmm exits with it as its status.
pub(crate) const EXIT: u16 = 0x604;

/// RAM below the 32-bit MMIO hole, and above 4 GiB.
pub(crate) fn ram(size: u64) -> Vec<Range<u64>> {
    let low = size.min(MMIO32.start);
    let high = RAM_HIGH..RAM_HIGH + size - low;
    [0..low, high]
        .into_iter()
        .filter(|r| !r.is_empty())
        .collect()
}
