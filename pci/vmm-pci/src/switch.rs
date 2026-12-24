use super::bridge::Bridge;
use super::config_space::PortType;
use super::port::{self, Port};
use super::{
    Access, Bdf, Bus, ConfigRequest, Count, DOWNSTREAM_PORT, Doorbell, ErrorMessage, Irq,
    PciDevice, UPSTREAM_PORT, routing,
};
use crate::dma::Requester;
use std::sync::Arc;
use vmm_api::config;
use vmm_api::config::Status;

/// An upstream port and the downstream ports on its internal bus, each a
/// hot-plug slot named `<id>.<n>`.
#[derive(Debug)]
pub struct Switch {
    id: String,
    upstream: Bridge,
    ports: Bus<Port>,
}

impl Switch {
    /// Slot numbers are `first_slot` on.
    pub fn new(id: &str, ports: u8, first_slot: u16, irq: &Irq) -> Self {
        let port = |n: u8| {
            let (kind, slot) = (PortType::Downstream, first_slot + u16::from(n));
            Box::new(Port::new(
                &config::port_id(id, n.into()),
                DOWNSTREAM_PORT,
                kind,
                n,
                slot,
                irq.clone(),
            ))
        };
        Self {
            id: id.to_owned(),
            upstream: Bridge::new(UPSTREAM_PORT, PortType::Upstream, 0, None),
            ports: Bus((0..ports).map(port).collect()),
        }
    }
}

impl PciDevice for Switch {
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

    fn number_buses(&mut self, bus: u8, next: u16) -> u16 {
        let last = match u8::try_from(next) {
            Ok(internal) => self.ports.number_buses(internal, next),
            Err(_) => next,
        };
        self.upstream.number(bus, next, last)
    }

    fn reset(&mut self) {
        self.upstream.reset();
        self.ports.reset();
    }

    fn port(&mut self, id: &str) -> Option<&mut Port> {
        self.ports.port(id)
    }

    fn device_config(&self) -> Option<config::Device> {
        Some(config::Device::Switch(config::Switch {
            id: self.id.clone(),
            ports: self.ports.0.iter().map(|p| p.device()).collect(),
        }))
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

    fn routing(&self) -> Option<routing::Node> {
        let ports = self.ports.0.iter().filter_map(|p| p.routing());
        Some(routing::Node::Switch {
            upstream: self.upstream.routing(),
            ports: ports.collect(),
        })
    }

    fn ports(&self, _at: Option<Bdf>, out: &mut Vec<Status>) {
        self.ports.ports(self.upstream.secondary(), out);
    }

    fn counts(&self, out: &mut Vec<Count>) {
        self.ports.counts(out);
    }

    fn route_errors(&mut self, at: Bdf, out: &mut Vec<ErrorMessage>) {
        let mut received = Vec::new();
        if let Some(bus) = self.upstream.secondary() {
            self.ports.route_errors(bus, &mut received);
        }
        self.upstream.route_errors(at, received, out);
    }
}
