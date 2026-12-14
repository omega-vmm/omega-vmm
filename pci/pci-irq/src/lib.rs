//! A PCI function's interrupts, kept by whoever sends its messages: the MSI
//! and MSI-X capabilities' state, the MSI-X table and PBA, and a function
//! that signals each vector on an eventfd, as one under VFIO does.

#![deny(missing_docs)]

pub mod eventfd_irqs;
pub mod msi;
pub mod msix;
mod vectors;

use std::fmt;
use std::sync::{Arc, Mutex};

/// A read or write of bytes, within one DW for configuration space.
#[derive(Debug)]
pub enum Access<'a> {
    /// Fills the bytes.
    Read(&'a mut [u8]),
    /// Stores the bytes.
    Write(&'a [u8]),
}

impl Access<'_> {
    /// How many bytes.
    pub const fn size(&self) -> usize {
        match self {
            Access::Read(d) => d.len(),
            Access::Write(d) => d.len(),
        }
    }

    /// Whether it is a write.
    pub const fn is_write(&self) -> bool {
        matches!(self, Access::Write(_))
    }

    /// The same access, for a shorter borrow.
    pub const fn reborrow(&mut self) -> Access<'_> {
        match self {
            Access::Read(d) => Access::Read(d),
            Access::Write(d) => Access::Write(d),
        }
    }

    /// At most the first `n` bytes.
    #[must_use]
    pub fn truncate(self, n: usize) -> Self {
        match self {
            Access::Read(d) => {
                let n = n.min(d.len());
                Access::Read(&mut d[..n])
            }
            Access::Write(d) => Access::Write(&d[..n.min(d.len())]),
        }
    }

    /// Completes an access nothing claimed: reads return all ones.
    pub fn unclaimed(self) {
        if let Access::Read(d) = self {
            d.fill(0xff);
        }
    }
}

/// Delivers MSI writes.
#[derive(Clone)]
pub struct Irq(Arc<dyn Fn(u64, u32) + Send + Sync>);

impl Irq {
    /// Delivers each message by calling `f` with its address and data.
    pub fn new<F: Fn(u64, u32) + Send + Sync + 'static>(f: F) -> Self {
        Self(Arc::new(f))
    }

    /// Sends the message `data` to `addr`.
    pub fn msi(&self, addr: u64, data: u32) {
        (self.0)(addr, data);
    }
}

impl fmt::Debug for Irq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Irq")
    }
}

/// The address and data of each message an `Irq` sent.
pub type Msis = Arc<Mutex<Vec<(u64, u32)>>>;

/// An `Irq` that records each message, for tests.
pub fn recording_irq() -> (Irq, Msis) {
    let msis = Msis::default();
    let log = Arc::clone(&msis);
    (Irq::new(move |a, d| log.lock().unwrap().push((a, d))), msis)
}
