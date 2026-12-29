use crate::port::{Port, Status};
use crate::{ErrorMessage, routing};
use metrics::Count;
use pci::dma::Requester;
use pci::{Access, Bdf, ConfigRequest, Doorbell};
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;

/// A device on the downstream end of a link, or on bus 0.
pub trait PciDevice: Send + fmt::Debug {
    /// False is an Unsupported Request.
    fn config_request(&mut self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool;
    /// False if no function claims `addr`.
    fn memory_request(&mut self, addr: u64, access: Access<'_>) -> bool;
    /// The buses below, for a bridge on bus 0.
    fn buses(&self) -> Option<RangeInclusive<u8>> {
        None
    }
    /// Numbers the buses below as firmware does at boot, depth first from
    /// `next`, this device being on `bus`; returns the last bus used.
    fn number_buses(&mut self, _bus: u8, next: u16) -> u16 {
        next - 1
    }
    /// Conventional Reset: power cycle, hot reset or secondary bus reset.
    fn reset(&mut self) {}
    /// False once the device is gone without being unplugged, as when the
    /// far end of its link closes.
    fn present(&self) -> bool {
        true
    }
    fn port(&mut self, _id: &str) -> Option<&mut Port> {
        None
    }
    /// Appends each hot-plug port at or below this device, which is at
    /// `at` once its bus is numbered.
    fn ports(&self, _at: Option<Bdf>, _out: &mut Vec<Status>) {}
    /// Appends each doorbell that a memory write from the CPU would reach.
    fn doorbells(&self, _out: &mut Vec<Doorbell>) {}
    /// Appends each function at or below this device, which is at `at`,
    /// that masters DMA, by its Requester ID.
    fn requesters(&self, _at: Bdf, _out: &mut Vec<(Bdf, Arc<Requester>)>) {}
    /// Whether an IOMMU translates the requests of everything below.
    fn iommu(&self) -> bool {
        false
    }
    /// Says whether the ports above forward requests from this device: each
    /// is a bus master.
    fn set_forwarded(&mut self, _forwarded: bool) {}
    /// What this device is to the routing of requests and completions from
    /// below the root ports; None if it routes none, as by default.
    fn routing(&self) -> Option<routing::Node> {
        None
    }
    /// Routes the Error Messages at or below this device, which is at
    /// `at`, toward the Root Complex: appends those it sends upstream.
    fn route_errors(&mut self, _at: Bdf, _out: &mut Vec<ErrorMessage>) {}
    /// Appends what this device and those below have counted.
    fn counts(&self, _out: &mut Vec<Count>) {}
}
