//! An `io_uring`. No filter sees what a ring does, so each may do only what
//! requests need, and is set up before the guest runs.

use crate::{Op, SECTOR};
use io_uring::register::Restriction;
use io_uring::{IoUring, opcode, types};
pub(crate) use libc::O_DIRECT;
use libc::iovec;
use log::warn;
use std::fmt;
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;

/// The most bytes to ask of one system call, which may do less.
pub const LEN_MAX: u64 = i64::MAX as u64;

/// Any file will do.
#[expect(clippy::unnecessary_wraps, reason = "macOS has disks it cannot serve")]
pub(crate) const fn check(_file: &File) -> io::Result<()> {
    Ok(())
}

/// The requests of one queue of a disk, each known by a number.
pub struct Ring(IoUring);

impl fmt::Debug for Ring {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("io_uring")
    }
}

impl Ring {
    /// With room for `entries` requests between calls of `submit`.
    pub fn new(entries: u16) -> io::Result<Self> {
        let uring = IoUring::builder()
            .setup_r_disabled()
            .build(entries.into())?;
        let submitter = uring.submitter();
        submitter.register_restrictions(&mut [
            Restriction::sqe_op(opcode::Readv::CODE),
            Restriction::sqe_op(opcode::Writev::CODE),
            Restriction::sqe_op(opcode::Fsync::CODE),
        ])?;
        submitter.register_enable_rings()?;
        Ok(Self(uring))
    }

    /// Queues request `at`, for `submit` or a full queue to start.
    ///
    /// # Safety
    ///
    /// Until `completion` says the request is done, `file` must stay open,
    /// `iovecs` where they are, and the memory they point to valid for `op`.
    pub unsafe fn push(
        &mut self,
        at: usize,
        file: &Arc<File>,
        op: Op,
        iovecs: &[iovec],
        durable: bool,
    ) {
        let fd = types::Fd(file.as_raw_fd());
        let (ptr, n) = (iovecs.as_ptr(), iovecs.len() as u32);
        let entry = match op {
            Op::Read(offset) => opcode::Readv::new(fd, ptr, n).offset(offset).build(),
            Op::Write(offset) => opcode::Writev::new(fd, ptr, n)
                .offset(offset)
                .rw_flags(if durable { libc::RWF_DSYNC } else { 0 })
                .build(),
            Op::Flush => opcode::Fsync::new(fd).build(),
        };
        let entry = entry.user_data(at as u64);
        // SAFETY: the caller keeps the iovecs and their memory.
        while unsafe { self.0.submission().push(&entry) }.is_err() {
            self.submit();
        }
    }

    /// Starts the requests queued.
    pub fn submit(&mut self) {
        if let Err(e) = self.0.submit() {
            warn!("io_uring: {e}");
        }
    }

    /// Waits until a request is done.
    pub fn wait(&self) -> io::Result<()> {
        self.0.submit_and_wait(1).map(|_| ())
    }

    /// The requests done, each with how many bytes it moved or the error,
    /// negative.
    pub fn completion(&mut self) -> impl Iterator<Item = (usize, i32)> {
        let done = self.0.completion();
        done.map(|cqe| (cqe.user_data() as usize, cqe.result()))
    }
}

/// Input once a request is done.
impl AsRawFd for Ring {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// The block that direct I/O on `file` is in multiples of. Fails unless
/// memory need only be aligned as every driver aligns it, to a sector.
pub fn direct_block(file: &File) -> io::Result<u32> {
    let mut stat = MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: the path is NUL-terminated, and `stat` has room for a statx.
    let result = unsafe {
        libc::statx(
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_DIOALIGN,
            stat.as_mut_ptr(),
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: all zeroes is a statx, and so is what the kernel wrote.
    let stat = unsafe { stat.assume_init() };
    // Both are 0 if the file has no direct I/O, or the kernel cannot say.
    let (block, memory) = (stat.stx_dio_offset_align, stat.stx_dio_mem_align);
    if block == 0 || memory > SECTOR {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "direct=on: the host cannot do direct I/O on it for a guest",
        ));
    }
    Ok(block.max(SECTOR))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ring_only_reads_writes_and_flushes() {
        let mut ring = Ring::new(1).unwrap().0;
        let socket = opcode::Socket::new(libc::AF_INET, libc::SOCK_STREAM, 0).build();
        // SAFETY: the entry points to nothing.
        unsafe { ring.submission().push(&socket) }.unwrap();
        ring.submit_and_wait(1).unwrap();
        let result = ring.completion().next().unwrap().result();
        assert_eq!(result, -libc::EACCES);
    }
}
