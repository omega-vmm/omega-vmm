//! PCI and PCI Express as the specifications define them: configuration
//! registers by byte offset, their bits, and the capabilities' layouts.

#![deny(missing_docs)]

use std::fmt;

/// Vendor ID, and in its upper half Device ID.
pub const ID: u16 = 0x00;
/// Command, and in its upper half Status.
pub const COMMAND: u16 = 0x04;
/// Revision ID, and above it Class Code.
pub const CLASS: u16 = 0x08;
/// Cache Line Size, Latency Timer, Header Type and BIST.
pub const HEADER: u16 = 0x0c;
/// The first Base Address Register.
pub const BAR0: u16 = 0x10;
/// The last of a Type 0 header's Base Address Registers.
pub const BAR5: u16 = 0x24;
/// Subsystem Vendor ID, and in its upper half Subsystem ID.
pub const SUBSYSTEM: u16 = 0x2c;
/// Expansion ROM Base Address.
pub const ROM: u16 = 0x30;
/// Capabilities Pointer.
pub const CAP_PTR: u16 = 0x34;
/// Interrupt Line and Interrupt Pin.
pub const INTERRUPT: u16 = 0x3c;
/// The first extended capability.
pub const EXT_CAPS: u16 = 0x100;

/// A Type 1 header's Primary, Secondary and Subordinate Bus Numbers.
pub const BUS_NUMBERS: u16 = 0x18;
/// I/O Base and Limit, and in its upper half Secondary Status.
pub const SECONDARY_STATUS: u16 = 0x1c;
/// Memory Base, and in its upper half Memory Limit.
pub const MEM_WINDOW: u16 = 0x20;
/// Prefetchable Memory Base, and in its upper half Prefetchable Memory
/// Limit.
pub const PREF_WINDOW: u16 = 0x24;
/// Prefetchable Base Upper 32 Bits.
pub const PREF_BASE_HI: u16 = 0x28;
/// Prefetchable Limit Upper 32 Bits.
pub const PREF_LIMIT_HI: u16 = 0x2c;
/// Interrupt Line and Pin, and in its upper half Bridge Control.
pub const BRIDGE_CONTROL: u16 = 0x3c;

/// Command: Memory Space Enable.
pub const CMD_MEM: u32 = 1 << 1;
/// Command: Bus Master Enable.
pub const CMD_BUS_MASTER: u32 = 1 << 2;
/// Command: SERR# Enable.
pub const CMD_SERR: u32 = 1 << 8;
/// Status: Capabilities List.
pub const STATUS_CAP_LIST: u32 = 1 << 20;
/// Signaled Target Abort, in Status and in Secondary Status.
pub const STATUS_SIGNALED_TARGET_ABORT: u32 = 1 << 27;
/// Signaled System Error in Status; Received System Error in Secondary
/// Status.
pub const STATUS_SYSTEM_ERROR: u32 = 1 << 30;
/// Status or Secondary Status, in its register's upper half: Detected
/// Parity Error, a poisoned TLP received.
pub const STATUS_DETECTED_PARITY_ERROR: u32 = 1 << 31;
/// Bridge Control: SERR# Enable.
pub const BRIDGE_SERR: u32 = 1 << 17;
/// Header Type, without its Multi-Function Device bit.
pub const HEADER_TYPE: u32 = 0x7f << 16;
/// Header Type's Multi-Function Device bit.
pub const MULTI_FUNCTION: u32 = 1 << 23;
/// Bridge Control: Secondary Bus Reset.
pub const BRIDGE_SBR: u32 = 1 << 22;
/// A BAR's Memory Space Indicator: set for I/O space.
pub const BAR_IO: u32 = 0b1;
/// A memory BAR's Type: 64-bit.
pub const BAR_64: u32 = 0b100;

