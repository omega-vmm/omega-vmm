//! Transaction Layer Packets (PCI Express Base 6.0, chapter 2), as DWs:
//! the requests the root complex and a device make, and their completions.

use pci_spec::Bdf;
use pci_spec::aer::Severity;
use pci_spec::ats::{self, Translation};
use std::fmt;
use std::ops::Range;

/// A request from the root complex.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// A Type 0 Configuration Read.
    CfgRd {
        /// The function.
        bdf: Bdf,
        /// The register's byte offset.
        reg: u16,
        /// Its byte enables.
        be: u8,
    },
    /// A Type 0 Configuration Write.
    CfgWr {
        /// The function.
        bdf: Bdf,
        /// The register's byte offset.
        reg: u16,
        /// Its byte enables.
        be: u8,
        /// The DW as software sees it, byte 0 lowest.
        data: u32,
    },
    /// A Memory Read.
    MemRd {
        /// The address of its first DW.
        addr: u64,
        /// Its Length, in DWs.
        len: u16,
        /// The First DW Byte Enables.
        first_be: u8,
        /// The Last DW Byte Enables, 0 for one DW.
        last_be: u8,
    },
    /// A Memory Write.
    MemWr {
        /// The address of its first DW.
        addr: u64,
        /// The First DW Byte Enables.
        first_be: u8,
        /// The Last DW Byte Enables, 0 for one DW.
        last_be: u8,
        /// Each DW as software sees it, byte 0 lowest.
        data: Vec<u32>,
    },
    /// An Invalidate Request: `device` must drop the translations it
    /// caches of the `size` bytes at `addr`, then send an Invalidate
    /// Completion with `itag`.
    Invalidate {
        /// The function whose translations it invalidates.
        device: Bdf,
        /// The `ITag`.
        itag: u8,
        /// The untranslated address of the range.
        addr: u64,
        /// The size of the range, a power of 2 of at least 4 KiB.
        size: u64,
    },
}

/// Fmt: a 4-DW header.
pub const FMT_4DW: u32 = 0b001;
/// Fmt: with data.
pub const FMT_DATA: u32 = 0b010;
/// Fmt: a TLP Prefix.
pub const FMT_PREFIX: u32 = 0b100;

/// Type: a Memory Read or Write.
pub const TYPE_MEM: u32 = 0b00000;
/// Type: a locked Memory Read.
pub const TYPE_MEM_LOCKED: u32 = 0b00001;
/// Type: an I/O Read or Write.
pub const TYPE_IO: u32 = 0b00010;
/// Type: a Type 0 Configuration Read or Write.
pub const TYPE_CFG0: u32 = 0b00100;
/// Type: a Type 1 Configuration Read or Write.
pub const TYPE_CFG1: u32 = 0b00101;
/// Type: a Completion.
pub const TYPE_CPL: u32 = 0b01010;
/// Type: a `FetchAdd` `AtomicOp`.
pub const TYPE_FETCH_ADD: u32 = 0b01100;
/// Type: a `Swap` `AtomicOp`.
pub const TYPE_SWAP: u32 = 0b01101;
/// Type: a `CAS` `AtomicOp`.
pub const TYPE_CAS: u32 = 0b01110;
/// Type: a Deferrable Memory Write.
pub const TYPE_DEFERRABLE_MEM: u32 = 0b11011;
/// Type: a Message, its routing in bits 2:0.
pub const TYPE_MSG: u32 = 0b10000;
/// A Message's routing: to the Root Complex.
pub const ROUTE_TO_ROOT: u32 = 0b000;
/// A Message's routing: by ID.
pub const ROUTE_BY_ID: u32 = 0b010;
/// Type: a Message routed to the Root Complex.
pub const TYPE_MSG_ROOT: u32 = TYPE_MSG | ROUTE_TO_ROOT;
/// Type: a Message routed by ID.
pub const TYPE_MSG_ID: u32 = TYPE_MSG | ROUTE_BY_ID;
/// Message Code: Invalidate Request.
pub const INVALIDATE_REQUEST: u8 = 0x01;
/// Message Code: Invalidate Completion.
pub const INVALIDATE_COMPLETION: u8 = 0x02;
/// Message Code: `ERR_COR`.
pub const ERR_COR: u8 = 0x30;
/// Message Code: `ERR_NONFATAL`.
pub const ERR_NONFATAL: u8 = 0x31;
/// Message Code: `ERR_FATAL`.
pub const ERR_FATAL: u8 = 0x33;
/// Address Type, in DW0 bits 11:10: a Translation Request.
pub const AT_TRANSLATION_REQUEST: u32 = 0b01;
/// Address Type: translated.
pub const AT_TRANSLATED: u32 = 0b10;
/// No Write, in a Translation Request's address bit 0.
const NW: u32 = 1;

/// Read Completion Boundary of the Root Complex.
const RCB: u64 = 64;

