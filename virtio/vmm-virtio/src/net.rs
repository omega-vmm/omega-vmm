//! virtio-net on a tap. Each queue pair has a worker and a tap queue of
//! its own; frames go between guest memory and the tap without a copy, and
//! the tap does the checksum and segmentation offloads the guest takes.
//! Only the queues of the pairs the driver uses stay attached, so the tap
//! spreads received frames over those alone.

use super::{
    Broken, DescriptorChain, DeviceConfig, Handler, IoVecs, Poll, VirtioDevice, Virtqueue, Workers,
    pieces, read, readable,
};
use log::{debug, warn};
use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tap::{TUN_F_CSUM, TUN_F_TSO_ECN, TUN_F_TSO4, TUN_F_TSO6, VNET_HDR_LEN};
use virtio_bindings::virtio_ids::VIRTIO_ID_NET;
use virtio_bindings::virtio_net::{
    VIRTIO_NET_CTRL_MAC, VIRTIO_NET_CTRL_MQ, VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET, VIRTIO_NET_CTRL_RX,
    VIRTIO_NET_ERR, VIRTIO_NET_F_CSUM, VIRTIO_NET_F_CTRL_VQ, VIRTIO_NET_F_GUEST_CSUM,
    VIRTIO_NET_F_GUEST_ECN, VIRTIO_NET_F_GUEST_TSO4, VIRTIO_NET_F_GUEST_TSO6,
    VIRTIO_NET_F_HOST_ECN, VIRTIO_NET_F_HOST_TSO4, VIRTIO_NET_F_HOST_TSO6, VIRTIO_NET_F_MAC,
    VIRTIO_NET_F_MQ, VIRTIO_NET_F_MRG_RXBUF, VIRTIO_NET_F_STATUS, VIRTIO_NET_OK,
    VIRTIO_NET_S_LINK_UP, virtio_net_config,
};
use virtio_spec::features::bit;
use vm_memory::Permissions;
use vmm_api::config::{self, Mac};
use vmm_pci::dma::InFlight;
use vmm_pci::{Count, Counter, Value};
use vmm_seccomp::Thread;
use vmm_sys_util::epoll::EventSet;
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

const QUEUE_SIZE: u16 = 256;
const CTRL_QUEUE_SIZE: u16 = 64;
/// Where `num_buffers` is in a `virtio_net_hdr_v1`.
const NUM_BUFFERS: u64 = 10;
/// The largest frame a tap gives with segmentation offloads, and without.
const GSO_MAX: usize = 65550;
const FRAME_MAX: usize = 1518;
/// Frames received at a time before the worker looks at other queues.
const BUDGET: usize = 64;

const RX: u64 = 0;
const TX: u64 = 1;
const TAP: u64 = 2;
const PAIRS: u64 = 3;

/// Offloads the guest takes, and the tap's flag for each.
const GUEST_OFFLOADS: [(u32, u32); 4] = [
    (VIRTIO_NET_F_GUEST_CSUM, TUN_F_CSUM),
    (VIRTIO_NET_F_GUEST_TSO4, TUN_F_TSO4),
    (VIRTIO_NET_F_GUEST_TSO6, TUN_F_TSO6),
    (VIRTIO_NET_F_GUEST_ECN, TUN_F_TSO_ECN),
];

pub(super) const FEATURES: u64 = bit(VIRTIO_NET_F_CSUM)
    | bit(VIRTIO_NET_F_GUEST_CSUM)
    | bit(VIRTIO_NET_F_GUEST_TSO4)
    | bit(VIRTIO_NET_F_GUEST_TSO6)
    | bit(VIRTIO_NET_F_GUEST_ECN)
    | bit(VIRTIO_NET_F_HOST_TSO4)
    | bit(VIRTIO_NET_F_HOST_TSO6)
    | bit(VIRTIO_NET_F_HOST_ECN)
    | bit(VIRTIO_NET_F_MRG_RXBUF)
    | bit(VIRTIO_NET_F_MAC)
    | bit(VIRTIO_NET_F_STATUS);
pub(super) const MQ_FEATURES: u64 = bit(VIRTIO_NET_F_CTRL_VQ) | bit(VIRTIO_NET_F_MQ);

