//! Virtio devices the VMM implements itself, on the virtio 1.4 PCI
//! transport. Each runs its queues on worker threads from `DRIVER_OK` to
//! reset; a write to a queue's notify address signals its eventfd, which
//! KVM signals itself once the address is a `Doorbell`. `VhostUser` has
//! another process run the queues, on those same eventfds.

mod blk;
mod console;
mod device;
#[cfg(target_os = "linux")]
mod fs;
mod interrupt;
mod iommu;
mod mem;
mod net;
mod queue;
mod rng;
mod transport;
#[cfg(target_os = "linux")]
mod vhost_user;
mod vsock;
mod worker;

pub use blk::{Blk, BlkConfig};
pub use console::Console;
pub use device::VirtioDevice;
pub(crate) use device::{DeviceConfig, read};
pub(crate) use interrupt::{Interrupt, QueueCounts};
pub use iommu::{Endpoints, Iommu};
pub use mem::{HotplugMemory, Mem};
pub use net::Net;
pub use queue::Virtqueue;
pub(crate) use queue::{Broken, DescriptorChain, IoVecs, pieces};
pub use rng::Rng;
pub use transport::VirtioPci;
#[cfg(target_os = "linux")]
pub use vhost_user::{VhostUser, VhostUserConfig};
pub use vsock::Vsock;
pub use worker::Workers;
pub(crate) use worker::{Handler, Poll, readable};

#[cfg(test)]
mod tests;
