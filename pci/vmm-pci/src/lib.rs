//! A PCI Express hierarchy built the way hardware routes it: each bridge
//! forwards configuration requests by bus number and memory requests by its
//! windows, so anything on the far side of a link, a switch included, sees
//! only the requests a real link would carry.

mod bridge;
mod bus;
pub mod config_space;
pub mod msix;
pub mod port;
pub mod root;
pub mod switch;

pub use bus::Bus;

use crate::config;
use crate::config::Status;
use config_space::PciId;
pub use pcie_spec::Bdf;
use port::Port;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;

pub const VENDOR: u16 = 0x1234;
pub const HOST_BRIDGE: PciId = PciId {
    vendor: VENDOR,
    device: 0x0e00,
    class: 0x060000,
    revision: 1,
};
pub const ROOT_PORT: PciId = PciId {
    device: 0x0e01,
    class: 0x060400,
    ..HOST_BRIDGE
};
pub const UPSTREAM_PORT: PciId = PciId {
    device: 0x0e02,
    ..ROOT_PORT
};
pub const DOWNSTREAM_PORT: PciId = PciId {
    device: 0x0e03,
    ..ROOT_PORT
};

/// A configuration request as it crosses a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cfg {
    /// For a function of the device that receives it: 0 to 7, or to 255
    /// with ARI.
    Type0 { function: u8 },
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
    pub fn size(&self) -> usize {
        match self {
            Access::Read(d) => d.len(),
            Access::Write(d) => d.len(),
        }
    }

    pub fn is_write(&self) -> bool {
        matches!(self, Access::Write(_))
    }

    pub fn reborrow(&mut self) -> Access<'_> {
        match self {
            Access::Read(d) => Access::Read(d),
            Access::Write(d) => Access::Write(d),
        }
    }

    /// At most the first `n` bytes.
    pub fn truncate(self, n: usize) -> Self {
        match self {
            Access::Read(d) => {
                let n = n.min(d.len());
                Access::Read(&mut d[..n])
            }
            Access::Write(d) => Access::Write(&d[..n.min(d.len())]),
        }
    }

    /// Completes an access nothing claimed: reads return all ones.
    pub fn unclaimed(self) {
        if let Access::Read(d) = self {
            d.fill(0xff);
        }
    }
}

/// Whatever is on the downstream end of a link, or on bus 0.
pub trait Device: Send + fmt::Debug {
    /// False is an Unsupported Request.
    fn cfg(&mut self, to: Cfg, off: u16, access: Access) -> bool;
    /// False if no function claims `addr`.
    fn mem(&mut self, addr: u64, access: Access) -> bool;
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
}

/// Delivers MSI writes.
#[derive(Clone)]
pub struct Irq(Arc<dyn Fn(u64, u32) + Send + Sync>);

impl Irq {
    pub fn new(f: impl Fn(u64, u32) + Send + Sync + 'static) -> Self {
        Irq(Arc::new(f))
    }

    pub fn msi(&self, addr: u64, data: u32) {
        (self.0)(addr, data)
    }
}

impl fmt::Debug for Irq {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("Irq")
    }
}

#[cfg(test)]
pub type Msis = Arc<std::sync::Mutex<Vec<(u64, u32)>>>;

/// An Irq that records each message.
#[cfg(test)]
pub fn recording_irq() -> (Irq, Msis) {
    let msis = Msis::default();
    let log = msis.clone();
    (Irq::new(move |a, d| log.lock().unwrap().push((a, d))), msis)
}

#[cfg(test)]
mod tests;
