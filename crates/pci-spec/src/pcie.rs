//! The PCI Express Capability.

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
/// Device Capabilities: Max Payload Size Supported, 512 bytes.
pub const MPSS_512: u32 = 0b010;

/// The capability's length.
pub const LEN: u16 = 0x3c;

/// Link Status: Data Link Layer Link Active.
pub const LINK_ACTIVE: u32 = 1 << 29;
/// Link Capabilities: Surprise Down Error Reporting Capable.
pub const SURPRISE_DOWN_REPORTING: u32 = 1 << 19;
/// Device Control 2: ARI Forwarding Enable.
pub const ARI_FORWARDING: u32 = 1 << 5;

/// Device Control: Initiate Function Level Reset.
pub const INITIATE_FLR: u32 = 1 << 15;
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
/// Power Indicator Control.
pub const SLOT_POWER_INDICATOR: u32 = 3 << 8;
/// The power indicator blinks.
pub const SLOT_POWER_BLINK: u32 = 2 << 8;
/// Power Controller Control: set for off.
pub const SLOT_POWER_OFF: u32 = 1 << 10;
/// Data Link Layer State Changed Enable, in Slot Control.
pub const SLOT_DLLSCE: u32 = 1 << 12;