#[derive(Debug)]
pub struct Net {
    config: config::Net,
    mac: Mac,
    /// A tap queue per queue pair.
    taps: Vec<Arc<File>>,
    /// False for a socket standing in for a tap, which has no offloads.
    tap: bool,
    queue_max_sizes: Vec<u16>,
    /// Each queue pair's, kept as the device resets.
    counts: Vec<Arc<FrameCounts>>,
}

/// What a queue pair moved: frames as they cross the tap, where one of a
/// segmentation offload is one, and their bytes without the virtio header.
///
/// On a cache line of its own, as each worker writes its pair's.
#[derive(Debug, Default)]
#[repr(align(64))]
struct FrameCounts {
    received: Counter,
    received_bytes: Counter,
    /// Times frames came to wait for the driver's buffers.
    starved: Counter,
    sent: Counter,
    sent_bytes: Counter,
    /// Frames from the driver that the tap or their memory refused.
    dropped: Counter,
}

impl FrameCounts {
    fn receive(&self, len: usize) {
        self.received.add(1);
        self.received_bytes
            .add(len.saturating_sub(VNET_HDR_LEN) as u64);
    }

    /// `written` is what the tap took, header included; 0 if the frame was
    /// not in memory.
    fn send(&self, written: &io::Result<usize>) {
        match written {
            Ok(len) if *len > 0 => {
                self.sent.add(1);
                self.sent_bytes.add(len.saturating_sub(VNET_HDR_LEN) as u64);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Ok(_) | Err(_) => self.dropped.add(1),
        }
    }
}

impl Net {
    pub fn new(config: &config::Net) -> io::Result<Self> {
        let pairs = usize::from(config.queues.get());
        let taps = tap::open_virtio(&config.tap, pairs)?;
        Ok(Self::with(config, taps, true))
    }

    /// On `taps`, a queue of a virtio tap or a socket like one for each
    /// queue pair.
    pub fn with(config: &config::Net, taps: Vec<File>, tap: bool) -> Self {
        let mut queue_max_sizes = vec![QUEUE_SIZE; 2 * taps.len()];
        if taps.len() > 1 {
            queue_max_sizes.push(CTRL_QUEUE_SIZE);
        }
        Self {
            mac: config.mac.unwrap_or_else(Mac::random),
            config: config.clone(),
            counts: taps.iter().map(|_| Arc::default()).collect(),
            taps: taps.into_iter().map(Arc::new).collect(),
            tap,
            queue_max_sizes,
        }
    }
}

impl VirtioDevice for Net {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_NET
    }

    fn class_code(&self) -> u32 {
        0x02_0000
    }

    fn features(&self) -> u64 {
        if self.taps.len() > 1 {
            FEATURES | MQ_FEATURES
        } else {
            FEATURES
        }
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_max_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let config = virtio_net_config {
            mac: self.mac.0,
            status: (VIRTIO_NET_S_LINK_UP as u16).to_le(),
            max_virtqueue_pairs: (self.taps.len() as u16).to_le(),
            ..Default::default()
        };
        read(config.as_bytes(), offset, data);
    }

    fn activate(
        &mut self,
        features: u64,
        queues: Vec<Virtqueue>,
        workers: &mut Workers,
    ) -> io::Result<()> {
        if self.tap {
            let offload = GUEST_OFFLOADS
                .iter()
                .filter(|(f, _)| features & bit(*f) != 0)
                .fold(0, |flags, (_, tun)| flags | tun);
            tap::set_offload(&self.taps[0], offload)?;
        }
        let gso = GUEST_OFFLOADS[1..]
            .iter()
            .any(|(f, _)| features & bit(*f) != 0);
        // The driver uses the first pair until it asks for more.
        let pairs = Arc::new(AtomicUsize::new(1));
        let mut steering = Steering {
            taps: if self.tap {
                self.taps.clone()
            } else {
                Vec::new()
            },
            pairs: Arc::clone(&pairs),
            changed: Vec::new(),
        };
        steering.set(1)?;
        let mut queues = queues.into_iter();
        for (n, tap) in self.taps.iter().enumerate() {
            let (Some(rx), Some(tx)) = (queues.next(), queues.next()) else {
                break;
            };
            let changed = Arc::new(EventFd::new(EFD_NONBLOCK)?);
            steering.changed.push(Arc::clone(&changed));
            let pair = Pair {
                index: n,
                pairs: Arc::clone(&pairs),
                changed,
                rx,
                tx,
                tap: TapQueue {
                    file: Arc::clone(tap),
                    used: n == 0,
                    starved: false,
                    blocked: false,
                },
                mergeable: features & bit(VIRTIO_NET_F_MRG_RXBUF) != 0,
                frame_max: VNET_HDR_LEN + if gso { GSO_MAX } else { FRAME_MAX },
                held: Vec::new(),
                buffers: IoVecs::default(),
                epoch: 0,
                room: 0,
                iovecs: IoVecs::default(),
                counts: Arc::clone(&self.counts[n]),
            };
            workers.spawn(Thread::Net, format!("net{n}"), pair)?;
        }
        if let Some(vq) = queues.next() {
            workers.spawn(Thread::NetCtrl, "net-ctrl".into(), Ctrl { vq, steering })?;
        }
        Ok(())
    }

