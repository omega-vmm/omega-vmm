//! A PCI Express hierarchy built the way hardware routes it: each bridge
//! forwards configuration requests by bus number and memory requests by its
//! windows, so anything on the far side of a link, a switch included, sees
//! only the requests a real link would carry.

mod bridge;
mod bus;
pub mod config_space;
pub mod dma;
pub mod msix;
pub mod port;
pub mod root;
pub mod switch;

pub use bus::Bus;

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

pub const VENDOR: u16 = 0x1234;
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
pub enum Cfg {
    /// For a function of the device on `bus` that receives it: 0 to 7, or
    /// to 255 with ARI.
    Type0 { bus: u8, function: u8 },
    /// For a bus below it.
    Type1(Bdf),
}

/// A read or write of bytes, within one DW for configuration space.
#[derive(Debug)]
pub enum Access<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

impl Access<'_> {
    pub const fn size(&self) -> usize {
        match self {
            Access::Read(d) => d.len(),
            Access::Write(d) => d.len(),
        }
    }

    pub const fn is_write(&self) -> bool {
        matches!(self, Access::Write(_))
    }

    pub const fn reborrow(&mut self) -> Access<'_> {
        match self {
            Access::Read(d) => Access::Read(d),
            Access::Write(d) => Access::Write(d),
        }
    }

    /// At most the first `n` bytes.
    #[must_use]
    pub(crate) fn truncate(self, n: usize) -> Self {
        match self {
            Access::Read(d) => {
                let n = n.min(d.len());
                Access::Read(&mut d[..n])
            }
            Access::Write(d) => Access::Write(&d[..n.min(d.len())]),
        }
    }

    /// Completes an access nothing claimed: reads return all ones.
    pub(crate) fn unclaimed(self) {
        if let Access::Read(d) = self {
            d.fill(0xff);
        }
    }
}

/// Whatever is on the downstream end of a link, or on bus 0.
pub trait Device: Send + fmt::Debug {
    /// False is an Unsupported Request.
    fn cfg(&mut self, to: Cfg, off: u16, access: Access<'_>) -> bool;
    /// False if no function claims `addr`.
    fn mem(&mut self, addr: u64, access: Access<'_>) -> bool;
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
    fn port(&mut self, _id: &str) -> Option<&mut Port> {
        None
    }
    /// None for what the VMM adds itself, such as the console.
    fn config(&self) -> Option<config::Device> {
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

/// Delivers MSI writes.
#[derive(Clone)]
pub struct Irq(Arc<dyn Fn(u64, u32) + Send + Sync>);

impl Irq {
    pub fn new<F: Fn(u64, u32) + Send + Sync + 'static>(f: F) -> Self {
        Self(Arc::new(f))
    }

    pub fn msi(&self, addr: u64, data: u32) {
        (self.0)(addr, data);
    }
}

impl fmt::Debug for Irq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Irq")
    }
}

/// The address and data of each message an `Irq` sent.
pub type Msis = Arc<std::sync::Mutex<Vec<(u64, u32)>>>;

/// An `Irq` that records each message, for tests.
pub fn recording_irq() -> (Irq, Msis) {
    let msis = Msis::default();
    let log = Arc::clone(&msis);
    (Irq::new(move |a, d| log.lock().unwrap().push((a, d))), msis)
}

#[cfg(test)]
mod tests;