/// The fields of DW0, with which every TLP's header starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dw0 {
    /// The Fmt: `FMT_4DW`, `FMT_DATA` and `FMT_PREFIX`.
    pub fmt: u32,
    /// The Type.
    pub ty: u32,
    /// The Traffic Class.
    pub tc: u8,
    /// The Attributes: ID-Based Ordering, Relaxed Ordering and No Snoop,
    /// from bit 2.
    pub attr: u8,
    /// Poisoned: EP is set.
    pub poisoned: bool,
    /// The Address Type.
    pub at: u32,
    /// The Length field, in DWs: 0 for 1024.
    pub length: u16,
}

impl Dw0 {
    /// The fields of `dw0`.
    pub const fn decode(dw0: u32) -> Self {
        Self {
            fmt: dw0 >> 29,
            ty: dw0 >> 24 & 0x1f,
            tc: (dw0 >> 20 & 7) as u8,
            attr: (dw0 >> 12 & 3 | (dw0 >> 18 & 1) << 2) as u8,
            poisoned: dw0 >> 14 & 1 != 0,
            at: dw0 >> 10 & 3,
            length: (dw0 & 0x3ff) as u16,
        }
    }

    /// The DW.
    pub const fn encode(&self) -> u32 {
        (self.fmt & 7) << 29
            | (self.ty & 0x1f) << 24
            | (self.tc as u32 & 7) << 20
            | (self.attr as u32 >> 2 & 1) << 18
            | (self.attr as u32 & 3) << 12
            | (self.poisoned as u32) << 14
            | (self.at & 3) << 10
            | self.length as u32 & 0x3ff
    }

    /// The DWs the Length counts: 1 to 1024.
    pub const fn dws(&self) -> usize {
        match self.length & 0x3ff {
            0 => 1024,
            n => n as usize,
        }
    }

    /// The header's DWs: 3 or 4.
    pub const fn header_dws(&self) -> usize {
        if self.fmt & FMT_4DW != 0 { 4 } else { 3 }
    }

    /// Whether data follows the header.
    pub const fn has_data(&self) -> bool {
        self.fmt & FMT_DATA != 0
    }
}

/// The first two DWs of a request's or a message's header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// DW0.
    pub dw0: Dw0,
    /// The Requester ID.
    pub requester: Bdf,
    /// The Tag.
    pub tag: u8,
    /// A request's Last DW Byte Enables in bits 7:4 and First DW Byte
    /// Enables in bits 3:0, or a message's Message Code.
    pub be: u8,
}

impl Header {
    /// The fields of `dw0` and `dw1`.
    pub const fn decode(dw0: u32, dw1: u32) -> Self {
        Self {
            dw0: Dw0::decode(dw0),
            requester: Bdf::from_id((dw1 >> 16) as u16),
            tag: (dw1 >> 8) as u8,
            be: dw1 as u8,
        }
    }

    /// The DWs.
    pub fn encode(&self) -> [u32; 2] {
        [
            self.dw0.encode(),
            u32::from(self.requester.id()) << 16 | u32::from(self.tag) << 8 | u32::from(self.be),
        ]
    }

    /// The First DW Byte Enables.
    pub const fn first_be(&self) -> u8 {
        self.be & 0xf
    }

    /// The Last DW Byte Enables.
    pub const fn last_be(&self) -> u8 {
        self.be >> 4
    }

    /// A message's Message Code.
    pub const fn code(&self) -> u8 {
        self.be
    }
}

/// The byte enables of a request's header: `first` in bits 3:0, `last` in
/// 7:4.
const fn be(first: u8, last: u8) -> u8 {
    (last & 0xf) << 4 | first & 0xf
}

/// The header of `tlp` as the AER Header Log holds it, zero-padded to 4 DWs.
///
/// # Panics
///
/// If `tlp` is shorter than its header.
pub fn header(tlp: &[u32]) -> [u32; 4] {
    let n = Dw0::decode(tlp[0]).header_dws();
    let mut header = [0; 4];
    header[..n].copy_from_slice(&tlp[..n]);
    header
}

/// Payload DWs carry byte 0 (lowest address) first, i.e. in bits 31:24.
const fn payload(data: u32) -> u32 {
    data.swap_bytes()
}

impl Request {
    /// A memory read of the bytes `be` enables in the DW at `addr`.
    pub const fn mem_rd(addr: u64, be: u8) -> Self {
        Self::MemRd {
            addr,
            len: 1,
            first_be: be,
            last_be: 0,
        }
    }

    /// A memory write of the bytes `be` enables in the DW at `addr`.
    pub fn mem_wr(addr: u64, be: u8, data: u32) -> Self {
        Self::MemWr {
            addr,
            first_be: be,
            last_be: 0,
            data: vec![data],
        }
    }

    /// A memory read of `len` bytes from `addr`, 1 to 4096 within a 4 KiB
    /// page, in one TLP.
    pub fn read(addr: u64, len: usize) -> Self {
        let (first_be, last_be, dws) = span(addr, len);
        Self::MemRd {
            addr: addr & !3,
            len: dws.len() as u16,
            first_be,
            last_be,
        }
    }

