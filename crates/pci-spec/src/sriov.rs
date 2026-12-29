//! The SR-IOV Extended Capability.

/// SR-IOV Capabilities.
pub const CAPS: u16 = 0x04;
/// SR-IOV Control, and in its upper half SR-IOV Status.
pub const CTRL: u16 = 0x08;
/// `InitialVFs`, and in its upper half `TotalVFs`.
pub const VFS: u16 = 0x0c;
/// `NumVFs`, and above it Function Dependency Link.
pub const NUM_VFS: u16 = 0x10;
/// First VF Offset, and in its upper half VF Stride.
pub const ROUTING: u16 = 0x14;
/// In its upper half, VF Device ID.
pub const VF_DEVICE: u16 = 0x18;
/// Supported Page Sizes.
pub const PAGE_SIZES: u16 = 0x1c;
/// System Page Size.
pub const PAGE_SIZE: u16 = 0x20;
/// The first VF BAR.
pub const VF_BAR0: u16 = 0x24;
/// The capability's length.
pub const LEN: u16 = 0x40;

/// SR-IOV Control: VF Enable.
pub const VF_ENABLE: u32 = 1 << 0;
/// SR-IOV Control: VF MSE, memory space for the VFs.
pub const VF_MEM: u32 = 1 << 3;
