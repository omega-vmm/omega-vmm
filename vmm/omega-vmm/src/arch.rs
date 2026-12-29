//! What depends on the guest's architecture: its address map, how its CPUs
//! are numbered and firmware describes them, how Linux starts, and where
//! the platform's devices are.

#[cfg(target_arch = "x86_64")]
mod x86_64;

#[cfg(target_arch = "x86_64")]
pub(crate) use x86_64::*;