    /// A memory write of `data` at `addr`, within a 4 KiB page, in one TLP.
    pub fn write(addr: u64, data: &[u8]) -> Self {
        if data.is_empty() {
            return Self::mem_wr(addr & !3, 0, 0);
        }
        let (first_be, last_be, dws) = span(addr, data.len());
        let mut bytes = vec![0; 4 * dws.len()];
        let at = (addr & 3) as usize;
        bytes[at..at + data.len()].copy_from_slice(data);
        Self::MemWr {
            addr: addr & !3,
            first_be,
            last_be,
            data: (bytes.chunks_exact(4))
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
                .collect(),
        }
    }

    /// Whether it is posted: no completion answers it.
    pub const fn is_posted(&self) -> bool {
        matches!(self, Self::MemWr { .. } | Self::Invalidate { .. })
    }

    /// The TLP, from `requester` with `tag`.
    pub fn encode(&self, requester: Bdf, tag: u8) -> Vec<u32> {
        let (ty, len, first_be, last_be, data): (_, _, _, _, &[u32]) = match self {
            &Self::Invalidate {
                device,
                itag,
                addr,
                size,
            } => {
                let range = ats::encode_range(addr, size);
                let header = Header {
                    dw0: Dw0 {
                        fmt: FMT_4DW | FMT_DATA,
                        ty: TYPE_MSG_ID,
                        length: 2,
                        ..Dw0::default()
                    },
                    requester,
                    tag: itag & 0x1f,
                    be: INVALIDATE_REQUEST,
                };
                let [dw0, dw1] = header.encode();
                return vec![
                    dw0,
                    dw1,
                    u32::from(device.id()) << 16,
                    0,
                    (range >> 32) as u32,
                    range as u32,
                ];
            }
            Self::CfgRd { be, .. } => (TYPE_CFG0, 1, *be, 0, &[]),
            Self::CfgWr { be, data, .. } => (TYPE_CFG0, 1, *be, 0, std::slice::from_ref(data)),
            Self::MemRd {
                len,
                first_be,
                last_be,
                ..
            } => (TYPE_MEM, *len, *first_be, *last_be, &[]),
            Self::MemWr {
                first_be,
                last_be,
                data,
                ..
            } => (TYPE_MEM, data.len() as u16, *first_be, *last_be, data),
        };
        let addr64 = matches!(*self, Self::MemRd { addr, .. } | Self::MemWr { addr, .. }
            if addr >> 32 != 0);
        let fmt = if addr64 { FMT_4DW } else { 0 } | if data.is_empty() { 0 } else { FMT_DATA };

        let header = Header {
            dw0: Dw0 {
                fmt,
                ty,
                length: len,
                ..Dw0::default()
            },
            requester,
            tag,
            be: be(first_be, last_be),
        };
        let mut tlp = header.encode().to_vec();
        match *self {
            Self::CfgRd { bdf, reg, .. } | Self::CfgWr { bdf, reg, .. } => {
                tlp.push(u32::from(bdf.id()) << 16 | u32::from(reg & 0xffc));
            }
            Self::MemRd { addr, .. } | Self::MemWr { addr, .. } => {
                if addr64 {
                    tlp.push((addr >> 32) as u32);
                }
                tlp.push(addr as u32 & !3);
            }
            Self::Invalidate { .. } => {}
        }
        tlp.extend(data.iter().map(|&d| payload(d)));
        tlp
    }
}

/// The byte enables of the first and last DW of `len` bytes at `addr`, and
/// the DWs.
fn span(addr: u64, len: usize) -> (u8, u8, Vec<(u64, usize, usize)>) {
    assert!(
        (1..=4096).contains(&len) && (addr & 0xfff) + len as u64 <= 4096,
        "{len} bytes at {addr:#x} is not within a page"
    );
    let dws: Vec<_> = dws(addr, len).collect();
    let be = |&(_, at, n): &(u64, usize, usize)| byte_enables(at, n);
    let first = be(&dws[0]);
    let last = if dws.len() == 1 {
        0
    } else {
        be(&dws[dws.len() - 1])
    };
    (first, last, dws)
}

impl Request {
    /// A request as `encode` makes it, with its requester and tag.
    pub fn decode(dws: &[u32]) -> Result<(Self, Bdf, u8), DecodeError> {
        let malformed = || DecodeError::Malformed(dws.to_vec());
        let &[dw0, dw1, dw2, ..] = dws else {
            return Err(malformed());
        };
        let h = Header::decode(dw0, dw1);
        let fmt = h.dw0.fmt;
        if h.dw0.ty == TYPE_MSG_ID && h.code() == INVALIDATE_REQUEST {
            let &[_, _, dw2, _, hi, lo] = dws else {
                return Err(malformed());
            };
            if fmt != FMT_4DW | FMT_DATA || h.dw0.length != 2 {
                return Err(malformed());
            }
            let (addr, size) = ats::decode_range(u64::from(hi) << 32 | u64::from(lo));
            let req = Self::Invalidate {
                device: Bdf::from_id((dw2 >> 16) as u16),
                itag: h.tag & 0x1f,
                addr,
                size,
            };
            return Ok((req, h.requester, 0));
        }
        let hdr = h.dw0.header_dws();
        let len = h.dw0.dws() as u16;
        let (first_be, last_be) = (h.first_be(), h.last_be());
        let data: Vec<u32> = dws
            .get(hdr..)
            .unwrap_or_default()
            .iter()
            .map(|&d| payload(d))
            .collect();
        let with_data = h.dw0.has_data();
        if dws.len() < hdr
            || (len == 1) != (last_be == 0)
            || data.len() != if with_data { usize::from(len) } else { 0 }
        {
            return Err(malformed());
        }
        let (bdf, reg) = (Bdf::from_id((dw2 >> 16) as u16), (dw2 & 0xffc) as u16);
        let addr = if hdr == 4 {
            u64::from(dw2) << 32 | u64::from(dws[3])
        } else {
            u64::from(dw2)
        } & !3;
        let be = first_be;
        let req = match (h.dw0.ty, with_data) {
            (TYPE_CFG0, false) if hdr == 3 && len == 1 => Self::CfgRd { bdf, reg, be },
            (TYPE_CFG0, true) if hdr == 3 && len == 1 => Self::CfgWr {
                bdf,
                reg,
                be,
                data: data[0],
            },
            (TYPE_MEM, false) => Self::MemRd {
                addr,
                len,
                first_be,
                last_be,
            },
            (TYPE_MEM, true) => Self::MemWr {
                addr,
                first_be,
                last_be,
                data,
            },
            _ => return Err(DecodeError::Unexpected(dws.to_vec())),
        };
        Ok((req, h.requester, h.tag))
    }
}

