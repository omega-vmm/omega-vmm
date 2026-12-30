//! What runs the guest: KVM on Linux, Hypervisor.framework on macOS. Each is
//! a [`Vm`] with a [`Vcpu`], and one is compiled in; the vCPUs' threads are
//! the same for both.

mod descriptor_limit;
mod exit_durations;
mod failures;
#[cfg(target_os = "macos")]
pub mod hvf;
#[cfg(target_os = "linux")]
pub mod kvm;
mod metrics;
mod run;
mod vcpu;
mod vm;

pub use exit_durations::Access;
#[cfg(target_os = "macos")]
pub use hvf::Vm as Hypervisor;
#[cfg(target_os = "linux")]
pub use kvm::Vm as Hypervisor;
pub use metrics::Metrics;
pub use vcpu::{Exit, Vcpu};
pub use vm::{Exits, Hotplug, Memory, Vm};

/// The architecture of the guests that the hypervisor runs.
pub type Arch = <Hypervisor as Vm>::Arch;
