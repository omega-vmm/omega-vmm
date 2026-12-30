use event::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use event::eventfd::{EFD_NONBLOCK, EventFd};
use log::warn;
use seccomp::{Seccomp, Thread};
use std::hint;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// What a worker thread does with the file descriptors it watches.
pub(crate) trait Handler: Send + 'static {
    /// Watches its descriptors and does the work already waiting.
    fn start(&mut self, poll: &Poll);
    fn event(&mut self, token: u64, events: EventSet, poll: &Poll);
    /// Does work that waits in guest memory, where no descriptor need tell
    /// of it; whether there was any.
    fn work(&mut self, _poll: &Poll) -> bool {
        false
    }
    /// Asks to be told of such work, as the worker is to sleep; false if
    /// some is waiting.
    fn rest(&mut self) -> bool {
        true
    }
    /// Waits for the I/O in flight to guest memory, and completes it, for
    /// the worker is to pause.
    fn finish(&mut self) {}
    /// Goes on after a pause.
    fn resume(&mut self) {}
    /// How many milliseconds to sleep at most, with work that no descriptor
    /// would tell of.
    fn sleep_max(&self) -> Option<i32> {
        None
    }
    /// Nothing to do until something outside changes.
    fn idle(&self) -> bool;
}

/// The epoll set of a worker, as its handler changes it.
#[derive(Debug)]
pub(crate) struct Poll(Epoll);

impl Poll {
    /// Watches `fd` for `events`, or stops watching it if they are empty.
    pub(crate) fn watch(&self, fd: &impl AsRawFd, token: u64, events: EventSet) {
        self.ctl(fd.as_raw_fd(), token, events);
    }

    fn ctl(&self, fd: RawFd, token: u64, events: EventSet) {
        let event = EpollEvent::new(events, token);
        if events.is_empty() {
            // Not Modify, which would still report errors and hang-ups.
            drop(self.0.ctl(ControlOperation::Delete, fd, event));
            return;
        }
        let result = self
            .0
            .ctl(ControlOperation::Modify, fd, event)
            .or_else(|_| self.0.ctl(ControlOperation::Add, fd, event));
        if let Err(e) = result {
            warn!("epoll: {e}");
        }
    }
}

enum Ctl {
    Stop,
    /// Leave guest memory alone until `Resume`; answered once it does.
    Pause(Sender<()>),
    Resume,
    #[cfg_attr(not(test), expect(dead_code, reason = "tests wait for workers"))]
    Settle(Sender<()>),
}

const WAKE: u64 = u64::MAX;

/// A device's workers, each held to the seccomp filter of its work.
#[derive(Debug)]
pub struct Workers {
    seccomp: Seccomp,
    running: Vec<Worker>,
    paused: bool,
}

impl Workers {
    pub(crate) const fn new(seccomp: Seccomp) -> Self {
        Self {
            seccomp,
            running: Vec::new(),
            paused: false,
        }
    }

    pub(crate) fn spawn(
        &mut self,
        work: Thread,
        name: String,
        handler: impl Handler,
    ) -> io::Result<()> {
        let worker = Worker::spawn(self.seccomp, work, name, handler, self.paused)?;
        self.running.push(worker);
        Ok(())
    }

    pub(crate) fn stop(&mut self) {
        self.running.clear();
    }

    /// Has the workers, and those spawned from now on, leave guest memory
    /// alone; returns once they do.
    pub(crate) fn pause(&mut self) {
        if !self.paused {
            self.paused = true;
            let pausing: Vec<_> = self.running.iter().map(Worker::pause).collect();
            for paused in pausing {
                // An error if the worker has ended.
                _ = paused.recv();
            }
        }
    }

    pub(crate) fn resume(&mut self) {
        if self.paused {
            self.paused = false;
            self.running.iter().for_each(|w| w.send(Ctl::Resume));
        }
    }

    /// Waits until every worker is idle.
    #[cfg(test)]
    pub(crate) fn settle(&self) {
        self.running.iter().for_each(Worker::settle);
    }
}

/// A thread running a `Handler`, stopped when this drops.
#[derive(Debug)]
struct Worker {
    ctl: Sender<Ctl>,
    wake: EventFd,
    thread: Option<JoinHandle<()>>,
}

/// Why a thread, or a ring, did not start. The system says only "try again"
/// when there are as many threads as it allows, which helps nobody.
pub(crate) fn explain(e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::WouldBlock {
        io::Error::new(
            e.kind(),
            "no more threads: the host limits them; fewer queues need fewer",
        )
    } else {
        e
    }
}

