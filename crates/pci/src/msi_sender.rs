use std::fmt;
use std::sync::{Arc, Mutex};

/// Delivers MSI writes.
#[derive(Clone)]
pub struct MsiSender(Arc<dyn Fn(u64, u32) + Send + Sync>);

impl MsiSender {
    /// Delivers each message by calling `f` with its address and data.
    pub fn new<F: Fn(u64, u32) + Send + Sync + 'static>(f: F) -> Self {
        Self(Arc::new(f))
    }

    /// Sends the message `data` to `addr`.
    pub fn send(&self, addr: u64, data: u32) {
        (self.0)(addr, data);
    }
}

impl fmt::Debug for MsiSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MsiSender")
    }
}

/// The address and data of each message an `MsiSender` sent.
pub type Msis = Arc<Mutex<Vec<(u64, u32)>>>;

/// An `MsiSender` that records each message, for tests.
pub fn recording_msi_sender() -> (MsiSender, Msis) {
    let msis = Msis::default();
    let log = Arc::clone(&msis);
    (
        MsiSender::new(move |a, d| log.lock().unwrap().push((a, d))),
        msis,
    )
}
