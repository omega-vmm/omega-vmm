//! The guest physical address map and I/O ports.

use std::ops::{Range, RangeInclusive};

pub const GDT: u64 = 0x500;
pub const ZERO_PAGE: u64 = 0x7000;
pub const BOOT_STACK: u64 = 0x8ff0;
pub const PML4: u64 = 0x9000;
pub const PDPT: u64 = 0xa000;
/// Four page directories map the first 4 GiB.
pub const PD: u64 = 0xb000;
pub const CMDLINE: u64 = 0x20000;
/// Room for a command line and its NUL.
pub const CMDLINE_MAX: usize = 4096;
pub const EBDA: u64 = 0x9fc00;
pub const ACPI: Range<u64> = 0xe0000..RESET_VECTOR;
/// Where a guest jumps in real mode, at ffff:0000, for a BIOS to reboot it.
pub const RESET_VECTOR: u64 = 0xffff0;
pub const HIMEM: u64 = 0x0010_0000;

pub const MMIO32: Range<u64> = 0xc000_0000..0xe000_0000;
pub const ECAM: Range<u64> = 0xe000_0000..0xf000_0000;
pub const IOAPIC: u64 = 0xfec0_0000;
/// The VT-d remapping unit's registers.
pub const VTD: Range<u64> = 0xfed9_0000..0xfed9_0000 + vtd::SIZE;
pub const LAPIC: u64 = 0xfee0_0000;
/// Where a device's memory write is a message signalled interrupt.
pub const MSI: RangeInclusive<u64> = LAPIC..=0xfeef_ffff;
pub const RAM_HIGH: u64 = 1 << 32;

pub const PCI_CONFIG_IO: Range<u16> = 0xcf8..0xd00;
pub const COM1: Range<u16> = 0x3f8..0x400;
pub const COM1_IRQ: u32 = 4;
pub const POWER_BUTTON_IRQ: u32 = 5;
/// `SLP_CNT`, `SLP_STS` and `RESET_REG` of hardware-reduced ACPI.
pub const ACPI_SHUTDOWN: Range<u16> = 0x600..0x603;

/// RAM below the 32-bit MMIO hole, and above 4 GiB.
pub fn ram(size: u64) -> Vec<Range<u64>> {
    let low = size.min(MMIO32.start);
    let high = RAM_HIGH..RAM_HIGH + size - low;
    [0..low, high]
        .into_iter()
        .filter(|r| !r.is_empty())
        .collect()
}