impl fmt::Display for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CfgRd { bdf, reg, be } => {
                write!(f, "CfgRd0 {bdf} reg {reg:#05x} be {be:04b}")
            }
            Self::CfgWr { bdf, reg, be, data } => {
                write!(
                    f,
                    "CfgWr0 {bdf} reg {reg:#05x} be {be:04b} data {data:#010x}"
                )
            }
            Self::MemRd {
                addr,
                len,
                first_be,
                last_be,
            } => write!(f, "MRd {addr:#x} {len} DW be {first_be:04b} {last_be:04b}"),
            Self::MemWr {
                addr,
                first_be,
                last_be,
                data,
            } => {
                write!(
                    f,
                    "MWr {addr:#x} be {first_be:04b} {last_be:04b} data {data:08x?}"
                )
            }
            Self::Invalidate {
                device,
                itag,
                addr,
                size,
            } => write!(
                f,
                "Invalidate {device} {size:#x} bytes at {addr:#x} itag {itag}"
            ),
        }
    }
}

/// A request the device makes, as `pcie_rq` sends them.
///
/// Memory reads are of the bytes from the first their byte enables select
/// to the last; writes are of those they select, which must be contiguous.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceRequest {
    /// A Memory Read.
    Read {
        /// The Requester ID.
        requester: Bdf,
        /// The Tag.
        tag: u8,
        /// The address of its first byte.
        addr: u64,
        /// Its bytes: 0 to flush the writes before it, which a completion
        /// with a DW of no meaning answers.
        len: usize,
        /// The address is one a Translation Agent gave.
        translated: bool,
    },
    /// A Memory Write.
    Write {
        /// The Requester ID.
        requester: Bdf,
        /// The address of its first byte.
        addr: u64,
        /// Its bytes.
        data: Vec<u8>,
        /// The address is one a Translation Agent gave.
        translated: bool,
    },
    /// A Translation Request for the page at `addr`.
    Translate {
        /// The Requester ID.
        requester: Bdf,
        /// The Tag.
        tag: u8,
        /// The untranslated address of the page.
        addr: u64,
        /// For writing too: No Write is clear.
        write: bool,
    },
    /// The Invalidate Requests to `requester` whose `ITag`s `itags` sets
    /// are done; `count` such messages complete them.
    InvalidateCompletion {
        /// The Requester ID.
        requester: Bdf,
        /// The `ITag` Vector.
        itags: u32,
        /// The Completion Count.
        count: u8,
    },
    /// An Error Message: `ERR_COR`, `ERR_NONFATAL` or `ERR_FATAL`.
    Error {
        /// The Requester ID.
        requester: Bdf,
        /// The error's severity.
        severity: Severity,
    },
}

