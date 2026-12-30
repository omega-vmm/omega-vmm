use crate::{CpuList, Cpus, DiskSerial, FsTag, Mac, Size};
use serde::{Deserialize, Serialize};

/// Serializes each type as the string its `Display` writes, and
/// deserializes it with its `FromStr`.
macro_rules! serde_string {
    ($($t:ty),*) => {$(
        impl Serialize for $t {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                String::deserialize(d)?
                    .parse()
                    .map_err(serde::de::Error::custom)
            }
        }
    )*};
}

serde_string!(Cpus, CpuList, DiskSerial, FsTag, Mac, Size);
