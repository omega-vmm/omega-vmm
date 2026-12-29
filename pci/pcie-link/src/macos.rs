//! Reads of a Unix socket that its end always ends.
//!
//! macOS's kernel looks whether a stream has ended, lets go of the socket's
//! lock to tell the far end of the room there is, and then sleeps without
//! looking again: a `shutdown` in between wakes nobody, and the read waits
//! for ever. `poll` misses nothing, so the wait is there.

use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;

/// `stream.read(buf)`, for a blocking stream.
pub(crate) fn read(stream: &UnixStream, buf: &mut [u8]) -> io::Result<usize> {
    let fd = stream.as_raw_fd();
    loop {
        // SAFETY: `buf` is writable for its length.
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
        if let Ok(n) = usize::try_from(n) {
            return Ok(n);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::WouldBlock {
            return Err(e);
        }
        let mut wait = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll reads and writes the one pollfd given.
        if unsafe { libc::poll(&raw mut wait, 1, -1) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
}
