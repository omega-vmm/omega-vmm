use pci_spec::Bdf;
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    CfgRd {
        bdf: Bdf,
        reg: u16,
        be: u8,
    },
    CfgWr {
        bdf: Bdf,
        reg: u16,
        be: u8,
        data: u32,
    },
    MemRd {
        addr: u64,
        be: u8,
    },
    MemWr {
        addr: u64,
        be: u8,
        data: u32,
    },
}

const FMT_4DW: u32 = 0b001;
const FMT_DATA: u32 = 0b010;
const TYPE_MEM: u32 = 0b00000;
const TYPE_CFG0: u32 = 0b00100;
const TYPE_CPL: u32 = 0b01010;

/// Payload DWs carry byte 0 (lowest address) first, i.e. in bits 31:24.
const fn payload(data: u32) -> u32 {
    data.swap_bytes()
}

impl Request {
    pub const fn is_posted(&self) -> bool {
        matches!(self, Self::MemWr { .. })
    }

    pub fn encode(&self, requester: Bdf, tag: u8) -> Vec<u32> {
        let (ty, be, data) = match *self {
            Self::CfgRd { be, .. } => (TYPE_CFG0, be, None),
            Self::CfgWr { be, data, .. } => (TYPE_CFG0, be, Some(data)),
            Self::MemRd { be, .. } => (TYPE_MEM, be, None),
            Self::MemWr { be, data, .. } => (TYPE_MEM, be, Some(data)),
        };
        let addr64 = matches!(*self, Self::MemRd { addr, .. } | Self::MemWr { addr, .. }
            if addr >> 32 != 0);
        let fmt = if addr64 { FMT_4DW } else { 0 } | if data.is_some() { FMT_DATA } else { 0 };

        let mut tlp = vec![
            fmt << 29 | ty << 24 | 1,
            u32::from(requester.id()) << 16 | u32::from(tag) << 8 | u32::from(be & 0xf),
        ];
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
        }
        tlp.extend(data.map(payload));
        tlp
    }
}

impl Request {
    /// A request as `encode` makes it, with its requester and tag.
    pub fn decode(dws: &[u32]) -> Result<(Self, Bdf, u8), String> {
        let malformed = || format!("malformed request: {dws:08x?}");
        let &[dw0, dw1, dw2, ..] = dws else {
            return Err(malformed());
        };
        let fmt = dw0 >> 29;
        let hdr = if fmt & FMT_4DW != 0 { 4 } else { 3 };
        let data = fmt & FMT_DATA != 0;
        if dw0 & 0x3ff != 1 || dws.len() != hdr + usize::from(data) {
            return Err(malformed());
        }
        let be = (dw1 & 0xf) as u8;
        let data = data.then(|| payload(dws[hdr]));
        let (bdf, reg) = (Bdf::from_id((dw2 >> 16) as u16), (dw2 & 0xffc) as u16);
        let addr = if hdr == 4 {
            u64::from(dw2) << 32 | u64::from(dws[3])
        } else {
            u64::from(dw2)
        } & !3;
        let req = match (dw0 >> 24 & 0x1f, data) {
            (TYPE_CFG0, None) if hdr == 3 => Self::CfgRd { bdf, reg, be },
            (TYPE_CFG0, Some(data)) if hdr == 3 => Self::CfgWr { bdf, reg, be, data },
            (TYPE_MEM, None) => Self::MemRd { addr, be },
            (TYPE_MEM, Some(data)) => Self::MemWr { addr, be, data },
            _ => return Err(format!("not a request: {dws:08x?}")),
        };
        Ok((req, Bdf::from_id((dw1 >> 16) as u16), (dw1 >> 8) as u8))
    }
}

impl fmt::Display for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::CfgRd { bdf, reg, be } => {
                write!(f, "CfgRd0 {bdf} reg {reg:#05x} be {be:04b}")
            }
            Self::CfgWr { bdf, reg, be, data } => {
                write!(
                    f,
                    "CfgWr0 {bdf} reg {reg:#05x} be {be:04b} data {data:#010x}"
                )
            }
            Self::MemRd { addr, be } => write!(f, "MRd {addr:#x} be {be:04b}"),
            Self::MemWr { addr, be, data } => {
                write!(f, "MWr {addr:#x} be {be:04b} data {data:#010x}")
            }
        }
    }
}

