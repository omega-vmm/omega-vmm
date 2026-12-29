use crate::port::{Port, Status};
use crate::{ErrorMessage, Node};
use pci::{Access, Bdf, ConfigRequest};
use std::fmt::Debug;

/// The devices on one bus, device n at index n.
#[derive(Debug)]
pub(crate) struct Bus<C>(pub Vec<Node<C>>);

impl<C: Debug + Send + 'static> Bus<C> {
    /// Routes a request for a bridge that reached bus `number`: to one on it,
    /// or to that whose buses hold `bdf`.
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
        node.is_some_and(|n| n.config_request(to, off, access))
    }

    /// Numbers the buses below each device on bus `number` in turn, from
    /// `last + 1`; returns the last bus used.
    pub(crate) fn number_buses(&mut self, number: u8, mut last: u16) -> u16 {
        for n in &mut self.0 {
            last = n.number_buses(number, last + 1);
        }
        last
    }

    /// What each device is to the requests that route by it.
    pub(crate) fn routing(&self) -> Vec<crate::routing::Node> {
        self.0.iter().map(Node::routing).collect()
    }

    pub(crate) fn remove(self) {
        self.0.into_iter().for_each(Node::remove);
    }

    pub(crate) fn reset(&mut self) {
        self.0.iter_mut().for_each(Node::reset);
    }

    pub(crate) fn port(&self, id: &str) -> Option<&Port<C>> {
        self.0.iter().find_map(|n| n.port(id))
    }

    pub(crate) fn port_mut(&mut self, id: &str) -> Option<&mut Port<C>> {
        self.0.iter_mut().find_map(|n| n.port_mut(id))
    }

    pub(crate) fn set_forwarded(&mut self, forwarded: bool) {
        for n in &mut self.0 {
            n.set_forwarded(forwarded);
        }
    }

    pub(crate) fn route_errors(&mut self, number: u8, out: &mut Vec<ErrorMessage>) {
        for (i, n) in self.0.iter_mut().enumerate() {
            n.route_errors(Bdf::new(number, i as u8, 0), out);
        }
    }

    pub(crate) fn ports(&self, number: Option<u8>, out: &mut Vec<Status>) {
        for (i, n) in self.0.iter().enumerate() {
            n.ports(number.map(|bus| Bdf::new(bus, i as u8, 0)), out);
        }
    }
}
