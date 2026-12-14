use crate::tlp::{self, Completion, Request};
use crate::{Addr, Host, Map, Message, ROOT, Stream, Unmap};
use log::{debug, warn};
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Long enough for a simulated device in a waveform trace.
const TIMEOUT: Duration = Duration::from_secs(30);

/// The downstream port above a device: requests go down to it, and its own
/// requests are served, on a thread of their own, until the link closes.
#[derive(Debug)]
pub struct DownstreamPort {
    tx: Mutex<Stream>,
    shared: Arc<Shared>,
    reader: Option<JoinHandle<()>>,
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn update(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.state.lock().unwrap());
        self.changed.notify_all();
    }
}

#[derive(Debug, Default)]
struct State {
    next_tag: u8,
    completions: BTreeMap<u8, Completion>,
    resets: u64,
    unmapped: Vec<Unmap>,
    closed: bool,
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
        let shared = Arc::<Shared>::default();
        let reader = {
            let (rx, tx, shared) = (
                stream.try_clone()?,
                stream.try_clone()?,
                Arc::clone(&shared),
            );
            std::thread::spawn(move || serve(rx, tx, &shared, host))
        };
        Ok(Self {
            tx: Mutex::new(stream),
            shared,
            reader: Some(reader),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().unwrap()
    }

    fn send(&self, m: &Message) -> io::Result<()> {
        m.write(&mut self.tx.lock().unwrap())
    }

    pub fn post(&self, req: Request) -> io::Result<()> {
        debug!("-> {req}");
        self.send(&Message::Tlp(req.encode(ROOT, 0)))
    }

    pub fn request(&self, req: Request) -> io::Result<Completion> {
        let tag = {
            let mut s = self.state();
            let tag = s.next_tag;
            s.next_tag = tag.wrapping_add(1);
            s.completions.remove(&tag);
            tag
        };
        debug!("-> {req} tag {tag}");
        self.send(&Message::Tlp(req.encode(ROOT, tag)))?;
        let cpl = self.wait(|s| s.completions.remove(&tag))?;
        debug!("<- {cpl}");
        Ok(cpl)
    }

    /// Holds the device in reset; returns once it is out.
    pub fn reset(&self) -> io::Result<()> {
        let before = self.state().resets;
        self.send(&Message::Reset)?;
        self.wait(|s| (s.resets != before).then_some(()))
    }

    /// Whether the link can carry `Map`s: it is a Unix socket.
    pub fn shares_memory(&self) -> bool {
        matches!(*self.tx.lock().unwrap(), Stream::Unix(_))
    }

    pub fn map(&self, m: Map) -> io::Result<()> {
        debug!(
            "-> map {:#x}+{:#x} for function {}",
            m.iova, m.len, m.function
        );
        self.send(&Message::Map(m))
    }

    /// Returns once the device has `u` out of its reach.
    pub fn unmap(&self, u: Unmap) -> io::Result<()> {
        debug!(
            "-> unmap {:#x}+{:#x} for function {}",
            u.iova, u.len, u.function
        );
        self.send(&Message::Unmap(u))?;
        self.wait(|s| {
            let i = s.unmapped.iter().position(|&done| done == u)?;
            s.unmapped.swap_remove(i);
            Some(())
        })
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
        drop(self.tx.lock().unwrap().shutdown());
        if let Some(reader) = self.reader.take() {
            drop(reader.join());
        }
    }
}

/// Collects the device's completions and serves its requests.
fn serve<H: Host>(mut rx: Stream, mut tx: Stream, shared: &Shared, mut host: H) {
    loop {
        let tlp = match Message::read(&mut rx) {
            Ok(Some(Message::Tlp(tlp))) => tlp,
            Ok(Some(Message::Reset)) => {
                shared.update(|s| s.resets += 1);
                continue;
            }
            Ok(Some(Message::Unmap(u))) => {
                shared.update(|s| s.unmapped.push(u));
                continue;
            }
            Ok(Some(Message::Map(_))) => {
                warn!("link: a device sent Map");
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
                .try_for_each(|cpl| Message::Tlp(cpl).write(&mut tx));
            if let Err(e) = sent {
                warn!("link: {e}");
                break;
            }
            continue;
        }
        match Completion::decode(&tlp) {
            Ok(cpl) => shared.update(|s| {
                s.completions.insert(cpl.tag, cpl);
            }),
            Err(e) => warn!("dropped: {e}"),
        }
    }
    shared.update(|s| s.closed = true);
}
