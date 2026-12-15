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
/// I/O Base and Limit, and in its upper half Secondary Status.
pub const SECONDARY_STATUS: u16 = 0x1c;
pub const MEM_WINDOW: u16 = 0x20;
pub const PREF_WINDOW: u16 = 0x24;
pub const PREF_BASE_HI: u16 = 0x28;
pub const PREF_LIMIT_HI: u16 = 0x2c;
pub const BRIDGE_CONTROL: u16 = 0x3c;

pub const CMD_MEM: u32 = 1 << 1;
pub const CMD_BUS_MASTER: u32 = 1 << 2;
pub const CMD_SERR: u32 = 1 << 8;
pub const STATUS_CAP_LIST: u32 = 1 << 20;
/// Signaled Target Abort, in Status and in Secondary Status.
pub const STATUS_SIGNALED_TARGET_ABORT: u32 = 1 << 27;
/// Signaled System Error in Status; Received System Error in Secondary
/// Status.
pub const STATUS_SYSTEM_ERROR: u32 = 1 << 30;
pub const BRIDGE_SERR: u32 = 1 << 17;
pub const HEADER_TYPE: u32 = 0x7f << 16;
pub const BRIDGE_SBR: u32 = 1 << 22;
pub const BAR_IO: u32 = 0b1;
pub const BAR_64: u32 = 0b100;

pub const CAP_MSI: u8 = 0x05;
pub const CAP_VENDOR: u8 = 0x09;
pub const CAP_PCIE: u8 = 0x10;
pub const CAP_MSIX: u8 = 0x11;
pub const EXT_CAP_AER: u16 = 0x01;
pub const EXT_CAP_ACS: u16 = 0x0d;
pub const EXT_CAP_ARI: u16 = 0x0e;
pub const EXT_CAP_ATS: u16 = 0x0f;
pub const EXT_CAP_SRIOV: u16 = 0x10;
pub const EXT_CAP_VF_REBAR: u16 = 0x24;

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
    pub const SURPRISE_DOWN_REPORTING: u32 = 1 << 19;
    pub const ARI_FORWARDING: u32 = 1 << 5;

    /// Device Control's Correctable, Non-Fatal and Fatal Error Reporting
    /// Enables; in Device Status, the same errors Detected, then
    /// Unsupported Request Detected.
    pub const COR_ERR: u32 = 1 << 0;
    pub const NONFATAL_ERR: u32 = 1 << 1;
    pub const FATAL_ERR: u32 = 1 << 2;
    pub const DETECTED_SHIFT: u32 = 16;
    pub const UR_DETECTED: u32 = 1 << 19;

    /// Slot Control, and in its upper half Slot Status.
    pub const SLOT_ABP: u32 = 1 << 0;
    pub const SLOT_PDC: u32 = 1 << 3;
    pub const SLOT_HPIE: u32 = 1 << 5;
    pub const SLOT_PDS: u32 = 1 << 6;
    pub const SLOT_DLLSC: u32 = 1 << 8;
    pub const SLOT_POWER_OFF: u32 = 1 << 10;
}

/// The MSI Capability: its Message Control bits, in its first DW.
pub mod msi {
    pub const ENABLE: u32 = 1 << 16;
    /// Multiple Message Enable: log2 of the vectors software allocated.
    pub const MME_SHIFT: u32 = 20;
    pub const ADDR_64: u32 = 1 << 23;
    pub const MASKABLE: u32 = 1 << 24;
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

/// The Advanced Error Reporting Extended Capability.
pub mod aer {
    pub const UNCOR_STATUS: u16 = 0x04;
    pub const UNCOR_MASK: u16 = 0x08;
    pub const UNCOR_SEVERITY: u16 = 0x0c;
    pub const COR_STATUS: u16 = 0x10;
    pub const COR_MASK: u16 = 0x14;
    /// Advanced Error Capabilities and Control: the First Error Pointer.
    pub const CAP_CTRL: u16 = 0x18;
    /// The header of the TLP of the error the First Error Pointer points
    /// to, 4 DWs.
    pub const HEADER_LOG: u16 = 0x1c;
    pub const ROOT_COMMAND: u16 = 0x2c;
    pub const ROOT_STATUS: u16 = 0x30;
    /// The first `ERR_COR`'s Requester ID, and in the upper half the first
    /// `ERR_FATAL`'s or `ERR_NONFATAL`'s.
    pub const SOURCE_ID: u16 = 0x34;
    /// Without the root port registers.
    pub const LEN: u16 = 0x2c;
    pub const ROOT_LEN: u16 = 0x38;

