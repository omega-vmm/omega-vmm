//! An `io_uring`. No filter sees what a ring does, so each may do only what
//! requests need, and is set up before the guest runs.

use crate::{Op, SECTOR, zeroes};
use io_uring::register::Restriction;
use io_uring::{IoUring, SubmissionQueue, Submitter, opcode, squeue, types};
pub(crate) use libc::O_DIRECT;
use libc::iovec;
use log::warn;
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::mem::MaybeUninit;
use std::ops::ControlFlow;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// The most bytes to ask of one system call, which may do less.
pub const LEN_MAX: u64 = i64::MAX as u64;

/// Any file will do.
#[expect(clippy::unnecessary_wraps, reason = "macOS has disks it cannot serve")]
pub(crate) const fn check(_file: &File) -> io::Result<()> {
    Ok(())
}

/// Frees blocks, which then read as zeroes. A block device does so only if
/// it has a command that zeroes; one that merely discards has an ioctl, which
/// a ring has no equivalent of before Linux 6.12.
const PUNCH: i32 = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
/// Zeroes blocks and keeps them. A block device with no command for it has
/// the kernel write.
const ZERO: i32 = libc::FALLOC_FL_ZERO_RANGE | libc::FALLOC_FL_KEEP_SIZE;

/// The requests of one queue of a disk, each known by a number.
pub struct Ring {
    uring: IoUring,
    /// Those that may take several operations.
    ranges: HashMap<usize, Range>,
}

/// A range to free or zero, and how far that is.
#[derive(Clone, Copy, Debug)]
struct Range {
    fd: types::Fd,
    offset: u64,
    end: u64,
    durable: bool,
    /// The operation in the ring.
    step: Step,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Discard,
    /// Zeroing with `fallocate`, in this mode.
    Zero(i32),
    /// Writing the zeroes, as `fallocate` failed.
    Write,
    Flush,
}

impl Range {
    fn entry(&self) -> squeue::Entry {
        let len = self.end - self.offset;
        let fallocate = |mode| {
            let entry = opcode::Fallocate::new(self.fd, len);
            entry.offset(self.offset).mode(mode).build()
        };
        match self.step {
            Step::Discard => fallocate(PUNCH),
            Step::Zero(mode) => fallocate(mode),
            Step::Write => {
                let (data, n) = zeroes(len);
                let entry = opcode::Write::new(self.fd, data, n as u32);
                entry.offset(self.offset).build()
            }
            Step::Flush => flush(self.fd),
        }
    }

    /// Goes on from the operation in the ring, of this result, to the next,
    /// or ends with the request's result.
    fn next(&mut self, result: i32) -> ControlFlow<i32> {
        match self.step {
            // The disk cannot, or not blocks as small: nothing is freed.
            Step::Discard if [-libc::EOPNOTSUPP, -libc::EINVAL].contains(&result) => {
                return ControlFlow::Break(0);
            }
            Step::Discard | Step::Flush => return ControlFlow::Break(result),
            // Whatever the reason: if the disk is at fault, so it is again.
            Step::Zero(_) if result < 0 => {}
            Step::Zero(_) => self.offset = self.end,
            Step::Write if result < 0 => return ControlFlow::Break(result),
            Step::Write if result == 0 => return ControlFlow::Break(-libc::EIO),
            Step::Write => self.offset += u64::from(result.cast_unsigned()),
        }
        self.step = if self.offset < self.end {
            Step::Write
        } else if self.durable {
            Step::Flush
        } else {
            return ControlFlow::Break(0);
        };
        ControlFlow::Continue(())
    }
}

