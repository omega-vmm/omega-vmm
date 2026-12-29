//! The registers of a remapping unit, by offset, and their bits.

/// The size of the registers.
pub const SIZE: u64 = 0x1000;
pub(crate) const VER: u64 = 0x00;
pub(crate) const CAP: u64 = 0x08;
pub(crate) const ECAP: u64 = 0x10;
/// GCMD, and GSTS above it.
pub(crate) const GCMD: u64 = 0x18;
pub(crate) const RTADDR: u64 = 0x20;
pub(crate) const CCMD: u64 = 0x28;
/// FSTS is the upper half.
pub(crate) const FSTS: u64 = 0x30;
/// FECTL, and FEDATA above it.
pub(crate) const FECTL: u64 = 0x38;
/// FEADDR, and FEUADDR above it.
pub(crate) const FEADDR: u64 = 0x40;
pub(crate) const IQH: u64 = 0x80;
pub(crate) const IQT: u64 = 0x88;
pub(crate) const IQA: u64 = 0x90;
/// ICS is the upper half.
pub(crate) const ICS: u64 = 0x98;
/// IECTL, and IEDATA above it.
pub(crate) const IECTL: u64 = 0xa0;
/// IEADDR, and IEUADDR above it.
pub(crate) const IEADDR: u64 = 0xa8;
pub(crate) const IVA: u64 = 0x200;
pub(crate) const IOTLB: u64 = 0x208;
/// The fault recording register, which never records one.
pub(crate) const FRCD: u64 = 0x220;
pub(crate) const VERSION: u64 = 0x10;
/// The largest page-selective invalidation, 2^MAMV pages.
pub(crate) const MAMV: u64 = 18;
/// Caching Mode.
pub(crate) const CM: u64 = 1 << 7;

/// 16-bit domain IDs, 3- and 4-level tables, 48-bit
/// addresses, 2 MiB and 1 GiB pages, page-selective invalidation, one
/// fault recording register, and read and write draining.
pub(crate) const CAPABILITY: u64 = 6
    | 0b0110 << 8
    | 47 << 16
    | (FRCD / 16) << 24
    | 0b11 << 34
    | 1 << 39
    | MAMV << 48
    | 1 << 54
    | 1 << 55;
/// Coherent page walks, queued invalidation, Device-TLBs and pass-through.
pub(crate) const EXTENDED_CAPABILITY: u64 = 1 | 1 << 1 | 1 << 2 | 1 << 6 | (IVA / 16) << 8;
pub(crate) const ADDRESS_BITS: u32 = 48;
/// GCMD bits, and the GSTS bits that report them.
pub(crate) const TE: u32 = 1 << 31;
pub(crate) const SRTP: u32 = 1 << 30;
pub(crate) const QIE: u32 = 1 << 26;
pub(crate) const SIRTP: u32 = 1 << 24;
pub(crate) const CFI: u32 = 1 << 23;
/// FSTS: Invalidation Queue Error, and the bits a write clears.
pub(crate) const IQE: u32 = 1 << 4;
pub(crate) const FSTS_W1C: u32 = 0x71;
/// ICS: Invalidation Wait Descriptor Complete.
pub(crate) const IWC: u32 = 1;
/// The legacy queue's tail, a 128-bit descriptor index.
pub(crate) const QUEUE_TAIL: u64 = 0x7fff0;
/// CCMD and IOTLB: invalidate, and the granularity asked and done.
pub(crate) const ICC: u64 = 1 << 63;
pub(crate) const IVT: u64 = 1 << 63;
/// FECTL's and IECTL's Interrupt Mask and Interrupt Pending.
pub(crate) const IM: u32 = 1 << 31;
pub(crate) const IP: u32 = 1 << 30;
