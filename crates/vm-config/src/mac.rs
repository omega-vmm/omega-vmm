use crate::{ConfigError, Result};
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
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self> {
        let bytes: Vec<u8> = s
            .split(':')
            .map(|b| u8::from_str_radix(b, 16))
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| ConfigError::Number(format!("MAC address {s:?}"), e))?;
        let bytes = bytes.try_into();
        bytes
            .map(Self)
            .map_err(|_| ConfigError::MacLength(s.into()))
    }
}

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes: Vec<String> = self.0.iter().map(|b| format!("{b:02x}")).collect();
        f.write_str(&bytes.join(":"))
    }
}
