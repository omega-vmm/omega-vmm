use crate::{Seccomp, Thread};
use std::io;

impl Seccomp {
    /// Fails unless off.
    pub fn confine(self, _thread: Thread) -> io::Result<()> {
        self.confine_process()
    }

    /// Fails unless off.
    pub fn confine_process(self) -> io::Result<()> {
        match self {
            Self::Off => Ok(()),
            Self::On | Self::Log => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "macOS has no seccomp: only --seccomp off",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_fails_rather_than_confine_nothing() {
        assert!(Seccomp::On.confine(Thread::Net).is_err());
        assert!(Seccomp::Log.confine_process().is_err());
        Seccomp::default().confine(Thread::Net).unwrap();
        Seccomp::default().confine_process().unwrap();
    }
}
