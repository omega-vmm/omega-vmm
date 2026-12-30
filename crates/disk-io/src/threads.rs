//! Threads that each do one request at a time, for want of an `io_uring`.

use crate::{Op, SECTOR, zeroes};
use event::eventfd::{EFD_NONBLOCK, EventFd};
use libc::iovec;
use log::warn;
use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

/// As many requests of a queue as the disk works on at once.
const THREADS: usize = 4;

/// The most bytes to ask of one system call, which fails with more.
pub const LEN_MAX: u64 = i32::MAX as u64;

/// What opens a file for direct I/O: `direct_block` asks for it once open.
pub(crate) const O_DIRECT: i32 = 0;

/// Fails unless the host can serve `file`.
pub(crate) fn check(file: &File) -> io::Result<()> {
    // A device has its length and its flush by other means.
    if file.metadata()?.is_file() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "not a regular file, the only disk on macOS",
        ))
    }
}

/// Keeps the I/O on `file` out of the host's page cache; the block it is in
/// multiples of. The host copies what is not aligned.
pub fn direct_block(file: &File) -> io::Result<u32> {
    // SAFETY: F_NOCACHE takes an int.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(SECTOR)
}

/// A request, and the memory it is for.
#[derive(Debug)]
struct Job {
    at: usize,
    file: Arc<File>,
    op: Op,
    iovecs: *const iovec,
    len: libc::c_int,
    durable: bool,
}

// SAFETY: the iovecs are read by one thread at a time, and `Ring::push` has
// its caller keep them and the memory they point to.
unsafe impl Send for Job {}

#[derive(Debug, Default)]
struct State {
    waiting: VecDeque<Job>,
    /// Each with how many bytes it moved or the error, negative.
    done: Vec<(usize, i32)>,
    stop: bool,
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    /// More is waiting, or `stop`.
    work: Condvar,
    /// `done` is no longer empty.
    finished: Condvar,
    /// Changes with `state` locked, so it has input while `done` is not
    /// empty.
    signal: EventFd,
}

/// The requests of one queue of a disk, each known by a number.
#[derive(Debug)]
pub struct Ring {
    shared: Arc<Shared>,
    pushed: Vec<Job>,
    threads: Vec<JoinHandle<()>>,
}

impl Ring {
    /// With room for any number of requests, whatever `_entries` is.
    pub fn new(_entries: u16) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            work: Condvar::new(),
            finished: Condvar::new(),
            signal: EventFd::new(EFD_NONBLOCK)?,
        });
        let mut ring = Self {
            shared,
            pushed: Vec::new(),
            threads: Vec::new(),
        };
        for _ in 0..THREADS {
            let shared = Arc::clone(&ring.shared);
            let builder = thread::Builder::new().name("disk".into());
            let thread = builder.spawn(move || shared.run())?;
            ring.threads.push(thread);
        }
        Ok(ring)
    }

    /// Whether a discard frees blocks of `file`, of `len` bytes: asks for
    /// those past its end.
    pub fn can_free(&mut self, file: &Arc<File>, len: u64) -> bool {
        let block = file.metadata().map_or(1, |m| m.blksize().max(1));
        punch(file, len.next_multiple_of(block), block).is_ok()
    }

    /// Queues request `at`, for `submit` to start.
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
        self.pushed.push(Job {
            at,
            file: Arc::clone(file),
            op,
            iovecs: iovecs.as_ptr(),
            len: (iovecs.len() as u32).cast_signed(),
            durable,
        });
    }

    /// Starts the requests queued.
    pub fn submit(&mut self) {
        let n = self.pushed.len();
        let mut state = self.shared.state.lock().unwrap();
        state.waiting.extend(self.pushed.drain(..));
        drop(state);
        for _ in 0..n.min(THREADS) {
            self.shared.work.notify_one();
        }
    }

    /// Waits until a request is done.
    pub fn wait(&self) -> io::Result<()> {
        let state = self.shared.state.lock().unwrap();
        let finished = &self.shared.finished;
        drop(finished.wait_while(state, |s| s.done.is_empty()).unwrap());
        Ok(())
    }

    /// The requests done, each with how many bytes it moved or the error,
    /// negative.
    pub fn completion(&mut self) -> impl Iterator<Item = (usize, i32)> + use<> {
        let mut state = self.shared.state.lock().unwrap();
        if !state.done.is_empty() {
            drop(self.shared.signal.read());
        }
        std::mem::take(&mut state.done).into_iter()
    }
}

/// Input once a request is done.
impl AsRawFd for Ring {
    fn as_raw_fd(&self) -> RawFd {
        self.shared.signal.as_raw_fd()
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().stop = true;
        self.shared.work.notify_all();
        for t in self.threads.drain(..) {
            drop(t.join());
        }
    }
}

