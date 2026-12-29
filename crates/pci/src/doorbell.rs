use event::eventfd::EventFd;
use std::fmt::Debug;
use std::sync::Arc;

/// An address whose writes only signal `fd`, so the hypervisor can signal
/// it without leaving the kernel.
#[derive(Clone, Debug)]
pub struct Doorbell {
    /// Where the write goes.
    pub addr: u64,
    /// What it signals.
    pub fd: Arc<EventFd>,
}

impl PartialEq for Doorbell {
    fn eq(&self, other: &Self) -> bool {
        self.addr == other.addr && Arc::ptr_eq(&self.fd, &other.fd)
    }
}

/// The doorbells that the hypervisor signals itself.
pub trait Doorbells: Debug + Send + Sync {
    /// Has the hypervisor signal `doorbell`.
    fn register(&self, doorbell: &Doorbell);
    /// Leaves `doorbell` to its device again.
    fn unregister(&self, doorbell: &Doorbell);
}

/// A hypervisor that signals none: each is its device's to signal.
impl Doorbells for () {
    fn register(&self, _: &Doorbell) {}
    fn unregister(&self, _: &Doorbell) {}
}
