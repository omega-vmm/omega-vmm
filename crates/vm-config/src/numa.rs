use crate::{ConfigError, Result, Size};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// A NUMA node: its vCPUs, its share of the memory, and its distance to
/// each node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    #[serde(default, skip_serializing_if = "CpuList::is_empty")]
    pub cpus: CpuList,
    pub memory: Size,
    /// To node n at index n, 10 to itself; if not given, 10 to itself
    /// and 20 to the others.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub distances: Vec<u8>,
}

/// vCPU numbers, written as ranges and numbers joined by colons: "0-3:8".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuList(pub Vec<u8>);

impl CpuList {
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromStr for CpuList {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self> {
        let mut cpus = Vec::new();
        for part in s.split(':').filter(|p| !p.is_empty()) {
            let n = |n: &str| {
                let cpu = n.parse::<u8>();
                cpu.map_err(|e| ConfigError::Number(format!("CPU {n:?}"), e))
            };
            let (first, last) = match part.split_once('-') {
                Some((a, b)) => (n(a)?, n(b)?),
                None => (n(part)?, n(part)?),
            };
            if first > last {
                return Err(ConfigError::CpusBackwards(part.into()));
            }
            cpus.extend(first..=last);
        }
        let mut sorted = cpus.clone();
        sorted.sort_unstable();
        sorted.dedup();
        if sorted.len() != cpus.len() {
            return Err(ConfigError::CpusTwice(s.into()));
        }
        Ok(Self(sorted))
    }
}

impl fmt::Display for CpuList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut ranges: Vec<(u8, u8)> = Vec::new();
        for &n in &self.0 {
            match ranges.last_mut() {
                Some((_, last)) if last.checked_add(1) == Some(n) => *last = n,
                _ => ranges.push((n, n)),
            }
        }
        let ranges: Vec<String> = ranges
            .into_iter()
            .map(|(a, b)| {
                if a == b {
                    a.to_string()
                } else {
                    format!("{a}-{b}")
                }
            })
            .collect();
        f.write_str(&ranges.join(":"))
    }
}
