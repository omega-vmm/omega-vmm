//! virtio-blk on a file or block device. Each queue has a worker with an `io_uring` of its
//! own, which reads and writes guest memory in place, many requests at a
//! time. No filter sees what a ring does, so each may do only what requests
//! need, and is set up before the guest runs.

use super::{
    Broken, DescriptorChain, DeviceConfig, Handler, IoVecs, Poll, VirtioDevice, Virtqueue, Workers,
    pieces, read,
};
use io_uring::register::Restriction;
use io_uring::{IoUring, opcode, types};
use log::warn;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use virtio_bindings::virtio_blk::{
    VIRTIO_BLK_F_BLK_SIZE, VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_F_MQ, VIRTIO_BLK_F_RO,
    VIRTIO_BLK_F_SEG_MAX, VIRTIO_BLK_ID_BYTES, VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK,
    VIRTIO_BLK_S_UNSUPP, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_GET_ID, VIRTIO_BLK_T_IN,
    VIRTIO_BLK_T_OUT, virtio_blk_config,
};
use virtio_bindings::virtio_ids::VIRTIO_ID_BLOCK;
use virtio_spec::features::bit;
use vm_memory::{Address, Bytes, GuestAddress, Permissions};
use vmm_pci::dma::InFlight;
use vmm_pci::{Count, Counter, Durations, Histogram, Value};
use vmm_seccomp::Thread;
use vmm_sys_util::epoll::EventSet;

pub(super) const QUEUE_SIZE: u16 = 128;
pub(super) const FEATURES: u64 = bit(VIRTIO_BLK_F_FLUSH) | bit(VIRTIO_BLK_F_SEG_MAX);
const SECTOR: u64 = 512;
const HEADER: u64 = 16;
/// Requests started before those done complete, so that the driver has some to
/// go on with.
const BATCH: usize = 8;
const KICK: u64 = 0;
const DONE: u64 = 1;

/// What a [`Blk`] serves, and how.
#[derive(Clone, Debug)]
pub struct BlkConfig {
    pub path: PathBuf,
    pub readonly: bool,
    /// Past the host's page cache.
    pub direct: bool,
    /// Request queues, each with a worker.
    pub queues: u8,
    /// What the guest reads as its serial number, up to 20 bytes.
    pub serial: String,
}

#[derive(Debug)]
pub struct Blk {
    config: BlkConfig,
    disk: Disk,
    /// Each queue's.
    rings: Vec<Arc<Mutex<Ring>>>,
    queue_max_sizes: Vec<u16>,
    /// Each queue's, kept as the device resets.
    counts: Vec<Arc<RequestCounts>>,
}

/// What a queue's worker counts. On a cache line of its own, as others
/// write other queues'.
#[derive(Debug, Default)]
#[repr(align(64))]
struct RequestCounts {
    /// From when the worker takes a request to when the disk is done; not
    /// what it waits in the queue before, nor for its interrupt after.
    reads: Histogram,
    writes: Histogram,
    flushes: Histogram,
    read_bytes: Counter,
    written_bytes: Counter,
    /// Requests the disk failed.
    failed: Counter,
    /// Requests the device refused, being invalid.
    refused: Counter,
}

impl RequestCounts {
    /// The disk is done with `slot`, having taken `duration`.
    fn done(&self, slot: &Slot, ok: bool, duration: Duration) {
        let (durations, bytes) = match slot.op {
            Op::Read(_) => (&self.reads, Some(&self.read_bytes)),
            Op::Write(_) => (&self.writes, Some(&self.written_bytes)),
            Op::Flush => (&self.flushes, None),
        };
        durations.record(duration);
        if !ok {
            self.failed.add(1);
        } else if let Some(bytes) = bytes {
            bytes.add(slot.len as u64);
        }
    }
}

struct Ring(IoUring);

impl fmt::Debug for Ring {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("io_uring")
    }
}

impl Ring {
    fn new() -> io::Result<Self> {
        let uring = IoUring::builder()
            .setup_r_disabled()
            .build(u32::from(QUEUE_SIZE))?;
        let submitter = uring.submitter();
        submitter.register_restrictions(&mut [
            Restriction::sqe_op(opcode::Readv::CODE),
            Restriction::sqe_op(opcode::Writev::CODE),
            Restriction::sqe_op(opcode::Fsync::CODE),
        ])?;
        submitter.register_enable_rings()?;
        Ok(Self(uring))
    }
}

