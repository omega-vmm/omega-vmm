use event::eventfd::EventFd;
use std::fmt;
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

/// Has the hypervisor signal a doorbell itself (true), or stop (false).
#[derive(Clone)]
pub struct IoEvents(Arc<SetDoorbell>);

type SetDoorbell = dyn Fn(&Doorbell, bool) + Send + Sync;

impl IoEvents {
    /// Calls `f` with each doorbell, and whether to signal it.
    pub fn new<F: Fn(&Doorbell, bool) + Send + Sync + 'static>(f: F) -> Self {
        Self(Arc::new(f))
    }

    /// Has the hypervisor signal `doorbell`, or stop.
    pub fn set(&self, doorbell: &Doorbell, on: bool) {
        (self.0)(doorbell, on);
    }
}

impl fmt::Debug for IoEvents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IoEvents")
    }
}

impl PartialEq for Doorbell {
    fn eq(&self, other: &Self) -> bool {
        self.addr == other.addr && Arc::ptr_eq(&self.fd, &other.fd)
    }
}
