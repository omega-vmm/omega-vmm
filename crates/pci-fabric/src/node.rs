use crate::port::{Port, Status};
use crate::switch::Switch;
use crate::{PciDevice, routing};
use pci::Bdf;
use std::fmt::Debug;
use std::ops::RangeInclusive;

/// A device of the hierarchy, or a part of the hierarchy itself.
///
/// A root bus has devices and root ports; a port has a device or a switch,
/// whose own bus has its downstream ports. `C` is what each port keeps of
/// what is in it.
#[derive(Debug)]
pub enum Node<C = ()> {
    Device(Box<dyn PciDevice>),
    Port(Box<Port<C>>),
    Switch(Box<Switch<C>>),
}

impl<C: Debug + Send + 'static> Node<C> {
    /// As what answers requests, whichever it is.
    pub(crate) fn device(&self) -> &dyn PciDevice {
        match self {
            Self::Device(d) => &**d,
            Self::Port(p) => &**p,
            Self::Switch(s) => &**s,
        }
    }

    pub(crate) fn device_mut(&mut self) -> &mut dyn PciDevice {
        match self {
            Self::Device(d) => &mut **d,
            Self::Port(p) => &mut **p,
            Self::Switch(s) => &mut **s,
        }
    }

    /// The buses below, for a port.
    pub(crate) fn buses(&self) -> Option<RangeInclusive<u8>> {
        match self {
            Self::Port(p) => p.buses(),
            Self::Device(_) | Self::Switch(_) => None,
        }
    }

    /// Numbers the buses below as firmware does at boot, depth first from
    /// `next`, this being on `bus`; returns the last bus used.
    pub(crate) fn number_buses(&mut self, bus: u8, next: u16) -> u16 {
        match self {
            Self::Device(_) => next - 1,
            Self::Port(p) => p.number_buses(bus, next),
            Self::Switch(s) => s.number_buses(bus, next),
        }
    }

    pub(crate) fn port(&self, id: &str) -> Option<&Port<C>> {
        match self {
            Self::Device(_) => None,
            Self::Port(p) => p.find(id),
            Self::Switch(s) => s.port(id),
        }
    }

    pub(crate) fn port_mut(&mut self, id: &str) -> Option<&mut Port<C>> {
        match self {
            Self::Device(_) => None,
            Self::Port(p) => p.find_mut(id),
            Self::Switch(s) => s.port_mut(id),
        }
    }

    /// Appends each port at or below this, which is at `at` once its bus is
    /// numbered.
    pub(crate) fn ports(&self, at: Option<Bdf>, out: &mut Vec<Status>) {
        match self {
            Self::Device(_) => {}
            Self::Port(p) => p.ports(at, out),
            Self::Switch(s) => s.ports(out),
        }
    }

    /// Whether an IOMMU translates the requests of everything below.
    pub(crate) fn iommu(&self) -> bool {
        matches!(self, Self::Port(p) if p.iommu())
    }

    /// What this is to the routing of requests and completions from below
    /// the root ports; None if it routes none.
    pub(crate) fn routing(&self) -> Option<routing::Node> {
        match self {
            Self::Device(d) => d.link().map(routing::Node::Link),
            Self::Port(p) => Some(p.routing()),
            Self::Switch(s) => Some(s.routing()),
        }
    }
}

impl<C> From<Box<dyn PciDevice>> for Node<C> {
    fn from(device: Box<dyn PciDevice>) -> Self {
        Self::Device(device)
    }
}

impl<C, D: PciDevice + 'static> From<Box<D>> for Node<C> {
    fn from(device: Box<D>) -> Self {
        Self::Device(device)
    }
}

impl<C> From<Port<C>> for Node<C> {
    fn from(port: Port<C>) -> Self {
        Self::Port(Box::new(port))
    }
}

impl<C> From<Switch<C>> for Node<C> {
    fn from(switch: Switch<C>) -> Self {
        Self::Switch(Box::new(switch))
    }
}
