use std::fmt;
use std::sync::{Arc, Mutex};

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
