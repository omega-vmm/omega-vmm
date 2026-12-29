//! What is asked of a tap beyond its frames.

use std::fs::File;
use std::io;
use tap::{TUN_F_CSUM, TUN_F_TSO_ECN, TUN_F_TSO4, TUN_F_TSO6};
pub(super) use tap::{open_virtio as open, set_queue};
use virtio_bindings::virtio_net::{
    VIRTIO_NET_F_GUEST_CSUM, VIRTIO_NET_F_GUEST_ECN, VIRTIO_NET_F_GUEST_TSO4,
    VIRTIO_NET_F_GUEST_TSO6,
};
use virtio_spec::features::bit;

/// Offloads the guest takes, and the tap's flag for each.
const OFFLOADS: [(u32, u32); 4] = [
    (VIRTIO_NET_F_GUEST_CSUM, TUN_F_CSUM),
    (VIRTIO_NET_F_GUEST_TSO4, TUN_F_TSO4),
    (VIRTIO_NET_F_GUEST_TSO6, TUN_F_TSO6),
    (VIRTIO_NET_F_GUEST_ECN, TUN_F_TSO_ECN),
];

/// Has the tap give frames that need no more than `features` of the guest.
pub(super) fn set_features(tap: &File, features: u64) -> io::Result<()> {
    let offload = OFFLOADS
        .iter()
        .filter(|(f, _)| features & bit(*f) != 0)
        .fold(0, |flags, (_, tun)| flags | tun);
    tap::set_offload(tap, offload)
}
