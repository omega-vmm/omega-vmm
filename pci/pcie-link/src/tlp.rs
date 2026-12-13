use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bdf {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
}

impl Bdf {
    pub fn id(self) -> u16 {
        (self.bus as u16) << 8 | (self.dev as u16 & 0x1f) << 3 | (self.func as u16 & 0x7)
    }

    pub fn from_id(id: u16) -> Bdf {
        Bdf {
            bus: (id >> 8) as u8,
            dev: (id >> 3 & 0x1f) as u8,
            func: (id & 0x7) as u8,
        }
    }
}

impl fmt::Display for Bdf {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:02x}:{:02x}.{}", self.bus, self.dev, self.func)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Request {
    CfgRd {
        bdf: Bdf,
        dw: u16,
        be: u8,
    },
    CfgWr {
        bdf: Bdf,
        dw: u16,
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
fn payload(data: u32) -> u32 {
    data.swap_bytes()
}

impl Request {
    pub fn is_posted(&self) -> bool {
        matches!(self, Request::MemWr { .. })
    }

    pub fn encode(&self, requester: Bdf, tag: u8) -> Vec<u32> {
        let (ty, be, data) = match *self {
            Request::CfgRd { be, .. } => (TYPE_CFG0, be, None),
            Request::CfgWr { be, data, .. } => (TYPE_CFG0, be, Some(data)),
            Request::MemRd { be, .. } => (TYPE_MEM, be, None),
            Request::MemWr { be, data, .. } => (TYPE_MEM, be, Some(data)),
        };
        let addr64 = matches!(*self, Request::MemRd { addr, .. } | Request::MemWr { addr, .. }
            if addr >> 32 != 0);
        let fmt = if addr64 { FMT_4DW } else { 0 } | if data.is_some() { FMT_DATA } else { 0 };

        let mut tlp = vec![
            fmt << 29 | ty << 24 | 1,
            u32::from(requester.id()) << 16 | u32::from(tag) << 8 | u32::from(be & 0xf),
        ];
        match *self {
            Request::CfgRd { bdf, dw, .. } | Request::CfgWr { bdf, dw, .. } => {
                tlp.push(u32::from(bdf.id()) << 16 | u32::from(dw & 0x3ff) << 2);
            }
            Request::MemRd { addr, .. } | Request::MemWr { addr, .. } => {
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

impl fmt::Display for Request {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            Request::CfgRd { bdf, dw, be } => {
                write!(f, "CfgRd0 {bdf} reg {:#05x} be {be:04b}", dw * 4)
            }
            Request::CfgWr { bdf, dw, be, data } => {
                write!(
                    f,
                    "CfgWr0 {bdf} reg {:#05x} be {be:04b} data {data:#010x}",
                    dw * 4
                )
            }
            Request::MemRd { addr, be } => write!(f, "MRd {addr:#x} be {be:04b}"),
            Request::MemWr { addr, be, data } => {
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
        addr: u64,
        data: Vec<u8>,
    },
}

impl DeviceRequest {
    pub fn decode(dws: &[u32]) -> Result<DeviceRequest, String> {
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
            return Ok(DeviceRequest::Read {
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
        Ok(DeviceRequest::Write {
            addr: addr + start as u64,
            data: data[start..start + bytes.len()].to_vec(),
        })
    }
}

impl fmt::Display for DeviceRequest {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            DeviceRequest::Read {
                requester,
                tag,
                addr,
                len,
            } => write!(f, "MRd {addr:#x} {len} bytes from {requester} tag {tag}"),
            DeviceRequest::Write { addr, data } => {
                write!(f, "MWr {addr:#x} {} bytes", data.len())
            }
        }
    }
}

/// A completion the root complex sends: CplD with `data`, or Cpl if empty.
pub fn completion(
    completer: Bdf,
    requester: Bdf,
    tag: u8,
    status: CplStatus,
    byte_count: usize,
    lower_addr: u8,
    data: &[u8],
) -> Vec<u32> {
    let fmt = if data.is_empty() { 0 } else { FMT_DATA };
    let len = data.len() as u32 / 4;
    let mut tlp = vec![
        fmt << 29 | TYPE_CPL << 24 | len,
        u32::from(completer.id()) << 16 | status.bits() << 13 | (byte_count as u32 & 0xfff),
        u32::from(requester.id()) << 16 | u32::from(tag) << 8 | u32::from(lower_addr & 0x7f),
    ];
    tlp.extend(
        data.chunks_exact(4)
            .map(|b| u32::from_be_bytes(b.try_into().unwrap())),
    );
    tlp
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
            CplStatus::Success => 0b000,
            CplStatus::UnsupportedRequest => 0b001,
            CplStatus::ConfigRetry => 0b010,
            CplStatus::CompleterAbort => 0b100,
            CplStatus::Reserved(v) => u32::from(v),
        }
    }
}

impl From<u32> for CplStatus {
    fn from(v: u32) -> Self {
        match v {
            0b000 => CplStatus::Success,
            0b001 => CplStatus::UnsupportedRequest,
            0b010 => CplStatus::ConfigRetry,
            0b100 => CplStatus::CompleterAbort,
            v => CplStatus::Reserved(v as u8),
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
    pub fn decode(dws: &[u32]) -> Result<Completion, String> {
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
        Ok(Completion {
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

impl fmt::Display for Completion {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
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
