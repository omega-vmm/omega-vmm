//! The guest physical address map.

use std::ops::{Range, RangeInclusive};

pub const GDT: u64 = 0x500;
pub const ZERO_PAGE: u64 = 0x7000;
pub const BOOT_STACK: u64 = 0x8ff0;
pub const PML4: u64 = 0x9000;
pub const PDPT: u64 = 0xa000;
/// Four page directories map the first 4 GiB.
pub const PD: u64 = 0xb000;
pub const CMDLINE: u64 = 0x20000;
pub const CMDLINE_MAX: usize = 4096;
pub const EBDA: u64 = 0x9fc00;
pub const ACPI: Range<u64> = 0xe0000..0x100000;
pub const HIMEM: u64 = 0x100000;

/// CONFIG_ADDRESS and CONFIG_DATA.
pub const PCI_CONFIG_IO: RangeInclusive<u16> = 0xcf8..=0xcff;

pub const MMIO32: Range<u64> = 0xc000_0000..0xe000_0000;
pub const ECAM: Range<u64> = 0xe000_0000..0xf000_0000;
pub const IOAPIC: u64 = 0xfec0_0000;
pub const LAPIC: u64 = 0xfee0_0000;
pub const RAM_HIGH: u64 = 1 << 32;
pub const MMIO64: Range<u64> = 0x10_0000_0000..0x20_0000_0000;

/// SLP_CNT, SLP_STS and RESET_REG, the ACPI hardware-reduced sleep and
/// reset registers.
pub const SLEEP_CONTROL: u16 = 0x600;
pub const SLEEP_STATUS: u16 = 0x601;
pub const RESET: u16 = 0x602;
pub const RESET_VALUE: u8 = 1;
pub const S5: u8 = 5;
/// A byte written here stops the VM, and vmm exits with it as its status.
pub const EXIT: u16 = 0x604;

/// RAM below the 32-bit MMIO hole, and above 4 GiB.
pub fn ram(size: u64) -> Vec<Range<u64>> {
    let low = size.min(MMIO32.start);
    let high = RAM_HIGH..RAM_HIGH + size - low;
    [0..low, high]
        .into_iter()
        .filter(|r| !r.is_empty())
        .collect()
}