    fn device_config(&self) -> Option<config::Device> {
        Some(config::Device::Net(config::Net {
            mac: Some(self.mac),
            ..self.config.clone()
        }))
    }

    fn counts(&self, out: &mut Vec<Count>) {
        for (queue, c) in self.counts.iter().enumerate() {
            let counts = [
                ("virtio_net_receive_packets_total", &c.received),
                ("virtio_net_receive_bytes_total", &c.received_bytes),
                ("virtio_net_receive_no_buffers_total", &c.starved),
                ("virtio_net_transmit_packets_total", &c.sent),
                ("virtio_net_transmit_bytes_total", &c.sent_bytes),
                ("virtio_net_transmit_drop_total", &c.dropped),
            ];
            out.extend(counts.map(|(name, counter)| Count {
                name,
                labels: vec![
                    ("tap", self.config.tap.clone()),
                    ("queue", queue.to_string()),
                ],
                value: Value::Total(counter.get()),
            }));
        }
    }
}

/// A receive chain the device has popped and not yet filled.
#[derive(Debug)]
struct Held {
    chain: DescriptorChain,
    len: usize,
    /// How many of `Pair::buffers` are its.
    iovecs: usize,
}

struct Pair {
    index: usize,
    /// How many pairs the driver uses, and a signal that it changed.
    pairs: Arc<AtomicUsize>,
    changed: Arc<EventFd>,
    rx: Virtqueue,
    tx: Virtqueue,
    tap: TapQueue,
    mergeable: bool,
    /// What a receive buffer must hold for any frame, header included.
    frame_max: usize,
    held: Vec<Held>,
    /// The memory of the chains held, as looked up in `epoch`, and its
    /// bytes.
    buffers: IoVecs,
    epoch: u64,
    room: usize,
    /// The frame `transmit` is sending.
    iovecs: IoVecs,
    counts: Arc<FrameCounts>,
}

/// A pair's tap queue, and what its worker waits on it for.
struct TapQueue {
    file: Arc<File>,
    /// The driver uses the pair, and the queue is attached.
    used: bool,
    /// Frames wait for receive buffers.
    starved: bool,
    /// The tap takes no more frames for now.
    blocked: bool,
}

/// Adds the memory of `chain`, a receive buffer, to `buffers`; how many
/// iovecs it is.
fn add_buffer(
    rx: &Virtqueue,
    io: &InFlight,
    chain: &DescriptorChain,
    buffers: &mut IoVecs,
) -> Result<usize, Broken> {
    let before = buffers.len();
    let buffer = pieces(chain.writable(), 0, u64::MAX);
    rx.iovecs(io, buffer, Permissions::Write, buffers)?;
    Ok(buffers.len() - before)
}

impl Pair {
    /// Not at all while the queue is detached, when it reports nothing but
    /// errors; nor for frames a broken ring cannot take.
    fn watch_tap(&self, poll: &Poll) {
        let mut events = EventSet::empty();
        if self.tap.used && !self.tap.starved && !self.rx.broken() {
            events |= EventSet::IN;
        }
        if self.tap.used && self.tap.blocked {
            events |= EventSet::OUT;
        }
        poll.watch(&*self.tap.file, TAP, events);
    }

