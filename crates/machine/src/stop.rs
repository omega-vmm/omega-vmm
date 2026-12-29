use std::fmt;

/// Why the guest has the machine stop, or who else does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Shutdown,
    Reset,
    /// By the user: a signal, or Ctrl-A x.
    Stopped,
}

/// Has the machine stop.
pub struct Stop(Box<dyn Fn(StopReason) + Send + Sync>);

impl Stop {
    /// Stops it by calling `f`, which may be on a vCPU's thread and with a
    /// device locked.
    pub fn new<F: Fn(StopReason) + Send + Sync + 'static>(f: F) -> Self {
        Self(Box::new(f))
    }

    pub fn stop(&self, why: StopReason) {
        (self.0)(why);
    }
}

impl fmt::Debug for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Stop")
    }
}
