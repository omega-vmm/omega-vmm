//! Configuration registers and their bits, and the capabilities' IDs.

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
/// A memory BAR's Prefetchable bit.
pub const BAR_PREFETCHABLE: u32 = 0b1000;
/// Capability ID: Power Management.
pub const CAP_PM: u8 = 0x01;
/// Capability ID: MSI.
pub const CAP_MSI: u8 = 0x05;
/// Capability ID: Vendor Specific.
pub const CAP_VENDOR: u8 = 0x09;
/// Capability ID: PCI Express.
pub const CAP_PCIE: u8 = 0x10;
/// Capability ID: MSI-X.
pub const CAP_MSIX: u8 = 0x11;
/// Capability ID: Advanced Features.
pub const CAP_AF: u8 = 0x13;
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
/// Extended Capability ID: Resizable BAR.
pub const EXT_CAP_REBAR: u16 = 0x15;
/// Extended Capability ID: VF Resizable BAR.
pub const EXT_CAP_VF_REBAR: u16 = 0x24;
