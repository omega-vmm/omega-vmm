use crate::{ConfigError, Result};
use std::fmt;
use std::str::FromStr;

/// A byte count, written with an optional K, M or G suffix: "512M".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size(pub u64);

const UNITS: [(u32, char); 3] = [(30, 'G'), (20, 'M'), (10, 'K')];

impl FromStr for Size {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self> {
        let (n, shift) = UNITS
            .into_iter()
            .find_map(|(shift, u)| Some((s.strip_suffix([u, u.to_ascii_lowercase()])?, shift)))
            .unwrap_or((s, 0));
        let n: u64 = n
            .parse()
            .map_err(|e| ConfigError::Number(format!("size {s:?}"), e))?;
        let bytes = n.checked_shl(shift).filter(|b| b >> shift == n);
        bytes
            .map(Self)
            .ok_or_else(|| ConfigError::SizeOverflows(s.into()))
    }
}

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.0;
        match UNITS
            .into_iter()
            .find(|(shift, _)| n != 0 && n.trailing_zeros() >= *shift)
        {
            Some((shift, unit)) => write!(f, "{}{unit}", n >> shift),
            None => write!(f, "{n}"),
        }
    }
}
