//! The frontend's end of a vhost-user connection.
//!
//! rust-vmm's `vhost` has one too, but it waits for ever: it retries a read
//! or a write that a timeout on the socket ends. Here a deadline bounds
//! each exchange, however slowly the backend answers.

use event::eventfd::EventFd;
use log::debug;
use socket2::{Domain, SockAddr, Socket, Type};
use std::io::{self, ErrorKind, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use virtio_bindings::virtio_config::{VIRTIO_F_ACCESS_PLATFORM, VIRTIO_F_VERSION_1};
use virtio_spec::features::bit;
use vm_memory::{Address, FileOffset, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vmm_sys_util::sock_ctrl_msg::ScmSocket;

/// How long a backend may take to do what one call here asks of it: a vCPU
/// may wait for it.
pub(super) const PATIENCE: Duration = Duration::from_secs(5);

/// A message is a request, flags and the length of what follows, each 32
/// bits.
const HEADER: usize = 12;
const VERSION: u32 = 1;
const REPLY: u32 = 1 << 2;
const NEED_REPLY: u32 = 1 << 3;

/// `VHOST_USER_F_PROTOCOL_FEATURES`, among the virtio features.
pub(super) const F_PROTOCOL_FEATURES: u64 = 1 << 30;
/// `VHOST_USER_PROTOCOL_F_MQ`.
pub(super) const PROTOCOL_F_MQ: u64 = 1 << 0;
/// `VHOST_USER_PROTOCOL_F_REPLY_ACK`.
pub(super) const PROTOCOL_F_REPLY_ACK: u64 = 1 << 3;

/// The most regions a backend need take.
const REGIONS_MAX: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum Request {
    GetFeatures = 1,
    SetFeatures = 2,
    SetOwner = 3,
    SetMemTable = 5,
    SetVringNum = 8,
    SetVringAddr = 9,
    SetVringBase = 10,
    GetVringBase = 11,
    SetVringKick = 12,
    SetVringCall = 13,
    GetProtocolFeatures = 15,
    SetProtocolFeatures = 16,
    GetQueueNum = 17,
    SetVringEnable = 18,
}

/// Guest RAM, as `SET_MEM_TABLE` tells a backend of it.
#[derive(Clone, Debug)]
pub(super) struct MemTable {
    payload: Vec<u8>,
    files: Vec<FileOffset>,
}

impl MemTable {
    pub(super) fn new(ram: &GuestMemoryMmap) -> io::Result<Self> {
        let n = ram.num_regions();
        if n > REGIONS_MAX {
            return Err(io::Error::other(format!("guest RAM is in {n} regions")));
        }
        let mut payload = [n as u32, 0].map(u32::to_ne_bytes).concat();
        let mut files = Vec::new();
        for r in ram.iter() {
            let file = r.file_offset();
            let file = file.ok_or_else(|| io::Error::other("it needs shared guest memory"))?;
            let start = r.start_addr().raw_value();
            let region = [start, r.len(), r.as_ptr() as u64, file.start()];
            payload.extend(region.map(u64::to_ne_bytes).as_flattened());
            files.push(file.clone());
        }
        Ok(Self { payload, files })
    }
}

/// A virtqueue for the backend to run.
#[derive(Debug)]
pub(super) struct Ring {
    pub(super) index: u32,
    pub(super) size: u16,
    /// The available index to go on from.
    pub(super) base: u16,
    /// The parts' addresses in this process, by which the backend finds them
    /// in the `MemTable`.
    pub(super) desc: u64,
    pub(super) used: u64,
    pub(super) avail: u64,
    /// What the driver's notifications signal.
    pub(super) kick: Arc<EventFd>,
    /// What the backend signals to interrupt the driver.
    pub(super) call: EventFd,
}

/// A connection to a backend. After an error it is of no more use, for a
/// late reply would pass for the next.
#[derive(Debug)]
pub(super) struct Backend {
    pub(super) socket: UnixStream,
    /// The virtio features it offers.
    pub(super) features: u64,
    /// The most queues it runs.
    pub(super) queues: u64,
    /// Whether it says how each request went.
    acks: bool,
    /// The queues it may be running.
    running: Vec<u32>,
}

impl Backend {
    /// Connects to `path`, waiting a while for a backend that is still
    /// starting, and learns what it offers.
    pub(super) fn connect(path: &Path) -> io::Result<Self> {
        let deadline = Instant::now() + PATIENCE;
        let mut backend = Self {
            socket: connect(path, deadline)?,
            features: 0,
            queues: 1,
            acks: false,
            running: Vec::new(),
        };
        backend.features = backend.get(Request::GetFeatures, deadline)?;
        for (feature, name) in [
            (bit(VIRTIO_F_VERSION_1), "VIRTIO_F_VERSION_1"),
            (F_PROTOCOL_FEATURES, "VHOST_USER_F_PROTOCOL_FEATURES"),
        ] {
            if backend.features & feature == 0 {
                return Err(io::Error::other(format!("the backend lacks {name}")));
            }
        }
        let protocol = backend.get(Request::GetProtocolFeatures, deadline)?
            & (PROTOCOL_F_MQ | PROTOCOL_F_REPLY_ACK);
        backend.set_u64(Request::SetProtocolFeatures, protocol, deadline)?;
        backend.acks = protocol & PROTOCOL_F_REPLY_ACK != 0;
        backend.set(Request::SetOwner, &[], &[], deadline)?;
        if protocol & PROTOCOL_F_MQ != 0 {
            backend.queues = backend.get(Request::GetQueueNum, deadline)?;
        }
        Ok(backend)
    }

    /// Tells the backend the features the driver accepted, and where guest
    /// RAM is. The backend reaches it at the addresses the driver gives:
    /// `VIRTIO_F_ACCESS_PLATFORM` would have it ask for translations.
    pub(super) fn configure(&self, features: u64, table: &MemTable) -> io::Result<()> {
        let deadline = Instant::now() + PATIENCE;
        let features = features & self.features & !bit(VIRTIO_F_ACCESS_PLATFORM);
        let features = features | F_PROTOCOL_FEATURES;
        self.set_u64(Request::SetFeatures, features, deadline)?;
        let fds: Vec<_> = table.files.iter().map(|f| f.file().as_raw_fd()).collect();
        self.set(Request::SetMemTable, &table.payload, &fds, deadline)
    }

    /// Has the backend run `rings`, and look at once for what the driver
    /// has already made available.
    pub(super) fn start<'a>(
        &mut self,
        rings: impl Iterator<Item = &'a Ring> + Clone,
    ) -> io::Result<()> {
        let deadline = Instant::now() + PATIENCE;
        for ring in rings.clone() {
            self.running.push(ring.index);
            let state = |value: u32| [ring.index, value].map(u32::to_ne_bytes).concat();
            // No flags, and no log.
            let addresses = [ring.desc, ring.used, ring.avail, 0].map(u64::to_ne_bytes);
            let addresses = [&state(0), addresses.as_flattened()].concat();
            let index = u64::from(ring.index).to_ne_bytes();
            let (call, kick) = ([ring.call.as_raw_fd()], [ring.kick.as_raw_fd()]);
            let messages: [(Request, &[u8], &[RawFd]); 6] = [
                (Request::SetVringNum, &state(ring.size.into()), &[]),
                (Request::SetVringBase, &state(ring.base.into()), &[]),
                (Request::SetVringAddr, &addresses, &[]),
                (Request::SetVringCall, &index, &call),
                (Request::SetVringKick, &index, &kick),
                (Request::SetVringEnable, &state(1), &[]),
            ];
            for (request, payload, fds) in messages {
                self.set(request, payload, fds, deadline)?;
            }
        }
        if !self.acks {
            // Its answer says that it has done the rest.
            self.get(Request::GetFeatures, deadline)?;
        }
        for ring in rings {
            ring.kick.write(1)?;
        }
        Ok(())
    }

    /// Has the backend leave its queues and guest memory alone; each queue
    /// it ran, and the available index to go on from.
    pub(super) fn stop(&mut self) -> io::Result<Vec<(u32, u16)>> {
        let deadline = Instant::now() + PATIENCE;
        let mut stopped = Vec::new();
        for index in std::mem::take(&mut self.running) {
            let state = [index, 0].map(u32::to_ne_bytes);
            self.send(
                Request::GetVringBase,
                0,
                state.as_flattened(),
                &[],
                deadline,
            )?;
            let reply = self.receive(Request::GetVringBase, deadline)?;
            let [of, base] = halves(reply);
            match u16::try_from(base) {
                Ok(base) if of == index => stopped.push((index, base)),
                _ => {
                    return Err(invalid(format!(
                        "queue {of} stopped at {base}, not {index}"
                    )));
                }
            }
        }
        Ok(stopped)
    }

    fn get(&self, request: Request, deadline: Instant) -> io::Result<u64> {
        self.send(request, 0, &[], &[], deadline)?;
        self.receive(request, deadline).map(u64::from_ne_bytes)
    }

    fn set_u64(&self, request: Request, value: u64, deadline: Instant) -> io::Result<()> {
        self.set(request, &value.to_ne_bytes(), &[], deadline)
    }

    /// Sends a request that the backend need not answer, and if it can, has
    /// it say how it went.
    fn set(
        &self,
        request: Request,
        payload: &[u8],
        fds: &[RawFd],
        deadline: Instant,
    ) -> io::Result<()> {
        let flags = if self.acks { NEED_REPLY } else { 0 };
        self.send(request, flags, payload, fds, deadline)?;
        if self.acks && self.receive(request, deadline)? != [0; 8] {
            return Err(io::Error::other(format!("the backend refused {request:?}")));
        }
        Ok(())
    }

    fn send(
        &self,
        request: Request,
        flags: u32,
        payload: &[u8],
        mut fds: &[RawFd],
        deadline: Instant,
    ) -> io::Result<()> {
        debug!("vhost-user: {request:?} {payload:x?}");
        let header = [request as u32, VERSION | flags, payload.len() as u32];
        let message = [header.map(u32::to_ne_bytes).as_flattened(), payload].concat();
        let mut rest = message.as_slice();
        while !rest.is_empty() {
            match self.socket.send_with_fds(&[rest], fds) {
                Ok(n) => {
                    rest = &rest[n..];
                    // They go with the first byte.
                    fds = &[];
                }
                Err(e) => self.retry(e.into(), libc::POLLOUT, request, deadline)?,
            }
        }
        Ok(())
    }

    /// The reply to `request`, which for all of those here is of 8 bytes.
    fn receive(&self, request: Request, deadline: Instant) -> io::Result<[u8; 8]> {
        let mut header = [0; HEADER];
        self.fill(&mut header, request, deadline)?;
        let mut words = [[0; 4]; 3];
        words.as_flattened_mut().copy_from_slice(&header);
        let [of, flags, len] = words.map(u32::from_ne_bytes);
        let mut payload = [0; 8];
        // The version is the low 2 bits.
        let is_reply = of == request as u32 && flags & 7 == VERSION | REPLY;
        if !is_reply || len as usize != payload.len() {
            let header = format!("request {of}, flags {flags:#x}, {len} bytes");
            return Err(invalid(format!("no reply to {request:?}: {header}")));
        }
        self.fill(&mut payload, request, deadline)?;
        Ok(payload)
    }

    fn fill(&self, mut buf: &mut [u8], request: Request, deadline: Instant) -> io::Result<()> {
        while !buf.is_empty() {
            match (&self.socket).read(buf) {
                Ok(0) => return Err(hung_up()),
                Ok(n) => buf = &mut buf[n..],
                Err(e) => self.retry(e, libc::POLLIN, request, deadline)?,
            }
        }
        Ok(())
    }

    /// Waits for `events` if `e` is that there were none.
    fn retry(
        &self,
        e: io::Error,
        events: libc::c_short,
        request: Request,
        deadline: Instant,
    ) -> io::Result<()> {
        if e.kind() == ErrorKind::Interrupted {
            return Ok(());
        }
        if e.kind() != ErrorKind::WouldBlock {
            return Err(e);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let e = format!("the backend does not answer {request:?}");
            return Err(io::Error::new(ErrorKind::TimedOut, e));
        }
        let mut p = libc::pollfd {
            fd: self.socket.as_raw_fd(),
            events,
            revents: 0,
        };
        // SAFETY: poll reads and writes the one pollfd given. If it fails,
        // or nothing comes, the caller tries again until the deadline.
        unsafe { libc::poll(&raw mut p, 1, left.as_millis() as i32 + 1) };
        Ok(())
    }

    /// Fails if the backend has hung up, or sent what nothing asked for.
    pub(super) fn check(&self) -> io::Result<()> {
        match (&self.socket).read(&mut [0; HEADER]) {
            Ok(0) => Err(hung_up()),
            Ok(_) => Err(invalid("a message that nothing asked for".to_owned())),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

fn hung_up() -> io::Error {
    io::Error::new(ErrorKind::UnexpectedEof, "the backend hung up")
}

fn invalid(e: String) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, e)
}

fn halves(b: [u8; 8]) -> [u32; 2] {
    let mut words = [[0; 4]; 2];
    words.as_flattened_mut().copy_from_slice(&b);
    words.map(u32::from_ne_bytes)
}

/// Does not block, not even for a server that accepts nobody.
fn connect(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    let address = SockAddr::unix(path)?;
    loop {
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket.set_nonblocking(true)?;
        match socket.connect(&address) {
            Ok(()) => return Ok(socket.into()),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::WouldBlock
                ) && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
}
