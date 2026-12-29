//! Where the host has its memory, and a function its BARs.

use std::ops::Range;

/// Where the host puts BAR0.
pub const BAR0: u64 = 0x8000_0000;
/// Where the host puts the VFs' BARs: VF n's at `n - 1` times BAR0's size
/// past it.
pub const VF_BAR0: u64 = 0x9000_0000;
/// The host's RAM.
pub const HOST: u64 = 0x1000_0000;
/// The size of the host's RAM.
pub const HOST_SIZE: u64 = 4 << 20;
/// The first address past the host's RAM, where DMA reaches nothing.
pub const NOWHERE: u64 = HOST + HOST_SIZE;
/// The host's page size.
pub const PAGE: u64 = 4096;
/// Where a write is an MSI, as on x86.
pub const MSI_WINDOW: Range<u64> = 0xfee0_0000..0xfef0_0000;
/// Where a function's DMA reaches host RAM: elsewhere than the driver has
/// it, as an IOMMU would put it, so a device that took the driver's
/// addresses for its own would miss.
pub const IOVA: u64 = 0x1_0000_0000;

/// Where the function reaches host address `addr`.
pub const fn iova(addr: u64) -> u64 {
    addr - HOST + IOVA
}

/// `len` bytes of xorshift64 from `seed`, so data written by one test
/// differs from another's.
pub fn pattern(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}