impl Worker {
    fn spawn(
        seccomp: Seccomp,
        work: Thread,
        name: String,
        mut handler: impl Handler,
        paused: bool,
    ) -> io::Result<Self> {
        let poll = Poll(Epoll::new()?);
        let wake = EventFd::new(EFD_NONBLOCK)?;
        poll.watch(&wake, WAKE, EventSet::IN);
        let (ctl, rx) = mpsc::channel();
        let woken = wake.try_clone()?;
        let (confined, result) = mpsc::channel();
        let builder = thread::Builder::new().name(name);
        let body = move || {
            let ok = seccomp.confine(work);
            let failed = ok.is_err();
            drop(confined.send(ok));
            if !failed && (!paused || resumed(&rx)) {
                run(&mut handler, &poll, &woken, &rx);
            }
        };
        let thread = builder.spawn(body).map_err(explain)?;
        result.recv().map_err(io::Error::other)??;
        Ok(Self {
            ctl,
            wake,
            thread: Some(thread),
        })
    }

    fn send(&self, ctl: Ctl) {
        // An error if the worker has ended.
        drop(self.ctl.send(ctl));
        drop(self.wake.write(1));
    }

    /// Received from once the worker has paused.
    fn pause(&self) -> Receiver<()> {
        let (tx, rx) = mpsc::channel();
        self.send(Ctl::Pause(tx));
        rx
    }

    /// Waits until the handler is idle.
    #[cfg(test)]
    fn settle(&self) {
        let (tx, rx) = mpsc::channel();
        self.send(Ctl::Settle(tx));
        rx.recv_timeout(Duration::from_secs(10))
            .expect("the worker settles");
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.send(Ctl::Stop);
        if let Some(t) = self.thread.take() {
            drop(t.join());
        }
    }
}

/// How long a worker looks for work before it sleeps. A wake-up costs more
/// than most waits for a busy driver, so the worker looks for longer after
/// sleeps that were short, and not at all after a long one.
#[derive(Debug)]
struct Polling {
    limit: Duration,
    /// When there last was work.
    busy: Instant,
}

impl Polling {
    const MIN: Duration = Duration::from_micros(4);
    const MAX: Duration = Duration::from_micros(32);
    /// Looks at guest memory for each at the descriptors.
    const LOOKS: u32 = 16;

    /// Whether to look on.
    fn again(&mut self, handler: &mut impl Handler, poll: &Poll) -> bool {
        let mut busy = false;
        for _ in 0..Self::LOOKS {
            if handler.work(poll) {
                busy = true;
            } else {
                hint::spin_loop();
            }
        }
        if busy {
            self.busy = Instant::now();
        }
        busy || self.busy.elapsed() < self.limit || !handler.rest()
    }

    fn woke(&mut self, slept: Duration) {
        if slept > Self::MAX {
            self.limit = Duration::ZERO;
        } else if slept > self.limit {
            self.limit = (self.limit * 2).clamp(Self::MIN, Self::MAX);
        }
        self.busy = Instant::now();
    }
}

/// Waits, paused, for `Resume`; false if told to stop instead.
fn resumed(ctl: &Receiver<Ctl>) -> bool {
    loop {
        match ctl.recv() {
            Ok(Ctl::Resume) => return true,
            Ok(Ctl::Stop) | Err(_) => return false,
            Ok(Ctl::Pause(done) | Ctl::Settle(done)) => _ = done.send(()),
        }
    }
}

fn run(handler: &mut impl Handler, poll: &Poll, wake: &EventFd, ctl: &Receiver<Ctl>) {
    handler.start(poll);
    let mut events = [EpollEvent::default(); 64];
    let mut settled: Vec<Sender<()>> = Vec::new();
    let mut polling = Polling {
        limit: Duration::ZERO,
        busy: Instant::now(),
    };
    loop {
        let again = polling.again(handler, poll);
        if !again && !settled.is_empty() && handler.idle() {
            for done in std::mem::take(&mut settled) {
                _ = done.send(());
            }
        }
        let asleep = Instant::now();
        let timeout = if again {
            0
        } else {
            handler.sleep_max().unwrap_or(-1)
        };
        let n = match poll.0.wait(timeout, &mut events) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return warn!("epoll: {e}"),
        };
        if !again {
            polling.woke(asleep.elapsed());
        } else if n > 0 {
            polling.busy = asleep;
        }
        for e in &events[..n] {
            if e.data() != WAKE {
                handler.event(e.data(), e.event_set(), poll);
            }
        }
        if events[..n].iter().any(|e| e.data() == WAKE) {
            drop(wake.read());
            for c in ctl.try_iter() {
                match c {
                    Ctl::Stop => return,
                    Ctl::Pause(done) => {
                        handler.finish();
                        _ = done.send(());
                        if !resumed(ctl) {
                            return;
                        }
                        handler.resume();
                    }
                    Ctl::Resume => {}
                    Ctl::Settle(done) => settled.push(done),
                }
            }
        }
    }
}

/// Whether a read of `fd` would not block.
pub(crate) fn readable(fd: &impl AsRawFd) -> bool {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll reads and writes the one pollfd given.
    unsafe { libc::poll(&raw mut p, 1, 0) > 0 }
}
