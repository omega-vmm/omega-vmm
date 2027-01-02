use crate::tlp::{self, Completion, DeviceRequest, Request};
use crate::upstream::{complete, refuse};
use crate::{Addr, Message, ROOT, Stream, Upstream};
use log::{debug, warn};
use pci_spec::Bdf;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{self, BufReader, Write as _};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long the device has to answer, or to read what it is sent. Long
/// enough for a simulated device in a waveform trace.
const TIMEOUT: Duration = Duration::from_secs(30);

/// How much of what the device sends is read at a time, and of completions for
/// it written.
const BATCH: usize = 1 << 16;

thread_local! {
    /// This thread serves a device's requests.
    static SERVING: Cell<bool> = const { Cell::new(false) };
}

/// The Downstream Port above a device: requests go down to it, and its own
/// requests are served, on a thread of their own, until the link closes.
#[derive(Debug)]
pub struct DownstreamPort {
    shared: Arc<Shared>,
    reader: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct Shared {
    tx: Mutex<Stream>,
    /// The same connection, to shut down while a thread sends on it.
    connection: Stream,
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    /// Sends `m`, waiting for room. If the device reads nothing for
    /// `TIMEOUT` the link goes down, as part of `m` may have gone.
    fn send(&self, m: &Message) -> io::Result<()> {
        let sent = m.write(&mut self.tx.lock().unwrap());
        self.sent(sent)
    }

    /// Sends the completions in `batch`, which it empties, unless a reset has
    /// begun since there had been `resets`: that ended their requests.
    fn complete(&self, batch: &mut Vec<u8>, resets: u64) -> io::Result<()> {
        let mut tx = self.tx.lock().unwrap();
        let sent = if self.state.lock().unwrap().resets == resets {
            tx.write_all(batch)
        } else {
            Ok(())
        };
        drop(tx);
        batch.clear();
        self.sent(sent)
    }

    fn sent(&self, sent: io::Result<()>) -> io::Result<()> {
        if let Err(e) = &sent {
            if !self.state.lock().unwrap().closed {
                warn!("link: down, as a send failed: {e}");
            }
            drop(self.connection.shutdown());
        }
        sent
    }

    fn update(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
        self.changed.notify_all();
    }
}

#[derive(Debug, Default)]
struct State {
    next_tag: u8,
    /// The non-posted requests that wait, by tag.
    requests: BTreeMap<u8, Outstanding>,
    /// How many resets have begun: each ends the requests before it.
    resets: u64,
    /// The last is still to be sent.
    reset_unsent: bool,
    /// How many the device has still to answer.
    resets_due: u32,
    /// The device is in reset, and until when it may be.
    in_reset: Option<Instant>,
    /// The `ITag`s of Invalidate Requests outstanding, and of those the
    /// device has completed.
    itags: u32,
    invalidated: u32,
    closed: bool,
    /// The port is taking the link down.
    closing: bool,
}

/// A non-posted request that waits for its completion.
#[derive(Debug)]
struct Outstanding {
    /// The most DWs it completes with.
    len: usize,
    /// What has come of it so far.
    completion: Option<Completion>,
    /// The last of it has.
    done: bool,
}

impl State {
    /// The device has answered a reset.
    const fn reset_done(&mut self) {
        self.resets_due = self.resets_due.saturating_sub(1);
        if self.resets_due == 0 && !self.reset_unsent {
            self.in_reset = None;
        }
    }

    /// Adds a request that completes with up to `len` DWs; its tag, or None
    /// if every one is taken.
    fn begin(&mut self, len: usize) -> Option<u8> {
        let mut tags = (0..=u8::MAX).map(|n| self.next_tag.wrapping_add(n));
        let tag = tags.find(|tag| !self.requests.contains_key(tag))?;
        self.next_tag = tag.wrapping_add(1);
        let request = Outstanding {
            len,
            completion: None,
            done: false,
        };
        self.requests.insert(tag, request);
        Some(tag)
    }

    /// Takes `cpl`, which may be one of several a read completes with: as
    /// one, they are its data in order, the last with the Byte Count left.
    /// Drops one that no request waits for, or with more than was asked.
    fn receive(&mut self, cpl: Completion) {
        let Some(request) = self.requests.get_mut(&cpl.tag).filter(|r| !r.done) else {
            warn!("dropped: no request waits for {cpl}");
            return;
        };
        let bytes = match cpl.byte_count {
            0 => 4096,
            n => usize::from(n),
        };
        let last =
            cpl.data.is_empty() || usize::from(cpl.lower_addr & 3) + bytes <= 4 * cpl.data.len();
        let before = (request.completion.as_ref()).filter(|first| first.status == cpl.status);
        if before.map_or(0, |first| first.data.len()) + cpl.data.len() > request.len {
            warn!("dropped: more than was asked for in {cpl}");
            return;
        }
        request.completion = Some(match request.completion.take() {
            Some(mut first) if cpl.status == first.status => {
                first.data.extend(cpl.data);
                first.poisoned |= cpl.poisoned;
                first
            }
            _ => cpl,
        });
        request.done = last;
    }

