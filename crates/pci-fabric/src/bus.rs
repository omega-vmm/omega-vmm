use super::port::{Port, Status};
use super::{ErrorMessage, PciDevice};
use metrics::Count;
use pci::dma::Requester;
use pci::{Access, Bdf, ConfigRequest, Doorbell};
use std::sync::Arc;

/// The devices on one bus, device n at index n.
#[derive(Debug)]
pub struct Bus<D: ?Sized = dyn PciDevice>(pub Vec<Box<D>>);

impl<D: PciDevice + ?Sized> Bus<D> {
    /// Routes a request that reached bus `number`: to a device on it, or
    /// to the bridge whose buses hold `bdf`.
    pub fn config_request(&mut self, number: u8, bdf: Bdf, off: u16, access: Access<'_>) -> bool {
        let (dev, to) = if bdf.bus == number {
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
            let dev = below.find(|d| d.buses().is_some_and(|b| b.contains(&bdf.bus)));
            (dev, ConfigRequest::Type1(bdf))
        };
        dev.is_some_and(|d| d.config_request(to, off, access))
    }

    pub fn memory_request(&mut self, addr: u64, mut access: Access<'_>) -> bool {
        self.0
            .iter_mut()
            .any(|d| d.memory_request(addr, access.reborrow()))
    }

    /// Numbers the buses below each device on bus `number` in turn, from
    /// `last + 1`; returns the last bus used.
    pub fn number_buses(&mut self, number: u8, mut last: u16) -> u16 {
        for d in &mut self.0 {
            last = d.number_buses(number, last + 1);
        }
        last
    }

    pub fn reset(&mut self) {
        self.0.iter_mut().for_each(|d| d.reset());
    }

    pub fn port(&mut self, id: &str) -> Option<&mut Port> {
        self.0.iter_mut().find_map(|d| d.port(id))
    }

    pub fn doorbells(&self, out: &mut Vec<Doorbell>) {
        self.0.iter().for_each(|d| d.doorbells(out));
    }

    /// Each device, with its address on bus `number`.
    pub fn devices(&self, number: u8) -> impl Iterator<Item = (Bdf, &D)> {
        (self.0.iter().enumerate()).map(move |(n, d)| (Bdf::new(number, n as u8, 0), &**d))
    }

    pub fn requesters(&self, number: u8, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        for (at, d) in self.devices(number) {
            d.requesters(at, out);
        }
    }

    pub fn set_forwarded(&mut self, forwarded: bool) {
        self.0.iter_mut().for_each(|d| d.set_forwarded(forwarded));
    }

    pub fn route_errors(&mut self, number: u8, out: &mut Vec<ErrorMessage>) {
        for (n, d) in self.0.iter_mut().enumerate() {
            d.route_errors(Bdf::new(number, n as u8, 0), out);
        }
    }

    pub fn counts(&self, out: &mut Vec<Count>) {
        self.0.iter().for_each(|d| d.counts(out));
    }

    pub fn ports(&self, number: Option<u8>, out: &mut Vec<Status>) {
        for (n, d) in self.0.iter().enumerate() {
            let at = number.map(|bus| Bdf::new(bus, n as u8, 0));
            d.ports(at, out);
        }
    }
}
