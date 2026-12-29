use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

/// A socket that listens on the guest's port `port`, for the host.
pub(crate) fn listen(port: u32) -> io::Result<OwnedFd> {
    // SAFETY: socket takes no pointers and returns a new descriptor or -1.
    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    check(fd)?;
    // SAFETY: the descriptor is new and ours.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: sockaddr_vm is plain data, valid zeroed.
    let mut at: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    at.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    at.svm_cid = libc::VMADDR_CID_ANY;
    at.svm_port = port;
    let len = size_of::<libc::sockaddr_vm>() as libc::socklen_t;
    // SAFETY: bind reads the address, of `len` bytes.
    check(unsafe { libc::bind(socket.as_raw_fd(), (&raw const at).cast(), len) })?;
    // SAFETY: listen takes no pointers.
    check(unsafe { libc::listen(socket.as_raw_fd(), 128) })?;
    Ok(socket)
}

/// The next connection from the host. One from the guest itself, which any of
/// its users could make to have root do as they ask, is closed.
pub(crate) fn accept(listener: &OwnedFd) -> io::Result<UnixStream> {
    loop {
        // SAFETY: sockaddr_vm is plain data, valid zeroed.
        let mut from: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
        let mut len = size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        // SAFETY: accept4 writes at most `len` bytes of the address.
        let fd = unsafe {
            libc::accept4(
                listener.as_raw_fd(),
                (&raw mut from).cast(),
                &raw mut len,
                libc::SOCK_CLOEXEC,
            )
        };
        match check(fd) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            accepted => accepted?,
        }
        // SAFETY: the descriptor is new and ours.
        let connection = unsafe { OwnedFd::from_raw_fd(fd) };
        if from.svm_cid == libc::VMADDR_CID_HOST {
            // It reads, writes and shuts down as any stream socket does.
            return Ok(connection.into());
        }
    }
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