/// A memory request the device makes, as `pcie_rq` sends them: reads of
/// whole DWs, and writes of the bytes their byte enables select, which must
/// be contiguous.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceRequest {
    Read {
        requester: Bdf,
        tag: u8,
        addr: u64,
        len: usize,
    },
    Write {
        requester: Bdf,
        addr: u64,
        data: Vec<u8>,
    },
}

impl DeviceRequest {
    pub fn decode(dws: &[u32]) -> Result<Self, String> {
        let malformed = || format!("malformed request: {dws:08x?}");
        let &[dw0, dw1, ..] = dws else {
            return Err(malformed());
        };
        let fmt = dw0 >> 29;
        if dw0 >> 24 & 0x1f != TYPE_MEM || fmt & !(FMT_4DW | FMT_DATA) != 0 {
            return Err(format!("not a memory request: {dws:08x?}"));
        }
        let len = match dw0 & 0x3ff {
            0 => 1024,
            n => n as usize,
        };
        let hdr = if fmt & FMT_4DW != 0 { 4 } else { 3 };
        let (first_be, last_be) = (dw1 & 0xf, dw1 >> 4 & 0xf);
        if dws.len() < hdr || (len == 1) != (last_be == 0) {
            return Err(malformed());
        }
        let addr = if hdr == 4 {
            u64::from(dws[2]) << 32 | u64::from(dws[3])
        } else {
            u64::from(dws[2])
        } & !3;
        let payload = &dws[hdr..];
        if fmt & FMT_DATA == 0 {
            if !payload.is_empty() || first_be != 0xf || len > 1 && last_be != 0xf {
                return Err(malformed());
            }
            return Ok(Self::Read {
                requester: Bdf::from_id((dw1 >> 16) as u16),
                tag: (dw1 >> 8) as u8,
                addr,
                len: len * 4,
            });
        }
        if payload.len() != len {
            return Err(malformed());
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
            requester: Bdf::from_id((dw1 >> 16) as u16),
            addr: addr + start as u64,
            data: data[start..start + bytes.len()].to_vec(),
        })
    }
}

impl fmt::Display for DeviceRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read {
                requester,
                tag,
                addr,
                len,
            } => write!(f, "MRd {addr:#x} {len} bytes from {requester} tag {tag}"),
            Self::Write {
                requester,
                addr,
                data,
            } => {
                write!(f, "MWr {addr:#x} {} bytes from {requester}", data.len())
            }
        }
    }
}

/// The DWs an access of `len` bytes at `addr` touches, as a request takes
/// them: each DW's address, its first byte and the number of bytes.
pub fn dws(addr: u64, len: usize) -> impl Iterator<Item = (u64, usize, usize)> {
    let end = addr + len as u64;
    let mut pos = addr;
    std::iter::from_fn(move || {
        if pos >= end {
            return None;
        }
        let at = (pos & 3) as usize;
        let n = (4 - at).min((end - pos) as usize);
        let dw = (pos & !3, at, n);
        pos += n as u64;
        Some(dw)
    })
}

/// The byte enables of `n` bytes from byte `at` of a DW.
pub const fn byte_enables(at: usize, n: usize) -> u8 {
    (((1_u32 << n) - 1) << at) as u8
}

pub fn is_completion(tlp: &[u32]) -> bool {
    tlp.first().is_some_and(|dw0| dw0 >> 24 & 0x1f == TYPE_CPL)
}