/// Has the disk keep what was written, and of a file's metadata only what
/// finding it again takes: not when it was written, as `fdatasync`.
fn flush(fd: types::Fd) -> squeue::Entry {
    let entry = opcode::Fsync::new(fd);
    entry.flags(types::FsyncFlags::DATASYNC).build()
}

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
            Restriction::sqe_op(opcode::Fallocate::CODE),
            Restriction::sqe_op(opcode::Write::CODE),
        ])?;
        submitter.register_enable_rings()?;
        Ok(Self {
            uring,
            ranges: HashMap::new(),
        })
    }

    /// Whether a discard frees blocks of `file`, of `len` bytes. For before
    /// any request: a file's blocks past its end are asked for, on the ring,
    /// and what a block device says of itself is read.
    pub fn can_free(&mut self, file: &Arc<File>, len: u64) -> bool {
        let Ok(metadata) = file.metadata() else {
            return false;
        };
        if metadata.file_type().is_block_device() {
            return has_zeroing(metadata.rdev());
        }
        let block = metadata.blksize().max(1);
        let entry = opcode::Fallocate::new(types::Fd(file.as_raw_fd()), block)
            .offset(len.next_multiple_of(block))
            .mode(PUNCH)
            .build();
        // SAFETY: the entry points to nothing.
        if unsafe { self.uring.submission().push(&entry) }.is_err() {
            return false;
        }
        while let Err(e) = self.wait() {
            if e.kind() != io::ErrorKind::Interrupted {
                return false;
            }
        }
        let done = self.uring.completion().next();
        done.is_some_and(|cqe| cqe.result() == 0)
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
            Op::Flush => flush(fd),
            Op::Discard { offset, len } => self.range(at, fd, offset, len, durable, Step::Discard),
            Op::Zero { offset, len, free } => {
                let step = Step::Zero(if free { PUNCH } else { ZERO });
                self.range(at, fd, offset, len, durable, step)
            }
        };
        let entry = entry.user_data(at as u64);
        // SAFETY: the caller keeps the iovecs and their memory.
        while unsafe { self.uring.submission().push(&entry) }.is_err() {
            self.submit();
        }
    }

    fn range(
        &mut self,
        at: usize,
        fd: types::Fd,
        offset: u64,
        len: u64,
        durable: bool,
        step: Step,
    ) -> squeue::Entry {
        let range = Range {
            fd,
            offset,
            end: offset + len,
            durable,
            step,
        };
        self.ranges.insert(at, range);
        range.entry()
    }

    /// Starts the requests queued.
    pub fn submit(&mut self) {
        let (submitter, mut queue, _) = self.uring.split();
        submit(&submitter, &mut queue);
    }

    /// Starts what is still queued, and waits until a request, or a part of
    /// one, is done; not if the kernel does not take all that is queued.
    pub fn wait(&self) -> io::Result<()> {
        self.uring.submit_and_wait(1).map(|_| ())
    }

    /// The requests done, each with how many bytes it moved or the error,
    /// negative. Starts what the rest have still to do.
    pub fn completion(&mut self) -> impl Iterator<Item = (usize, i32)> {
        let Self { uring, ranges } = self;
        let (submitter, mut queue, done) = uring.split();
        done.filter_map(move |cqe| {
            let (at, result) = (cqe.user_data() as usize, cqe.result());
            let Some(range) = ranges.get_mut(&at) else {
                return Some((at, result));
            };
            if let ControlFlow::Break(result) = range.next(result) {
                ranges.remove(&at);
                return Some((at, result));
            }
            let entry = range.entry().user_data(at as u64);
            // SAFETY: the zeroes it may point to are static.
            if unsafe { queue.push(&entry) }.is_err() {
                ranges.remove(&at);
                return Some((at, -libc::EAGAIN));
            }
            submit(&submitter, &mut queue);
            None
        })
    }
}

/// Has the kernel take all of `queue`. It stops at a request that fails as it
/// starts, which is done, and takes none while it has no memory for them:
/// nothing else would have it take the rest.
fn submit(submitter: &Submitter<'_>, queue: &mut SubmissionQueue<'_>) {
    const RETRY: Duration = Duration::from_millis(1);
    let mut warned = false;
    loop {
        queue.sync();
        if queue.is_empty() {
            return;
        }
        match submitter.submit() {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                if !warned {
                    warn!("io_uring: {e}");
                    warned = true;
                }
                if ![Some(libc::EAGAIN), Some(libc::EBUSY)].contains(&e.raw_os_error()) {
                    return;
                }
                thread::sleep(RETRY);
            }
        }
    }
}

/// Input once a request is done.
impl AsRawFd for Ring {
    fn as_raw_fd(&self) -> RawFd {
        self.uring.as_raw_fd()
    }
}

