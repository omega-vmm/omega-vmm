use metrics::Count;
use pci::dma::{BarMemory, Requester};
use pci::{Access, Bdf, ConfigRequest, Doorbell};
use std::fmt;
use std::sync::{Arc, Mutex};

/// A device on the downstream end of a link, or on bus 0, which answers in
/// little time.
pub trait PciDevice: Send + fmt::Debug {
    /// False is an Unsupported Request.
    fn config_request(&mut self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool;
    /// False if no function claims `addr`.
    fn memory_request(&mut self, addr: u64, access: Access<'_>) -> bool;
    /// Conventional Reset: power cycle, hot reset or secondary bus reset.
    fn reset(&mut self) {}
    /// Appends each doorbell that a memory write from the CPU would reach.
    fn doorbells(&self, _out: &mut Vec<Doorbell>) {}
    /// Appends each function of this device, which is at `at`, that masters
    /// DMA, by its Requester ID.
    fn requesters(&self, _at: Bdf, _out: &mut Vec<(Bdf, Arc<Requester>)>) {}
    /// Appends the memory in this device's BARs that others' DMA can be
    /// given.
    fn bar_memory(&self, _out: &mut Vec<BarMemory>) {}
    /// Says whether the ports above forward requests from this device: each
    /// is a bus master.
    fn set_forwarded(&mut self, _forwarded: bool) {}
    /// Appends what this device has counted.
    fn counts(&self, _out: &mut Vec<Count>) {}
}

/// Where a device is, for as long as anything may reach for it: once it is
/// removed, nothing is there.
#[derive(Debug)]
pub struct Slot(Mutex<Option<Box<dyn PciDevice>>>);

impl Slot {
    pub(crate) fn new(device: Box<dyn PciDevice>) -> Self {
        Self(Mutex::new(Some(device)))
    }

    /// One access of the device at a time; None if it has been removed.
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut (dyn PciDevice + 'static)) -> R) -> Option<R> {
        self.0.lock().unwrap().as_deref_mut().map(f)
    }

    /// Drops the device, once the access of it in progress is done.
    pub(crate) fn remove(&self) {
        *self.0.lock().unwrap() = None;
    }
}