impl DeviceRequest {
    /// The request `encode` makes.
    pub fn decode(dws: &[u32]) -> Result<Self, DecodeError> {
        let malformed = || DecodeError::Malformed(dws.to_vec());
        let &[dw0, dw1, ..] = dws else {
            return Err(malformed());
        };
        let h = Header::decode(dw0, dw1);
        let (fmt, requester) = (h.dw0.fmt, h.requester);
        if h.dw0.ty & 0b11000 == TYPE_MSG {
            return Self::decode_message(&h, dws);
        }
        if h.dw0.ty != TYPE_MEM || fmt & !(FMT_4DW | FMT_DATA) != 0 {
            return Err(DecodeError::Unexpected(dws.to_vec()));
        }
        let len = h.dw0.dws();
        let hdr = h.dw0.header_dws();
        let (first_be, last_be) = (h.first_be(), h.last_be());
        if dws.len() < hdr || (len == 1) != (last_be == 0) || len > 1 && first_be == 0 {
            return Err(malformed());
        }
        let addr_lo = dws[hdr - 1];
        let addr = if hdr == 4 {
            u64::from(dws[2]) << 32 | u64::from(addr_lo)
        } else {
            u64::from(addr_lo)
        } & !3;
        let payload = &dws[hdr..];
        let tag = h.tag;
        let translated = match h.dw0.at {
            0 => false,
            AT_TRANSLATED => true,
            AT_TRANSLATION_REQUEST => {
                if h.dw0.has_data() || !len.is_multiple_of(2) || first_be != 0xf || last_be != 0xf {
                    return Err(malformed());
                }
                return Ok(Self::Translate {
                    requester,
                    tag,
                    addr: addr & !0xfff,
                    write: addr_lo & NW == 0,
                });
            }
            _ => return Err(malformed()),
        };
        // 2.2.7: a request does not cross a 4 KiB boundary.
        if (addr & 0xfff) + 4 * len as u64 > 4096 {
            return Err(malformed());
        }
        if !h.dw0.has_data() {
            if !payload.is_empty() {
                return Err(malformed());
            }
            let bytes = if first_be == 0 {
                0
            } else {
                byte_count(len, first_be, last_be)
            };
            return Ok(Self::Read {
                requester,
                tag,
                addr: addr + u64::from(first_byte(first_be)),
                len: bytes as usize,
                translated,
            });
        }
        if payload.len() != len {
            return Err(malformed());
        }
        if h.dw0.poisoned {
            return Err(DecodeError::Poisoned(dws.to_vec()));
        }
        let enabled = |i: &usize| {
            let be = match i / 4 {
                0 => first_be,
                dw if dw == len - 1 => last_be,
                _ => 0xf,
            };
            be >> (i % 4) & 1 != 0
        };
        let bytes: Vec<usize> = (0..4 * len).filter(enabled).collect();
        let start = bytes.first().copied().unwrap_or(0);
        if bytes
            .last()
            .is_some_and(|&end| end + 1 - start != bytes.len())
        {
            return Err(malformed());
        }
        let data: Vec<u8> = payload.iter().flat_map(|d| d.to_be_bytes()).collect();
        Ok(Self::Write {
            requester,
            addr: addr + start as u64,
            data: data[start..start + bytes.len()].to_vec(),
            translated,
        })
    }
}

impl DeviceRequest {
    /// The message `dws`, whose header starts with `h`.
    fn decode_message(h: &Header, dws: &[u32]) -> Result<Self, DecodeError> {
        let malformed = || DecodeError::Malformed(dws.to_vec());
        let (fmt, requester) = (h.dw0.fmt, h.requester);
        if h.dw0.ty == TYPE_MSG_ID && h.code() == INVALIDATE_COMPLETION {
            let &[_, _, dw2, itags] = dws else {
                return Err(malformed());
            };
            if fmt != FMT_4DW || h.dw0.length != 0 {
                return Err(malformed());
            }
            let count = match dw2 & 7 {
                0 => 8,
                n => n as u8,
            };
            return Ok(Self::InvalidateCompletion {
                requester,
                itags,
                count,
            });
        }
        if h.dw0.ty == TYPE_MSG_ROOT
            && fmt == FMT_4DW
            && let Some(severity) = severity(h.code())
        {
            if dws.len() != 4 {
                return Err(malformed());
            }
            return Ok(Self::Error {
                requester,
                severity,
            });
        }
        Err(DecodeError::Unexpected(dws.to_vec()))
    }

    /// The Requester ID and address of a memory request, and whether the
    /// address is translated.
    pub const fn memory(&self) -> Option<(Bdf, u64, bool)> {
        match *self {
            Self::Read {
                requester,
                addr,
                translated,
                ..
            }
            | Self::Write {
                requester,
                addr,
                translated,
                ..
            } => Some((requester, addr, translated)),
            Self::Translate { .. } | Self::InvalidateCompletion { .. } | Self::Error { .. } => None,
        }
    }

    /// A memory request, sent on untranslated at `at`.
    #[must_use]
    pub fn untranslated(&self, at: u64) -> Self {
        let mut req = self.clone();
        if let Self::Read {
            addr, translated, ..
        }
        | Self::Write {
            addr, translated, ..
        } = &mut req
        {
            (*addr, *translated) = (at, false);
        }
        req
    }