/// The completions with `data`, read from `addr`: one up to each Read
/// Completion Boundary.
pub fn read_completions(
    completer: Bdf,
    requester: Bdf,
    tag: u8,
    addr: u64,
    data: &[u8],
) -> Vec<Vec<u32>> {
    const RCB: u64 = 64;
    let mut out = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let a = addr + at as u64;
        let n = ((RCB - a % RCB) as usize).min(data.len() - at);
        let cpl = Completion {
            completer,
            status: CplStatus::Success,
            byte_count: (data.len() - at) as u16,
            requester,
            tag,
            lower_addr: a as u8,
            data: None,
        };
        out.push(cpl.encode_with(&data[at..at + n]));
        at += n;
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CplStatus {
    Success,
    UnsupportedRequest,
    ConfigRetry,
    CompleterAbort,
    Reserved(u8),
}

impl CplStatus {
    fn bits(self) -> u32 {
        match self {
            Self::Success => 0b000,
            Self::UnsupportedRequest => 0b001,
            Self::ConfigRetry => 0b010,
            Self::CompleterAbort => 0b100,
            Self::Reserved(v) => u32::from(v),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    pub completer: Bdf,
    pub status: CplStatus,
    pub byte_count: u16,
    pub requester: Bdf,
    pub tag: u8,
    pub lower_addr: u8,
    pub data: Option<u32>,
}

impl Completion {
    pub fn decode(dws: &[u32]) -> Result<Self, String> {
        if dws.len() < 3 {
            return Err(format!("completion too short: {dws:08x?}"));
        }
        let fmt = dws[0] >> 29;
        let ty = dws[0] >> 24 & 0x1f;
        let len = dws[0] & 0x3ff;
        if ty != TYPE_CPL || fmt & FMT_4DW != 0 {
            return Err(format!("not a completion: {dws:08x?}"));
        }
        let data = match (fmt, len) {
            (0, _) if dws.len() == 3 => None,
            (FMT_DATA, 1) if dws.len() == 4 => Some(payload(dws[3])),
            _ => return Err(format!("malformed completion: {dws:08x?}")),
        };
        Ok(Self {
            completer: Bdf::from_id((dws[1] >> 16) as u16),
            status: CplStatus::from(dws[1] >> 13 & 0x7),
            byte_count: (dws[1] & 0xfff) as u16,
            requester: Bdf::from_id((dws[2] >> 16) as u16),
            tag: (dws[2] >> 8) as u8,
            lower_addr: (dws[2] & 0x7f) as u8,
            data,
        })
    }
}

impl Completion {
    /// `CplD` with `data`, or `Cpl` without.
    pub fn encode(&self) -> Vec<u32> {
        let data = self.data.map(u32::to_le_bytes);
        self.encode_with(data.as_ref().map_or(&[], |d| d))
    }

    /// With the DWs of `payload` in place of `data`.
    fn encode_with(&self, payload: &[u8]) -> Vec<u32> {
        let fmt = if payload.is_empty() { 0 } else { FMT_DATA };
        let len = payload.len() as u32 / 4;
        let mut tlp = vec![
            fmt << 29 | TYPE_CPL << 24 | len,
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
        let name = if self.data.is_some() { "CplD" } else { "Cpl" };
        write!(
            f,
            "{name} from {} tag {} {:?} bc {} la {:#x}",
            self.completer, self.tag, self.status, self.byte_count, self.lower_addr
        )?;
        if let Some(d) = self.data {
            write!(f, " data {d:#010x}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_unaligned_accesses() {
        let p: Vec<_> = dws(0x2, 4).collect();
        assert_eq!(p, vec![(0x0, 2, 2), (0x4, 0, 2)]);
        let p: Vec<_> = dws(0x8, 8).collect();
        assert_eq!(p, vec![(0x8, 0, 4), (0xc, 0, 4)]);
        assert_eq!(byte_enables(2, 2), 0b1100);
        assert_eq!(byte_enables(0, 4), 0b1111);
    }

    #[test]
    fn requests_round_trip() {
        let (bdf, root) = (Bdf::new(1, 0, 3), Bdf::new(0, 0, 0));
        for req in [
            Request::CfgRd {
                bdf,
                reg: 0x104,
                be: 0b1100,
            },
            Request::CfgWr {
                bdf,
                reg: 0x10,
                be: 0xf,
                data: 0x1234_5678,
            },
            Request::MemRd {
                addr: 0x9000_0004,
                be: 0x1,
            },
            Request::MemWr {
                addr: 0x1_0000_0008,
                be: 0xf,
                data: 7,
            },
        ] {
            assert_eq!(Request::decode(&req.encode(root, 9)), Ok((req, root, 9)));
        }
        let cpl = Completion {
            completer: bdf,
            status: CplStatus::Success,
            byte_count: 4,
            requester: root,
            tag: 9,
            lower_addr: 0,
            data: Some(0x1122_3344),
        };
        assert!(Request::decode(&cpl.encode()).is_err());
        assert_eq!(Completion::decode(&cpl.encode()), Ok(cpl));
    }
}
