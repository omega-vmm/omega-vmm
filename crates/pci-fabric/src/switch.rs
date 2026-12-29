use crate::bridge::Bridge;
use crate::bus::Bus;
use crate::port::{self, Port, Status};
use crate::{DOWNSTREAM_PORT, ErrorMessage, Node, PciDevice, UPSTREAM_PORT, routing};
use metrics::Count;
use pci::config_space::PortType;
use pci::dma::Requester;
use pci::{Access, Bdf, ConfigRequest, Doorbell, MsiSender};
use std::fmt::Debug;
use std::sync::Arc;

/// An upstream port and the downstream ports on its internal bus, each a
/// hot-plug slot named `<id>.<n>`.
#[derive(Debug)]
pub struct Switch<C = ()> {
    upstream: Bridge,
    ports: Bus<C>,
}

impl<C: Debug + Send + 'static> Switch<C> {
    /// Slot numbers are `first_slot` on.
    pub fn new(id: &str, ports: u8, first_slot: u16, msi_sender: &MsiSender) -> Self {
        let port = |n: u8| {
            let (kind, slot) = (PortType::Downstream, first_slot + u16::from(n));
            Port::new(
                &format!("{id}.{n}"),
                DOWNSTREAM_PORT,
                kind,
                n,
                slot,
                msi_sender.clone(),
            )
            .into()
        };
        Self {
            upstream: Bridge::new(UPSTREAM_PORT, PortType::Upstream, 0, None),
            ports: Bus((0..ports).map(port).collect()),
        }
    }

    pub(crate) fn number_buses(&mut self, bus: u8, next: u16) -> u16 {
        let last = match u8::try_from(next) {
            Ok(internal) => self.ports.number_buses(internal, next),
            Err(_) => next,
        };
        self.upstream.number(bus, next, last)
    }

    pub(crate) fn port(&self, id: &str) -> Option<&Port<C>> {
        self.ports.port(id)
    }

    /// Downstream port `id`, or one below it.
    pub fn port_mut(&mut self, id: &str) -> Option<&mut Port<C>> {
        self.ports.port_mut(id)
    }

    pub(crate) fn routing(&self) -> routing::Node {
        let ports = self.ports.0.iter().filter_map(Node::routing);
        routing::Node::Switch {
            upstream: self.upstream.routing(),
            ports: ports.collect(),
        }
    }

    pub(crate) fn ports(&self, out: &mut Vec<Status>) {
        self.ports.ports(self.upstream.secondary(), out);
    }
}

impl<C: Debug + Send + 'static> PciDevice for Switch<C> {
    fn config_request(&mut self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool {
        match to {
            ConfigRequest::Type0 { function: 0, .. } => {
                if self.upstream.access(off, access) {
                    self.ports.reset();
                }
                true
            }
            ConfigRequest::Type0 { .. } => false,
            ConfigRequest::Type1(bdf) => match self.upstream.secondary() {
                Some(bus) => self.ports.config_request(bus, bdf, off, access),
                None => false,
            },
        }
    }

    fn memory_request(&mut self, addr: u64, access: Access<'_>) -> bool {
        self.upstream.forwards(addr) && self.ports.memory_request(addr, access)
    }

    fn reset(&mut self) {
        self.upstream.reset();
        self.ports.reset();
    }

    fn doorbells(&self, out: &mut Vec<Doorbell>) {
        let from = out.len();
        self.ports.doorbells(out);
        port::forwarded(&self.upstream, out, from);
    }

    fn requesters(&self, _at: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        if let Some(bus) = self.upstream.secondary() {
            self.ports.requesters(bus, out);
        }
    }

    fn counts(&self, out: &mut Vec<Count>) {
        self.ports.counts(out);
    }

    fn set_forwarded(&mut self, forwarded: bool) {
        self.ports
            .set_forwarded(forwarded && self.upstream.bus_master());
    }

    fn route_errors(&mut self, at: Bdf, out: &mut Vec<ErrorMessage>) {
        let mut received = Vec::new();
        if let Some(bus) = self.upstream.secondary() {
            self.ports.route_errors(bus, &mut received);
        }
        self.upstream.route_errors(at, received, out);
    }
}