/// Whether block device `dev`, or the disk it is a partition of, has a
/// command that zeroes.
fn has_zeroing(dev: u64) -> bool {
    let dir = format!("/sys/dev/block/{}:{}", libc::major(dev), libc::minor(dev));
    let most = |queue| fs::read_to_string(format!("{dir}/{queue}/write_zeroes_max_bytes"));
    let most = most("queue").or_else(|_| most("../queue"));
    most.is_ok_and(|n| n.trim() != "0")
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
    use crate::tests::zeroes_the_range_alone;
    use std::os::fd::FromRawFd;

    #[test]
    fn a_ring_does_nothing_but_disk_io() {
        let mut ring = Ring::new(1).unwrap().uring;
        let socket = opcode::Socket::new(libc::AF_INET, libc::SOCK_STREAM, 0).build();
        // SAFETY: the entry points to nothing.
        unsafe { ring.submission().push(&socket) }.unwrap();
        ring.submit_and_wait(1).unwrap();
        let result = ring.completion().next().unwrap().result();
        assert_eq!(result, -libc::EACCES);
    }

    /// The kernel stops at the first of these, which the ring may not do.
    #[test]
    fn a_request_that_fails_as_it_starts_holds_up_no_other() {
        let mut ring = Ring::new(4).unwrap();
        let socket = opcode::Socket::new(libc::AF_INET, libc::SOCK_STREAM, 0).build();
        for at in 0..4 {
            let entry = socket.clone().user_data(at);
            // SAFETY: the entry points to nothing.
            unsafe { ring.uring.submission().push(&entry) }.unwrap();
        }
        ring.submit();
        assert!(ring.uring.submission().is_empty());
        let done: Vec<_> = ring.completion().collect();
        assert_eq!(done, [0, 1, 2, 3].map(|at| (at, -libc::EACCES)));
    }

    /// tmpfs frees blocks but has no `FALLOC_FL_ZERO_RANGE`.
    #[test]
    fn a_file_system_that_cannot_zero_has_zeroes_written() {
        // SAFETY: the name is NUL-terminated.
        let fd = unsafe { libc::memfd_create(c"disk".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        // SAFETY: the descriptor is new, and nothing else's.
        let file = Arc::new(unsafe { File::from_raw_fd(fd) });
        // SAFETY: fallocate takes no pointers.
        let zeroed = unsafe { libc::fallocate(fd, ZERO, 0, 4096) };
        let e = io::Error::last_os_error();
        assert_eq!((zeroed, e.raw_os_error()), (-1, Some(libc::EOPNOTSUPP)));
        zeroes_the_range_alone(&file);
    }

    const fn range(step: Step, durable: bool) -> Range {
        Range {
            fd: types::Fd(-1),
            offset: 512,
            end: 2048,
            durable,
            step,
        }
    }

    #[test]
    fn a_discard_the_disk_cannot_do_succeeds() {
        for (result, want) in [
            (0, 0),
            (-libc::EOPNOTSUPP, 0),
            (-libc::EINVAL, 0),
            (-libc::EIO, -libc::EIO),
        ] {
            let next = range(Step::Discard, true).next(result);
            assert_eq!(next, ControlFlow::Break(want));
        }
    }

    #[test]
    fn zeroes_are_written_if_need_be_and_then_kept() {
        for durable in [false, true] {
            let mut r = range(Step::Zero(PUNCH), durable);
            assert_eq!(r.next(-libc::EOPNOTSUPP), ControlFlow::Continue(()));
            assert_eq!((r.step, r.offset), (Step::Write, 512));
            assert_eq!(r.next(512), ControlFlow::Continue(()), "a short write");
            assert_eq!((r.step, r.offset), (Step::Write, 1024));
            let last = r.next(1024);
            if durable {
                assert_eq!((last, r.step), (ControlFlow::Continue(()), Step::Flush));
                assert_eq!(r.next(-libc::EIO), ControlFlow::Break(-libc::EIO));
            } else {
                assert_eq!(last, ControlFlow::Break(0));
            }
        }
        let next = |result| range(Step::Write, false).next(result);
        assert_eq!(next(-libc::ENOSPC), ControlFlow::Break(-libc::ENOSPC));
        assert_eq!(next(0), ControlFlow::Break(-libc::EIO));
    }
}
