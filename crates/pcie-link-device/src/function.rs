//! A device's functions, as the IOMMU knows them.

use pci::Bdf;
use pci::dma::{self, DeviceTlb, Requester};
use pcie_link::DownstreamPort;
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, RwLock, Weak};
use vm_memory::GuestMemoryMmap;

/// Guest memory as each function reaches it, by function number: the
/// device is device 0 on its bus.
pub(crate) type Functions = RwLock<BTreeMap<u8, dma::Memory>>;

pub(crate) fn memory(ram: &GuestMemoryMmap, link: &Arc<DownstreamPort>) -> dma::Memory {
    let atc = Box::new(Atc(Arc::downgrade(link)));
    let requester = Requester::new(ram.clone(), None).expect("no mapper to fail");
    dma::Memory::new(requester.with_device_tlb(atc))
}

/// The Address Translation Caches of the device on a link.
#[derive(Debug)]
struct Atc(Weak<DownstreamPort>);

impl DeviceTlb for Atc {
    fn invalidate(&self, function: Bdf, addr: u64, size: u64) -> io::Result<()> {
        match self.0.upgrade() {
            Some(link) if !link.is_closed() => link.invalidate(function, addr, size),
            _ => Ok(()),
        }
    }
}
