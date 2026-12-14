use super::bridge::Bridge;
use super::config_space::PortType;
use super::port::{self, Port};
use super::{Access, Bdf, Bus, Cfg, DOWNSTREAM_PORT, Device, Doorbell, Irq, UPSTREAM_PORT};
use crate::dma::Requester;
use omega_vmm_api::config;
use omega_vmm_api::config::Status;
use std::sync::Arc;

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
            let name = format!("{id}.{n}");
            Box::new(Port::new(
                &name,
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

impl Device for Switch {
    fn cfg(&mut self, to: Cfg, off: u16, access: Access<'_>) -> bool {
        match to {
            Cfg::Type0 { function: 0 } => {
                if self.upstream.access(off, access) {
                    self.ports.reset();
                }
                true
            }
            Cfg::Type0 { .. } => false,
            Cfg::Type1(bdf) => match self.upstream.secondary() {
                Some(bus) => self.ports.cfg(bus, bdf, off, access),
                None => false,
            },
        }
    }

    fn mem(&mut self, addr: u64, access: Access<'_>) -> bool {
        self.upstream.forwards(addr) && self.ports.mem(addr, access)
    }

    fn number_buses(&mut self, bus: u8, next: u16) -> u16 {
        let last = match u8::try_from(next) {
            Ok(internal) => self.ports.number_buses(internal, next),
            Err(_) => next,
        };
        self.upstream.number(bus, next, last)
    }

    fn reset(&mut self) {
        self.upstream.cfg.reset();
        self.ports.reset();
    }

    fn port(&mut self, id: &str) -> Option<&mut Port> {
        self.ports.port(id)
    }

    fn config(&self) -> Option<config::Device> {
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

    fn ports(&self, _at: Option<Bdf>, out: &mut Vec<Status>) {
        self.ports.ports(self.upstream.secondary(), out);
    }
}
