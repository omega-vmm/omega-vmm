//! The feature bits virtio 1.4 defines, and those each needs: what a
//! device may offer (2.2.2, 6.2) and a driver may accept.

use virtio_bindings::virtio_blk::{
    VIRTIO_BLK_F_BLK_SIZE, VIRTIO_BLK_F_CONFIG_WCE, VIRTIO_BLK_F_DISCARD, VIRTIO_BLK_F_FLUSH,
    VIRTIO_BLK_F_GEOMETRY, VIRTIO_BLK_F_MQ, VIRTIO_BLK_F_RO, VIRTIO_BLK_F_SECURE_ERASE,
    VIRTIO_BLK_F_SEG_MAX, VIRTIO_BLK_F_SIZE_MAX, VIRTIO_BLK_F_TOPOLOGY, VIRTIO_BLK_F_WRITE_ZEROES,
    VIRTIO_BLK_F_ZONED,
};
use virtio_bindings::virtio_config::{
    VIRTIO_F_ACCESS_PLATFORM, VIRTIO_F_ADMIN_VQ, VIRTIO_F_IN_ORDER, VIRTIO_F_NOTIF_CONFIG_DATA,
    VIRTIO_F_NOTIFICATION_DATA, VIRTIO_F_ORDER_PLATFORM, VIRTIO_F_RING_PACKED, VIRTIO_F_RING_RESET,
    VIRTIO_F_SR_IOV, VIRTIO_F_VERSION_1,
};
use virtio_bindings::virtio_ids::{
    VIRTIO_ID_BLOCK, VIRTIO_ID_CONSOLE, VIRTIO_ID_FS, VIRTIO_ID_IOMMU, VIRTIO_ID_NET,
    VIRTIO_ID_RNG, VIRTIO_ID_VSOCK,
};
use virtio_bindings::virtio_net::{
    VIRTIO_NET_F_CSUM, VIRTIO_NET_F_CTRL_GUEST_OFFLOADS, VIRTIO_NET_F_CTRL_MAC_ADDR,
    VIRTIO_NET_F_CTRL_RX, VIRTIO_NET_F_CTRL_RX_EXTRA, VIRTIO_NET_F_CTRL_VLAN, VIRTIO_NET_F_CTRL_VQ,
    VIRTIO_NET_F_GUEST_ANNOUNCE, VIRTIO_NET_F_GUEST_CSUM, VIRTIO_NET_F_GUEST_ECN,
    VIRTIO_NET_F_GUEST_TSO4, VIRTIO_NET_F_GUEST_TSO6, VIRTIO_NET_F_GUEST_UFO,
    VIRTIO_NET_F_HOST_ECN, VIRTIO_NET_F_HOST_TSO4, VIRTIO_NET_F_HOST_TSO6, VIRTIO_NET_F_HOST_UFO,
    VIRTIO_NET_F_MAC, VIRTIO_NET_F_MQ, VIRTIO_NET_F_MRG_RXBUF, VIRTIO_NET_F_MTU,
    VIRTIO_NET_F_STATUS,
};
use virtio_bindings::virtio_ring::{VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC};

/// Feature bit `feature` as a mask.
pub const fn bit(feature: u32) -> u64 {
    1 << feature
}

pub(crate) const fn bits(features: &[u32]) -> u64 {
    let mut b = 0;
    let mut i = 0;
    while i < features.len() {
        b |= bit(features[i]);
        i += 1;
    }
    b
}

/// `VIRTIO_F_SUSPEND`.
const SUSPEND: u32 = 43;

/// What 6.2 lets a device refuse `FEATURES_OK` without, if it offers them.
pub const INSISTED: u64 = bits(&[
    VIRTIO_F_VERSION_1,
    VIRTIO_F_ACCESS_PLATFORM,
    VIRTIO_F_ORDER_PLATFORM,
]);

/// The reserved feature bits the PCI transport has (6).
pub const TRANSPORT: u64 = bits(&[
    VIRTIO_RING_F_INDIRECT_DESC,
    VIRTIO_RING_F_EVENT_IDX,
    VIRTIO_F_VERSION_1,
    VIRTIO_F_ACCESS_PLATFORM,
    VIRTIO_F_RING_PACKED,
    VIRTIO_F_IN_ORDER,
    VIRTIO_F_ORDER_PLATFORM,
    VIRTIO_F_SR_IOV,
    VIRTIO_F_NOTIFICATION_DATA,
    VIRTIO_F_NOTIF_CONFIG_DATA,
    VIRTIO_F_RING_RESET,
    VIRTIO_F_ADMIN_VQ,
    SUSPEND,
]);

