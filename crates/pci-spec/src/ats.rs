//! Address Translation Services (PCI Express Base 6.0, chapter 10).
//!
//! The Extended Capability, the translations that a Translation Agent gives,
//! and the size encoding that its Translation Completions and Invalidate
//! Requests share.

/// ATS Capability, and in its upper half ATS Control.
pub const CAP: u16 = 0x04;
/// The capability's length.
pub const LEN: u16 = 0x08;

/// ATS Capability: Invalidate Queue Depth.
pub const INVALIDATE_QUEUE_DEPTH: u32 = 0x1f;
/// ATS Capability: Page Aligned Request.
pub const PAGE_ALIGNED_REQUEST: u32 = 1 << 5;
/// ATS Control: Smallest Translation Unit.
pub const STU: u32 = 0x1f << 16;
/// ATS Control: Enable.
pub const ENABLE: u32 = 1 << 31;

/// S: the range is larger than 4 KiB, its size in the low address bits.
const S: u64 = 1 << 11;
const R: u32 = 1;
const W: u32 = 1 << 1;
const U: u32 = 1 << 2;

/// A translation of a naturally aligned range of untranslated addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Translation {
    /// The translated address of the range, aligned to its size.
    pub addr: u64,
    /// A power of 2, at least 4 KiB.
    pub size: u64,
    /// Reads may use it.
    pub read: bool,
    /// Writes may use it.
    pub write: bool,
    /// The range is reached only by untranslated requests.
    pub untranslated_only: bool,
}

impl Translation {
    /// No translation: neither reads nor writes may use it.
    pub const NONE: Self = Self {
        addr: 0,
        size: 4096,
        read: false,
        write: false,
        untranslated_only: false,
    };

    /// The Translation Completion Data Entry, DWs as drawn (§ Figure
    /// 10-14): Translated Address bits 63:32, then 31:12 with S, U, W and R.
    pub fn entry(&self) -> [u32; 2] {
        let range = encode_range(self.addr, self.size);
        let flags = if self.read { R } else { 0 }
            | if self.write { W } else { 0 }
            | if self.untranslated_only { U } else { 0 };
        [(range >> 32) as u32, range as u32 | flags]
    }

    /// The translation a Translation Completion Data Entry gives.
    pub fn from_entry([hi, lo]: [u32; 2]) -> Self {
        let (addr, size) = decode_range(u64::from(hi) << 32 | u64::from(lo));
        Self {
            addr,
            size,
            read: lo & R != 0,
            write: lo & W != 0,
            untranslated_only: lo & U != 0,
        }
    }
}

/// `addr`, aligned to `size`, with S and the low address bits saying
/// `size` (§ Section 10.2.3.2); bits 10:0 clear.
pub fn encode_range(addr: u64, size: u64) -> u64 {
    assert!(
        size.is_power_of_two() && size >= 4096 && addr.is_multiple_of(size),
        "{size:#x} bytes at {addr:#x} is not a naturally aligned range"
    );
    if size == 4096 {
        addr
    } else {
        addr | ((size >> 1) - 1) & !0xfff | S
    }
}

/// The address and size `encode_range` gives `bits`; size 0 for all 2^64
/// bytes.
pub const fn decode_range(bits: u64) -> (u64, u64) {
    let page = bits >> 12;
    if bits & S == 0 {
        return (page << 12, 4096);
    }
    // The ones from bit 12 up to the lowest clear bit.
    let mask = page ^ page.wrapping_add(1);
    ((page & !mask) << 12, mask.wrapping_add(1) << 12)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_in_the_low_address_bits() {
        assert_eq!(encode_range(0x1234_5000, 0x1000), 0x1234_5000);
        assert_eq!(encode_range(0x1234_4000, 0x2000), 0x1234_4000 | S);
        assert_eq!(encode_range(0x1234_4000, 0x4000), 0x1234_5000 | S);
        assert_eq!(encode_range(0x4000_0000, 0x20_0000), 0x400f_f000 | S);
        for (addr, size) in [(0x1000, 0x1000), (0x8000, 0x8000), (1 << 40, 1 << 30)] {
            assert_eq!(decode_range(encode_range(addr, size)), (addr, size));
        }
    }

    #[test]
    fn entries_round_trip() {
        let t = Translation {
            addr: 0x12_3456_0000,
            size: 0x1_0000,
            read: true,
            write: false,
            untranslated_only: false,
        };
        assert_eq!(t.entry(), [0x12, 0x3456_7801]);
        assert_eq!(Translation::from_entry(t.entry()), t);
        assert_eq!(Translation::NONE.entry(), [0, 0]);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// A naturally aligned range of any size that has an encoding.
    fn any_range() -> (u64, u64) {
        let size = 1_u64 << kani::any_where::<u32, _>(|s| (12..64).contains(s));
        (kani::any::<u64>() & !(size - 1), size)
    }

    #[kani::proof]
    fn translations_round_trip() {
        let (addr, size) = any_range();
        let t = Translation {
            addr,
            size,
            read: kani::any(),
            write: kani::any(),
            untranslated_only: kani::any(),
        };
        assert_eq!(Translation::from_entry(t.entry()), t);
    }

    #[kani::proof]
    fn whatever_a_peer_sends_is_a_naturally_aligned_range() {
        let (addr, size) = decode_range(kani::any());
        if size == 0 {
            assert_eq!(addr, 0);
        } else {
            assert!(size.is_power_of_two() && size >= 4096);
            assert_eq!(addr & (size - 1), 0);
        }
    }
}
