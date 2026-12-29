//! virtio-vsock: one side echoes what the other sends.

use crate::check::ok;
use anyhow::{Context, Result, ensure};
use pci_testing::pattern;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::thread;

pub(crate) const HOST_CID: u32 = 2;

/// How much `send` does.
const LEN: usize = 1 << 20;

/// Sends to the host's `port`, which must echo it.
pub fn send(port: u32) -> Result<()> {
    let stream = connect(HOST_CID, port).context("connecting to the host")?;
    let mut writer = stream.try_clone()?;
    let data = pattern(7, LEN);
    let sent = data.clone();
    let sending = thread::spawn(move || -> io::Result<()> {
        writer.write_all(&sent)?;
        shutdown_write(&writer)
    });
    let mut back = Vec::new();
    (&stream)
        .read_to_end(&mut back)
        .context("reading the echo")?;
    sending.join().expect("the writer")?;
    ensure!(
        back == data,
        "the host echoed {} bytes, not the {LEN} sent",
        back.len()
    );
    ok(format_args!("{LEN} bytes echoed by the host"));
    Ok(())
}

/// Echoes what the first to connect to `port` sends.
pub fn echo(port: u32) -> Result<()> {
    let listener = listen(port)?;
    let stream = accept(&listener).context("accepting the host")?;
    let n = io::copy(&mut &stream, &mut &stream).context("echoing")?;
    shutdown_write(&stream)?;
    ok(format_args!("{n} bytes echoed to the host"));
    Ok(())
}

fn socket() -> io::Result<OwnedFd> {
    // SAFETY: socket takes no pointers and returns a new descriptor or -1.
    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new and ours.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

const fn addr(cid: u32, port: u32) -> libc::sockaddr_vm {
    // SAFETY: sockaddr_vm is plain data, valid zeroed.
    let mut a: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    a.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    a.svm_cid = cid;
    a.svm_port = port;
    a
}

const ADDR_LEN: libc::socklen_t = size_of::<libc::sockaddr_vm>() as libc::socklen_t;

fn check(r: libc::c_int) -> io::Result<()> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn connect(cid: u32, port: u32) -> io::Result<File> {
    let fd = socket()?;
    let a = addr(cid, port);
    // SAFETY: connect reads the address, ADDR_LEN bytes.
    check(unsafe { libc::connect(fd.as_raw_fd(), (&raw const a).cast(), ADDR_LEN) })?;
    Ok(File::from(fd))
}

/// A socket listening on the guest's port `port`.
pub fn listen(port: u32) -> io::Result<OwnedFd> {
    let fd = socket()?;
    let a = addr(libc::VMADDR_CID_ANY, port);
    // SAFETY: bind reads the address, ADDR_LEN bytes.
    check(unsafe { libc::bind(fd.as_raw_fd(), (&raw const a).cast(), ADDR_LEN) })?;
    // SAFETY: listen takes no pointers.
    check(unsafe { libc::listen(fd.as_raw_fd(), 1) })?;
    Ok(fd)
}

/// The next connection to `listener`.
pub fn accept(listener: &OwnedFd) -> io::Result<File> {
    // SAFETY: accept with no address to fill returns a new descriptor or -1.
    let fd = unsafe {
        libc::accept4(
            listener.as_raw_fd(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            libc::SOCK_CLOEXEC,
        )
    };
    check(fd)?;
    // SAFETY: the descriptor is new and ours.
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

fn shutdown_write(stream: &File) -> io::Result<()> {
    // SAFETY: shutdown takes no pointers.
    check(unsafe { libc::shutdown(stream.as_raw_fd(), libc::SHUT_WR) })
}
