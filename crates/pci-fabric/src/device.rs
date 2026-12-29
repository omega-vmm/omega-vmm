use crate::ErrorMessage;
use metrics::Count;
use pci::dma::Requester;
use pci::{Access, Bdf, ConfigRequest, Doorbell};
use pcie_link::DownstreamPort;
use std::fmt;
use std::sync::Arc;

/// A device on the downstream end of a link, or on bus 0.
pub trait PciDevice: Send + fmt::Debug {
    /// False is an Unsupported Request.
    fn config_request(&mut self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool;
    /// False if no function claims `addr`.
    fn memory_request(&mut self, addr: u64, access: Access<'_>) -> bool;
    /// Conventional Reset: power cycle, hot reset or secondary bus reset.
    fn reset(&mut self) {}
    /// False once the device is gone without being unplugged, as when the
    /// far end of its link closes.
    fn present(&self) -> bool {
        true
    }
    /// Appends each doorbell that a memory write from the CPU would reach.
    fn doorbells(&self, _out: &mut Vec<Doorbell>) {}
    /// Appends each function at or below this device, which is at `at`,
    /// that masters DMA, by its Requester ID.
    fn requesters(&self, _at: Bdf, _out: &mut Vec<(Bdf, Arc<Requester>)>) {}
    /// Says whether the ports above forward requests from this device: each
    /// is a bus master.
    fn set_forwarded(&mut self, _forwarded: bool) {}
    /// The link the device is at the far end of, if it is: requests from
    /// other links route to it.
    fn link(&self) -> Option<Arc<DownstreamPort>> {
        None
    }
    /// Routes the Error Messages at or below this device, which is at
    /// `at`, toward the Root Complex: appends those it sends upstream.
    fn route_errors(&mut self, _at: Bdf, _out: &mut Vec<ErrorMessage>) {}
    /// Appends what this device and those below have counted.
    fn counts(&self, _out: &mut Vec<Count>) {}
}
