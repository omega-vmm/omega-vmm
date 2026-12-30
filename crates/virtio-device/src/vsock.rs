//! virtio-vsock, its host side on Unix sockets.
//!
//! A host program reaches the guest's port P by writing `CONNECT P\n` to the
//! device's socket and, once the guest accepts, reading `OK <host port>\n`;
//! the guest's connections to the host's port P go to `<socket>_P`.
//!
//! One worker carries every connection. The device takes as much of a
//! connection's stream from the guest as it advertises in `buf_alloc`, and
//! holds what the host program has yet to read.

use super::{Broken, DescriptorChain, Handler, IoVecs, Poll, VirtioDevice, Virtqueue, Workers};
use super::{pieces, read, readable};
use event::epoll::EventSet;
use log::{debug, warn};
use seccomp::Thread;
use socket2::{Domain, SockAddr, SockRef, Socket, Type};
use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::{self, IoSlice, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use virtio_bindings::virtio_ids::VIRTIO_ID_VSOCK;
use virtio_spec::features::bit;
use virtio_spec::vsock::{
    F_STREAM, HOST_CID, Header, OP_CREDIT_REQUEST, OP_CREDIT_UPDATE, OP_REQUEST, OP_RESPONSE,
    OP_RST, OP_RW, OP_SHUTDOWN, SHUTDOWN_F_RECEIVE, SHUTDOWN_F_SEND, TYPE_STREAM,
};
use vm_memory::Permissions;

const QUEUE_SIZES: [u16; 3] = [256; 3];
pub(super) const FEATURES: u64 = bit(F_STREAM);
/// What the device holds of each connection's stream from the guest.
const BUF_ALLOC: u32 = 256 << 10;
/// The first host port a host program's connection gets.
const LOCAL_PORTS: u32 = 1 << 30;
/// The longest `CONNECT <port>` line.
const COMMAND_MAX: usize = 32;
/// The most connections there may be, which each side can open.
const CONNECTIONS_MAX: usize = 512;
/// The control packets that may wait for receive buffers before the device
/// takes no more from the guest, each of whose packets may call for one.
const CONTROL_MAX: usize = 256;
/// The most receive buffers one read of a stream fills: Linux's are 4 KiB.
const BATCH: usize = 64;
/// Iovecs past which a read takes no more buffers; Linux allows 1024.
const IOVECS: usize = 512;
const HDR: u64 = Header::LEN as u64;

const RX: u64 = 0;
const TX: u64 = 1;
const LISTENER: u64 = 2;
/// Connection n's token is `CONNECTIONS + n`.
const CONNECTIONS: u64 = 3;

/// A virtio socket device.
pub struct Vsock {
    cid: u32,
    socket: PathBuf,
    listener: Arc<UnixListener>,
}

impl fmt::Debug for Vsock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "vsock {}", self.socket.display())
    }
}

impl Vsock {
    /// The guest's end is at `cid`; listens on `socket`, replacing a socket
    /// there.
    pub fn new(cid: u32, socket: PathBuf) -> io::Result<Self> {
        if cid < 3 || cid == u32::MAX {
            let e = format!("CID {cid}: 0 to 2 and {} are reserved", u32::MAX);
            return Err(io::Error::new(io::ErrorKind::InvalidInput, e));
        }
        unix_socket::remove_stale(&socket)?;
        let listener = UnixListener::bind(&socket)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", socket.display())))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            cid,
            socket,
            listener: Arc::new(listener),
        })
    }
}

impl Drop for Vsock {
    fn drop(&mut self) {
        drop(std::fs::remove_file(&self.socket));
    }
}

impl VirtioDevice for Vsock {
    fn name(&self) -> String {
        format!("vsock {}", self.socket.display())
    }

    fn device_type(&self) -> u32 {
        VIRTIO_ID_VSOCK
    }

    fn class_code(&self) -> u32 {
        0x07_8000
    }

    fn features(&self) -> u64 {
        FEATURES
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read(&u64::from(self.cid).to_le_bytes(), offset, data);
    }

