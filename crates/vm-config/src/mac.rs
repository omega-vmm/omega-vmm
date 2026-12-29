use anyhow::{Context, Result};
use std::fmt;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::str::FromStr;

/// A MAC address, written as six hex bytes: "52:54:00:12:34:56".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mac(pub [u8; 6]);

impl Mac {
    /// A random unicast address, locally administered.
    pub fn random() -> Self {
        // A hasher's keys are random.
        let bits = RandomState::new().build_hasher().finish().to_le_bytes();
        let mut mac = [0; 6];
        mac.copy_from_slice(&bits[..6]);
        mac[0] = mac[0] & 0xfc | 0x02;
        Self(mac)
    }
}

impl FromStr for Mac {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let bytes: Vec<u8> = s
            .split(':')
            .map(|b| u8::from_str_radix(b, 16))
            .collect::<Result<_, _>>()
            .with_context(|| format!("MAC address {s:?}"))?;
        let bytes = bytes.try_into().ok();
        Ok(Self(bytes.with_context(|| {
            format!("MAC address {s:?} is not 6 bytes")
        })?))
    }
}

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes: Vec<String> = self.0.iter().map(|b| format!("{b:02x}")).collect();
        f.write_str(&bytes.join(":"))
    }
}
