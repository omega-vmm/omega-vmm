//! The machines that guests find themselves in: for each architecture its
//! address map and the devices in it, how its CPUs are numbered and firmware
//! describes them, and how Linux starts.
//!
//! All of it is of the guest's architecture alone, and builds and is tested
//! on a host of any; what runs a guest is not here.

pub mod aarch64;
pub mod acpi;
mod arch;
mod bus;
mod device;
mod error;
#[cfg(test)]
mod golden;
mod initramfs;
mod line;
mod linux;
mod machine;
pub mod numa;
mod serial;
mod stop;
mod vtd;
pub mod x86_64;

pub use aarch64::Aarch64;
pub use arch::{Arch, Map, Topology};
pub use bus::{Bus, Labels, Target};
pub use device::{OnMmio, OnPorts, Parts, PlatformDevice, Region};
pub use error::{KernelError, MachineError, Result};
pub use line::Line;
pub use linux::Linux;
pub use machine::{Machine, mmio64};
pub use serial::{SerialDevice, SerialInput};
pub use stop::{Stop, StopReason};
pub use x86_64::X86_64;
