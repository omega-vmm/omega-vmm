//! Endpoints with VFIO's interface: served over vfio-user, or on this host
//! and bound to vfio-pci. The device keeps its own configuration space;
//! the VMM keeps the BARs, which the client must place, and sends the
//! device's MSI and MSI-X messages, since VFIO signals interrupts as
//! eventfds, so it keeps the MSI-X table too. There is no I/O space. A
//! vfio-user PF given VF sockets gets SR-IOV and ARI capabilities, and each
//! VF socket serves one VF.

#![cfg(target_os = "linux")]

mod caps;
mod device;
mod dma_buf;
mod function;
mod host;
mod irqs;
mod msi;
mod user;
mod vectors;
mod vfio;

pub use device::VfioDevice;
pub use dma_buf::DmaBuf;
pub use host::Host;
pub use user::Client;
pub use vfio::Vfio;
