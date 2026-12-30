use crate::flags::options;
use anyhow::{Context, Result, anyhow};
use std::fmt;
use std::num::NonZeroU8;
use std::str::FromStr;

/// The vCPUs: sockets of dies of cores of threads.
///
/// vCPU n is thread n % threads of its core, the next vCPU the next thread
/// or core. Written as a count, of cores in one socket, or as
/// "sockets=2,dies=1,cores=4,threads=2", any of them 1 if not given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cpus {
    pub sockets: NonZeroU8,
    pub dies: NonZeroU8,
    pub cores: NonZeroU8,
    pub threads: NonZeroU8,
}

impl Cpus {
    /// `n` cores of one thread, in one socket.
    pub const fn cores(n: NonZeroU8) -> Self {
        Self {
            sockets: NonZeroU8::MIN,
            dies: NonZeroU8::MIN,
            cores: n,
            threads: NonZeroU8::MIN,
        }
    }

    /// How many vCPUs there are.
    pub fn count(self) -> u8 {
        // FromStr makes sure the product fits.
        [self.sockets, self.dies, self.cores, self.threads]
            .iter()
            .map(|n| n.get())
            .product()
    }
}

const LEVELS: [&str; 4] = ["sockets", "dies", "cores", "threads"];

impl FromStr for Cpus {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        if let Ok(n) = s.parse() {
            return Ok(Self::cores(n));
        }
        let mut o = options(s, &LEVELS).map_err(|e| anyhow!("cpus: {e}"))?;
        let mut level = |key| -> Result<NonZeroU8> {
            o.remove(key)
                .map_or(Ok(NonZeroU8::MIN), str::parse)
                .map_err(|e| anyhow!("{key}= is 1 to 255: {e}"))
        };
        let cpus = Self {
            sockets: level("sockets")?,
            dies: level("dies")?,
            cores: level("cores")?,
            threads: level("threads")?,
        };
        let count = [cpus.sockets, cpus.dies, cpus.cores, cpus.threads]
            .iter()
            .try_fold(1_u8, |n, l| n.checked_mul(l.get()));
        count
            .map(|_| cpus)
            .with_context(|| format!("{s}: more than 255 CPUs"))
    }
}

impl fmt::Display for Cpus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::cores(self.cores) {
            return write!(f, "{}", self.cores);
        }
        let levels = [self.sockets, self.dies, self.cores, self.threads];
        let given = LEVELS.iter().zip(levels);
        let given: Vec<String> = given
            .filter(|&(key, n)| n.get() > 1 || *key == "cores")
            .map(|(key, n)| format!("{key}={n}"))
            .collect();
        f.write_str(&given.join(","))
    }
}
