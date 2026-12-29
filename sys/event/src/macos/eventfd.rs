//! A counter whose descriptor has input while it is not zero.

use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, Condvar, Mutex};

/// Has reads of a counter of zero, and writes past its maximum, fail with
/// `WouldBlock` rather than wait.
pub const EFD_NONBLOCK: i32 = libc::O_NONBLOCK;

const MAX: u64 = u64::MAX - 1;

/// A counter shared by its clones, as Linux's `eventfd` is.
#[derive(Debug)]
pub struct EventFd {
    counter: Arc<Counter>,
    /// Holds a byte while the counter is not zero. Each clone has a
    /// descriptor of its own, as on Linux.
    pipe: PipeReader,
    nonblock: bool,
}

#[derive(Debug)]
struct Counter {
    count: Mutex<u64>,
    /// Changes with `count` locked, so the byte is there exactly while the
    /// counter is not zero, and neither end ever blocks.
    pipe: PipeWriter,
    changed: Condvar,
}

impl EventFd {
    /// A counter of zero; `flags` is 0 or `EFD_NONBLOCK`.
    pub fn new(flags: i32) -> io::Result<Self> {
        if flags & !EFD_NONBLOCK != 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let (reader, writer) = io::pipe()?;
        Ok(Self {
            counter: Arc::new(Counter {
                count: Mutex::new(0),
                pipe: writer,
                changed: Condvar::new(),
            }),
            pipe: reader,
            nonblock: flags & EFD_NONBLOCK != 0,
        })
    }

    /// Adds `v`.
    pub fn write(&self, v: u64) -> io::Result<()> {
        if v > MAX {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let mut count = self.counter.count.lock().unwrap();
        while *count > MAX - v {
            if self.nonblock {
                return Err(io::Error::from_raw_os_error(libc::EAGAIN));
            }
            count = self.counter.changed.wait(count).unwrap();
        }
        if *count == 0 && v > 0 {
            (&self.counter.pipe).write_all(&[1])?;
            self.counter.changed.notify_all();
        }
        *count += v;
        Ok(())
    }

    /// The counter, which becomes zero.
    pub fn read(&self) -> io::Result<u64> {
        let mut count = self.counter.count.lock().unwrap();
        while *count == 0 {
            if self.nonblock {
                return Err(io::Error::from_raw_os_error(libc::EAGAIN));
            }
            count = self.counter.changed.wait(count).unwrap();
        }
        (&self.pipe).read_exact(&mut [0])?;
        self.counter.changed.notify_all();
        Ok(std::mem::take(&mut *count))
    }

    /// Another descriptor of the same counter.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            counter: Arc::clone(&self.counter),
            pipe: self.pipe.try_clone()?,
            nonblock: self.nonblock,
        })
    }
}

impl AsRawFd for EventFd {
    fn as_raw_fd(&self) -> RawFd {
        self.pipe.as_raw_fd()
    }
}
