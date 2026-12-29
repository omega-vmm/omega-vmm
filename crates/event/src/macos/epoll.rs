//! Level-triggered epoll as a kqueue, which has a filter for each
//! direction of a descriptor where epoll has one registration.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;
use std::sync::Mutex;
use std::time::Duration;

/// The most events one wait takes; the rest are there for the next.
const BATCH: usize = 64;

const FILTERS: [(EventSet, i16); 2] = [
    (EventSet::IN, libc::EVFILT_READ),
    (EventSet::OUT, libc::EVFILT_WRITE),
];
const WATCHABLE: EventSet = EventSet::IN.union(EventSet::OUT);

const NO_EVENT: libc::kevent = libc::kevent {
    ident: 0,
    filter: 0,
    flags: 0,
    fflags: 0,
    data: 0,
    udata: ptr::null_mut(),
};

/// What `Epoll::ctl` does with a descriptor.
#[derive(Clone, Copy, Debug)]
pub enum ControlOperation {
    /// Watches it, which it must not be already.
    Add,
    /// Changes what a watched one is watched for.
    Modify,
    /// Stops watching it.
    Delete,
}

bitflags::bitflags! {
    /// What a descriptor is watched for, and what happened. The values are
    /// epoll's.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct EventSet: u32 {
        /// A read would not block, be it for the end of the input.
        const IN = 0x001;
        /// A write would not block.
        const OUT = 0x004;
        /// The descriptor has an error; not to be watched for.
        const ERROR = 0x008;
        /// The other end is gone; not to be watched for.
        const HANG_UP = 0x010;
    }
}

/// Events, and the token of the descriptor they are of.
#[derive(Clone, Copy)]
pub struct EpollEvent {
    events: EventSet,
    data: u64,
}

impl EpollEvent {
    /// To watch for `events`, which are reported with `data`.
    pub const fn new(events: EventSet, data: u64) -> Self {
        Self { events, data }
    }

    /// The bits of `event_set`.
    pub const fn events(&self) -> u32 {
        self.events.bits()
    }

    /// The events.
    pub const fn event_set(&self) -> EventSet {
        self.events
    }

    /// The token.
    pub const fn data(&self) -> u64 {
        self.data
    }
}

impl Default for EpollEvent {
    fn default() -> Self {
        Self::new(EventSet::empty(), 0)
    }
}

impl fmt::Debug for EpollEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{{ events: {}, data: {} }}", self.events(), self.data())
    }
}

/// A set of watched descriptors.
#[derive(Debug)]
pub struct Epoll {
    kqueue: OwnedFd,
    /// What each descriptor is watched for, by which token. The kqueue
    /// drops those that close, so an entry may be stale.
    watched: Mutex<HashMap<RawFd, (EventSet, u64)>>,
}

