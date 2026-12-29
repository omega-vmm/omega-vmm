//! The MSI-X Capability, and the table it points to.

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