    /// The completion of request `tag`, once it is whole.
    fn completed(&mut self, tag: u8) -> Option<Completion> {
        let request = self.requests.get_mut(&tag).filter(|r| r.done)?;
        request.completion.take()
    }
}

impl DownstreamPort {
    /// Connects to the device at `addr`, waiting up to `wait` for it to
    /// start listening.
    pub fn connect<H: Upstream + Send + 'static>(
        addr: &Addr,
        wait: Duration,
        upstream: H,
    ) -> io::Result<Self> {
        Self::connect_with(addr, wait, upstream, TIMEOUT)
    }

    pub(crate) fn connect_with<H: Upstream + Send + 'static>(
        addr: &Addr,
        wait: Duration,
        upstream: H,
        send_timeout: Duration,
    ) -> io::Result<Self> {
        let deadline = Instant::now() + wait;
        let stream = loop {
            match addr.connect() {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                s => break s?,
            }
        };
        stream.set_write_timeout(send_timeout)?;
        let rx = stream.try_clone()?;
        let shared = Arc::new(Shared {
            connection: stream.try_clone()?,
            tx: Mutex::new(stream),
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let reader = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || serve(rx, &shared, upstream))
        };
        Ok(Self {
            shared,
            reader: Some(reader),
        })
    }

    /// Whether the link is down.
    pub fn is_closed(&self) -> bool {
        self.state().closed
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().unwrap()
    }

    /// Takes the link down: everything that waits for the device ends at
    /// once, and no request of its is served that has not been already.
    pub fn close(&self) {
        self.shared.update(|s| {
            s.closing = true;
            s.closed = true;
        });
        drop(self.shared.connection.shutdown());
    }

    /// Whether the device is in reset, in which it has nothing to say.
    pub fn in_reset(&self) -> bool {
        self.state().in_reset.is_some()
    }

    /// Sends a peer's request, or the completion of one, down the link; not
    /// to a device in reset.
    pub fn forward(&self, tlp: Vec<u32>) -> io::Result<()> {
        if self.in_reset() {
            return Err(io::ErrorKind::ConnectionReset.into());
        }
        self.shared.send(&Message::Tlp(tlp))
    }

    /// Sends `req`, a posted request, once the device is out of reset.
    pub fn post(&self, req: &Request) -> io::Result<()> {
        self.out_of_reset(|_| ())?;
        debug!("-> {req}");
        self.shared.send(&Message::Tlp(req.encode(ROOT, 0)))
    }

    /// Sends `req`, a non-posted request, once the device is out of reset,
    /// and waits for its completion, or for the next reset.
    pub fn request(&self, req: &Request) -> io::Result<Completion> {
        let len = match req {
            Request::MemRd { len, .. } => usize::from(*len),
            Request::CfgRd { .. }
            | Request::CfgWr { .. }
            | Request::MemWr { .. }
            | Request::Invalidate { .. } => 1,
        };
        let (tag, resets) = self
            .out_of_reset(|s| Some((s.begin(len)?, s.resets)))?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    "every tag waits for a completion",
                )
            })?;
        debug!("-> {req} tag {tag}");
        let sent = self.shared.send(&Message::Tlp(req.encode(ROOT, tag)));
        let cpl = sent.and_then(|()| {
            self.wait(|s| match s.completed(tag) {
                Some(cpl) => Some(Ok(cpl)),
                None if s.resets == resets => None,
                None => Some(Err(io::ErrorKind::ConnectionReset.into())),
            })?
        });
        self.state().requests.remove(&tag);
        let cpl = cpl?;
        debug!("<- {cpl}");
        Ok(cpl)
    }

    /// Has `device` drop the translations it caches of the `size` bytes at
    /// `addr`, a naturally aligned power of 2; returns once it has, or is
    /// reset, which leaves it none.
    pub fn invalidate(&self, device: Bdf, addr: u64, size: u64) -> io::Result<()> {
        let resets = self.state().resets;
        if self.in_reset() {
            return Ok(());
        }
        let itag = self.wait(|s| {
            let free = !s.itags;
            (free != 0).then(|| {
                let itag = free.trailing_zeros();
                s.itags |= 1 << itag;
                s.invalidated &= !(1 << itag);
                itag
            })
        })?;
        let req = Request::Invalidate {
            device,
            itag: itag as u8,
            addr,
            size,
        };
        let done = self.post(&req).and_then(|()| {
            self.wait(|s| (s.invalidated & 1 << itag != 0 || s.resets != resets).then_some(()))
        });
        self.shared.update(|s| s.itags &= !(1 << itag));
        done
    }

    /// Holds the device in reset; returns once it is out.
    pub fn reset(&self) -> io::Result<()> {
        self.begin_reset();
        self.send_reset()?;
        self.await_reset()
    }

    /// Begins to reset the device, without waiting for anything: from now
    /// on requests to it wait until it is out, and those before end. To be
    /// followed by `send_reset`.
    pub fn begin_reset(&self) {
        self.shared.update(|s| {
            s.resets += 1;
            s.reset_unsent = true;
            s.in_reset = Some(Instant::now() + TIMEOUT);
        });
    }

    /// Sends the device the reset that has begun, if none has yet.
    pub fn send_reset(&self) -> io::Result<()> {
        let mut s = self.state();
        if !s.reset_unsent {
            return Ok(());
        }
        s.reset_unsent = false;
        s.resets_due += 1;
        drop(s);
        self.shared.send(&Message::Reset)
    }

    /// Returns once the device is out of reset.
    pub fn await_reset(&self) -> io::Result<()> {
        self.out_of_reset(|_| ())
    }

    /// Runs `f` once the device is out of reset. If it does not come out in
    /// time that fails once, and then it is taken to be.
    fn out_of_reset<T>(&self, f: impl FnOnce(&mut State) -> T) -> io::Result<T> {
        let mut s = self.state();
        loop {
            if s.closed {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let Some(until) = s.in_reset else {
                return Ok(f(&mut s));
            };
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                s.in_reset = None;
                s.resets_due = 0;
                drop(s);
                self.shared.changed.notify_all();
                return Err(io::ErrorKind::TimedOut.into());
            }
            s = self.shared.changed.wait_timeout(s, left).unwrap().0;
        }
    }

    fn wait<T>(&self, mut done: impl FnMut(&mut State) -> Option<T>) -> io::Result<T> {
        let deadline = Instant::now() + TIMEOUT;
        let mut s = self.state();
        loop {
            if let Some(t) = done(&mut s) {
                return Ok(t);
            }
            if s.closed {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            s = self.shared.changed.wait_timeout(s, left).unwrap().0;
        }
    }
}

