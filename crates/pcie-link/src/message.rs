use crate::Stream;
use std::io::{self, Read, Write};

const TLP: u32 = 0;
const RESET: u32 = 1;
/// More than any TLP: 4 header DWs, 1024 of data and a prefix or two.
const MAX_DWS: usize = 1100;

/// A message on the link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    /// A TLP.
    Tlp(Vec<u32>),
    /// The fundamental reset, from the port; from the device, the end of it.
    Reset,
}

impl Message {
    /// None if the far end closed the link between messages.
    pub fn read(s: &mut Stream) -> io::Result<Option<Self>> {
        let mut header = [0; 4];
        let n = s.read(&mut header)?;
        if n == 0 {
            return Ok(None);
        }
        s.read_exact(&mut header[n..])?;
        let header = u32::from_be_bytes(header);
        let len = (header & 0xff_ffff) as usize;
        if len > MAX_DWS {
            return Err(io::Error::other(format!("message of {len} DWs")));
        }
        let mut bytes = vec![0; 4 * len];
        s.read_exact(&mut bytes)?;
        let dws: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
            .collect();
        let bad = || io::Error::other(format!("bad message header {header:#010x}"));
        Ok(Some(match (header >> 24, dws.as_slice()) {
            (TLP, [_, ..]) => Self::Tlp(dws),
            (RESET, []) => Self::Reset,
            _ => return Err(bad()),
        }))
    }

    /// In one write, so that writers sharing a stream do not interleave.
    pub fn write(&self, s: &mut Stream) -> io::Result<()> {
        let (kind, dws): (u32, &[u32]) = match self {
            Self::Tlp(dws) => (TLP, dws),
            Self::Reset => (RESET, &[]),
        };
        let mut bytes = Vec::with_capacity(4 + 4 * dws.len());
        bytes.extend((kind << 24 | dws.len() as u32).to_be_bytes());
        bytes.extend(dws.iter().flat_map(|d| d.to_be_bytes()));
        s.write_all(&bytes)
    }
}