    /// Holds chains until they can take the largest frame: one chain
    /// without mergeable buffers. False if the driver has too few.
    fn hold(&mut self, io: &InFlight) -> Result<bool, Broken> {
        if self.epoch != io.epoch() {
            self.epoch = io.epoch();
            self.buffers.clear();
            for h in &mut self.held {
                h.iovecs = add_buffer(&self.rx, io, &h.chain, &mut self.buffers)?;
            }
        }
        while self.room < self.frame_max && (self.mergeable || self.held.is_empty()) {
            let Some(chain) = self.rx.pop_during(io)? else {
                return Ok(false);
            };
            let held = Held {
                len: chain.writable_len() as usize,
                iovecs: add_buffer(&self.rx, io, &chain, &mut self.buffers)?,
                chain,
            };
            self.room += held.len;
            self.held.push(held);
        }
        Ok(true)
    }

    /// Reads one frame into held chains; false if the tap has none.
    fn read_frame(&mut self) -> Result<bool, Broken> {
        let mut left = match self.buffers.readv(self.tap.file.as_fd()) {
            Ok(n) => n,
            Err(e) => {
                if e.kind() != io::ErrorKind::WouldBlock {
                    warn!("reading tap: {e}");
                }
                return Ok(false);
            }
        };
        self.counts.receive(left);
        let (mut chains, mut iovecs) = (0, 0);
        for h in &mut self.held {
            self.room -= h.len;
            h.len = h.len.min(left);
            left -= h.len;
            chains += 1;
            iovecs += h.iovecs;
            if left == 0 {
                break;
            }
        }
        self.buffers.remove_first(iovecs);
        let num_buffers = (chains as u16).to_le_bytes();
        self.rx
            .write(&self.held[0].chain, NUM_BUFFERS, &num_buffers)?;
        let used = self.held.drain(..chains);
        self.rx
            .add_used_together(used.map(|h| (h.chain.head, h.len as u32)))?;
        Ok(true)
    }

    fn receive(&mut self, poll: &Poll) {
        if self.rx.broken() || !self.tap.used {
            return;
        }
        let mut starved = false;
        if self.fill(&mut starved).is_err() {
            self.rx.fail();
            self.watch_tap(poll);
        }
        if starved != self.tap.starved {
            self.tap.starved = starved;
            self.counts.starved.add(starved.into());
            self.watch_tap(poll);
        }
    }

    fn fill(&mut self, starved: &mut bool) -> Result<(), Broken> {
        let mut frames = 0;
        while frames < BUDGET {
            // Not while the chains held wait for a frame, which may never come.
            let io = self.rx.mem.begin();
            if !self.hold(&io)? {
                if self.rx.notifications(true)? {
                    continue;
                }
                *starved = readable(&*self.tap.file);
                break;
            }
            if !self.read_frame()? {
                break;
            }
            frames += 1;
        }
        if frames > 0 {
            self.rx.signal()?;
        }
        Ok(())
    }

    /// Sends the frames available; whether there were any.
    fn transmit(&mut self, poll: &Poll) -> bool {
        let tap = &self.tap.file;
        let iovecs = &mut self.iovecs;
        let mut sent = 0;
        let mut blocked = false;
        self.tx.guard(|vq| {
            while sent < BUDGET {
                let io = vq.mem.begin();
                let Some(chain) = vq.pop_during(&io)? else {
                    break;
                };
                if sent == 0 {
                    vq.notifications(false)?;
                }
                iovecs.clear();
                let frame = pieces(chain.readable(), 0, u64::MAX);
                let written = match vq.iovecs(&io, frame, Permissions::Read, iovecs) {
                    Ok(()) => iovecs.writev(tap.as_fd()),
                    Err(Broken) => Ok(0),
                };
                drop(io);
                iovecs.clear();
                self.counts.send(&written);
                if let Err(e) = written {
                    if e.kind() == io::ErrorKind::WouldBlock {
                        vq.unpop();
                        blocked = true;
                        break;
                    }
                    debug!("frame dropped: {e}");
                }
                vq.add_used(chain.head, 0)?;
                sent += 1;
            }
            vq.signal()
        });
        if blocked != self.tap.blocked {
            self.tap.blocked = blocked;
            self.watch_tap(poll);
        }
        sent > 0
    }
}

