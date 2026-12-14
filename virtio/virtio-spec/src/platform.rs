//! What this project asks of every virtio device beyond virtio 1.4.
//!
//! Each is a `PCIe` function whose DMA the platform translates, so each
//! offers `VIRTIO_F_ACCESS_PLATFORM`, as 6.2 says such a device SHOULD, and
//! refuses `FEATURES_OK` without it, as 6.2 lets it.

use crate::features::{bit, bits};
use virtio_bindings::virtio_config::{
    VIRTIO_F_ACCESS_PLATFORM, VIRTIO_F_ORDER_PLATFORM, VIRTIO_F_VERSION_1,
};

/// What every device refuses `FEATURES_OK` without.
pub const REQUIRED: u64 = bits(&[VIRTIO_F_VERSION_1, VIRTIO_F_ACCESS_PLATFORM]);

/// What every chip offers, as 6.2 recommends a `PCIe` add-in card does.
pub const CHIP: u64 = REQUIRED | bit(VIRTIO_F_ORDER_PLATFORM);
