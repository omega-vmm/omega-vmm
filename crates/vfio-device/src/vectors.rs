use log::warn;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::Arc;
use std::thread;
use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

/// An eventfd for each of a device's MSI or MSI-X vectors, and a thread
/// that calls `fire` with a vector's number each time its eventfd is
/// signalled.
#[derive(Debug)]
pub(crate) struct Vectors {
    fds: Arc<[EventFd]>,
    stop: EventFd,
    thread: Option<thread::JoinHandle<()>>,
}

impl Vectors {
    pub(crate) fn start<F: Fn(usize) + Send + 'static>(
        vectors: usize,
        fire: F,
    ) -> io::Result<Self> {
        let fds = (0..vectors)
            .map(|_| EventFd::new(EFD_NONBLOCK))
            .collect::<io::Result<Arc<[_]>>>()?;
        let stop = EventFd::new(EFD_NONBLOCK)?;
        let epoll = Epoll::new()?;
        let watch = |fd: &EventFd, token: u64| {
            let event = EpollEvent::new(EventSet::IN, token);
            epoll.ctl(ControlOperation::Add, fd.as_raw_fd(), event)
        };
        for (i, fd) in fds.iter().enumerate() {
            watch(fd, i as u64)?;
        }
        watch(&stop, u64::MAX)?;
        let thread = thread::Builder::new().spawn({
            let fds = Arc::clone(&fds);
            move || {
                let mut events = [EpollEvent::default(); 16];
                loop {
                    let n = match epoll.wait(-1, &mut events) {
                        Ok(n) => n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return warn!("interrupt eventfds: {e}"),
                    };
                    for e in &events[..n] {
                        let vector = e.data() as usize;
                        let Some(fd) = fds.get(vector) else {
                            return;
                        };
                        drop(fd.read());
                        fire(vector);
                    }
                }
            }
        })?;
        Ok(Self {
            fds,
            stop,
            thread: Some(thread),
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.fds.len()
    }

    /// Each vector's eventfd.
    pub(crate) fn fds(&self) -> Vec<BorrowedFd<'_>> {
        let borrow = |fd: &EventFd| {
            // SAFETY: `self` keeps the eventfd open for as long as the borrow.
            unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) }
        };
        self.fds.iter().map(borrow).collect()
    }
}

impl Drop for Vectors {
    fn drop(&mut self) {
        drop(self.stop.write(1));
        if let Some(t) = self.thread.take() {
            drop(t.join());
        }
    }
}