    /// The driver keeps the event queue full; the device never reports a
    /// transport reset, having no migration.
    fn activate(
        &mut self,
        _features: u64,
        queues: Vec<Virtqueue>,
        workers: &mut Workers,
    ) -> io::Result<()> {
        let [rx, tx, _event] = <[Virtqueue; 3]>::try_from(queues).expect("three queues");
        let queues = Queues {
            rx,
            tx,
            host: Host {
                cid: self.cid.into(),
                socket: self.socket.clone(),
                spare: self.listener.try_clone().ok(),
                listener: Arc::clone(&self.listener),
                conns: BTreeMap::new(),
                next_token: CONNECTIONS,
                next_port: LOCAL_PORTS,
                control: VecDeque::new(),
                ready: VecDeque::new(),
                iovecs: IoVecs::default(),
            },
        };
        workers.spawn(Thread::Vsock, "vsock".into(), queues)
    }
}

/// A connection's ports: the host's, then the guest's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ports {
    local: u32,
    peer: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum State {
    /// A host program's connection, reading its `CONNECT` line.
    Command(Vec<u8>),
    /// Waiting for the guest's response to a request.
    Connecting,
    Established,
}

#[derive(Debug)]
struct Connection {
    stream: UnixStream,
    /// None until a host program says which port.
    ports: Option<Ports>,
    state: State,
    /// What the guest sent that the stream has yet to take.
    pending: VecDeque<u8>,
    /// Bytes the stream has taken, and their count as the guest last
    /// heard it.
    fwd_cnt: u32,
    fwd_cnt_told: u32,
    /// A credit update waits for a receive buffer.
    update_queued: bool,
    /// Bytes sent to the guest, and the guest's buffer as it last told.
    tx_cnt: u32,
    peer_buf_alloc: u32,
    peer_fwd_cnt: u32,
    /// The guest's `SHUTDOWN` flags.
    peer_shutdown: u32,
    /// The stream ended, and the guest was told.
    eof: bool,
    /// In `Host::ready`, its input no longer watched.
    ready: bool,
    /// How many receive buffers to read into next: as many as the stream
    /// last filled, or twice that if it filled all there were.
    batch: usize,
}

impl Connection {
    const fn new(stream: UnixStream, ports: Option<Ports>, state: State) -> Self {
        Self {
            stream,
            ports,
            state,
            pending: VecDeque::new(),
            fwd_cnt: 0,
            fwd_cnt_told: 0,
            update_queued: false,
            tx_cnt: 0,
            peer_buf_alloc: 0,
            peer_fwd_cnt: 0,
            peer_shutdown: 0,
            eof: false,
            ready: false,
            batch: 1,
        }
    }

    /// How many more bytes the guest has room for.
    const fn credit(&self) -> u32 {
        let in_flight = self.tx_cnt.wrapping_sub(self.peer_fwd_cnt);
        self.peer_buf_alloc.saturating_sub(in_flight)
    }

    /// Whether the guest would take more of the stream.
    const fn wants_input(&self) -> bool {
        matches!(self.state, State::Established)
            && !self.eof
            && self.peer_shutdown & SHUTDOWN_F_RECEIVE == 0
            && self.credit() > 0
    }

    fn events(&self) -> EventSet {
        let mut events = EventSet::empty();
        let reading = matches!(self.state, State::Command(_)) || self.wants_input();
        if reading && !self.ready {
            events |= EventSet::IN;
        }
        if !self.pending.is_empty() {
            events |= EventSet::OUT;
        }
        events
    }

    /// Writes what the guest sent to the stream, as much as it takes.
    fn flush(&mut self) -> io::Result<()> {
        while !self.pending.is_empty() {
            let (a, b) = self.pending.as_slices();
            let n = match self
                .stream
                .write_vectored(&[IoSlice::new(a), IoSlice::new(b)])
            {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            };
            self.pending.drain(..n);
            self.fwd_cnt = self.fwd_cnt.wrapping_add(n as u32);
        }
        Ok(())
    }
}

/// A packet for the guest without data.
#[derive(Clone, Copy, Debug)]
struct Control {
    ports: Ports,
    op: u16,
}

/// The host's side: the listener, and every connection.
#[derive(Debug)]
struct Host {
    cid: u64,
    socket: PathBuf,
    listener: Arc<UnixListener>,
    /// A descriptor to give up, when the process has no other left, for one
    /// to refuse a connection with.
    spare: Option<UnixListener>,
    conns: BTreeMap<u64, Connection>,
    next_token: u64,
    next_port: u32,
    control: VecDeque<Control>,
    /// Connections whose streams have input, or ended.
    ready: VecDeque<u64>,
    iovecs: IoVecs,
}

