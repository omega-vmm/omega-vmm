//! A VM as its user describes it, in JSON or as flags, and its ports as the
//! REST API gives them.
//!
//! An error says all of why in its first message: clap and serde show no more.

mod console;
mod cpus;
mod device;
pub mod flags;
mod mac;
mod memory;
mod numa;
mod port;
mod serde_string;
mod size;
mod vm;

pub use console::ConsoleOutput;
pub use cpus::Cpus;
pub use device::{
    Device, Disk, DiskSerial, Fs, FsTag, Net, PcieLink, Rng, RootPort, Switch, Vfio, VfioUser,
    Vsock, Wire, port_id,
};
pub use mac::Mac;
pub use memory::{Memory, MemoryHotplug, MemoryRequest, NO_FS};
pub use numa::{CpuList, Node};
pub use pci_spec::aer::Error as PortError;
pub use pcie_link::Addr;
pub use port::{State, Status};
pub use size::Size;
pub use vm::{DEFAULT_CMDLINE, DEFAULT_CPUS, DEFAULT_MEMORY, Iommu, Vm};

#[cfg(test)]
mod tests;
