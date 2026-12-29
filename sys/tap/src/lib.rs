//! Tap interfaces: Ethernet frames to and from the host's network stack.
//! macOS has none, and there each function fails.

#![deny(missing_docs)]

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
pub use linux::{open, open_virtio, set_offload, set_queue};
#[cfg(target_os = "macos")]
pub use macos::{open, open_virtio, set_offload, set_queue};

/// `struct virtio_net_hdr_v1`, which a virtio tap puts before each frame.
pub const VNET_HDR_LEN: usize = 12;

/// Offload for `set_offload`: partial checksums.
pub const TUN_F_CSUM: u32 = 0x01;
/// Offload for `set_offload`: TCP segmentation over IPv4.
pub const TUN_F_TSO4: u32 = 0x02;
/// Offload for `set_offload`: TCP segmentation over IPv6.
pub const TUN_F_TSO6: u32 = 0x04;
/// Offload for `set_offload`: TCP segmentation with ECN.
pub const TUN_F_TSO_ECN: u32 = 0x08;
