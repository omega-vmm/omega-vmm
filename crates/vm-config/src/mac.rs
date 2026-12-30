use anyhow::{Context, Result, anyhow};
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
            .map(byte)
            .collect::<Option<_>>()
            .with_context(|| format!("MAC address {s:?}: each byte is one or two hex digits"))?;
        let bytes = bytes.try_into();
        bytes
            .map(Self)
            .map_err(|_| anyhow!("MAC address {s:?} is not 6 bytes"))
    }
}

/// Of digits alone: `from_str_radix` also takes a sign.
fn byte(s: &str) -> Option<u8> {
    let digits = s.bytes().all(|b| b.is_ascii_hexdigit());
    digits.then(|| u8::from_str_radix(s, 16).ok()).flatten()
}

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes: Vec<String> = self.0.iter().map(|b| format!("{b:02x}")).collect();
        f.write_str(&bytes.join(":"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mac_address_is_six_bytes_in_hex() {
        let mac: Mac = "52:54:0:aB:34:ff".parse().unwrap();
        assert_eq!(mac.to_string(), "52:54:00:ab:34:ff");
        for bad in [
            "",
            "52:54:00:12:34",
            "52:54:00:12:34:56:78",
            "52:54:00:12:34:+b",
            "52:54:00:12:34:",
            "52:54:00:12:34:100",
            "52:54:00:12:34:0g",
        ] {
            bad.parse::<Mac>().unwrap_err();
        }
    }
}