impl Host {
    fn token(&self, ports: Ports) -> Option<u64> {
        self.conns
            .iter()
            .find_map(|(&t, c)| (c.ports == Some(ports)).then_some(t))
    }

    fn add(&mut self, conn: Connection, poll: &Poll) {
        let token = self.next_token;
        self.next_token += 1;
        poll.watch(&conn.stream, token, conn.events());
        self.conns.insert(token, conn);
    }

    fn watch(&self, token: u64, poll: &Poll) {
        if let Some(c) = self.conns.get(&token) {
            poll.watch(&c.stream, token, c.events());
        }
    }

    /// Ends the connection, telling the guest if it knew of it.
    fn reset(&mut self, token: u64) {
        if let Some(ports) = self.conns.remove(&token).and_then(|c| c.ports) {
            self.send(ports, OP_RST);
        }
    }

    fn send(&mut self, ports: Ports, op: u16) {
        self.control.push_back(Control { ports, op });
    }

    /// Tells the guest how much the stream took, unless it will hear.
    fn update(&mut self, token: u64) {
        let Some(c) = self.conns.get_mut(&token) else {
            return;
        };
        if let (false, Some(ports)) = (c.update_queued, c.ports) {
            c.update_queued = true;
            self.send(ports, OP_CREDIT_UPDATE);
        }
    }

    fn accept(&mut self, poll: &Poll) {
        loop {
            match self.listener.accept() {
                Ok(_) if self.conns.len() >= CONNECTIONS_MAX => {
                    warn!("vsock: refused a host connection: there are {CONNECTIONS_MAX}");
                }
                Ok((stream, _)) => {
                    if let Err(e) = stream.set_nonblocking(true) {
                        warn!("vsock: {e}");
                        continue;
                    }
                    let conn = Connection::new(stream, None, State::Command(Vec::new()));
                    self.add(conn, poll);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) => {
                    warn!("vsock: accepting: {e}");
                    // Left waiting, the connection would wake the worker again
                    // at once.
                    drop(self.spare.take());
                    drop(self.listener.accept());
                    self.spare = self.listener.try_clone().ok();
                    return;
                }
            }
        }
    }

    /// A host port no connection has.
    fn local_port(&mut self) -> u32 {
        loop {
            let port = self.next_port;
            self.next_port = self.next_port.checked_add(1).unwrap_or(LOCAL_PORTS);
            if !self
                .conns
                .values()
                .any(|c| c.ports.is_some_and(|p| p.local == port))
            {
                return port;
            }
        }
    }