/// Capability ID: MSI.
pub const CAP_MSI: u8 = 0x05;
/// Capability ID: Vendor Specific.
pub const CAP_VENDOR: u8 = 0x09;
/// Capability ID: PCI Express.
pub const CAP_PCIE: u8 = 0x10;
/// Capability ID: MSI-X.
pub const CAP_MSIX: u8 = 0x11;
/// Extended Capability ID: Advanced Error Reporting.
pub const EXT_CAP_AER: u16 = 0x01;
/// Extended Capability ID: Access Control Services.
pub const EXT_CAP_ACS: u16 = 0x0d;
/// Extended Capability ID: Alternative Routing-ID Interpretation.
pub const EXT_CAP_ARI: u16 = 0x0e;
/// Extended Capability ID: Address Translation Services.
pub const EXT_CAP_ATS: u16 = 0x0f;
/// Extended Capability ID: Single Root I/O Virtualization.
pub const EXT_CAP_SRIOV: u16 = 0x10;
/// Extended Capability ID: VF Resizable BAR.
pub const EXT_CAP_VF_REBAR: u16 = 0x24;

/// The PCI Express Capability.
pub mod pcie {
    /// Device Capabilities.
    pub const DEVCAP: u16 = 0x04;
    /// Device Control, and in its upper half Device Status.
    pub const DEVCTL: u16 = 0x08;
    /// Link Capabilities.
    pub const LINKCAP: u16 = 0x0c;
    /// Link Control, and in its upper half Link Status.
    pub const LINKCTL: u16 = 0x10;
    /// Slot Capabilities.
    pub const SLOTCAP: u16 = 0x14;
    /// Slot Control, and in its upper half Slot Status.
    pub const SLOTCTL: u16 = 0x18;
    /// Root Control, and in its upper half Root Capabilities.
    pub const ROOTCTL: u16 = 0x1c;
    /// Device Capabilities 2.
    pub const DEVCAP2: u16 = 0x24;
    /// Device Control 2, and in its upper half Device Status 2.
    pub const DEVCTL2: u16 = 0x28;
    /// Link Capabilities 2.
    pub const LINKCAP2: u16 = 0x2c;
    /// Link Control 2, and in its upper half Link Status 2.
    pub const LINKCTL2: u16 = 0x30;
    /// The capability's length.
    pub const LEN: u16 = 0x3c;

    /// Link Status: Data Link Layer Link Active.
    pub const LINK_ACTIVE: u32 = 1 << 29;
    /// Link Capabilities: Surprise Down Error Reporting Capable.
    pub const SURPRISE_DOWN_REPORTING: u32 = 1 << 19;
    /// Device Control 2: ARI Forwarding Enable.
    pub const ARI_FORWARDING: u32 = 1 << 5;

    /// Device Control: Correctable Error Reporting Enable; `DETECTED_SHIFT`
    /// up, in Device Status, Correctable Error Detected.
    pub const COR_ERR: u32 = 1 << 0;
    /// Non-Fatal Error Reporting Enable, as `COR_ERR`.
    pub const NONFATAL_ERR: u32 = 1 << 1;
    /// Fatal Error Reporting Enable, as `COR_ERR`.
    pub const FATAL_ERR: u32 = 1 << 2;
    /// From an error's Reporting Enable to its Detected bit.
    pub const DETECTED_SHIFT: u32 = 16;
    /// Device Status: Unsupported Request Detected.
    pub const UR_DETECTED: u32 = 1 << 19;

    /// The bits of Slot Control, and in its upper half Slot Status:
    /// Attention Button Pressed Enable, and Attention Button Pressed.
    pub const SLOT_ABP: u32 = 1 << 0;
    /// Presence Detect Changed Enable, and Presence Detect Changed.
    pub const SLOT_PDC: u32 = 1 << 3;
    /// Hot-Plug Interrupt Enable.
    pub const SLOT_HPIE: u32 = 1 << 5;
    /// Presence Detect State, in Slot Status.
    pub const SLOT_PDS: u32 = 1 << 6;
    /// Data Link Layer State Changed, in Slot Status.
    pub const SLOT_DLLSC: u32 = 1 << 8;
    /// Power Controller Control: set for off.
    pub const SLOT_POWER_OFF: u32 = 1 << 10;
    /// Data Link Layer State Changed Enable, in Slot Control.
    pub const SLOT_DLLSCE: u32 = 1 << 12;
}

