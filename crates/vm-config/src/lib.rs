//! A VM as its user describes it, in JSON or as flags, and its ports as the
//! REST API gives them.

mod config;
pub mod flags;

pub use config::{
    Addr, ConsoleOutput, CpuList, Cpus, DEFAULT_CMDLINE, DEFAULT_CPUS, DEFAULT_MEMORY, Device,
    Disk, Iommu, Mac, Net, Node, PcieLink, PortError, RootPort, Size, State, Status, Switch, Vfio,
    VfioUser, Vm, Vsock, Wire, port_id,
};