impl Handler for Pair {
    fn start(&mut self, poll: &Poll) {
        poll.watch(&*self.rx.kick, RX, EventSet::IN);
        poll.watch(&*self.tx.kick, TX, EventSet::IN);
        poll.watch(&*self.changed, PAIRS, EventSet::IN);
        self.watch_tap(poll);
        self.receive(poll);
    }

    fn event(&mut self, token: u64, events: EventSet, poll: &Poll) {
        match token {
            RX => {
                self.rx.take_notifications();
                self.receive(poll);
            }
            TX => self.tx.take_notifications(),
            PAIRS => {
                drop(self.changed.read());
                self.tap.used = self.index < self.pairs.load(Ordering::Acquire);
                self.watch_tap(poll);
                self.receive(poll);
            }
            _ => {
                if events.contains(EventSet::ERROR) {
                    // Detached: the driver's last change of pairs failed.
                    self.tap.used = false;
                    self.watch_tap(poll);
                    return;
                }
                if events.contains(EventSet::OUT) {
                    self.transmit(poll);
                }
                if events.intersects(EventSet::IN | EventSet::ERROR | EventSet::HANG_UP) {
                    self.receive(poll);
                }
            }
        }
    }

    fn work(&mut self, poll: &Poll) -> bool {
        !self.tap.blocked && self.transmit(poll)
    }

    fn rest(&mut self) -> bool {
        self.tap.blocked || self.tx.rest()
    }

    fn idle(&self) -> bool {
        let rx_waits =
            !self.tap.used || self.tap.starved || self.rx.broken() || !readable(&*self.tap.file);
        (self.tap.blocked || !self.tx.kicked()) && rx_waits && !readable(&*self.changed)
    }
}

/// The control queue. Receive filters are accepted and ignored, the tap
/// passing every frame.
struct Ctrl {
    vq: Virtqueue,
    steering: Steering,
}

/// Which pairs the driver uses.
struct Steering {
    /// The tap queues to attach and detach; none for sockets.
    taps: Vec<Arc<File>>,
    pairs: Arc<AtomicUsize>,
    /// Each pair's signal that `pairs` changed.
    changed: Vec<Arc<EventFd>>,
}

impl Steering {
    /// The first `n` pairs.
    fn set(&self, n: usize) -> io::Result<()> {
        self.pairs.store(n, Ordering::Release);
        let attached = self
            .taps
            .iter()
            .enumerate()
            .try_for_each(|(i, tap)| tap::set_queue(tap, i < n));
        for changed in &self.changed {
            drop(changed.write(1));
        }
        attached.inspect_err(|e| warn!("steering frames to {n} tap queues: {e}"))
    }
}

impl Ctrl {
    fn process(&mut self) {
        let steering = &self.steering;
        let max = steering.changed.len();
        self.vq.drain(|vq, chain| {
            let mut head = [0; 4];
            let at = vq.read(&chain, 0, &mut head)?;
            let (class, command) = (u32::from(head[0]), u32::from(head[1]));
            let ok = match class {
                VIRTIO_NET_CTRL_MQ => {
                    let n = usize::from(u16::from_le_bytes([head[2], head[3]]));
                    command == VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET
                        && at == 4
                        && (1..=max).contains(&n)
                        && steering.set(n).is_ok()
                }
                VIRTIO_NET_CTRL_RX | VIRTIO_NET_CTRL_MAC => true,
                _ => false,
            };
            let ack = if ok { VIRTIO_NET_OK } else { VIRTIO_NET_ERR };
            let len = chain.writable_len().saturating_sub(1);
            let n = vq.write(&chain, len, &[ack as u8])?;
            vq.add_used(chain.head, n as u32)
        });
    }
}

impl Handler for Ctrl {
    fn start(&mut self, poll: &Poll) {
        poll.watch(&*self.vq.kick, 0, EventSet::IN);
        self.process();
    }

    fn event(&mut self, _token: u64, _events: EventSet, _poll: &Poll) {
        self.process();
    }

    fn idle(&self) -> bool {
        !self.vq.kicked()
    }
}