/// Each feature that needs others, and what: one of each group.
pub type Needs = &'static [(u32, &'static [&'static [u32]])];

/// A device type's feature bits (5.x.3) below 64.
#[derive(Clone, Copy, Debug)]
pub struct Type {
    /// The bits it defines.
    pub defined: u64,
    /// What each of them needs.
    pub needs: Needs,
}

const NET_HASH_REPORT: u32 = 57;
const NET_RSS: u32 = 60;
const NET_GUEST_USO4: u32 = 54;
const NET_GUEST_USO6: u32 = 55;
const NET_HOST_USO: u32 = 56;

/// 5.1.3, and the requirements of 5.1.3.1.
pub const NET: Type = Type {
    defined: bits(&[
        VIRTIO_NET_F_CSUM,
        VIRTIO_NET_F_GUEST_CSUM,
        VIRTIO_NET_F_CTRL_GUEST_OFFLOADS,
        VIRTIO_NET_F_MTU,
        VIRTIO_NET_F_MAC,
        VIRTIO_NET_F_GUEST_TSO4,
        VIRTIO_NET_F_GUEST_TSO6,
        VIRTIO_NET_F_GUEST_ECN,
        VIRTIO_NET_F_GUEST_UFO,
        VIRTIO_NET_F_HOST_TSO4,
        VIRTIO_NET_F_HOST_TSO6,
        VIRTIO_NET_F_HOST_ECN,
        VIRTIO_NET_F_HOST_UFO,
        VIRTIO_NET_F_MRG_RXBUF,
        VIRTIO_NET_F_STATUS,
        VIRTIO_NET_F_CTRL_VQ,
        VIRTIO_NET_F_CTRL_RX,
        VIRTIO_NET_F_CTRL_VLAN,
        VIRTIO_NET_F_CTRL_RX_EXTRA,
        VIRTIO_NET_F_GUEST_ANNOUNCE,
        VIRTIO_NET_F_MQ,
        VIRTIO_NET_F_CTRL_MAC_ADDR,
        50, // DEVICE_STATS
        51, // HASH_TUNNEL
        52, // VQ_NOTF_COAL
        53, // NOTF_COAL
        NET_GUEST_USO4,
        NET_GUEST_USO6,
        NET_HOST_USO,
        NET_HASH_REPORT,
        59, // GUEST_HDRLEN
        NET_RSS,
        61, // RSC_EXT
        62, // STANDBY
        63, // SPEED_DUPLEX
    ]),
    needs: &[
        (VIRTIO_NET_F_GUEST_TSO4, &[&[VIRTIO_NET_F_GUEST_CSUM]]),
        (VIRTIO_NET_F_GUEST_TSO6, &[&[VIRTIO_NET_F_GUEST_CSUM]]),
        (
            VIRTIO_NET_F_GUEST_ECN,
            &[&[VIRTIO_NET_F_GUEST_TSO4, VIRTIO_NET_F_GUEST_TSO6]],
        ),
        (VIRTIO_NET_F_GUEST_UFO, &[&[VIRTIO_NET_F_GUEST_CSUM]]),
        (NET_GUEST_USO4, &[&[VIRTIO_NET_F_GUEST_CSUM]]),
        (NET_GUEST_USO6, &[&[VIRTIO_NET_F_GUEST_CSUM]]),
        (VIRTIO_NET_F_HOST_TSO4, &[&[VIRTIO_NET_F_CSUM]]),
        (VIRTIO_NET_F_HOST_TSO6, &[&[VIRTIO_NET_F_CSUM]]),
        (
            VIRTIO_NET_F_HOST_ECN,
            &[&[VIRTIO_NET_F_HOST_TSO4, VIRTIO_NET_F_HOST_TSO6]],
        ),
        (VIRTIO_NET_F_HOST_UFO, &[&[VIRTIO_NET_F_CSUM]]),
        (NET_HOST_USO, &[&[VIRTIO_NET_F_CSUM]]),
        (VIRTIO_NET_F_CTRL_RX, &[&[VIRTIO_NET_F_CTRL_VQ]]),
        (VIRTIO_NET_F_CTRL_VLAN, &[&[VIRTIO_NET_F_CTRL_VQ]]),
        (VIRTIO_NET_F_GUEST_ANNOUNCE, &[&[VIRTIO_NET_F_CTRL_VQ]]),
        (VIRTIO_NET_F_MQ, &[&[VIRTIO_NET_F_CTRL_VQ]]),
        (VIRTIO_NET_F_CTRL_MAC_ADDR, &[&[VIRTIO_NET_F_CTRL_VQ]]),
        (53, &[&[VIRTIO_NET_F_CTRL_VQ]]),
        (61, &[&[VIRTIO_NET_F_HOST_TSO4, VIRTIO_NET_F_HOST_TSO6]]),
        (NET_RSS, &[&[VIRTIO_NET_F_CTRL_VQ]]),
        (52, &[&[VIRTIO_NET_F_CTRL_VQ]]),
        (51, &[&[VIRTIO_NET_F_CTRL_VQ], &[NET_RSS, NET_HASH_REPORT]]),
    ],
};

/// `VIRTIO_BLK_F_LIFETIME`.
const BLK_LIFETIME: u32 = 15;

/// 5.2.3, and 5.2.5.2: `VIRTIO_BLK_F_CONFIG_WCE` only with
/// `VIRTIO_BLK_F_FLUSH`.
pub const BLK: Type = Type {
    defined: bits(&[
        VIRTIO_BLK_F_SIZE_MAX,
        VIRTIO_BLK_F_SEG_MAX,
        VIRTIO_BLK_F_GEOMETRY,
        VIRTIO_BLK_F_RO,
        VIRTIO_BLK_F_BLK_SIZE,
        VIRTIO_BLK_F_FLUSH,
        VIRTIO_BLK_F_TOPOLOGY,
        VIRTIO_BLK_F_CONFIG_WCE,
        VIRTIO_BLK_F_MQ,
        VIRTIO_BLK_F_DISCARD,
        VIRTIO_BLK_F_WRITE_ZEROES,
        BLK_LIFETIME,
        VIRTIO_BLK_F_SECURE_ERASE,
        VIRTIO_BLK_F_ZONED,
    ]),
    needs: &[(VIRTIO_BLK_F_CONFIG_WCE, &[&[VIRTIO_BLK_F_FLUSH]])],
};

/// 5.3.3: `SIZE`, `MULTIPORT` and `EMERG_WRITE`.
pub const CONSOLE: Type = Type {
    defined: bits(&[0, 1, 2]),
    needs: &[],
};

/// 5.11.3: `NOTIFICATION`.
pub const FS: Type = Type {
    defined: bits(&[0]),
    needs: &[],
};

/// 5.13.3: `INPUT_RANGE` to `BYPASS_CONFIG`.
pub const IOMMU: Type = Type {
    defined: bits(&[0, 1, 2, 3, 4, 5, 6]),
    needs: &[],
};

/// 5.4.3: none.
pub const RNG: Type = Type {
    defined: 0,
    needs: &[],
};

/// 5.10.3: `STREAM`, `SEQPACKET` and `NO_IMPLIED_STREAM`.
pub const VSOCK: Type = Type {
    defined: bits(&[0, 1, 2]),
    needs: &[],
};

/// The feature bits of device type `id`, a `VIRTIO_ID_*`.
pub fn of(id: u16) -> Type {
    match u32::from(id) {
        VIRTIO_ID_NET => NET,
        VIRTIO_ID_BLOCK => BLK,
        VIRTIO_ID_CONSOLE => CONSOLE,
        VIRTIO_ID_FS => FS,
        VIRTIO_ID_IOMMU => IOMMU,
        VIRTIO_ID_RNG => RNG,
        VIRTIO_ID_VSOCK => VSOCK,
        _ => panic!("no feature table for device ID {id}"),
    }
}

/// Whether every feature in `features` has what it needs.
pub fn closed(features: u64, needs: Needs) -> bool {
    needs.iter().all(|&(f, groups)| {
        features & bit(f) == 0
            || groups
                .iter()
                .all(|group| group.iter().any(|&g| features & bit(g) != 0))
    })
}

/// `feature` and what it needs, taking from each group the first of
/// `offered`.
pub fn closure(feature: u32, offered: u64, needs: Needs) -> u64 {
    let mut set = bit(feature);
    while !closed(set, needs) {
        for &(f, groups) in needs {
            if set & bit(f) == 0 {
                continue;
            }
            for group in groups {
                if group.iter().all(|&g| set & bit(g) == 0) {
                    let g = group.iter().find(|&&g| offered & bit(g) != 0);
                    set |= bit(*g.expect("offered with what it needs"));
                }
            }
        }
    }
    set
}