impl Shared {
    fn run(&self) {
        let mut state = self.state.lock().unwrap();
        loop {
            let idle = |s: &mut State| s.waiting.is_empty() && !s.stop;
            state = self.work.wait_while(state, idle).unwrap();
            // None is left once the ring drops, its worker having waited.
            let Some(job) = state.waiting.pop_front() else {
                return;
            };
            drop(state);
            let result = match job.run() {
                Ok(n) => i32::try_from(n).unwrap_or(i32::MAX),
                Err(e) => -e.raw_os_error().unwrap_or(libc::EIO),
            };
            state = self.state.lock().unwrap();
            if state.done.is_empty()
                && let Err(e) = self.signal.write(1)
            {
                warn!("disk: {e}");
            }
            state.done.push((job.at, result));
            self.finished.notify_one();
        }
    }
}

impl Job {
    fn run(&self) -> io::Result<usize> {
        match self.op {
            Op::Read(offset) => self.transfer(libc::preadv, libc::readv, offset),
            Op::Write(offset) => {
                let n = self.transfer(libc::pwritev, libc::writev, offset)?;
                if self.durable {
                    flush(&self.file)?;
                }
                Ok(n)
            }
            Op::Flush => flush(&self.file).map(|()| 0),
            Op::Discard { offset, len } => {
                let (start, end) = whole_blocks(&self.file, offset, len)?;
                if start < end
                    && let Err(e) = punch(&self.file, start, end - start)
                    && !matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL))
                {
                    return Err(e);
                }
                Ok(0)
            }
            Op::Zero { offset, len, free } => {
                let last = offset + len;
                let (start, end) = whole_blocks(&self.file, offset, len)?;
                if free && start < end && punch(&self.file, start, end - start).is_ok() {
                    zero(&self.file, offset, start)?;
                    zero(&self.file, end, last)?;
                } else {
                    zero(&self.file, offset, last)?;
                }
                if self.durable {
                    flush(&self.file)?;
                }
                Ok(0)
            }
        }
    }

    fn transfer(&self, at: TransferAt, stream: Transfer, offset: u64) -> io::Result<usize> {
        let fd = self.file.as_raw_fd();
        let offset = i64::try_from(offset).map_err(|_| io::ErrorKind::InvalidInput)?;
        loop {
            // SAFETY: whoever pushed the job keeps the iovecs, and the memory
            // they point to, until it is done.
            let mut n = unsafe { at(fd, self.iovecs, self.len, offset) };
            let mut e = io::Error::last_os_error();
            if n < 0 && e.raw_os_error() == Some(libc::ESPIPE) {
                // A pipe has no offsets, and an io_uring does without.
                // SAFETY: as above.
                n = unsafe { stream(fd, self.iovecs, self.len) };
                e = io::Error::last_os_error();
            }
            if let Ok(n) = usize::try_from(n) {
                return Ok(n);
            }
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

type Transfer = unsafe extern "C" fn(libc::c_int, *const iovec, libc::c_int) -> libc::ssize_t;
type TransferAt =
    unsafe extern "C" fn(libc::c_int, *const iovec, libc::c_int, libc::off_t) -> libc::ssize_t;

/// The blocks of `file` wholly in a range, the only ones to be freed: where
/// they start and end.
fn whole_blocks(file: &File, offset: u64, len: u64) -> io::Result<(u64, u64)> {
    let block = file.metadata()?.blksize().max(1);
    let end = offset + len;
    Ok((offset.next_multiple_of(block), end / block * block))
}

/// Frees blocks of `file`, which then read as zeroes.
fn punch(file: &File, offset: u64, len: u64) -> io::Result<()> {
    let signed = |n| i64::try_from(n).map_err(|_| io::ErrorKind::InvalidInput);
    let hole = libc::fpunchhole_t {
        fp_flags: 0,
        reserved: 0,
        fp_offset: signed(offset)?,
        fp_length: signed(len)?,
    };
    // SAFETY: F_PUNCHHOLE reads a `fpunchhole_t`.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &raw const hole) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Writes zeroes to `file` from `at` to `end`.
fn zero(file: &File, mut at: u64, end: u64) -> io::Result<()> {
    while at < end {
        let (data, n) = zeroes(end - at);
        let offset = i64::try_from(at).map_err(|_| io::ErrorKind::InvalidInput)?;
        // SAFETY: there are `n` bytes at `data`.
        let written = unsafe { libc::pwrite(file.as_raw_fd(), data.cast(), n, offset) };
        match u64::try_from(written) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => at += n,
            Err(_) => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

/// Has the disk itself keep what was written: `fsync` leaves it in the
/// disk's cache, but is all that some file systems have.
fn flush(file: &File) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: F_FULLFSYNC takes no argument.
    if unsafe { libc::fcntl(fd, libc::F_FULLFSYNC) } >= 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if !matches!(
        e.raw_os_error(),
        Some(libc::ENOTSUP | libc::ENOTTY | libc::EINVAL)
    ) {
        return Err(e);
    }
    // SAFETY: fsync takes a descriptor.
    if unsafe { libc::fsync(fd) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, Write};
    use std::os::fd::OwnedFd;

    const fn iovecs(buf: &mut [u8]) -> [iovec; 1] {
        [iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        }]
    }

    fn file(len: u64) -> Arc<File> {
        let path = std::env::temp_dir().join(format!(
            "vmm-threads-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let mut options = File::options();
        let options = options.read(true).write(true).create_new(true);
        let file = options.open(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        file.set_len(len).unwrap();
        Arc::new(file)
    }

    /// The results of the next `n` requests done, in order of request.
    fn results(ring: &mut Ring, n: usize) -> Vec<i32> {
        let mut done = Vec::new();
        while done.len() < n {
            ring.wait().unwrap();
            done.extend(ring.completion());
        }
        done.sort_unstable();
        done.into_iter().map(|(_, result)| result).collect()
    }

    #[test]
    fn many_requests_each_complete_once() {
        const N: usize = 128;
        let mut ring = Ring::new(128).unwrap();
        let file = file((N * 512) as u64);
        for round in 0..200_u8 {
            let mut data: Vec<[u8; 512]> = (0..N).map(|i| [i as u8 ^ round; 512]).collect();
            let mut back = vec![[0; 512]; N];
            let write: Vec<_> = data.iter_mut().map(|b| iovecs(b)).collect();
            let read: Vec<_> = back.iter_mut().map(|b| iovecs(b)).collect();
            for (i, v) in write.iter().enumerate() {
                let at = (i * 512) as u64;
                // SAFETY: the buffers live until every result is in.
                unsafe { ring.push(i, &file, Op::Write(at), v, false) };
            }
            ring.submit();
            assert_eq!(results(&mut ring, N), [512; N]);
            for (i, v) in read.iter().enumerate() {
                let at = (i * 512) as u64;
                // SAFETY: as above.
                unsafe { ring.push(i, &file, Op::Read(at), v, false) };
                ring.submit();
            }
            assert_eq!(results(&mut ring, N), [512; N]);
            assert_eq!(data, back, "round {round}");
        }
        assert_eq!(ring.completion().count(), 0);
        assert!(ring.shared.signal.read().is_err(), "nothing left to tell");
    }

    #[test]
    fn a_durable_write_a_flush_and_a_read_past_the_end() {
        let mut ring = Ring::new(128).unwrap();
        let mut file = file(100);
        let mut buf = [7; 512];
        let data = iovecs(&mut buf);
        // SAFETY: the buffer outlives the requests.
        unsafe { ring.push(0, &file, Op::Write(0), &data, true) };
        ring.submit();
        assert_eq!(results(&mut ring, 1), [512]);
        // SAFETY: as above.
        unsafe { ring.push(0, &file, Op::Flush, &[], false) };
        ring.submit();
        assert_eq!(results(&mut ring, 1), [0]);
        // SAFETY: as above.
        unsafe { ring.push(0, &file, Op::Read(256), &data, false) };
        ring.submit();
        assert_eq!(results(&mut ring, 1), [256], "short");
        let mut back = Vec::new();
        file.rewind().unwrap();
        file.read_to_end(&mut back).unwrap();
        assert_eq!(back, [7; 512]);
    }

    #[test]
    fn a_pipe_has_no_offsets() {
        let mut ring = Ring::new(1).unwrap();
        let (reader, writer) = io::pipe().unwrap();
        let reader = Arc::new(File::from(OwnedFd::from(reader)));
        let writer = Arc::new(File::from(OwnedFd::from(writer)));
        let (mut from, mut to) = ([5; 512], [0; 512]);
        let (data, back) = (iovecs(&mut from), iovecs(&mut to));
        // SAFETY: the buffers and files outlive the requests.
        unsafe { ring.push(0, &writer, Op::Write(512), &data, false) };
        // SAFETY: as above.
        unsafe { ring.push(1, &reader, Op::Read(1024), &back, false) };
        ring.submit();
        assert_eq!(results(&mut ring, 2), [512; 2]);
        assert_eq!(from, to);
    }

    #[test]
    fn an_error_is_the_requests() {
        let mut ring = Ring::new(128).unwrap();
        let read_only = Arc::new(File::open("/dev/null").unwrap());
        let mut buf = [0; 512];
        let data = iovecs(&mut buf);
        // SAFETY: the buffer outlives the request.
        unsafe { ring.push(0, &read_only, Op::Write(0), &data, false) };
        ring.submit();
        assert_eq!(results(&mut ring, 1), [-libc::EBADF]);
    }

    #[test]
    fn a_disk_is_a_regular_file() {
        assert!(check(&File::open("/dev/null").unwrap()).is_err());
        check(&file(0)).unwrap();
    }

    #[test]
    fn direct_io_need_not_be_aligned() {
        let file = file(1 << 16);
        assert_eq!(direct_block(&file).unwrap(), 512);
        let mut ring = Ring::new(128).unwrap();
        let mut buf = [9; 1025];
        let data = iovecs(&mut buf[1..]);
        for op in [Op::Write(512), Op::Read(512)] {
            // SAFETY: the buffer outlives the request.
            unsafe { ring.push(0, &file, op, &data, false) };
            ring.submit();
            assert_eq!(results(&mut ring, 1), [1024]);
        }
        (&*file).flush().unwrap();
    }
}
