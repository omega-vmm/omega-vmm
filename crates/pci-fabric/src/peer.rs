use crate::ErrorMessage;
use pci::dma::Requester;
use pci::{Access, Bdf, ConfigRequest};
use std::sync::Arc;
use std::{fmt, io};

/// A device at the far end of a link to another program, which may take its
/// time to answer, or never do.
///
/// Only the requests of a CPU, `send_reset` and `await_reset` wait for it.
/// The rest are for when the hierarchy is locked.
pub trait Peer: Send + Sync + fmt::Debug {
    /// False is an Unsupported Request.
    fn config_request(&self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool;
    /// The link takes every request its port forwards.
    fn memory_request(&self, addr: u64, access: Access<'_>);
    /// Sends down another device's request, or the completion of one.
    fn forward(&self, tlp: Vec<u32>) -> io::Result<()>;
    /// Whether the link is down.
    fn is_closed(&self) -> bool;
    /// Takes the link down, which ends all that waits for the device.
    fn close(&self);
    /// Begins a Conventional Reset: until the device has come out of it,
    /// requests to it wait, and its own are refused.
    fn begin_reset(&self);
    /// Sends the reset that has begun, if none has yet.
    fn send_reset(&self);
    /// Waits for the device to come out of reset.
    fn await_reset(&self);
    /// Waits for those of its requests to memory that have been let
    /// through, but for no other device.
    fn settle(&self);
    /// Appends each of its functions, the device being at `at`, by its
    /// Requester ID.
    fn requesters(&self, at: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>);
    /// Appends the Error Messages it has sent.
    fn take_errors(&self, out: &mut Vec<ErrorMessage>);
}