    /// The TLP, as the hierarchy routes it on to the completer; an Invalidate
    /// Completion or an Error Message goes to the Root Complex.
    pub fn encode(&self) -> Vec<u32> {
        match *self {
            Self::Read {
                requester,
                tag,
                addr,
                len,
                translated,
            } => {
                let req = if len == 0 {
                    Request::mem_rd(addr, 0)
                } else {
                    Request::read(addr, len)
                };
                at(req.encode(requester, tag), translated)
            }
            Self::Write {
                requester,
                addr,
                ref data,
                translated,
            } => at(Request::write(addr, data).encode(requester, 0), translated),
            Self::Translate {
                requester,
                tag,
                addr,
                write,
            } => {
                let req = Request::MemRd {
                    addr,
                    len: 2,
                    first_be: 0xf,
                    last_be: 0xf,
                };
                let mut tlp = with_at(req.encode(requester, tag), AT_TRANSLATION_REQUEST);
                *tlp.last_mut().unwrap() |= if write { 0 } else { NW };
                tlp
            }
            Self::InvalidateCompletion {
                requester,
                itags,
                count,
            } => {
                let header = Header {
                    dw0: Dw0 {
                        fmt: FMT_4DW,
                        ty: TYPE_MSG_ID,
                        ..Dw0::default()
                    },
                    requester,
                    tag: 0,
                    be: INVALIDATE_COMPLETION,
                };
                let [dw0, dw1] = header.encode();
                vec![
                    dw0,
                    dw1,
                    u32::from(crate::ROOT.id()) << 16 | u32::from(count & 7),
                    itags,
                ]
            }
            Self::Error {
                requester,
                severity,
            } => {
                let header = Header {
                    dw0: Dw0 {
                        fmt: FMT_4DW,
                        ty: TYPE_MSG_ROOT,
                        ..Dw0::default()
                    },
                    requester,
                    tag: 0,
                    be: match severity {
                        Severity::Correctable => ERR_COR,
                        Severity::NonFatal => ERR_NONFATAL,
                        Severity::Fatal => ERR_FATAL,
                    },
                };
                let [dw0, dw1] = header.encode();
                vec![dw0, dw1, 0, 0]
            }
        }
    }
}

/// What the Error Message of Message Code `code` is for.
const fn severity(code: u8) -> Option<Severity> {
    match code {
        ERR_COR => Some(Severity::Correctable),
        ERR_NONFATAL => Some(Severity::NonFatal),
        ERR_FATAL => Some(Severity::Fatal),
        _ => None,
    }
}

/// `tlp`, a memory request, with a translated address if `translated`.
fn at(tlp: Vec<u32>, translated: bool) -> Vec<u32> {
    with_at(tlp, if translated { AT_TRANSLATED } else { 0 })
}

/// `tlp` with Address Type `at`.
fn with_at(mut tlp: Vec<u32>, at: u32) -> Vec<u32> {
    let mut dw0 = Dw0::decode(tlp[0]);
    dw0.at = at;
    tlp[0] = dw0.encode();
    tlp
}

impl fmt::Display for DeviceRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = |translated: bool| if translated { " translated" } else { "" };
        match self {
            Self::Read {
                requester,
                tag,
                addr,
                len,
                translated,
            } => write!(
                f,
                "MRd{} {addr:#x} {len} bytes from {requester} tag {tag}",
                at(*translated)
            ),
            Self::Write {
                requester,
                addr,
                data,
                translated,
            } => write!(
                f,
                "MWr{} {addr:#x} {} bytes from {requester}",
                at(*translated),
                data.len()
            ),
            Self::Translate {
                requester,
                tag,
                addr,
                write,
            } => {
                let nw = if *write { "" } else { " NW" };
                write!(f, "Translate {addr:#x}{nw} from {requester} tag {tag}")
            }
            Self::InvalidateCompletion {
                requester,
                itags,
                count,
            } => write!(
                f,
                "Invalidate Completion from {requester} itags {itags:#010x} of {count}"
            ),
            Self::Error {
                requester,
                severity,
            } => write!(f, "{severity:?} Error Message from {requester}"),
        }
    }
}

/// The Translation Completion for `requester`'s Translation Request `tag`:
/// `translation`, or Unsupported Request without one.
pub fn translation_completion(
    completer: Bdf,
    requester: Bdf,
    tag: u8,
    translation: Option<Translation>,
) -> Vec<u32> {
    let mut cpl = Completion {
        completer,
        status: CplStatus::UnsupportedRequest,
        requester,
        tag,
        ..Completion::default()
    };
    let Some(t) = translation else {
        return cpl.encode();
    };
    cpl.status = CplStatus::Success;
    cpl.byte_count = 8;
    cpl.lower_addr = RCB as u8 - 8;
    let entry: Vec<u8> = t.entry().iter().flat_map(|d| d.to_be_bytes()).collect();
    cpl.encode_with(&entry)
}

/// The DWs an access of `len` bytes at `addr` touches, as a request takes
/// them: each DW's address, its first byte and the number of bytes.
pub fn dws(addr: u64, len: usize) -> impl Iterator<Item = (u64, usize, usize)> {
    let mut done = 0;
    std::iter::from_fn(move || {
        // Wraps only once done.
        let pos = addr.wrapping_add(done as u64);
        let at = (pos & 3) as usize;
        let n = (4 - at).min(len - done);
        done += n;
        (n > 0).then_some((pos & !3, at, n))
    })
}

/// The parts of `len` bytes at `addr` that requests take, one in each 4 KiB
/// page: each part's address and its bytes among the `len`.
pub fn pages(addr: u64, len: usize) -> impl Iterator<Item = (u64, Range<usize>)> {
    let mut done = 0;
    std::iter::from_fn(move || {
        // Wraps only once done.
        let at = addr.wrapping_add(done as u64);
        let n = (len - done).min(0x1000 - (at & 0xfff) as usize);
        let part = (n > 0).then(|| (at, done..done + n));
        done += n;
        part
    })
}

/// The byte enables of `n` bytes from byte `at` of a DW.
pub const fn byte_enables(at: usize, n: usize) -> u8 {
    (((1_u32 << n) - 1) << at) as u8
}

