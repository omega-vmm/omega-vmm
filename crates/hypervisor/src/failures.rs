use log::{debug, warn};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

/// Failures of one kind, which a guest can cause as often as it likes: the
/// first is a warning, and the rest are not to fill the host's log.
#[derive(Debug, Default)]
pub(crate) struct Failures(AtomicBool);

impl Failures {
    pub(crate) fn log(&self, failure: fmt::Arguments<'_>) {
        if self.first() {
            warn!("{failure}; any more are for the debug log");
        } else {
            debug!("{failure}");
        }
    }

    fn first(&self) -> bool {
        !self.0.swap(true, Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_failure_of_a_kind_is_a_warning() {
        let (msis, doorbells) = (Failures::default(), Failures::default());
        assert!(msis.first());
        assert!(!msis.first());
        assert!(doorbells.first());
    }
}