/// The block that direct I/O on `file` is in multiples of. Fails unless
/// memory need only be aligned as every driver aligns it, to a sector.
fn direct_block(file: &File) -> io::Result<u32> {
    let mut stat = MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: the path is NUL-terminated, and `stat` has room for a statx.
    let result = unsafe {
        libc::statx(
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_DIOALIGN,
            stat.as_mut_ptr(),
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: all zeroes is a statx, and so is what the kernel wrote.
    let stat = unsafe { stat.assume_init() };
    // Both are 0 if the file has no direct I/O, or the kernel cannot say.
    let (block, memory) = (stat.stx_dio_offset_align, stat.stx_dio_mem_align);
    if block == 0 || u64::from(memory) > SECTOR {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "direct=on: the host cannot do direct I/O on it for a guest",
        ));
    }
    Ok(block.max(SECTOR as u32))
}

/// What a request needs of the disk.
#[derive(Clone, Debug)]
struct Disk {
    file: Arc<File>,
    readonly: bool,
    bytes: u64,
    /// What the offset and length of a request must be a multiple of.
    block: u32,
    serial: [u8; VIRTIO_BLK_ID_BYTES as usize],
}

impl Blk {
    pub fn new(config: BlkConfig) -> io::Result<Self> {
        let path = config.path.clone();
        let failed = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
        let mut file = OpenOptions::new()
            .read(true)
            .write(!config.readonly)
            .custom_flags(if config.direct { libc::O_DIRECT } else { 0 })
            .open(&path)
            .map_err(failed)?;
        // A block device's metadata has no length.
        let len = file.seek(SeekFrom::End(0)).map_err(failed)?;
        Self::with(config, file, len).map_err(failed)
    }

    /// On `file`, of `len` bytes.
    pub(super) fn with(config: BlkConfig, file: File, len: u64) -> io::Result<Self> {
        let mut serial = [0; VIRTIO_BLK_ID_BYTES as usize];
        let id = config.serial.as_bytes();
        let n = id.len().min(serial.len());
        serial[..n].copy_from_slice(&id[..n]);
        let block = if config.direct {
            direct_block(&file)?
        } else {
            SECTOR as u32
        };
        let disk = Disk {
            bytes: len / u64::from(block) * u64::from(block),
            block,
            file: Arc::new(file),
            readonly: config.readonly,
            serial,
        };
        let rings: Vec<_> = (0..config.queues)
            .map(|_| Ring::new().map(Mutex::new).map(Arc::new))
            .collect::<io::Result<_>>()?;
        Ok(Self {
            disk,
            counts: rings.iter().map(|_| Arc::default()).collect(),
            rings,
            queue_max_sizes: vec![QUEUE_SIZE; config.queues.into()],
            config,
        })
    }
}

impl VirtioDevice for Blk {
    fn name(&self) -> String {
        format!("disk {}", self.config.path.display())
    }

    fn device_type(&self) -> u32 {
        VIRTIO_ID_BLOCK
    }

    fn class_code(&self) -> u32 {
        0x01_0000
    }