/// The bits of a DW that byte enables `be` enable.
pub const fn byte_mask(be: u8) -> u32 {
    let mut mask = 0;
    let mut i = 0;
    while i < 4 {
        if be >> i & 1 != 0 {
            mask |= 0xff << (8 * i);
        }
        i += 1;
    }
    mask
}

/// The first byte that `be` enables, 0 for none.
const fn first_byte(be: u8) -> u32 {
    if be == 0 { 0 } else { be.trailing_zeros() }
}

/// The Byte Count of a read of `len` DWs, as Table 2-38 of the
/// specification calculates it from its Length and Byte Enables.
pub fn byte_count(len: usize, first_be: u8, last_be: u8) -> u32 {
    match (len, first_be) {
        (1, 0) => 1,
        (1, be) => 8 - be.leading_zeros() - be.trailing_zeros(),
        (n, be) => 4 * n as u32 - first_byte(be) - (last_be << 4).leading_zeros().min(3),
    }
}

/// The Byte Count of a completion of that read whose data starts at its
/// DW `at`: the bytes left to return.
pub fn remaining_byte_count(len: usize, first_be: u8, last_be: u8, at: usize) -> u32 {
    if at == 0 {
        byte_count(len, first_be, last_be)
    } else {
        byte_count(len, first_be, last_be) + first_byte(first_be) - 4 * at as u32
    }
}

/// The Lower Address of the first completion of a read from DW address
/// `addr`.
pub const fn lower_addr(addr: u64, first_be: u8) -> u8 {
    addr as u8 & 0x7c | first_byte(first_be) as u8
}

/// Whether `tlp` is a completion.
pub fn is_completion(tlp: &[u32]) -> bool {
    tlp.first()
        .is_some_and(|&dw0| Dw0::decode(dw0).ty == TYPE_CPL)
}

/// The completions with `data`, read from `addr`: one up to each Read
/// Completion Boundary, or for no data, one with a DW of no meaning.
pub fn read_completions(
    completer: Bdf,
    requester: Bdf,
    tag: u8,
    addr: u64,
    data: &[u8],
) -> Vec<Vec<u32>> {
    let mut out = Vec::new();
    let mut at = 0;
    loop {
        let a = addr + at as u64;
        let n = ((RCB - a % RCB) as usize).min(data.len() - at);
        let cpl = Completion {
            completer,
            byte_count: (data.len() - at).max(1) as u16,
            requester,
            tag,
            lower_addr: a as u8,
            ..Completion::default()
        };
        // Whole DWs, whichever of their bytes the request asked for.
        let mut dws = vec![0; (a & 3) as usize];
        dws.extend_from_slice(&data[at..at + n]);
        dws.resize(dws.len().next_multiple_of(4).max(4), 0);
        out.push(cpl.encode_with(&dws));
        at += n;
        if at == data.len() {
            return out;
        }
    }
}

/// The completion, with Unsupported Request, of `tlp` if it is a non-posted
/// request other than a `DeviceRequest`: without one, its requester would
/// wait for its Completion Timeout.
pub fn unsupported_request(completer: Bdf, tlp: &[u32]) -> Option<Vec<u32>> {
    let &[dw0, dw1, ..] = tlp else {
        return None;
    };
    let h = Header::decode(dw0, dw1);
    let non_posted = matches!(
        h.dw0.ty,
        TYPE_MEM_LOCKED
            | TYPE_IO
            | TYPE_CFG0
            | TYPE_CFG1
            | TYPE_FETCH_ADD
            | TYPE_SWAP
            | TYPE_CAS
            | TYPE_DEFERRABLE_MEM
    );
    let cpl = Completion {
        completer,
        status: CplStatus::UnsupportedRequest,
        byte_count: 4,
        requester: h.requester,
        tag: h.tag,
        tc: h.dw0.tc,
        attr: h.dw0.attr,
        ..Completion::default()
    };
    (non_posted && h.dw0.fmt & FMT_PREFIX == 0).then(|| cpl.encode())
}

/// A Completion Status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CplStatus {
    /// Successful Completion.
    #[default]
    Success,
    /// Unsupported Request.
    UnsupportedRequest,
    /// Configuration Request Retry Status.
    ConfigRetry,
    /// Completer Abort.
    CompleterAbort,
    /// A reserved encoding.
    Reserved(u8),
}

impl CplStatus {
    /// Its 3-bit encoding.
    pub const fn bits(self) -> u32 {
        match self {
            Self::Success => 0b000,
            Self::UnsupportedRequest => 0b001,
            Self::ConfigRetry => 0b010,
            Self::CompleterAbort => 0b100,
            Self::Reserved(v) => v as u32,
        }
    }
}

impl From<u32> for CplStatus {
    fn from(v: u32) -> Self {
        match v {
            0b000 => Self::Success,
            0b001 => Self::UnsupportedRequest,
            0b010 => Self::ConfigRetry,
            0b100 => Self::CompleterAbort,
            v => Self::Reserved(v as u8),
        }
    }
}