/// The MSI Capability: its Message Control bits, in its first DW.
pub mod msi {
    /// MSI Enable.
    pub const ENABLE: u32 = 1 << 16;
    /// Multiple Message Enable: log2 of the vectors software allocated.
    pub const MME_SHIFT: u32 = 20;
    /// 64 Bit Address Capable.
    pub const ADDR_64: u32 = 1 << 23;
    /// Per-Vector Masking Capable.
    pub const MASKABLE: u32 = 1 << 24;
}

/// The MSI-X Capability, and the table it points to.
pub mod msix {
    /// Table Offset and Table BIR.
    pub const TABLE: u16 = 0x04;
    /// PBA Offset and PBA BIR.
    pub const PBA: u16 = 0x08;
    /// The capability's length.
    pub const LEN: u16 = 0x0c;

    /// Message Control, in the first DW: MSI-X Enable.
    pub const ENABLE: u32 = 1 << 31;
    /// Message Control, in the first DW: Function Mask.
    pub const FUNCTION_MASK: u32 = 1 << 30;

    /// The vectors a function has, from the capability's first DW: its
    /// Table Size field plus one.
    pub const fn table_size(dw: u32) -> u32 {
        (dw >> 16 & 0x7ff) + 1
    }

    /// A table entry's length.
    pub const ENTRY: usize = 16;
    /// The Vector Control word of an entry.
    pub const ENTRY_CONTROL: usize = 12;
    /// Vector Control: Mask Bit.
    pub const ENTRY_MASKED: u32 = 1;
}

/// The Advanced Error Reporting Extended Capability.
pub mod aer {
    use std::fmt;
    use std::str::FromStr;

    /// Uncorrectable Error Status.
    pub const UNCOR_STATUS: u16 = 0x04;
    /// Uncorrectable Error Mask.
    pub const UNCOR_MASK: u16 = 0x08;
    /// Uncorrectable Error Severity.
    pub const UNCOR_SEVERITY: u16 = 0x0c;
    /// Correctable Error Status.
    pub const COR_STATUS: u16 = 0x10;
    /// Correctable Error Mask.
    pub const COR_MASK: u16 = 0x14;
    /// Advanced Error Capabilities and Control: the First Error Pointer.
    pub const CAP_CTRL: u16 = 0x18;
    /// The header of the TLP of the error the First Error Pointer points
    /// to, 4 DWs.
    pub const HEADER_LOG: u16 = 0x1c;
    /// Root Error Command.
    pub const ROOT_COMMAND: u16 = 0x2c;
    /// Root Error Status.
    pub const ROOT_STATUS: u16 = 0x30;
    /// The first `ERR_COR`'s Requester ID, and in the upper half the first
    /// `ERR_FATAL`'s or `ERR_NONFATAL`'s.
    pub const SOURCE_ID: u16 = 0x34;
    /// The capability's length without the root port registers.
    pub const LEN: u16 = 0x2c;
    /// The capability's length with the root port registers.
    pub const ROOT_LEN: u16 = 0x38;

    /// Root Error Status: `ERR_COR` Received.
    pub const ROOT_COR: u32 = 1 << 0;
    /// Root Error Status: Multiple `ERR_COR` Received.
    pub const ROOT_MULTIPLE_COR: u32 = 1 << 1;
    /// Root Error Status: `ERR_FATAL`/`NONFATAL` Received.
    pub const ROOT_UNCOR: u32 = 1 << 2;
    /// Root Error Status: Multiple `ERR_FATAL`/`NONFATAL` Received.
    pub const ROOT_MULTIPLE_UNCOR: u32 = 1 << 3;
    /// Root Error Status: First Uncorrectable Fatal.
    pub const ROOT_FIRST_FATAL: u32 = 1 << 4;
    /// Root Error Status: Non-Fatal Error Messages Received.
    pub const ROOT_NONFATAL: u32 = 1 << 5;
    /// Root Error Status: Fatal Error Messages Received.
    pub const ROOT_FATAL: u32 = 1 << 6;

