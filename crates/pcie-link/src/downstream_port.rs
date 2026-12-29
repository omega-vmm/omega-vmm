use crate::tlp::{self, Completion, DeviceRequest, Request};
use crate::upstream::{complete, refuse};
use crate::{Addr, Message, ROOT, Stream, Upstream};
use log::{debug, warn};
use pci_spec::Bdf;
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Long enough for a simulated device in a waveform trace.
const TIMEOUT: Duration = Duration::from_secs(30);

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
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn send(&self, m: &Message) -> io::Result<()> {
        m.write(&mut self.tx.lock().unwrap())
    }

    fn update(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
        self.changed.notify_all();
    }
}

#[derive(Debug, Default)]
struct State {
    next_tag: u8,
    completions: BTreeMap<u8, Completion>,
    /// Reads whose last completion is still to come.
    partial: BTreeMap<u8, Completion>,
    resets: u64,
    /// The `ITag`s of Invalidate Requests outstanding, and of those the
    /// device has completed.
    itags: u32,
    invalidated: u32,
    closed: bool,
    /// The port is taking the link down.
    closing: bool,
}

impl State {
    /// Takes `cpl`, which may be one of several a read completes with: as
    /// one, they are its data in order, the last with the Byte Count left.
    fn receive(&mut self, cpl: Completion) {
        let bytes = match cpl.byte_count {
            0 => 4096,
            n => usize::from(n),
        };
        let last =
            cpl.data.is_empty() || usize::from(cpl.lower_addr & 3) + bytes <= 4 * cpl.data.len();
        let cpl = match self.partial.remove(&cpl.tag) {
            Some(mut first) if cpl.status == first.status => {
                first.data.extend(cpl.data);
                first.poisoned |= cpl.poisoned;
                first
            }
            _ => cpl,
        };
        let done = if last {
            &mut self.completions
        } else {
            &mut self.partial
        };
        done.insert(cpl.tag, cpl);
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
        let rx = stream.try_clone()?;
        let shared = Arc::new(Shared {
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

    /// Sends a peer's request, or the completion of one, down the link.
    pub fn forward(&self, tlp: Vec<u32>) -> io::Result<()> {
        self.shared.send(&Message::Tlp(tlp))
    }

    /// Sends `req`, a posted request.
    pub fn post(&self, req: &Request) -> io::Result<()> {
        debug!("-> {req}");
        self.shared.send(&Message::Tlp(req.encode(ROOT, 0)))
    }

    /// Sends `req`, a non-posted request, and waits for its completion.
    pub fn request(&self, req: &Request) -> io::Result<Completion> {
        let tag = {
            let mut s = self.state();
            let tag = s.next_tag;
            s.next_tag = tag.wrapping_add(1);
            s.completions.remove(&tag);
            s.partial.remove(&tag);
            tag
        };
        debug!("-> {req} tag {tag}");
        self.shared.send(&Message::Tlp(req.encode(ROOT, tag)))?;
        let cpl = self.wait(|s| s.completions.remove(&tag))?;
        debug!("<- {cpl}");
        Ok(cpl)
    }

    /// Has `device` drop the translations it caches of the `size` bytes at
    /// `addr`, a naturally aligned power of 2; returns once it has.
    pub fn invalidate(&self, device: Bdf, addr: u64, size: u64) -> io::Result<()> {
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
        let done = self
            .post(&req)
            .and_then(|()| self.wait(|s| (s.invalidated & 1 << itag != 0).then_some(())));
        self.shared.update(|s| s.itags &= !(1 << itag));
        done
    }

    /// Holds the device in reset; returns once it is out.
    pub fn reset(&self) -> io::Result<()> {
        let before = self.state().resets;
        self.shared.send(&Message::Reset)?;
        self.wait(|s| (s.resets != before).then_some(()))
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
        self.state().closing = true;
        drop(self.shared.tx.lock().unwrap().shutdown());
        if let Some(reader) = self.reader.take() {
            drop(reader.join());
        }
    }
}

/// Collects the device's completions and serves its requests, until the
/// link goes down.
fn serve<H: Upstream>(mut rx: Stream, shared: &Shared, mut upstream: H) {
    loop {
        let tlp = match Message::read(&mut rx) {
            Ok(Some(Message::Tlp(tlp))) => tlp,
            Ok(Some(Message::Reset)) => {
                shared.update(|s| s.resets += 1);
                continue;
            }
            Ok(None) => break,
            Err(e) => {
                warn!("link: {e}");
                break;
            }
        };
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
            Ok(req) => complete(&mut upstream, &req),
            Err(e) => refuse(&mut upstream, &e),
        };
        if let Err(e) = cpls
            .into_iter()
            .try_for_each(|c| shared.send(&Message::Tlp(c)))
        {
            warn!("link: {e}");
            break;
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