impl Drop for DownstreamPort {
    fn drop(&mut self) {
        self.close();
        // A thread that serves a device may hold the last of another, or of
        // its own: it waits for neither.
        if let Some(reader) = self.reader.take()
            && !SERVING.get()
        {
            drop(reader.join());
        }
    }
}

/// Collects the device's completions and serves its requests, until the
/// link goes down. The completions of requests that came together go
/// together, before it waits for more.
fn serve<H: Upstream>(rx: Stream, shared: &Shared, mut upstream: H) {
    SERVING.set(true);
    let mut rx = BufReader::with_capacity(BATCH, rx);
    let (mut batch, mut resets) = (Vec::new(), 0);
    loop {
        let waits = !Message::is_whole(rx.buffer());
        if (waits || batch.len() >= BATCH)
            && !batch.is_empty()
            && let Err(e) = shared.complete(&mut batch, resets)
        {
            warn!("link: {e}");
            break;
        }
        let tlp = match Message::read(&mut rx) {
            Ok(Some(Message::Tlp(tlp))) => tlp,
            Ok(Some(Message::Reset)) => {
                shared.update(State::reset_done);
                continue;
            }
            Ok(None) => break,
            Err(e) => {
                warn!("link: {e}");
                break;
            }
        };
        let (now, closing) = {
            let s = shared.state.lock().unwrap();
            (s.resets, s.closing)
        };
        // Of what was read before the port took the link down, no more is
        // served.
        if closing {
            break;
        }
        if now != resets {
            batch.clear();
            resets = now;
        }
        if tlp::is_completion(&tlp) {
            match Completion::decode(&tlp) {
                Ok(cpl) if cpl.requester == ROOT => {
                    if cpl.poisoned {
                        upstream.poisoned(&tlp);
                    }
                    shared.update(|s| s.receive(cpl));
                }
                Ok(cpl) => upstream.route_completion(cpl),
                Err(e) => warn!("dropped: {e}"),
            }
            continue;
        }
        let cpls = match DeviceRequest::decode(&tlp) {
            Ok(DeviceRequest::InvalidateCompletion { itags, .. }) => {
                shared.update(|s| s.invalidated |= itags);
                continue;
            }
            Ok(req) => {
                let cpls = complete(&mut upstream, &req);
                upstream.served();
                cpls
            }
            Err(e) => refuse(&mut upstream, &e),
        };
        for cpl in cpls {
            Message::Tlp(cpl).encode(&mut batch);
        }
    }
    let mut closing = false;
    shared.update(|s| {
        s.closed = true;
        closing = s.closing;
    });
    if !closing {
        upstream.link_down();
    }
}
