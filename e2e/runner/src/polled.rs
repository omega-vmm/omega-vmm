//! Reads of a Unix socket that the far end's `shutdown` always ends: on
//! macOS a blocking read can miss it, and sleep for ever, where poll does not.

use std::io::{self, Read};
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;

/// Waits in poll before each read, for the stream's read timeout at most.
#[derive(Debug)]
pub(crate) struct Polled<'a>(pub(crate) &'a UnixStream);

impl Read for Polled<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let limit = self.0.read_timeout()?;
        let limit = limit.map_or(-1, |t| t.as_millis().try_into().unwrap_or(i32::MAX));
        let mut wait = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll reads and writes the one pollfd given.
        match unsafe { libc::poll(&raw mut wait, 1, limit) } {
            0 => Err(io::ErrorKind::TimedOut.into()),
            n if n < 0 => Err(io::Error::last_os_error()),
            _ => self.0.read(buf),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Shutdown;
    use std::time::Duration;

    #[test]
    fn reads_to_the_end_and_no_longer_than_the_timeout() {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        let mut back = Vec::new();
        let late = Polled(&a).read_to_end(&mut back).unwrap_err();
        assert_eq!(late.kind(), io::ErrorKind::TimedOut);
        io::Write::write_all(&mut &b, b"all").unwrap();
        b.shutdown(Shutdown::Write).unwrap();
        Polled(&a).read_to_end(&mut back).unwrap();
        assert_eq!(back, b"all");
    }
}