    fn features(&self) -> u64 {
        let mut f = FEATURES;
        if self.config.readonly {
            f |= bit(VIRTIO_BLK_F_RO);
        }
        if self.config.direct {
            f |= bit(VIRTIO_BLK_F_BLK_SIZE);
        }
        if self.queue_max_sizes.len() > 1 {
            f |= bit(VIRTIO_BLK_F_MQ);
        }
        f
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_max_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let config = virtio_blk_config {
            capacity: (self.disk.bytes / SECTOR).to_le(),
            seg_max: u32::from(QUEUE_SIZE - 2).to_le(),
            blk_size: self.disk.block.to_le(),
            num_queues: (self.queue_max_sizes.len() as u16).to_le(),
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
        // 5.2.6.2: without a flush to ask for, every write is durable.
        let write_flags = if features & bit(VIRTIO_BLK_F_FLUSH) == 0 {
            libc::RWF_DSYNC
        } else {
            0
        };
        let queues = queues.into_iter().zip(&self.rings).zip(&self.counts);
        for ((vq, ring), counts) in queues {
            let name = format!("blk{}", vq.index);
            let requests = Requests {
                vq,
                disk: self.disk.clone(),
                write_flags,
                ring: Arc::clone(ring),
                slots: Vec::new(),
                free: Vec::new(),
                moderation: Moderation::new(),
                counts: Arc::clone(counts),
            };
            workers.spawn(Thread::Blk, name, requests)?;
        }
        Ok(())
    }

    fn counts(&self, out: &mut Vec<Count>) {
        let mut push = |name, key, label: &str, value| {
            let disk = self.config.path.display().to_string();
            out.push(Count {
                name,
                labels: vec![("disk", disk), (key, label.to_owned())],
                value,
            });
        };
        let durations = |get: fn(&RequestCounts) -> &Histogram| {
            let all: Durations = self.counts.iter().map(|c| get(c).get()).sum();
            Value::Durations(Box::new(all))
        };
        let total = |get: fn(&RequestCounts) -> &Counter| {
            Value::Total(self.counts.iter().map(|c| get(c).get()).sum())
        };
        let name = "virtio_blk_request_duration_seconds";
        push(name, "op", "read", durations(|c| &c.reads));
        push(name, "op", "write", durations(|c| &c.writes));
        push(name, "op", "flush", durations(|c| &c.flushes));
        let name = "virtio_blk_bytes_total";
        push(name, "op", "read", total(|c| &c.read_bytes));
        push(name, "op", "write", total(|c| &c.written_bytes));
        let name = "virtio_blk_errors_total";
        push(name, "error", "disk", total(|c| &c.failed));
        push(name, "error", "request", total(|c| &c.refused));
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Read(u64),
    Write(u64),
    Flush,
}

/// A request the ring is working on.
#[derive(Debug)]
struct Slot {
    op: Op,
    head: u16,
    status: GuestAddress,
    /// What the request writes to guest memory, status included.
    used: u32,
    /// What the ring must transfer for the request to succeed.
    len: usize,
    iovecs: IoVecs,
    /// For as long as the ring uses `iovecs`.
    _io: InFlight,
    started: Instant,
}

struct Requests {
    vq: Virtqueue,
    disk: Disk,
    /// `RWF_*` for every write.
    write_flags: i32,
    ring: Arc<Mutex<Ring>>,
    slots: Vec<Option<Slot>>,
    free: Vec<usize>,
    moderation: Moderation,
    counts: Arc<RequestCounts>,
}

/// When to interrupt the driver. One that keeps many requests going is still
/// adding some as the first complete, on the CPU an interrupt would take: it
/// gets one interrupt for many, once it stops adding. One that adds as many
/// each time and then waits, such as one request, is not kept waiting.
#[derive(Debug)]
struct Moderation {
    /// Requests completed since the last interrupt, and since when.
    held: usize,
    since: Instant,
    /// When the driver last added a request.
    added: Instant,
    /// How many the last interrupt was for, and how many in a row before it
    /// were for as many.
    size: usize,
    alike: u32,
}

impl Moderation {
    const QUIET: Duration = Duration::from_micros(3);
    const MAX: Duration = Duration::from_micros(20);
    /// Interrupts alike after which the next are expected to be, and after
    /// which to see again whether the driver would add more.
    const STEADY: u32 = 4;
    const RENEW: u32 = 256;

    fn new() -> Self {
        let now = Instant::now();
        Self {
            held: 0,
            since: now,
            added: now,
            size: 0,
            alike: 0,
        }
    }

    const fn complete(&mut self, n: usize, now: Instant) {
        if self.held == 0 {
            self.since = now;
        }
        self.held += n;
    }

    fn due(&self, now: Instant) -> bool {
        self.held > 0
            && (self.alike >= Self::STEADY && self.held >= self.size
                || now - self.added >= Self::QUIET
                || now - self.since >= Self::MAX)
    }

    const fn interrupted(&mut self) {
        if self.held == self.size && self.alike < Self::RENEW {
            self.alike += 1;
        } else {
            self.alike = 0;
        }
        self.size = self.held;
        self.held = 0;
    }
}

impl Requests {
    /// Starts requests; how many there were, and how many are done already,
    /// having nothing for the ring to do.
    fn submit(&mut self) -> (usize, usize) {
        let (mut started, mut done) = (0, 0);
        let Self {
            vq,
            disk,
            write_flags,
            ring,
            slots,
            free,
            counts,
            ..
        } = self;
        let mut now = None;
        let ring = &mut ring.lock().unwrap().0;
        let any = vq.serve(BATCH, |vq, chain| {
            started += 1;
            let now = *now.get_or_insert_with(Instant::now);
            let Some(slot) = disk.start(vq, &chain, now, counts)? else {
                done += 1;
                return Ok(());
            };
            let at = free.pop().unwrap_or(slots.len());
            let fd = types::Fd(disk.file.as_raw_fd());
            let (ptr, n) = slot.iovecs.raw();
            let entry = match slot.op {
                Op::Read(offset) => opcode::Readv::new(fd, ptr, n).offset(offset).build(),
                Op::Write(offset) => opcode::Writev::new(fd, ptr, n)
                    .offset(offset)
                    .rw_flags(*write_flags)
                    .build(),
                Op::Flush => opcode::Fsync::new(fd).build(),
            };
            if at == slots.len() {
                slots.push(None);
            }
            slots[at] = Some(slot);
            let entry = entry.user_data(at as u64);
            loop {
                // SAFETY: the slot keeps the iovecs, and the guest memory
                // they point to stays mapped, until the request completes.
                if unsafe { ring.submission().push(&entry) }.is_ok() {
                    break;
                }
                if let Err(e) = ring.submit() {
                    warn!("io_uring: {e}");
                }
            }
            Ok(())
        });
        if any && let Err(e) = ring.submit() {
            warn!("io_uring: {e}");
        }
        (started, done)
    }

    /// Completes the requests the ring has done; how many.
    fn complete(&mut self) -> usize {
        let mut done = 0;
        let mut now = None;
        for cqe in self.ring.lock().unwrap().0.completion() {
            let at = cqe.user_data() as usize;
            let Some(slot) = self.slots.get_mut(at).and_then(Option::take) else {
                continue;
            };
            self.free.push(at);
            done += 1;
            let ok = usize::try_from(cqe.result()) == Ok(slot.len);
            let now = *now.get_or_insert_with(Instant::now);
            self.counts.done(&slot, ok, now - slot.started);
            let (status, used) = if ok {
                (VIRTIO_BLK_S_OK, slot.used)
            } else {
                (VIRTIO_BLK_S_IOERR, 1)
            };
            self.vq
                .guard(|vq| finish(vq, slot.head, slot.status, status, used));
        }
        done
    }

    fn signal(&mut self) {
        self.moderation.interrupted();
        self.vq.guard(Virtqueue::signal);
    }

    fn in_flight(&self) -> bool {
        self.slots.iter().any(Option::is_some)
    }
}

impl Drop for Requests {
    /// Waits for the requests in flight: once reset, the device leaves guest
    /// memory and the disk alone, and the ring is empty for the next worker.
    fn drop(&mut self) {
        let ring = &mut self.ring.lock().unwrap().0;
        while self.in_flight() {
            if let Err(e) = ring.submit_and_wait(1)
                && e.kind() != io::ErrorKind::Interrupted
            {
                return warn!("io_uring: {e}");
            }
            for cqe in ring.completion() {
                if let Some(slot) = self.slots.get_mut(cqe.user_data() as usize) {
                    *slot = None;
                }
            }
        }
    }
}

fn finish(
    vq: &mut Virtqueue,
    head: u16,
    at: GuestAddress,
    status: u32,
    used: u32,
) -> Result<(), Broken> {
    vq.mem.write_obj(status as u8, at).map_err(|_| Broken)?;
    vq.add_used(head, used)
}

impl Disk {
    /// Completes the request in `chain`, or gives the slot for the ring to.
    fn start(
        &self,
        vq: &mut Virtqueue,
        chain: &DescriptorChain,
        started: Instant,
        counts: &RequestCounts,
    ) -> Result<Option<Slot>, Broken> {
        let Some(last) = chain.writable().last().filter(|d| d.len() > 0) else {
            counts.refused.add(1);
            vq.add_used(chain.head, 0)?;
            return Ok(None);
        };
        let status = last.addr().unchecked_add(u64::from(last.len()) - 1);
        let done = |vq: &mut Virtqueue, s: u32, used: u32| {
            counts.refused.add((s != VIRTIO_BLK_S_OK).into());
            finish(vq, chain.head, status, s, used).map(|()| None)
        };
        let mut h = [0; HEADER as usize];
        if vq.read(chain, 0, &mut h).ok() != Some(h.len()) {
            return done(vq, VIRTIO_BLK_S_IOERR, 1);
        }
        let kind = u32::from_le_bytes(h[..4].try_into().unwrap());
        let sector = u64::from_le_bytes(h[8..].try_into().unwrap());
        let readable = chain.readable_len();
        let writable = chain.writable_len() - 1;
        let (write, len) = match kind {
            VIRTIO_BLK_T_IN => (false, writable),
            VIRTIO_BLK_T_OUT => (true, readable - HEADER),
            VIRTIO_BLK_T_FLUSH => {
                let slot = Slot {
                    op: Op::Flush,
                    head: chain.head,
                    status,
                    used: 1,
                    len: 0,
                    iovecs: IoVecs::default(),
                    _io: vq.mem.begin(),
                    started,
                };
                return Ok(Some(slot));
            }
            VIRTIO_BLK_T_GET_ID => {
                let id = &self.serial[..self.serial.len().min(writable as usize)];
                return match vq.write(chain, 0, id) {
                    Ok(n) => done(vq, VIRTIO_BLK_S_OK, n as u32 + 1),
                    Err(Broken) => done(vq, VIRTIO_BLK_S_IOERR, 1),
                };
            }
            _ => return done(vq, VIRTIO_BLK_S_UNSUPP, 1),
        };
        let end = sector.checked_mul(SECTOR).and_then(|s| s.checked_add(len));
        if !len.is_multiple_of(SECTOR)
            || end.is_none_or(|e| e > self.bytes)
            || (write && self.readonly)
        {
            return done(vq, VIRTIO_BLK_S_IOERR, 1);
        }
        let io = vq.mem.begin();
        let mut iovecs = IoVecs::default();
        let mapped = if write {
            let data = pieces(chain.readable(), HEADER, len);
            vq.iovecs(&io, data, Permissions::Read, &mut iovecs)
        } else {
            let data = pieces(chain.writable(), 0, len);
            vq.iovecs(&io, data, Permissions::Write, &mut iovecs)
        };
        if mapped.is_err() {
            return done(vq, VIRTIO_BLK_S_IOERR, 1);
        }
        if len == 0 {
            return done(vq, VIRTIO_BLK_S_OK, 1);
        }
        let offset = sector * SECTOR;
        let (op, used) = if write {
            (Op::Write(offset), 1)
        } else {
            (Op::Read(offset), len as u32 + 1)
        };
        Ok(Some(Slot {
            op,
            head: chain.head,
            status,
            used,
            len: len as usize,
            iovecs,
            _io: io,
            started,
        }))
    }
}

impl Handler for Requests {
    fn start(&mut self, poll: &Poll) {
        poll.watch(&*self.vq.kick, KICK, EventSet::IN);
        poll.watch(&self.ring.lock().unwrap().0, DONE, EventSet::IN);
    }

    fn event(&mut self, token: u64, _events: EventSet, _poll: &Poll) {
        if token == KICK {
            self.vq.take_notifications();
        }
    }

    fn work(&mut self, _poll: &Poll) -> bool {
        let (started, done) = self.submit();
        // The page cache has completed some already.
        let done = done + self.complete();
        if started == 0 && done == 0 && self.moderation.held == 0 {
            return false;
        }
        let now = Instant::now();
        if started > 0 {
            self.moderation.added = now;
        }
        self.moderation.complete(done, now);
        if self.moderation.due(now) {
            self.signal();
        }
        started + done > 0
    }

    fn rest(&mut self) -> bool {
        if self.moderation.held > 0 {
            self.signal();
        }
        self.vq.rest()
    }

    fn finish(&mut self) {
        while self.in_flight() {
            let waited = self.ring.lock().unwrap().0.submit_and_wait(1);
            if let Err(e) = waited
                && e.kind() != io::ErrorKind::Interrupted
            {
                return warn!("io_uring: {e}");
            }
            let done = self.complete();
            self.moderation.complete(done, Instant::now());
        }
        if self.moderation.held > 0 {
            self.signal();
        }
    }

    fn idle(&self) -> bool {
        self.moderation.held == 0 && !self.in_flight() && !self.vq.kicked()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn us(n: u64) -> Duration {
        Duration::from_micros(n)
    }

    /// One request at a time is seldom kept waiting.
    #[test]
    fn a_lone_request_interrupts_at_once() {
        let mut m = Moderation::new();
        let mut now = Instant::now();
        let mut held = 0;
        for _ in 0..1000 {
            now += us(10);
            m.added = now;
            m.complete(1, now);
            if !m.due(now) {
                held += 1;
                assert!(m.due(now + Moderation::QUIET));
            }
            m.interrupted();
        }
        assert!(held < 30, "{held}");
    }

    #[test]
    fn a_driver_that_keeps_adding_gets_one_interrupt_for_many() {
        let mut m = Moderation::new();
        let mut now = Instant::now();
        let mut interrupts = 0;
        for _ in 0..1000 {
            now += us(1);
            m.added = now;
            m.complete(1, now);
            if m.due(now) {
                m.interrupted();
                interrupts += 1;
            }
        }
        assert!(interrupts < 100, "{interrupts}");
        m.complete(1, now);
        assert!(m.due(now + Moderation::QUIET), "once it stops");
    }

    #[test]
    fn a_ring_only_reads_writes_and_flushes() {
        let mut ring = Ring::new().unwrap().0;
        let socket = opcode::Socket::new(libc::AF_INET, libc::SOCK_STREAM, 0).build();
        // SAFETY: the entry points to nothing.
        unsafe { ring.submission().push(&socket) }.unwrap();
        ring.submit_and_wait(1).unwrap();
        let result = ring.completion().next().unwrap().result();
        assert_eq!(result, -libc::EACCES);
    }
}