impl Epoll {
    /// Watching nothing.
    pub fn new() -> io::Result<Self> {
        // SAFETY: kqueue takes nothing and returns a new descriptor or -1.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a new descriptor that nothing else owns.
        let kqueue = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: F_SETFD on a descriptor we own.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            kqueue,
            watched: Mutex::default(),
        })
    }

    /// Changes how `fd` is watched; if a kqueue cannot watch it so, it is
    /// left unwatched.
    pub fn ctl(&self, operation: ControlOperation, fd: RawFd, event: EpollEvent) -> io::Result<()> {
        let mut watched = self.watched.lock().unwrap();
        let known = match watched.get(&fd) {
            Some(&(events, token)) => self.watches(fd, events, token)?,
            None => false,
        };
        let (known_before, events) = match operation {
            ControlOperation::Add => (false, event.events),
            ControlOperation::Modify => (true, event.events),
            ControlOperation::Delete => (true, EventSet::empty()),
        };
        if known != known_before {
            let e = if known { libc::EEXIST } else { libc::ENOENT };
            return Err(io::Error::from_raw_os_error(e));
        }
        let result = self.set(fd, events, event.data);
        if result.is_err() {
            drop(self.set(fd, EventSet::empty(), 0));
        }
        if result.is_err() || (events & WATCHABLE).is_empty() {
            watched.remove(&fd);
        } else {
            watched.insert(fd, (events, event.data));
        }
        result
    }

    /// Waits until a descriptor has an event it is watched for, at most
    /// `timeout` milliseconds unless that is negative; how many of `events`
    /// it filled.
    pub fn wait(&self, timeout: i32, events: &mut [EpollEvent]) -> io::Result<usize> {
        if events.is_empty() {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let timeout = u64::try_from(timeout).ok().map(Duration::from_millis);
        let mut buf = [NO_EVENT; BATCH];
        let max = events.len().min(BATCH);
        let n = self.kevent(&[], &mut buf[..max], timeout)?;
        let mut filled = 0;
        // Both directions of a descriptor are one event.
        let mut idents = [0; BATCH];
        for e in &buf[..n] {
            let set = event_set(e);
            if let Some(i) = idents[..filled].iter().position(|&i| i == e.ident) {
                events[i].events |= set;
            } else {
                idents[filled] = e.ident;
                events[filled] = EpollEvent::new(set, e.udata.addr() as u64);
                filled += 1;
            }
        }
        Ok(filled)
    }

    /// Whether the kqueue still has a watch of `fd`: that of a descriptor
    /// since closed is gone, whatever has its number now.
    fn watches(&self, fd: RawFd, events: EventSet, token: u64) -> io::Result<bool> {
        for (flag, filter) in FILTERS {
            // With neither EV_ADD nor EV_DELETE, it is only looked up.
            if events.contains(flag) && self.change(fd, filter, 0, token)? == 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Has the kqueue watch `fd` for `events` alone.
    fn set(&self, fd: RawFd, events: EventSet, token: u64) -> io::Result<()> {
        for (flag, filter) in FILTERS {
            let (flags, no_change) = if events.contains(flag) {
                (libc::EV_ADD, 0)
            } else {
                (libc::EV_DELETE, libc::ENOENT)
            };
            let error = self.change(fd, filter, flags, token)?;
            if error != 0 && error != no_change {
                return Err(io::Error::from_raw_os_error(error));
            }
        }
        Ok(())
    }

    /// The error of one change to the kqueue, 0 for none.
    fn change(&self, fd: RawFd, filter: i16, flags: u16, token: u64) -> io::Result<i32> {
        let ident = usize::try_from(fd).map_err(|_| io::Error::from_raw_os_error(libc::EBADF))?;
        let change = libc::kevent {
            ident,
            filter,
            // Has the event given be this change's result.
            flags: flags | libc::EV_RECEIPT,
            fflags: 0,
            data: 0,
            udata: ptr::without_provenance_mut(token as usize),
        };
        let mut receipt = [NO_EVENT];
        self.kevent(&[change], &mut receipt, None)?;
        Ok(receipt[0].data as i32)
    }

    fn kevent(
        &self,
        changes: &[libc::kevent],
        events: &mut [libc::kevent],
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        let timeout = timeout.map(|t| libc::timespec {
            tv_sec: t.as_secs().cast_signed(),
            tv_nsec: t.subsec_nanos().into(),
        });
        let len = |n: usize| i32::try_from(n).map_err(io::Error::other);
        let (changes_len, events_len) = (len(changes.len())?, len(events.len())?);
        // SAFETY: `changes` and `events` are arrays of the lengths given,
        // and the timeout is null or a timespec.
        let n = unsafe {
            libc::kevent(
                self.kqueue.as_raw_fd(),
                changes.as_ptr(),
                changes_len,
                events.as_mut_ptr(),
                events_len,
                timeout.as_ref().map_or(ptr::null(), ptr::from_ref),
            )
        };
        usize::try_from(n).map_err(|_| io::Error::last_os_error())
    }
}

/// What epoll would report for a kqueue's event.
fn event_set(e: &libc::kevent) -> EventSet {
    let ended = e.flags & libc::EV_EOF != 0;
    let mut set = if e.filter == libc::EVFILT_READ {
        // Not a hang-up: the other way may still be open.
        EventSet::IN
    } else if ended {
        EventSet::OUT | EventSet::HANG_UP
    } else {
        EventSet::OUT
    };
    // At the end, a socket's error.
    if ended && e.fflags != 0 {
        set |= EventSet::ERROR;
    }
    set
}

impl AsRawFd for Epoll {
    fn as_raw_fd(&self) -> RawFd {
        self.kqueue.as_raw_fd()
    }
}
