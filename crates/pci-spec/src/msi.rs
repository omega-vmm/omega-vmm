//! The MSI Capability: its Message Control bits, in its first DW.

/// MSI Enable.
pub const ENABLE: u32 = 1 << 16;
/// Multiple Message Enable: log2 of the vectors software allocated.
pub const MME_SHIFT: u32 = 20;
/// 64 Bit Address Capable.
pub const ADDR_64: u32 = 1 << 23;
/// Per-Vector Masking Capable.
pub const MASKABLE: u32 = 1 << 24;
