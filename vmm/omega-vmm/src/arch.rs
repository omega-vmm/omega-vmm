//! What depends on the guest's architecture: its address map, how its CPUs
//! are numbered and firmware describes them, how Linux starts, and where
//! the platform's devices are.

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "x86_64")]
mod x86_64;

#[cfg(target_arch = "aarch64")]
pub(crate) use aarch64::*;
#[cfg(target_arch = "x86_64")]
pub(crate) use x86_64::*;

use std::ops::Range;

/// The 64-bit MMIO window: the upper half of what `bits` of physical address
/// reach, but no higher than 8 TiB. Linux with KASLR may leave room to map only
/// 10 TiB above RAM, which peer-to-peer DMA needs a BAR to be in.
pub(crate) fn mmio64(bits: u32) -> Range<u64> {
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
