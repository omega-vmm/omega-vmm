use super::port::Port;
use super::{Access, Bdf, Cfg, Device, Doorbell};
use crate::dma::Requester;
use std::sync::Arc;
use vmm_api::config::Status;

/// The devices on one bus, device n at index n.
#[derive(Debug)]
pub struct Bus<D: ?Sized = dyn Device>(pub Vec<Box<D>>);

impl<D: Device + ?Sized> Bus<D> {
    /// Routes a request that reached bus `number`: to a device on it, or
    /// to the bridge whose buses hold `bdf`.
    pub fn cfg(&mut self, number: u8, bdf: Bdf, off: u16, access: Access<'_>) -> bool {
        let (dev, to) = if bdf.bus == number {
            let function = bdf.devfn & 7;
            (
                self.0.get_mut(usize::from(bdf.devfn >> 3)),
                Cfg::Type0 {
                    bus: number,
                    function,
                },
            )
        } else {
            let mut below = self.0.iter_mut();
            let dev = below.find(|d| d.buses().is_some_and(|b| b.contains(&bdf.bus)));
            (dev, Cfg::Type1(bdf))
        };
        dev.is_some_and(|d| d.cfg(to, off, access))
    }

    pub fn mem(&mut self, addr: u64, mut access: Access<'_>) -> bool {
        self.0.iter_mut().any(|d| d.mem(addr, access.reborrow()))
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

    pub fn requesters(&self, number: u8, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        for (n, d) in self.0.iter().enumerate() {
            d.requesters(Bdf::new(number, n as u8, 0), out);
        }
    }

    pub fn ports(&self, number: Option<u8>, out: &mut Vec<Status>) {
        for (n, d) in self.0.iter().enumerate() {
            let at = number.map(|bus| Bdf::new(bus, n as u8, 0));
            d.ports(at, out);
        }
    }
}
