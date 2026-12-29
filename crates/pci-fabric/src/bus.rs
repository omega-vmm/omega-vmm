use crate::port::{Port, Status};
use crate::{ErrorMessage, Node};
use metrics::Count;
use pci::dma::Requester;
use pci::{Access, Bdf, ConfigRequest, Doorbell};
use std::fmt::Debug;
use std::sync::Arc;

/// The devices on one bus, device n at index n.
#[derive(Debug)]
pub(crate) struct Bus<C>(pub Vec<Node<C>>);

impl<C: Debug + Send + 'static> Bus<C> {
    /// Routes a request that reached bus `number`: to a device on it, or
    /// to the bridge whose buses hold `bdf`.
    pub(crate) fn config_request(
        &mut self,
        number: u8,
        bdf: Bdf,
        off: u16,
        access: Access<'_>,
    ) -> bool {
        let (node, to) = if bdf.bus == number {
            let function = bdf.devfn & 7;
            (
                self.0.get_mut(usize::from(bdf.devfn >> 3)),
                ConfigRequest::Type0 {
                    bus: number,
                    function,
                },
            )
        } else {
            let mut below = self.0.iter_mut();
            let node = below.find(|n| n.buses().is_some_and(|b| b.contains(&bdf.bus)));
            (node, ConfigRequest::Type1(bdf))
        };
        node.is_some_and(|n| n.device_mut().config_request(to, off, access))
    }

    pub(crate) fn memory_request(&mut self, addr: u64, mut access: Access<'_>) -> bool {
        self.0
            .iter_mut()
            .any(|n| n.device_mut().memory_request(addr, access.reborrow()))
    }

    /// Numbers the buses below each device on bus `number` in turn, from
    /// `last + 1`; returns the last bus used.
    pub(crate) fn number_buses(&mut self, number: u8, mut last: u16) -> u16 {
        for n in &mut self.0 {
            last = n.number_buses(number, last + 1);
        }
        last
    }

    pub(crate) fn reset(&mut self) {
        self.0.iter_mut().for_each(|n| n.device_mut().reset());
    }

    pub(crate) fn port(&self, id: &str) -> Option<&Port<C>> {
        self.0.iter().find_map(|n| n.port(id))
    }

    pub(crate) fn port_mut(&mut self, id: &str) -> Option<&mut Port<C>> {
        self.0.iter_mut().find_map(|n| n.port_mut(id))
    }

    pub(crate) fn doorbells(&self, out: &mut Vec<Doorbell>) {
        self.0.iter().for_each(|n| n.device().doorbells(out));
    }

    /// Each device, with its address on bus `number`.
    pub(crate) fn devices(&self, number: u8) -> impl Iterator<Item = (Bdf, &Node<C>)> {
        (self.0.iter().enumerate()).map(move |(i, n)| (Bdf::new(number, i as u8, 0), n))
    }

    pub(crate) fn requesters(&self, number: u8, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        for (at, n) in self.devices(number) {
            n.device().requesters(at, out);
        }
    }

    pub(crate) fn set_forwarded(&mut self, forwarded: bool) {
        for n in &mut self.0 {
            n.device_mut().set_forwarded(forwarded);
        }
    }

    pub(crate) fn route_errors(&mut self, number: u8, out: &mut Vec<ErrorMessage>) {
        for (i, n) in self.0.iter_mut().enumerate() {
            n.device_mut()
                .route_errors(Bdf::new(number, i as u8, 0), out);
        }
    }

    pub(crate) fn counts(&self, out: &mut Vec<Count>) {
        self.0.iter().for_each(|n| n.device().counts(out));
    }

    pub(crate) fn ports(&self, number: Option<u8>, out: &mut Vec<Status>) {
        for (i, n) in self.0.iter().enumerate() {
            n.ports(number.map(|bus| Bdf::new(bus, i as u8, 0)), out);
        }
    }
}
