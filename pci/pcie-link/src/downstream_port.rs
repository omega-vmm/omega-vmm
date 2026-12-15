use crate::ats::Translation;
use crate::tlp::{self, Completion, DeviceRequest, Request};
use crate::{Addr, Host, Message, ROOT, Route, Stream};
use log::{debug, warn};
use pci_spec::Bdf;
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Long enough for a simulated device in a waveform trace.
const TIMEOUT: Duration = Duration::from_secs(30);

/// The downstream port above a device: requests go down to it, and its own
/// requests are served, on a thread of their own, until the link closes.
///
/// What the hierarchy routes to the device from its peers goes down too.
#[derive(Debug)]
pub struct DownstreamPort {
    shared: Arc<Shared>,
    reader: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct Shared {
    /// Whole messages, whichever thread sends them.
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
    pub fn connect<H: Host + Send + 'static>(
        addr: &Addr,
        wait: Duration,
        host: H,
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
            std::thread::spawn(move || serve(rx, &shared, host))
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

    fn send(&self, m: &Message) -> io::Result<()> {
        self.shared.send(m)
    }

    /// Sends `tlp` down the link as the hierarchy routes it there from a
    /// peer: a request for the device, or a completion of one of its own.
    pub fn forward(&self, tlp: Vec<u32>) -> io::Result<()> {
        self.send(&Message::Tlp(tlp))
    }

    pub fn post(&self, req: &Request) -> io::Result<()> {
        debug!("-> {req}");
        self.send(&Message::Tlp(req.encode(ROOT, 0)))
    }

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
        self.send(&Message::Tlp(req.encode(ROOT, tag)))?;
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
        debug!("-> {req}");
        let done = self
            .send(&Message::Tlp(req.encode(ROOT, 0)))
            .and_then(|()| self.wait(|s| (s.invalidated & 1 << itag != 0).then_some(())));
        self.shared.update(|s| s.itags &= !(1 << itag));
        done
    }

    /// Holds the device in reset; returns once it is out.
    pub fn reset(&self) -> io::Result<()> {
        let before = self.state().resets;
        self.send(&Message::Reset)?;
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

/// The host a port serves: its Invalidate Completions are the port's.
struct Upstream<'a, H> {
    host: H,
    shared: &'a Shared,
}

impl<H: Host> Host for Upstream<'_, H> {
    fn read(&mut self, requester: Bdf, addr: u64, data: &mut [u8]) -> bool {
        self.host.read(requester, addr, data)
    }

    fn write(&mut self, requester: Bdf, addr: u64, data: &[u8]) {
        self.host.write(requester, addr, data);
    }

    fn is_msi(&self, addr: u64) -> bool {
        self.host.is_msi(addr)
    }

    fn msi(&mut self, addr: u64, data: u32) {
        self.host.msi(addr, data);
    }

    fn translate(&mut self, requester: Bdf, addr: u64, write: bool) -> Option<Translation> {
        self.host.translate(requester, addr, write)
    }

    fn read_translated(&mut self, requester: Bdf, addr: u64, data: &mut [u8]) -> bool {
        self.host.read_translated(requester, addr, data)
    }

    fn write_translated(&mut self, requester: Bdf, addr: u64, data: &[u8]) {
        self.host.write_translated(requester, addr, data);
    }

    fn route(&mut self, req: &DeviceRequest) -> Route {
        self.host.route(req)
    }

    fn route_completion(&mut self, cpl: Completion) {
        self.host.route_completion(cpl);
    }

    fn invalidated(&mut self, _: Bdf, itags: u32) {
        self.shared.update(|s| s.invalidated |= itags);
    }

    fn link_down(&mut self) {
        self.host.link_down();
    }
}

/// Collects the device's completions and serves its requests, until the
/// link goes down.
fn serve<H: Host>(mut rx: Stream, shared: &Shared, host: H) {
    let mut host = Upstream { host, shared };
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
        if !tlp::is_completion(&tlp) {
            let sent = crate::serve(&mut host, &tlp)
                .into_iter()
                .try_for_each(|cpl| shared.send(&Message::Tlp(cpl)));
            if let Err(e) = sent {
                warn!("link: {e}");
                break;
            }
            continue;
        }
        match Completion::decode(&tlp) {
            Ok(cpl) if cpl.requester == ROOT => shared.update(|s| s.receive(cpl)),
            Ok(cpl) => host.route_completion(cpl),
            Err(e) => warn!("dropped: {e}"),
        }
    }
    let mut closing = false;
    shared.update(|s| {
        s.closed = true;
        closing = s.closing;
    });
    if !closing {
        host.link_down();
    }
}