/// A Completion: `Cpl`, or `CplD` with data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    /// The Completer ID.
    pub completer: Bdf,
    /// The Completion Status.
    pub status: CplStatus,
    /// The Byte Count: the bytes left to return, 0 for 4096.
    pub byte_count: u16,
    /// The Requester ID.
    pub requester: Bdf,
    /// The request's Tag.
    pub tag: u8,
    /// The Lower Address: bits 6:0 of the first byte's address.
    pub lower_addr: u8,
    /// The Traffic Class.
    pub tc: u8,
    /// The Attributes: ID-Based Ordering, Relaxed Ordering and No Snoop,
    /// from bit 2.
    pub attr: u8,
    /// Poisoned: EP is set.
    pub poisoned: bool,
    /// Each DW as software sees it, byte 0 lowest; none for a Cpl.
    pub data: Vec<u32>,
}

impl Default for Completion {
    /// A successful `Cpl` from the root complex to itself.
    fn default() -> Self {
        Self {
            completer: crate::ROOT,
            status: CplStatus::Success,
            byte_count: 0,
            requester: crate::ROOT,
            tag: 0,
            lower_addr: 0,
            tc: 0,
            attr: 0,
            poisoned: false,
            data: Vec::new(),
        }
    }
}

impl Completion {
    /// The completion `encode` makes.
    pub fn decode(dws: &[u32]) -> Result<Self, DecodeError> {
        let &[dw0, dw1, dw2, ..] = dws else {
            return Err(DecodeError::Malformed(dws.to_vec()));
        };
        let h = Dw0::decode(dw0);
        if h.ty != TYPE_CPL || h.fmt & FMT_4DW != 0 {
            return Err(DecodeError::Unexpected(dws.to_vec()));
        }
        let len = h.dws();
        let data = match h.fmt {
            0 if dws.len() == 3 => Vec::new(),
            FMT_DATA if dws.len() == 3 + len => dws[3..].iter().map(|&d| payload(d)).collect(),
            _ => return Err(DecodeError::Malformed(dws.to_vec())),
        };
        Ok(Self {
            completer: Bdf::from_id((dw1 >> 16) as u16),
            status: CplStatus::from(dw1 >> 13 & 0x7),
            byte_count: (dw1 & 0xfff) as u16,
            requester: Bdf::from_id((dw2 >> 16) as u16),
            tag: (dw2 >> 8) as u8,
            lower_addr: (dw2 & 0x7f) as u8,
            tc: h.tc,
            attr: h.attr,
            poisoned: h.poisoned,
            data,
        })
    }

    /// The `len` bytes that a read of them from `addr` asked for, if this
    /// carries them.
    pub fn bytes(&self, addr: u64, len: usize) -> Option<Vec<u8>> {
        let data: Vec<u8> = self.data.iter().flat_map(|d| d.to_le_bytes()).collect();
        let at = (addr & 3) as usize;
        data.get(at..at + len).map(<[u8]>::to_vec)
    }

    /// `CplD` with `data`, or `Cpl` without.
    pub fn encode(&self) -> Vec<u32> {
        let data: Vec<u8> = self.data.iter().flat_map(|d| d.to_le_bytes()).collect();
        self.encode_with(&data)
    }

    /// With the DWs of `payload` in place of `data`.
    fn encode_with(&self, payload: &[u8]) -> Vec<u32> {
        let dw0 = Dw0 {
            fmt: if payload.is_empty() { 0 } else { FMT_DATA },
            ty: TYPE_CPL,
            tc: self.tc,
            attr: self.attr,
            poisoned: self.poisoned,
            at: 0,
            length: (payload.len() / 4) as u16,
        };
        let mut tlp = vec![
            dw0.encode(),
            u32::from(self.completer.id()) << 16
                | self.status.bits() << 13
                | u32::from(self.byte_count & 0xfff),
            u32::from(self.requester.id()) << 16
                | u32::from(self.tag) << 8
                | u32::from(self.lower_addr & 0x7f),
        ];
        tlp.extend(
            payload
                .chunks_exact(4)
                .map(|b| u32::from_be_bytes(b.try_into().unwrap())),
        );
        tlp
    }
}

impl fmt::Display for Completion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = if self.data.is_empty() { "Cpl" } else { "CplD" };
        write!(
            f,
            "{name} from {} tag {} {:?} bc {} la {:#x}",
            self.completer, self.tag, self.status, self.byte_count, self.lower_addr
        )?;
        if !self.data.is_empty() {
            write!(f, " data {:08x?}", self.data)?;
        }
        Ok(())
    }
}

/// DWs that are not the TLP a decode wants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Too short, or its header and length disagree.
    Malformed(Vec<u32>),
    /// A TLP of another kind.
    Unexpected(Vec<u32>),
    /// A Memory Write whose data is corrupt: EP is set.
    Poisoned(Vec<u32>),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(tlp) => write!(f, "malformed TLP: {tlp:08x?}"),
            Self::Unexpected(tlp) => write!(f, "unexpected TLP: {tlp:08x?}"),
            Self::Poisoned(tlp) => write!(f, "poisoned TLP: {tlp:08x?}"),
        }
    }
}

impl std::error::Error for DecodeError {}

#[cfg(kani)]
mod proofs;
#[cfg(test)]
mod tests;
