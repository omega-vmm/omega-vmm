//! A VMM that boots Linux, for x86-64 or arm64 on KVM and for arm64 on macOS's
//! Hypervisor.framework, on a PCI Express hierarchy of devices on links or
//! over vfio-user, optionally behind a virtio-iommu or VT-d; `omega-vmm
//! --help` and `omega-remote --help` say how to use it.

mod api;
mod device_manager;
mod host;
mod hypervisor;
mod prometheus;
mod signals;
mod terminal;
mod vcpu_exits;
mod vm;

pub use vm::{Consoles, OnReset, run};