    /// The bits of Uncorrectable Error Status, and of its Mask and
    /// Severity (PCI Express Base 7.8.4.2).
    #[expect(missing_docs, reason = "each is the error the specification names")]
    pub mod uncor {
        pub const DATA_LINK_PROTOCOL_ERROR: u32 = 1 << 4;
        pub const SURPRISE_DOWN_ERROR: u32 = 1 << 5;
        pub const POISONED_TLP_RECEIVED: u32 = 1 << 12;
        pub const FLOW_CONTROL_PROTOCOL_ERROR: u32 = 1 << 13;
        pub const COMPLETION_TIMEOUT: u32 = 1 << 14;
        pub const COMPLETER_ABORT: u32 = 1 << 15;
        pub const UNEXPECTED_COMPLETION: u32 = 1 << 16;
        pub const RECEIVER_OVERFLOW: u32 = 1 << 17;
        pub const MALFORMED_TLP: u32 = 1 << 18;
        pub const ECRC_ERROR: u32 = 1 << 19;
        pub const UNSUPPORTED_REQUEST_ERROR: u32 = 1 << 20;
        pub const ACS_VIOLATION: u32 = 1 << 21;
        pub const UNCORRECTABLE_INTERNAL_ERROR: u32 = 1 << 22;
        pub const MC_BLOCKED_TLP: u32 = 1 << 23;
        pub const ATOMICOP_EGRESS_BLOCKED: u32 = 1 << 24;
        pub const TLP_PREFIX_BLOCKED_ERROR: u32 = 1 << 25;
    }

    /// The bits of Correctable Error Status, and of its Mask (PCI Express
    /// Base 7.8.4.5).
    #[expect(missing_docs, reason = "each is the error the specification names")]
    pub mod cor {
        pub const RECEIVER_ERROR: u32 = 1 << 0;
        pub const BAD_TLP: u32 = 1 << 6;
        pub const BAD_DLLP: u32 = 1 << 7;
        pub const REPLAY_NUM_ROLLOVER: u32 = 1 << 8;
        pub const REPLAY_TIMER_TIMEOUT: u32 = 1 << 12;
        pub const ADVISORY_NON_FATAL_ERROR: u32 = 1 << 13;
        pub const CORRECTED_INTERNAL_ERROR: u32 = 1 << 14;
        pub const HEADER_LOG_OVERFLOW: u32 = 1 << 15;
    }

    /// The severity of an error, which each Error Message is for (PCI
    /// Express Base 6.2.2).
    #[expect(missing_docs, reason = "each is the severity the specification names")]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Severity {
        Correctable,
        NonFatal,
        Fatal,
    }

    /// An error a port can detect: one of the bits of Correctable or
    /// Uncorrectable Error Status. Written as its name in lower case, with
    /// hyphens: `bad-tlp`.
    #[expect(missing_docs, reason = "each is the error the specification names")]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Error {
        ReceiverError,
        BadTlp,
        BadDllp,
        ReplayNumRollover,
        ReplayTimerTimeout,
        CorrectedInternalError,
        DataLinkProtocolError,
        SurpriseDownError,
        PoisonedTlpReceived,
        FlowControlProtocolError,
        CompletionTimeout,
        CompleterAbort,
        UnexpectedCompletion,
        ReceiverOverflow,
        MalformedTlp,
        UnsupportedRequestError,
        AcsViolation,
        UncorrectableInternalError,
    }

    impl Error {
        /// Each, in order.
        pub const ALL: [Self; 18] = [
            Self::ReceiverError,
            Self::BadTlp,
            Self::BadDllp,
            Self::ReplayNumRollover,
            Self::ReplayTimerTimeout,
            Self::CorrectedInternalError,
            Self::DataLinkProtocolError,
            Self::SurpriseDownError,
            Self::PoisonedTlpReceived,
            Self::FlowControlProtocolError,
            Self::CompletionTimeout,
            Self::CompleterAbort,
            Self::UnexpectedCompletion,
            Self::ReceiverOverflow,
            Self::MalformedTlp,
            Self::UnsupportedRequestError,
            Self::AcsViolation,
            Self::UncorrectableInternalError,
        ];

        /// As it is written.
        pub const fn name(self) -> &'static str {
            match self {
                Self::ReceiverError => "receiver-error",
                Self::BadTlp => "bad-tlp",
                Self::BadDllp => "bad-dllp",
                Self::ReplayNumRollover => "replay-num-rollover",
                Self::ReplayTimerTimeout => "replay-timer-timeout",
                Self::CorrectedInternalError => "corrected-internal-error",
                Self::DataLinkProtocolError => "data-link-protocol-error",
                Self::SurpriseDownError => "surprise-down-error",
                Self::PoisonedTlpReceived => "poisoned-tlp-received",
                Self::FlowControlProtocolError => "flow-control-protocol-error",
                Self::CompletionTimeout => "completion-timeout",
                Self::CompleterAbort => "completer-abort",
                Self::UnexpectedCompletion => "unexpected-completion",
                Self::ReceiverOverflow => "receiver-overflow",
                Self::MalformedTlp => "malformed-tlp",
                Self::UnsupportedRequestError => "unsupported-request-error",
                Self::AcsViolation => "acs-violation",
                Self::UncorrectableInternalError => "uncorrectable-internal-error",
            }
        }
    }

    impl fmt::Display for Error {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.name())
        }
    }

    impl FromStr for Error {
        type Err = UnknownError;

        fn from_str(s: &str) -> Result<Self, UnknownError> {
            let mut all = Self::ALL.into_iter();
            all.find(|e| e.name() == s).ok_or(UnknownError)
        }
    }

    /// No [`Error`] has the name.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct UnknownError;

    impl fmt::Display for UnknownError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("no error a port detects")
        }
    }

    impl std::error::Error for UnknownError {}
}

