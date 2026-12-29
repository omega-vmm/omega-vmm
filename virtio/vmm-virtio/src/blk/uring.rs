//! An `io_uring`. No filter sees what a ring does, so each may do only what
//! requests need, and is set up before the guest runs.

use super::{IoVecs, Op, QUEUE_SIZE, SECTOR};
use io_uring::register::Restriction;
use io_uring::{IoUring, opcode, types};
pub(super) use libc::O_DIRECT;
use log::warn;
use std::fmt;
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, RawFd};

pub(super) struct Ring(IoUring);

impl fmt::Debug for Ring {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("io_uring")
    }
}

impl Ring {
    pub(super) fn new() -> io::Result<Self> {
        let uring = IoUring::builder()
            .setup_r_disabled()
            .build(u32::from(QUEUE_SIZE))?;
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
    /// `iovecs` and the memory they point to must outlive the request,
    /// which `completion` says is done.
    pub(super) unsafe fn push(
        &mut self,
        at: usize,
        file: &File,
        op: Op,
        iovecs: &IoVecs,
        durable: bool,
    ) {
        let fd = types::Fd(file.as_raw_fd());
        let (ptr, n) = iovecs.raw();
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

    pub(super) fn submit(&self) {
        if let Err(e) = self.0.submit() {
            warn!("io_uring: {e}");
        }
    }

    /// Waits until a request is done.
    pub(super) fn wait(&self) -> io::Result<()> {
        self.0.submit_and_wait(1).map(|_| ())
    }

    /// The requests done, each with how many bytes it moved or the error,
    /// negative.
    pub(super) fn completion(&mut self) -> impl Iterator<Item = (usize, i32)> {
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
pub(super) fn direct_block(file: &File) -> io::Result<u32> {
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
    if block == 0 || u64::from(memory) > SECTOR {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "direct=on: the host cannot do direct I/O on it for a guest",
        ));
    }
    Ok(block.max(SECTOR as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ring_only_reads_writes_and_flushes() {
        let mut ring = Ring::new().unwrap().0;
        let socket = opcode::Socket::new(libc::AF_INET, libc::SOCK_STREAM, 0).build();
        // SAFETY: the entry points to nothing.
        unsafe { ring.submission().push(&socket) }.unwrap();
        ring.submit_and_wait(1).unwrap();
        let result = ring.completion().next().unwrap().result();
        assert_eq!(result, -libc::EACCES);
    }
}
