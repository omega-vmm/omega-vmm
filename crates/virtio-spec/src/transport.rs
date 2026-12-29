//! The virtio PCI transport (virtio 1.4, 4.1): vendor capabilities that
//! point into a BAR, and the common configuration they point to.

use pci_spec::CAP_VENDOR;

/// Every virtio function's PCI Vendor ID (4.1.2.1).
pub const VENDOR_ID: u16 = 0x1af4;

/// The PCI Device ID of a function of virtio device type `device_type`,
/// a `VIRTIO_ID_*` (4.1.2.1).
pub const fn device_id(device_type: u32) -> u16 {
    0x1040 + device_type as u16
}

/// `cfg_type`: the common configuration.
pub const COMMON_CFG: u8 = 1;
/// `cfg_type`: the notifications.
pub const NOTIFY_CFG: u8 = 2;
/// `cfg_type`: the ISR status.
pub const ISR_CFG: u8 = 3;
/// `cfg_type`: the device-specific configuration.
pub const DEVICE_CFG: u8 = 4;
/// `cfg_type`: a window into the BARs from configuration space.
pub const PCI_CFG: u8 = 5;
/// Offset in a capability of `cfg_type`.
pub const CAP_CFG_TYPE: u16 = 3;
/// Offset in a capability of `bar`.
pub const CAP_BAR: u16 = 4;
/// Offset in a capability of `offset`, in the BAR.
pub const CAP_OFFSET: u16 = 8;
/// Offset in a capability of `length`.
pub const CAP_LENGTH: u16 = 12;
/// Offset in a `NOTIFY_CFG` capability of `notify_off_multiplier`.
pub const CAP_NOTIFY_MULTIPLIER: u16 = 16;
/// Offset in a `PCI_CFG` capability of `pci_cfg_data`.
pub const PCI_CFG_DATA: u16 = 16;
/// struct `virtio_pci_cap`'s length.
pub const CAP_LEN: u16 = 16;
/// struct `virtio_pci_notify_cap`'s length.
pub const NOTIFY_CAP_LEN: u16 = 20;
/// struct `virtio_pci_cfg_cap`'s length.
pub const PCI_CAP_LEN: u16 = 20;

/// `VIRTIO_MSI_NO_VECTOR`: no MSI-X vector.
pub const NO_VECTOR: u16 = 0xffff;
/// ISR status: a queue interrupt.
pub const ISR_QUEUE: u32 = 1;
/// ISR status: a configuration change.
pub const ISR_CONFIG: u32 = 2;

/// struct `virtio_pci_common_cfg`: each field's offset.
#[expect(missing_docs, reason = "each is the field of the same name")]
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
    /// `cap_len`.
    pub cap_len: u8,
    /// `cfg_type`, such as `COMMON_CFG`.
    pub cfg_type: u8,
    /// `bar`, the BAR the structure is in.
    pub bar: u8,
    /// `offset`, in the BAR.
    pub offset: u32,
    /// `length`.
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
    let vendor: Vec<u16> = pci_spec::caps(&mut read)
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
