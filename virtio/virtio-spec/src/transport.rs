//! The virtio PCI transport (virtio 1.4, 4.1): vendor capabilities that
//! point into a BAR, and the common configuration they point to.

use pcie_spec::CAP_VENDOR;

/// The `cfg_type` byte of each capability.
pub const COMMON_CFG: u8 = 1;
pub const NOTIFY_CFG: u8 = 2;
pub const ISR_CFG: u8 = 3;
pub const DEVICE_CFG: u8 = 4;
/// A window into the BARs from configuration space.
pub const PCI_CFG: u8 = 5;
/// Offsets in a capability: `cfg_type`, then the structure's BAR,
/// offset and length, then for `NOTIFY_CFG` the multiplier and for
/// `PCI_CFG` the window's data.
pub const CAP_CFG_TYPE: u16 = 3;
pub const CAP_BAR: u16 = 4;
pub const CAP_OFFSET: u16 = 8;
pub const CAP_LENGTH: u16 = 12;
pub const CAP_NOTIFY_MULTIPLIER: u16 = 16;
pub const PCI_CFG_DATA: u16 = 16;
pub const CAP_LEN: u16 = 16;
pub const NOTIFY_CAP_LEN: u16 = 20;
pub const PCI_CAP_LEN: u16 = 20;

pub const NO_VECTOR: u16 = 0xffff;
pub const ISR_QUEUE: u32 = 1;
pub const ISR_CONFIG: u32 = 2;

/// struct `virtio_pci_common_cfg`: each field's offset.
pub mod common {
    pub const DEVICE_FEATURE_SELECT: u64 = 0x00;
    pub const DEVICE_FEATURE: u64 = 0x04;
    pub const DRIVER_FEATURE_SELECT: u64 = 0x08;
    pub const DRIVER_FEATURE: u64 = 0x0c;
    pub const CONFIG_MSIX_VECTOR: u64 = 0x10;
    pub const NUM_QUEUES: u64 = 0x12;
    pub const DEVICE_STATUS: u64 = 0x14;
    pub const CONFIG_GENERATION: u64 = 0x15;
    pub const QUEUE_SELECT: u64 = 0x16;
    pub const QUEUE_SIZE: u64 = 0x18;
    pub const QUEUE_MSIX_VECTOR: u64 = 0x1a;
    pub const QUEUE_ENABLE: u64 = 0x1c;
    pub const QUEUE_NOTIFY_OFF: u64 = 0x1e;
    pub const QUEUE_DESC: u64 = 0x20;
    pub const QUEUE_DRIVER: u64 = 0x28;
    pub const QUEUE_DEVICE: u64 = 0x30;
    pub const LEN: u64 = 0x38;

    /// The size of the field at `offset`.
    pub const fn size(field: u64) -> usize {
        match field {
            DEVICE_STATUS | CONFIG_GENERATION => 1,
            CONFIG_MSIX_VECTOR | NUM_QUEUES | QUEUE_SELECT..QUEUE_DESC => 2,
            QUEUE_DESC.. => 8,
            _ => 4,
        }
    }
}

/// A virtio structure capability (4.1.4) as the device presents it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cap {
    /// Where it is in configuration space.
    pub at: u16,
    pub cap_len: u8,
    pub cfg_type: u8,
    pub bar: u8,
    pub offset: u32,
    pub length: u32,
    /// `notify_off_multiplier`, after a `NOTIFY_CFG` capability's.
    pub multiplier: u32,
}

/// The virtio structure capabilities of a function, in list order, whose
/// configuration space `read` gives a DW at a time.
#[expect(
    clippy::needless_collect,
    reason = "the list walk borrows `read`, which reads each capability's fields"
)]
pub fn caps<R: FnMut(u16) -> u32>(mut read: R) -> Vec<Cap> {
    let vendor: Vec<u16> = pcie_spec::caps(&mut read)
        .filter(|&(id, _)| id == CAP_VENDOR)
        .map(|(_, at)| at)
        .collect();
    vendor
        .into_iter()
        .map(|at| {
            let cfg_type = byte(&mut read, at + CAP_CFG_TYPE);
            Cap {
                at,
                cap_len: byte(&mut read, at + 2),
                cfg_type,
                bar: byte(&mut read, at + CAP_BAR),
                offset: read(at + CAP_OFFSET),
                length: read(at + CAP_LENGTH),
                multiplier: if cfg_type == NOTIFY_CFG {
                    read(at + CAP_NOTIFY_MULTIPLIER)
                } else {
                    0
                },
            }
        })
        .collect()
}

fn byte<R: FnMut(u16) -> u32>(read: &mut R, reg: u16) -> u8 {
    (read(reg & !3) >> (8 * (reg & 3))) as u8
}

/// The first structure of type `cfg_type`, the one a driver uses (4.1.4.1).
pub fn first(caps: &[Cap], cfg_type: u8) -> Option<Cap> {
    caps.iter().copied().find(|c| c.cfg_type == cfg_type)
}
