use crate::device::Slot;
use crate::port::{Port, Status};
use crate::switch::Switch;
use crate::{ErrorMessage, PciDevice, Peer, routing};
use pci::{Access, Bdf, ConfigRequest};
use std::fmt::Debug;
use std::ops::RangeInclusive;
use std::sync::Arc;

/// A device of the hierarchy, or a part of the hierarchy itself.
///
/// A root bus has devices and root ports; a port has a device or a switch,
/// whose own bus has its downstream ports. `C` is what each port keeps of
/// what is in it.
#[derive(Debug)]
pub enum Node<C = ()> {
    Device(Arc<Slot>),
    Link(Arc<dyn Peer>),
    Port(Box<Port<C>>),
    Switch(Box<Switch<C>>),
}

impl<C: Debug + Send + 'static> Node<C> {
    /// A configuration request to a port or a switch, or through one to
    /// another: none goes to a device by here.
    pub(crate) fn config_request(
        &mut self,
        to: ConfigRequest,
        off: u16,
        access: Access<'_>,
    ) -> bool {
        match self {
            Self::Device(_) | Self::Link(_) => false,
            Self::Port(p) => p.config_request(to, off, access),
            Self::Switch(s) => s.config_request(to, off, access),
        }
    }

    pub(crate) fn reset(&mut self) {
        match self {
            Self::Device(d) => drop(d.with(PciDevice::reset)),
            Self::Link(l) => l.begin_reset(),
            Self::Port(p) => p.reset(),
            Self::Switch(s) => s.reset(),
        }
    }

    /// Takes this out of the hierarchy: nothing reaches a device of it once
    /// this returns, and nothing waits for one on a link.
    pub(crate) fn remove(self) {
        match self {
            Self::Device(d) => d.remove(),
            Self::Link(l) => l.close(),
            Self::Port(mut p) => p.empty(),
            Self::Switch(s) => s.remove(),
        }
    }

    /// False once the device is gone without being unplugged: the far end of
    /// its link closed it.
    pub(crate) fn present(&self) -> bool {
        !matches!(self, Self::Link(l) if l.is_closed())
    }

    /// Says whether the ports above forward requests from here. A link's
    /// ask the routing.
    pub(crate) fn set_forwarded(&mut self, forwarded: bool) {
        match self {
            Self::Device(d) => drop(d.with(|d| d.set_forwarded(forwarded))),
            Self::Link(_) => {}
            Self::Port(p) => p.set_forwarded(forwarded),
            Self::Switch(s) => s.set_forwarded(forwarded),
        }
    }

    /// Routes the Error Messages at or below this, which is at `at`, toward
    /// the Root Complex: appends those it sends upstream.
    pub(crate) fn route_errors(&mut self, at: Bdf, out: &mut Vec<ErrorMessage>) {
        match self {
            Self::Device(_) => {}
            Self::Link(l) => l.take_errors(out),
            Self::Port(p) => p.route_errors(at, out),
            Self::Switch(s) => s.route_errors(at, out),
        }
    }

    /// The buses below, for a port.
    pub(crate) fn buses(&self) -> Option<RangeInclusive<u8>> {
        match self {
            Self::Port(p) => p.buses(),
            Self::Device(_) | Self::Link(_) | Self::Switch(_) => None,
        }
    }

    /// Numbers the buses below as firmware does at boot, depth first from
    /// `next`, this being on `bus`; returns the last bus used.
    pub(crate) fn number_buses(&mut self, bus: u8, next: u16) -> u16 {
        match self {
            Self::Device(_) | Self::Link(_) => next - 1,
            Self::Port(p) => p.number_buses(bus, next),
            Self::Switch(s) => s.number_buses(bus, next),
        }
    }

    pub(crate) fn port(&self, id: &str) -> Option<&Port<C>> {
        match self {
            Self::Device(_) | Self::Link(_) => None,
            Self::Port(p) => p.find(id),
            Self::Switch(s) => s.port(id),
        }
    }

    pub(crate) fn port_mut(&mut self, id: &str) -> Option<&mut Port<C>> {
        match self {
            Self::Device(_) | Self::Link(_) => None,
            Self::Port(p) => p.find_mut(id),
            Self::Switch(s) => s.port_mut(id),
        }
    }

    /// Appends each port at or below this, which is at `at` once its bus is
    /// numbered.
    pub(crate) fn ports(&self, at: Option<Bdf>, out: &mut Vec<Status>) {
        match self {
            Self::Device(_) | Self::Link(_) => {}
            Self::Port(p) => p.ports(at, out),
            Self::Switch(s) => s.ports(out),
        }
    }

    /// Whether an IOMMU translates the requests of everything below.
    pub(crate) fn iommu(&self) -> bool {
        matches!(self, Self::Port(p) if p.iommu())
    }

    /// What this is to the requests that route by it.
    pub(crate) fn routing(&self) -> routing::Node {
        match self {
            Self::Device(d) => routing::Node::Device(Arc::clone(d)),
            Self::Link(l) => routing::Node::Link(Arc::clone(l)),
            Self::Port(p) => p.routing(),
            Self::Switch(s) => s.routing(),
        }
    }
}

impl<C> From<Box<dyn PciDevice>> for Node<C> {
    fn from(device: Box<dyn PciDevice>) -> Self {
        Self::Device(Arc::new(Slot::new(device)))
    }
}

impl<C, D: PciDevice + 'static> From<Box<D>> for Node<C> {
    fn from(device: Box<D>) -> Self {
        let device: Box<dyn PciDevice> = device;
        Self::from(device)
    }
}

impl<C, P: Peer + 'static> From<Arc<P>> for Node<C> {
    fn from(peer: Arc<P>) -> Self {
        Self::Link(peer)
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
