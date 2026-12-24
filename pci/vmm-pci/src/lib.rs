//! A PCI Express hierarchy built the way hardware routes it: each bridge
//! forwards configuration requests by bus number and memory requests by its
//! windows, so anything on the far side of a link, a switch included, sees
//! only the requests a real link would carry.

mod aer;
mod bridge;
mod bus;
pub mod config_space;
mod count;
pub mod dma;
pub mod port;
pub mod root;
pub mod routing;
pub mod switch;

pub use aer::{ErrorMessage, Severity};
pub use bus::Bus;
pub use count::{Count, Counter, Durations, Histogram, Value};
pub use pci_irq::{Access, Irq, Msis, recording_irq};

use crate::dma::Requester;
use config_space::PciId;
pub use pci_spec::Bdf;
use port::Port;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;
use vmm_api::config;
use vmm_api::config::Status;
use vmm_sys_util::eventfd::EventFd;

const VENDOR: u16 = 0x1234;
pub(crate) const HOST_BRIDGE: PciId = PciId {
    vendor: VENDOR,
    device: 0x0e00,
    class: 0x0006_0000,
    revision: 1,
};
pub(crate) const ROOT_PORT: PciId = PciId {
    device: 0x0e01,
    class: 0x0006_0400,
    ..HOST_BRIDGE
};
pub(crate) const UPSTREAM_PORT: PciId = PciId {
    device: 0x0e02,
    ..ROOT_PORT
};
pub(crate) const DOWNSTREAM_PORT: PciId = PciId {
    device: 0x0e03,
    ..ROOT_PORT
};

/// A configuration request as it crosses a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigRequest {
    /// For a function of the device on `bus` that receives it: 0 to 7, or
    /// to 255 with ARI.
    Type0 { bus: u8, function: u8 },
    /// For a bus below it.
    Type1(Bdf),
}

/// Whatever is on the downstream end of a link, or on bus 0.
pub trait PciDevice: Send + fmt::Debug {
    /// False is an Unsupported Request.
    fn config_request(&mut self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool;
    /// False if no function claims `addr`.
    fn memory_request(&mut self, addr: u64, access: Access<'_>) -> bool;
    /// The buses below, for a bridge on bus 0.
    fn buses(&self) -> Option<RangeInclusive<u8>> {
        None
    }
    /// Numbers the buses below as firmware does at boot, depth first from
    /// `next`, this device being on `bus`; returns the last bus used.
    fn number_buses(&mut self, _bus: u8, next: u16) -> u16 {
        next - 1
    }
    /// Conventional Reset: power cycle, hot reset or secondary bus reset.
    fn reset(&mut self) {}
    /// False once the device is gone without being unplugged, as when the
    /// far end of its link closes.
    fn present(&self) -> bool {
        true
    }
    fn port(&mut self, _id: &str) -> Option<&mut Port> {
        None
    }
    /// None for what the VMM adds itself, such as the console.
    fn device_config(&self) -> Option<config::Device> {
        None
    }
    /// Appends each hot-plug port at or below this device, which is at
    /// `at` once its bus is numbered.
    fn ports(&self, _at: Option<Bdf>, _out: &mut Vec<Status>) {}
    /// Appends each doorbell that a memory write from the CPU would reach.
    fn doorbells(&self, _out: &mut Vec<Doorbell>) {}
    /// Appends each function at or below this device, which is at `at`,
    /// that masters DMA, by its Requester ID.
    fn requesters(&self, _at: Bdf, _out: &mut Vec<(Bdf, Arc<Requester>)>) {}
    /// Whether an IOMMU translates the requests of everything below.
    fn iommu(&self) -> bool {
        false
    }
    /// What this device is to the routing of requests and completions from
    /// below the root ports; None if it routes none, as by default.
    fn routing(&self) -> Option<routing::Node> {
        None
    }
    /// Routes the Error Messages at or below this device, which is at
    /// `at`, toward the Root Complex: appends those it sends upstream.
    fn route_errors(&mut self, _at: Bdf, _out: &mut Vec<ErrorMessage>) {}
    /// Appends what this device and those below have counted.
    fn counts(&self, _out: &mut Vec<Count>) {}
}

/// An address whose writes only signal `fd`, so the hypervisor can signal
/// it without leaving the kernel.
#[derive(Clone, Debug)]
pub struct Doorbell {
    pub addr: u64,
    pub fd: Arc<EventFd>,
}

/// Has the hypervisor signal a doorbell itself (true), or stop (false).
#[derive(Clone)]
pub struct IoEvents(Arc<SetDoorbell>);

type SetDoorbell = dyn Fn(&Doorbell, bool) + Send + Sync;

impl IoEvents {
    pub fn new<F: Fn(&Doorbell, bool) + Send + Sync + 'static>(f: F) -> Self {
        Self(Arc::new(f))
    }

    pub fn set(&self, doorbell: &Doorbell, on: bool) {
        (self.0)(doorbell, on);
    }
}

impl fmt::Debug for IoEvents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IoEvents")
    }
}

impl PartialEq for Doorbell {
    fn eq(&self, other: &Self) -> bool {
        self.addr == other.addr && Arc::ptr_eq(&self.fd, &other.fd)
    }
}

#[cfg(test)]
mod tests;
