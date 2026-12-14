//! PCI and PCI Express as the specifications define them: configuration
//! registers by byte offset, their bits, and the capabilities' layouts.

use std::fmt;

pub const ID: u16 = 0x00;
pub const COMMAND: u16 = 0x04;
pub const CLASS: u16 = 0x08;
pub const HEADER: u16 = 0x0c;
pub const BAR0: u16 = 0x10;
pub const BAR5: u16 = 0x24;
pub const SUBSYSTEM: u16 = 0x2c;
pub const ROM: u16 = 0x30;
pub const CAP_PTR: u16 = 0x34;
pub const INTERRUPT: u16 = 0x3c;
pub const EXT_CAPS: u16 = 0x100;

/// Type 1 (bridge) header registers.
pub const BUS_NUMBERS: u16 = 0x18;
pub const MEM_WINDOW: u16 = 0x20;
pub const PREF_WINDOW: u16 = 0x24;
pub const PREF_BASE_HI: u16 = 0x28;
pub const PREF_LIMIT_HI: u16 = 0x2c;
pub const BRIDGE_CONTROL: u16 = 0x3c;

pub const CMD_MEM: u32 = 1 << 1;
pub const CMD_BUS_MASTER: u32 = 1 << 2;
pub const STATUS_CAP_LIST: u32 = 1 << 20;
pub const HEADER_TYPE: u32 = 0x7f << 16;
pub const BRIDGE_SBR: u32 = 1 << 22;
pub const BAR_64: u32 = 0b100;

pub const CAP_MSI: u8 = 0x05;
pub const CAP_VENDOR: u8 = 0x09;
pub const CAP_PCIE: u8 = 0x10;
pub const CAP_MSIX: u8 = 0x11;
pub const EXT_CAP_ARI: u16 = 0x0e;
pub const EXT_CAP_SRIOV: u16 = 0x10;

/// The PCI Express Capability.
pub mod pcie {
    pub const DEVCAP: u16 = 0x04;
    pub const DEVCTL: u16 = 0x08;
    pub const LINKCAP: u16 = 0x0c;
    pub const LINKCTL: u16 = 0x10;
    pub const SLOTCAP: u16 = 0x14;
    pub const SLOTCTL: u16 = 0x18;
    pub const ROOTCTL: u16 = 0x1c;
    pub const DEVCAP2: u16 = 0x24;
    pub const DEVCTL2: u16 = 0x28;
    pub const LINKCAP2: u16 = 0x2c;
    pub const LINKCTL2: u16 = 0x30;
    pub const LEN: u16 = 0x3c;

    pub const LINK_ACTIVE: u32 = 1 << 29;
    pub const ARI_FORWARDING: u32 = 1 << 5;

    /// Slot Control, and in its upper half Slot Status.
    pub const SLOT_ABP: u32 = 1 << 0;
    pub const SLOT_PDC: u32 = 1 << 3;
    pub const SLOT_HPIE: u32 = 1 << 5;
    pub const SLOT_PDS: u32 = 1 << 6;
    pub const SLOT_DLLSC: u32 = 1 << 8;
    pub const SLOT_POWER_OFF: u32 = 1 << 10;
}

/// The MSI-X Capability, and the table it points to.
pub mod msix {
    pub const TABLE: u16 = 0x04;
    pub const PBA: u16 = 0x08;
    pub const LEN: u16 = 0x0c;

    pub const ENABLE: u32 = 1 << 31;
    pub const FUNCTION_MASK: u32 = 1 << 30;

    pub const ENTRY: usize = 16;
    /// The Vector Control word of an entry, and its mask bit.
    pub const ENTRY_CONTROL: usize = 12;
    pub const ENTRY_MASKED: u32 = 1;
}

/// The SR-IOV Extended Capability.
pub mod sriov {
    pub const CTRL: u16 = 0x08;
    pub const VFS: u16 = 0x0c;
    pub const NUM_VFS: u16 = 0x10;
    pub const ROUTING: u16 = 0x14;
    pub const VF_DEVICE: u16 = 0x18;
    pub const PAGE_SIZES: u16 = 0x1c;
    pub const PAGE_SIZE: u16 = 0x20;
    pub const VF_BAR0: u16 = 0x24;
    pub const LEN: u16 = 0x40;

    pub const VF_ENABLE: u32 = 1 << 0;
    pub const VF_MEM: u32 = 1 << 3;
}

/// The virtio PCI transport (virtio 1.4, 4.1): vendor capabilities that
/// point into a BAR, and the common configuration they point to.
pub mod virtio {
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
}

/// The capabilities of a function, as (id, offset), whose configuration
/// space `read` gives a DW at a time.
pub fn caps<F: FnMut(u16) -> u32>(mut read: F) -> impl Iterator<Item = (u8, u16)> {
    let mut ptr = if read(COMMAND) & STATUS_CAP_LIST != 0 {
        read(CAP_PTR) as u16 & 0xfc
    } else {
        0
    };
    // The list is in the 48 DWs after the header; anything longer loops.
    std::iter::from_fn(move || {
        if ptr < 0x40 {
            return None;
        }
        let at = ptr;
        let head = read(at);
        ptr = (head >> 8) as u16 & 0xfc;
        Some((head as u8, at))
    })
    .take(48)
}

pub fn find_cap<F: FnMut(u16) -> u32>(read: F, id: u8) -> Option<u16> {
    caps(read).find(|&(cap, _)| cap == id).map(|(_, at)| at)
}

/// A function's address: bus, then device and function as one byte, which
/// ARI reads as an 8-bit function number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bdf {
    pub bus: u8,
    pub devfn: u8,
}

impl Bdf {
    pub const fn new(bus: u8, dev: u8, func: u8) -> Self {
        Self {
            bus,
            devfn: dev << 3 | func & 7,
        }
    }

    pub const fn dev(self) -> u8 {
        self.devfn >> 3
    }

    pub const fn func(self) -> u8 {
        self.devfn & 7
    }

    /// The 16-bit Requester or Completer ID.
    pub fn id(self) -> u16 {
        u16::from(self.bus) << 8 | u16::from(self.devfn)
    }

    pub const fn from_id(id: u16) -> Self {
        Self {
            bus: (id >> 8) as u8,
            devfn: id as u8,
        }
    }
}

impl fmt::Display for Bdf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02x}:{:02x}.{}", self.bus, self.dev(), self.func())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bdf_ids() {
        let b = Bdf::new(0x12, 3, 5);
        assert_eq!(b.id(), 0x121d);
        assert_eq!(Bdf::from_id(0x121d), b);
        assert_eq!(b.to_string(), "12:03.5");
    }

    #[test]
    fn walks_capabilities() {
        let mut cfg = [0_u32; 64];
        cfg[1] = STATUS_CAP_LIST;
        cfg[13] = 0x40;
        cfg[16] = 0x50_00 | u32::from(CAP_PCIE);
        cfg[20] = 0x40_00 | u32::from(CAP_MSIX);
        let read = |reg: u16| cfg[usize::from(reg / 4)];
        assert_eq!(caps(read).count(), 48, "a loop ends");
        assert_eq!(find_cap(read, CAP_MSIX), Some(0x50));
        cfg[20] &= 0xff;
        let read = |reg: u16| cfg[usize::from(reg / 4)];
        assert_eq!(
            caps(read).collect::<Vec<_>>(),
            [(CAP_PCIE, 0x40), (CAP_MSIX, 0x50)]
        );
        assert_eq!(find_cap(read, CAP_VENDOR), None);
        cfg[1] = 0;
        assert_eq!(caps(|reg| cfg[usize::from(reg / 4)]).count(), 0);
    }
}
