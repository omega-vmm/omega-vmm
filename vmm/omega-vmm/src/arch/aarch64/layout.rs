//! The guest physical address map, and interrupts: devices below 2 GiB and
//! RAM from there, in one piece. Each device is in 64 KiB of its own, the
//! largest page a guest or host has.

use std::iter::once;
use std::ops::{Range, RangeInclusive};

/// The GIC's distributor. An SMMU gives a host's own MSIs the I/O virtual
/// addresses here, which RAM must therefore leave to devices.
pub(crate) const GICD: Range<u64> = 0x0800_0000..0x0801_0000;
/// The `GICv2m` frame.
pub(crate) const MSI_FRAME: Range<u64> = 0x0802_0000..0x0803_0000;
/// Where a device's memory write is a message signalled interrupt.
pub(crate) const MSI: RangeInclusive<u64> = MSI_FRAME.start..=MSI_FRAME.end - 1;
/// The GIC's redistributors, 128 KiB for each of up to 256 CPUs.
pub(crate) const GICR: Range<u64> = 0x0a00_0000..0x0c00_0000;
/// The 16550's registers, each a byte.
pub(crate) const SERIAL: Range<u64> = 0x0c00_0000..0x0c00_0008;
/// The wall clock, for EFI's code alone.
pub(crate) const CLOCK: Range<u64> = 0x0c01_0000..0x0c02_0000;
pub(crate) const MMIO32: Range<u64> = 0x1000_0000..0x7000_0000;
pub(crate) const ECAM: Range<u64> = 0x7000_0000..RAM;
pub(crate) const RAM: u64 = 0x8000_0000;

/// The first 2 MiB of RAM, for what the VMM tells Linux as firmware would.
pub(crate) const FIRMWARE: Range<u64> = RAM..KERNEL;
pub(crate) const FDT: Range<u64> = RAM..EFI.start;
pub(crate) const EFI: Range<u64> = RAM + 0x1_0000..EFI_RUNTIME.start;
/// What the guest calls of EFI, in pages of its own as it is executable.
pub(crate) const EFI_RUNTIME: Range<u64> = RAM + 0x2_0000..ACPI.start;
pub(crate) const ACPI: Range<u64> = RAM + 0x3_0000..KERNEL;
/// 2 MiB aligned, as an Image must be.
pub(crate) const KERNEL: u64 = RAM + 0x20_0000;

/// Interrupts are numbered as the GIC does: shared peripheral interrupts
/// (SPIs) from 32.
pub(crate) const COM1_IRQ: u32 = 32;
pub(crate) const POWER_BUTTON_IRQ: u32 = 33;
/// How many there are, CPUs' own included: the most that KVM gives, though a
/// GIC can have up to 1020.
pub(crate) const IRQS: u32 = 992;
/// The SPIs for MSIs, 32 to spare below them.
pub(crate) const MSI_IRQS: Range<u32> = 64..IRQS;

pub(crate) fn ram(size: u64) -> Vec<Range<u64>> {
    let ram = RAM..RAM + size;
    once(ram).filter(|r| !r.is_empty()).collect()
}
