use std::fmt;

/// An edge-triggered interrupt of the platform's, for the device that has
/// it to raise.
pub(crate) struct Line(Box<dyn Fn() + Send + Sync>);

impl Line {
    /// Raises the interrupt by calling `f`, which may be on a vCPU's thread
    /// and with the device locked.
    pub(crate) fn new(f: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Box::new(f))
    }

    pub(crate) fn raise(&self) {
        (self.0)();
    }
}

impl fmt::Debug for Line {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Line")
    }
}