    /// Reads a host program's `CONNECT` line a byte at a time, leaving what
    /// follows in the stream; then asks the guest.
    fn command(&mut self, token: u64, poll: &Poll) {
        let Some(c) = self.conns.get_mut(&token) else {
            return;
        };
        let State::Command(line) = &mut c.state else {
            return;
        };
        let mut b = [0];
        let port = loop {
            match c.stream.read(&mut b) {
                Ok(1) if b[0] == b'\n' => break parse_connect(line),
                Ok(1) if line.len() < COMMAND_MAX => line.push(b[0]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                _ => break None,
            }
        };
        let Some(peer) = port else {
            debug!("vsock: a host connection without a CONNECT line");
            self.conns.remove(&token);
            return;
        };
        let ports = Ports {
            local: self.local_port(),
            peer,
        };
        let c = self.conns.get_mut(&token).expect("still there");
        c.ports = Some(ports);
        c.state = State::Connecting;
        self.send(ports, OP_REQUEST);
        self.watch(token, poll);
    }

    /// The guest's request: a connection to `<socket>_<port>`.
    fn connect(&mut self, ports: Ports, h: &Header, poll: &Poll) {
        let path = format!("{}_{}", self.socket.display(), ports.local);
        let stream = if self.conns.len() < CONNECTIONS_MAX {
            connect(&path)
        } else {
            Err(io::Error::other(format!("there are {CONNECTIONS_MAX}")))
        };
        let op = match stream {
            Ok(stream) => {
                let mut conn = Connection::new(stream, Some(ports), State::Established);
                conn.peer_buf_alloc = h.buf_alloc;
                conn.peer_fwd_cnt = h.fwd_cnt;
                self.add(conn, poll);
                OP_RESPONSE
            }
            Err(e) => {
                debug!("vsock: {path}: {e}");
                OP_RST
            }
        };
        self.send(ports, op);
    }

    /// A packet from the guest on the transmit queue.
    fn packet(
        &mut self,
        vq: &Virtqueue,
        chain: &DescriptorChain,
        poll: &Poll,
    ) -> Result<(), Broken> {
        let mut b = [0; Header::LEN];
        if vq.read(chain, 0, &mut b)? < Header::LEN {
            return Err(Broken);
        }
        let h = Header::from_bytes(&b);
        if h.src_cid != self.cid || h.dst_cid != HOST_CID {
            debug!(
                "vsock: a packet from {} to {} dropped",
                h.src_cid, h.dst_cid
            );
            return Ok(());
        }
        let ports = Ports {
            local: h.dst_port,
            peer: h.src_port,
        };
        let Some(token) = self.token(ports).filter(|_| h.kind == TYPE_STREAM) else {
            if h.kind == TYPE_STREAM && h.op == OP_REQUEST {
                self.connect(ports, &h, poll);
            } else if h.op != OP_RST {
                self.send(ports, OP_RST);
            }
            return Ok(());
        };
        let c = self
            .conns
            .get_mut(&token)
            .expect("a connection with its token");
        c.peer_buf_alloc = h.buf_alloc;
        c.peer_fwd_cnt = h.fwd_cnt;
        let connecting = c.state == State::Connecting;
        let established = c.state == State::Established;
        let ok = match h.op {
            OP_RESPONSE if connecting => {
                c.state = State::Established;
                // It may have closed already, having sent all it had to.
                drop(writeln!(c.stream, "OK {}", ports.local));
                true
            }
            OP_RW if established => self.receive_data(token, vq, chain, &h)?,
            OP_SHUTDOWN if established => {
                c.peer_shutdown |= h.flags & (SHUTDOWN_F_RECEIVE | SHUTDOWN_F_SEND);
                true
            }
            OP_CREDIT_UPDATE => true,
            OP_CREDIT_REQUEST => {
                self.update(token);
                true
            }
            OP_RST => {
                self.conns.remove(&token);
                return Ok(());
            }
            _ => false,
        };
        if ok {
            self.settle(token, poll);
        } else {
            self.reset(token);
        }
        Ok(())
    }

    /// Data from the guest, for the stream; false if the guest sent more
    /// than its credit or the stream failed.
    fn receive_data(
        &mut self,
        token: u64,
        vq: &Virtqueue,
        chain: &DescriptorChain,
        h: &Header,
    ) -> Result<bool, Broken> {
        let len = u64::from(h.len);
        if chain.readable_len() < HDR + len {
            return Err(Broken);
        }
        let c = self.conns.get_mut(&token).expect("a connection");
        if c.peer_shutdown & SHUTDOWN_F_SEND != 0 || c.pending.len() as u64 + len > BUF_ALLOC.into()
        {
            return Ok(false);
        }
        let mut sent = 0;
        if c.pending.is_empty() {
            self.iovecs.clear();
            let data = pieces(chain.readable(), HDR, len);
            let io = vq.mem.begin();
            vq.iovecs(&io, data, Permissions::Read, &mut self.iovecs)?;
            match self.iovecs.writev(c.stream.as_fd()) {
                Ok(n) => sent = n as u64,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return Ok(false),
            }
            drop(io);
            self.iovecs.clear();
            c.fwd_cnt = c.fwd_cnt.wrapping_add(sent as u32);
        }
        let mut rest = vec![0; (len - sent) as usize];
        vq.read(chain, HDR + sent, &mut rest)?;
        c.pending.extend(rest);
        Ok(true)
    }

    /// After the guest's packet or the stream taking more: writes what
    /// waits, shuts the stream once the guest sent its last, ends the
    /// connection once the guest shut down both ways, and tells the guest of
    /// the room made once it may have half its buffer left.
    fn settle(&mut self, token: u64, poll: &Poll) {
        let Some(c) = self.conns.get_mut(&token) else {
            return;
        };
        if c.flush().is_err() {
            return self.reset(token);
        }
        if c.pending.is_empty() && c.peer_shutdown & SHUTDOWN_F_SEND != 0 {
            if c.peer_shutdown & SHUTDOWN_F_RECEIVE != 0 {
                return self.reset(token);
            }
            drop(c.stream.shutdown(Shutdown::Write));
        }
        if c.ready && !c.wants_input() {
            c.ready = false;
            self.ready.retain(|&t| t != token);
        }
        if c.fwd_cnt.wrapping_sub(c.fwd_cnt_told) >= BUF_ALLOC / 2 {
            self.update(token);
        }
        self.watch(token, poll);
    }

    /// The stream has input or ended: the guest's receive queue takes it.
    fn readable(&mut self, token: u64, poll: &Poll) {
        let Some(c) = self.conns.get_mut(&token) else {
            return;
        };
        if !c.ready && c.wants_input() {
            c.ready = true;
            self.ready.push_back(token);
        }
        self.watch(token, poll);
    }

    /// The header of a packet for the guest on `ports`, with the
    /// connection's credit if it has one.
    fn header(&mut self, ports: Ports, token: Option<u64>, op: u16) -> Header {
        let mut h = Header {
            src_cid: HOST_CID,
            dst_cid: self.cid,
            src_port: ports.local,
            dst_port: ports.peer,
            kind: TYPE_STREAM,
            op,
            ..Header::default()
        };
        if let Some(c) = token.and_then(|t| self.conns.get_mut(&t)) {
            h.buf_alloc = BUF_ALLOC;
            h.fwd_cnt = c.fwd_cnt;
            c.fwd_cnt_told = c.fwd_cnt;
            if op == OP_CREDIT_UPDATE {
                c.update_queued = false;
            }
        }
        h
    }

    /// Fills `chain`, which must have room for data after the header, with
    /// the next packet for the guest, if any: a control packet first, else
    /// data from a ready connection, which may go on in more chains. False
    /// to leave the chain for later.
    fn fill(
        &mut self,
        vq: &mut Virtqueue,
        chain: &DescriptorChain,
        poll: &Poll,
    ) -> Result<bool, Broken> {
        if chain.writable_len() <= HDR {
            return Err(Broken);
        }
        while let Some(p) = self.control.pop_front() {
            let token = self.token(p.ports);
            if token.is_none() && p.op != OP_RST {
                continue;
            }
            let h = self.header(p.ports, token, p.op);
            vq.write(chain, 0, &h.to_bytes())?;
            vq.add_used(chain.head, Header::LEN as u32)?;
            return Ok(true);
        }
        while let Some(&token) = self.ready.front() {
            if self.read_stream(token, vq, chain, poll)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Reads from connection `token`'s stream into `first` and the chains
    /// after it: data, a packet to a chain, or the end of the stream. False
    /// if it has nothing, and is no longer ready.
    fn read_stream(
        &mut self,
        token: u64,
        vq: &mut Virtqueue,
        first: &DescriptorChain,
        poll: &Poll,
    ) -> Result<bool, Broken> {
        let Some(c) = self.conns.get_mut(&token) else {
            self.ready.pop_front();
            return Ok(false);
        };
        let io = vq.mem.begin();
        self.iovecs.clear();
        let mut credit = u64::from(c.credit());
        // Each chain, and the data it has room for.
        let mut chains: Vec<(Cow<'_, DescriptorChain>, u64)> = Vec::new();
        while chains.len() < c.batch && self.iovecs.len() < IOVECS && credit > 0 {
            let chain = if chains.is_empty() {
                Cow::Borrowed(first)
            } else if let Some(next) = vq.pop_during(&io)? {
                Cow::Owned(next)
            } else {
                break;
            };
            if chain.writable_len() <= HDR {
                return Err(Broken);
            }
            let room = (chain.writable_len() - HDR).min(credit);
            let data = pieces(chain.writable(), HDR, room);
            vq.iovecs(&io, data, Permissions::Write, &mut self.iovecs)?;
            credit -= room;
            chains.push((chain, room));
        }
        let read = self.iovecs.readv(c.stream.as_fd());
        drop(io);
        self.iovecs.clear();
        let ports = c.ports.expect("an established connection");
        let (op, flags, mut left) = match read {
            Ok(0) => {
                c.eof = true;
                (OP_SHUTDOWN, SHUTDOWN_F_SEND, 0)
            }
            Ok(n) => {
                c.tx_cnt = c.tx_cnt.wrapping_add(n as u32);
                (OP_RW, 0, n as u64)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                c.ready = false;
                self.ready.pop_front();
                self.watch(token, poll);
                chains.iter().skip(1).for_each(|_| vq.unpop());
                return Ok(false);
            }
            Err(e) => {
                debug!("vsock: {e}");
                self.conns.remove(&token);
                (OP_RST, 0, 0)
            }
        };
        let mut used = Vec::with_capacity(chains.len());
        for (chain, room) in &chains {
            if left == 0 && !used.is_empty() {
                vq.unpop();
                continue;
            }
            let n = left.min(*room) as u32;
            left -= u64::from(n);
            let mut h = self.header(ports, Some(token), op);
            h.flags = flags;
            h.len = n;
            vq.write(chain, 0, &h.to_bytes())?;
            used.push((chain.head, Header::LEN as u32 + n));
        }
        let (filled, all) = (used.len(), used.len() == chains.len());
        vq.add_used_together(used)?;
        self.ready.pop_front();
        if let Some(c) = self.conns.get_mut(&token) {
            c.batch = if all { (2 * filled).min(BATCH) } else { filled };
            if c.wants_input() {
                self.ready.push_back(token);
            } else {
                c.ready = false;
                self.watch(token, poll);
            }
        }
        Ok(true)
    }

    fn has_output(&self) -> bool {
        !self.control.is_empty() || !self.ready.is_empty()
    }
}

/// Connects to the Unix socket at `path`, or fails if its program has yet to
/// accept as many connections as it lets wait.
pub(super) fn connect(path: &str) -> io::Result<UnixStream> {
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    let stream = UnixStream::from(OwnedFd::from(socket));
    // Not socket2's, whose system call the worker may not make on Linux.
    stream.set_nonblocking(true)?;
    SockRef::from(&stream).connect(&SockAddr::unix(path)?)?;
    Ok(stream)
}

/// `CONNECT <port>`.
fn parse_connect(line: &[u8]) -> Option<u32> {
    std::str::from_utf8(line)
        .ok()?
        .strip_prefix("CONNECT ")?
        .parse()
        .ok()
}

struct Queues {
    rx: Virtqueue,
    tx: Virtqueue,
    host: Host,
}

impl Queues {
    /// Packets for the guest, while it has receive buffers.
    fn receive(&mut self, poll: &Poll) {
        let (rx, host) = (&mut self.rx, &mut self.host);
        rx.guard(|vq| {
            while host.has_output() {
                let Some(chain) = vq.pop()? else {
                    if vq.notifications(true)? {
                        continue;
                    }
                    break;
                };
                if !host.fill(vq, &chain, poll)? {
                    vq.unpop();
                    break;
                }
            }
            vq.signal()
        });
    }

    /// Packets from the guest, and then for it; whether there were any from
    /// it. None while the guest gives no buffers for the control packets it
    /// is owed.
    fn transmit(&mut self, poll: &Poll) -> bool {
        let host = &mut self.host;
        let mut any = false;
        while host.control.len() < CONTROL_MAX
            && self.tx.serve(1, |vq, chain| {
                host.packet(vq, &chain, poll)?;
                vq.add_used(chain.head, 0)
            })
        {
            any = true;
        }
        if any {
            self.tx.guard(Virtqueue::signal);
            self.receive(poll);
        }
        any
    }
}

impl Handler for Queues {
    fn start(&mut self, poll: &Poll) {
        poll.watch(&*self.rx.kick, RX, EventSet::IN);
        poll.watch(&*self.tx.kick, TX, EventSet::IN);
        poll.watch(&*self.host.listener, LISTENER, EventSet::IN);
        self.host.accept(poll);
    }

    fn event(&mut self, token: u64, events: EventSet, poll: &Poll) {
        match token {
            RX => {
                self.rx.take_notifications();
                self.receive(poll);
            }
            TX => self.tx.take_notifications(),
            LISTENER => self.host.accept(poll),
            _ => {
                let command = self
                    .host
                    .conns
                    .get(&token)
                    .is_some_and(|c| matches!(c.state, State::Command(_)));
                if command {
                    self.host.command(token, poll);
                } else {
                    if events.intersects(EventSet::OUT | EventSet::HANG_UP | EventSet::ERROR) {
                        self.host.settle(token, poll);
                    }
                    if events.intersects(EventSet::IN | EventSet::HANG_UP | EventSet::ERROR) {
                        self.host.readable(token, poll);
                    }
                }
                self.receive(poll);
            }
        }
    }

    fn work(&mut self, poll: &Poll) -> bool {
        self.transmit(poll)
    }

    fn rest(&mut self) -> bool {
        self.host.control.len() >= CONTROL_MAX || self.tx.rest()
    }

    fn idle(&self) -> bool {
        !(self.tx.kicked() || self.rx.kicked() || readable(&*self.host.listener))
    }
}