/// The ACS Extended Capability: ACS Capability, and in its upper half ACS
/// Control.
pub mod acs {
    /// ACS Capability, and in its upper half ACS Control.
    pub const CAP: u16 = 0x04;
    /// The capability's length, without an Egress Control Vector.
    pub const LEN: u16 = 0x08;

    /// ACS Source Validation.
    pub const SOURCE_VALIDATION: u32 = 1 << 0;
    /// ACS Translation Blocking.
    pub const TRANSLATION_BLOCKING: u32 = 1 << 1;
    /// ACS P2P Request Redirect.
    pub const P2P_REQUEST_REDIRECT: u32 = 1 << 2;
    /// ACS P2P Completion Redirect.
    pub const P2P_COMPLETION_REDIRECT: u32 = 1 << 3;
    /// ACS Upstream Forwarding.
    pub const UPSTREAM_FORWARDING: u32 = 1 << 4;
    /// ACS Direct Translated P2P.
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

/// The ATS Extended Capability.
pub mod ats {
    /// ATS Capability, and in its upper half ATS Control.
    pub const CAP: u16 = 0x04;
    /// The capability's length.
    pub const LEN: u16 = 0x08;

    /// ATS Capability: Invalidate Queue Depth.
    pub const INVALIDATE_QUEUE_DEPTH: u32 = 0x1f;
    /// ATS Capability: Page Aligned Request.
    pub const PAGE_ALIGNED_REQUEST: u32 = 1 << 5;
    /// ATS Control: Smallest Translation Unit.
    pub const STU: u32 = 0x1f << 16;
    /// ATS Control: Enable.
    pub const ENABLE: u32 = 1 << 31;
}

/// The SR-IOV Extended Capability.
pub mod sriov {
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

/// The offset of the first capability with ID `id`.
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

/// The offset of the first extended capability with ID `id`.
pub fn find_ext_cap<F: FnMut(u16) -> u32>(read: F, id: u16) -> Option<u16> {
    ext_caps(read).find(|&(cap, _)| cap == id).map(|(_, at)| at)
}

/// A function's address: bus, then device and function as one byte, which
/// ARI reads as an 8-bit function number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bdf {
    /// Bus number.
    pub bus: u8,
    /// Device number in bits 7:3, function number in bits 2:0.
    pub devfn: u8,
}

impl Bdf {
    /// Bus `bus`, device `dev`, function `func`.
    pub const fn new(bus: u8, dev: u8, func: u8) -> Self {
        Self {
            bus,
            devfn: dev << 3 | func & 7,
        }
    }

    /// Device number.
    pub const fn dev(self) -> u8 {
        self.devfn >> 3
    }

    /// Function number, without ARI.
    pub const fn func(self) -> u8 {
        self.devfn & 7
    }

    /// The 16-bit Requester or Completer ID.
    pub fn id(self) -> u16 {
        u16::from(self.bus) << 8 | u16::from(self.devfn)
    }

    /// The function a Requester or Completer ID names.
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