    /// Root Error Status.
    pub const ROOT_COR: u32 = 1 << 0;
    pub const ROOT_MULTIPLE_COR: u32 = 1 << 1;
    pub const ROOT_UNCOR: u32 = 1 << 2;
    pub const ROOT_MULTIPLE_UNCOR: u32 = 1 << 3;
    pub const ROOT_FIRST_FATAL: u32 = 1 << 4;
    pub const ROOT_NONFATAL: u32 = 1 << 5;
    pub const ROOT_FATAL: u32 = 1 << 6;
}

/// The ACS Extended Capability: ACS Capability, and in its upper half ACS
/// Control.
pub mod acs {
    pub const CAP: u16 = 0x04;
    pub const LEN: u16 = 0x08;

    /// ACS Capability, and in its upper half the same bits of ACS Control.
    pub const SOURCE_VALIDATION: u32 = 1 << 0;
    pub const TRANSLATION_BLOCKING: u32 = 1 << 1;
    pub const P2P_REQUEST_REDIRECT: u32 = 1 << 2;
    pub const P2P_COMPLETION_REDIRECT: u32 = 1 << 3;
    pub const UPSTREAM_FORWARDING: u32 = 1 << 4;
    pub const DIRECT_TRANSLATED_P2P: u32 = 1 << 6;
    /// What a Switch Downstream Port must implement, or a Root Port with
    /// peer-to-peer traffic and ATS.
    pub const PORT: u32 = SOURCE_VALIDATION
        | TRANSLATION_BLOCKING
        | P2P_REQUEST_REDIRECT
        | P2P_COMPLETION_REDIRECT
        | UPSTREAM_FORWARDING
        | DIRECT_TRANSLATED_P2P;
}

/// The ATS Extended Capability: ATS Capability, and in its upper half ATS
/// Control.
pub mod ats {
    pub const CAP: u16 = 0x04;
    pub const LEN: u16 = 0x08;

    pub const INVALIDATE_QUEUE_DEPTH: u32 = 0x1f;
    pub const PAGE_ALIGNED_REQUEST: u32 = 1 << 5;
    /// Smallest Translation Unit, in ATS Control.
    pub const STU: u32 = 0x1f << 16;
    pub const ENABLE: u32 = 1 << 31;
}

/// The SR-IOV Extended Capability.
pub mod sriov {
    pub const CAPS: u16 = 0x04;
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

/// The extended capabilities of a PCI Express function, as (id, offset).
pub fn ext_caps<F: FnMut(u16) -> u32>(mut read: F) -> impl Iterator<Item = (u16, u16)> {
    let mut ptr = EXT_CAPS;
    // The list is in the 960 DWs after the first; anything longer loops.
    std::iter::from_fn(move || {
        if ptr < EXT_CAPS {
            return None;
        }
        let at = ptr;
        let head = read(at);
        if head == 0 || head == !0 {
            return None;
        }
        ptr = (head >> 20) as u16 & 0xffc;
        Some((head as u16, at))
    })
    .take(960)
}

pub fn find_ext_cap<F: FnMut(u16) -> u32>(read: F, id: u16) -> Option<u16> {
    ext_caps(read).find(|&(cap, _)| cap == id).map(|(_, at)| at)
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
