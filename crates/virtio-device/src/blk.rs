//! virtio-blk on a file or block device. Each queue has a worker, and a
//! `Ring` of its own that reads and writes guest memory in place, many
//! requests at a time: an `io_uring` on Linux, threads on macOS.

use super::worker::explain;
use super::{
    Broken, DescriptorChain, DeviceConfig, Handler, IoVecs, Poll, VirtioDevice, Virtqueue, Workers,
    pieces, read,
};
use disk_io::{Op, Ring};
use event::epoll::EventSet;
use log::warn;
use metrics::{Count, Counter, Durations, Histogram, Value};
use pci::dma::InFlight;
use seccomp::Thread;
use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use virtio_bindings::virtio_blk::{
    VIRTIO_BLK_F_BLK_SIZE, VIRTIO_BLK_F_DISCARD, VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_F_MQ,
    VIRTIO_BLK_F_RO, VIRTIO_BLK_F_SEG_MAX, VIRTIO_BLK_F_WRITE_ZEROES, VIRTIO_BLK_ID_BYTES,
    VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK, VIRTIO_BLK_S_UNSUPP, VIRTIO_BLK_T_DISCARD,
    VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_GET_ID, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT,
    VIRTIO_BLK_T_WRITE_ZEROES, VIRTIO_BLK_WRITE_ZEROES_FLAG_UNMAP, virtio_blk_config,
};
use virtio_bindings::virtio_ids::VIRTIO_ID_BLOCK;
use virtio_spec::features::bit;
use vm_memory::{Address, Bytes, GuestAddress, Permissions};

pub(super) const QUEUE_SIZE: u16 = 128;
pub(super) const FEATURES: u64 = bit(VIRTIO_BLK_F_FLUSH) | bit(VIRTIO_BLK_F_SEG_MAX);
const SECTOR: u64 = disk_io::SECTOR as u64;
const HEADER: u64 = 16;
/// `struct virtio_blk_discard_write_zeroes`. A request has one.
const SEGMENT: usize = 16;
/// The most sectors to free or zero at once, as a reset waits for it: 1 GiB,
/// and 64 MiB, which may have to be written.
pub(super) const DISCARD_MAX: u32 = 1 << 21;
pub(super) const ZERO_MAX: u32 = 1 << 17;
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

/// A virtio block device.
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
    discards: Histogram,
    zeroings: Histogram,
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
            Op::Discard { .. } => (&self.discards, None),
            Op::Zero { .. } => (&self.zeroings, None),
        };
        durations.record(duration);
        if !ok {
            self.failed.add(1);
        } else if let Some(bytes) = bytes {
            bytes.add(slot.len as u64);
        }
    }
}

/// What a request needs of the disk.
#[derive(Clone, Debug)]
struct Disk {
    file: Arc<File>,
    readonly: bool,
    bytes: u64,
    /// What the offset and length of a request must be a multiple of.
    block: u32,
    /// The bytes that are freed together, if any are.
    freed: Option<u32>,
    serial: [u8; VIRTIO_BLK_ID_BYTES as usize],
}

impl Blk {
    pub fn new(config: BlkConfig) -> io::Result<Self> {
        let path = config.path.clone();
        let failed = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
        let mut file = disk_io::open(&path, config.readonly, config.direct).map_err(failed)?;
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
            disk_io::direct_block(&file)?
        } else {
            disk_io::SECTOR
        };
        let rings: Vec<_> = (0..config.queues)
            .map(|_| {
                let ring = Ring::new(QUEUE_SIZE).map_err(explain)?;
                Ok(Arc::new(Mutex::new(ring)))
            })
            .collect::<io::Result<_>>()?;
        let file = Arc::new(file);
        let can_free = |ring: &Arc<Mutex<Ring>>| ring.lock().unwrap().can_free(&file, len);
        let freed = if !config.readonly && rings.first().is_some_and(can_free) {
            let together = u32::try_from(file.metadata()?.blksize()).unwrap_or(block);
            Some(together.max(block))
        } else {
            None
        };
        let disk = Disk {
            bytes: len / u64::from(block) * u64::from(block),
            block,
            freed,
            file,
            readonly: config.readonly,
            serial,
        };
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
        } else {
            // The device writes the zeroes if the disk has no other way.
            f |= bit(VIRTIO_BLK_F_WRITE_ZEROES);
        }
        if self.disk.freed.is_some() {
            f |= bit(VIRTIO_BLK_F_DISCARD);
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
        let mut config = virtio_blk_config {
            capacity: (self.disk.bytes / SECTOR).to_le(),
            seg_max: u32::from(QUEUE_SIZE - 2).to_le(),
            blk_size: self.disk.block.to_le(),
            num_queues: (self.queue_max_sizes.len() as u16).to_le(),
            ..Default::default()
        };
        if let Some(together) = self.disk.freed {
            config.max_discard_sectors = DISCARD_MAX.to_le();
            config.max_discard_seg = 1_u32.to_le();
            config.discard_sector_alignment = (together / disk_io::SECTOR).to_le();
            config.write_zeroes_may_unmap = 1;
        }
        if !self.config.readonly {
            config.max_write_zeroes_sectors = ZERO_MAX.to_le();
            config.max_write_zeroes_seg = 1_u32.to_le();
        }
        read(config.as_bytes(), offset, data);
    }

    fn activate(
        &mut self,
        features: u64,
        queues: Vec<Virtqueue>,
        workers: &mut Workers,
    ) -> io::Result<()> {
        // 5.2.6.2: without a flush to ask for, every write is durable.
        let durable = features & bit(VIRTIO_BLK_F_FLUSH) == 0;
        let queues = queues.into_iter().zip(&self.rings).zip(&self.counts);
        for ((vq, ring), counts) in queues {
            let name = format!("blk{}", vq.index);
            let requests = Requests {
                vq,
                disk: self.disk.clone(),
                features,
                durable,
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
        push(name, "op", "discard", durations(|c| &c.discards));
        push(name, "op", "write_zeroes", durations(|c| &c.zeroings));
        let name = "virtio_blk_bytes_total";
        push(name, "op", "read", total(|c| &c.read_bytes));
        push(name, "op", "write", total(|c| &c.written_bytes));
        let name = "virtio_blk_errors_total";
        push(name, "error", "disk", total(|c| &c.failed));
        push(name, "error", "request", total(|c| &c.refused));
    }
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
    /// Those the driver accepted.
    features: u64,
    /// Every write is on the disk itself once it completes.
    durable: bool,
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
            features,
            durable,
            ring,
            slots,
            free,
            counts,
            ..
        } = self;
        let mut now = None;
        let mut ring = ring.lock().unwrap();
        let any = vq.serve(BATCH, |vq, chain| {
            started += 1;
            let now = *now.get_or_insert_with(Instant::now);
            let Some(slot) = disk.start(vq, &chain, *features, now, counts)? else {
                done += 1;
                return Ok(());
            };
            let at = free.pop().unwrap_or(slots.len());
            if at == slots.len() {
                slots.push(None);
            }
            let slot = slots[at].insert(slot);
            // SAFETY: the disk keeps its file and the slot the iovecs, and
            // the guest memory they point to stays mapped, until the request
            // completes.
            unsafe { ring.push(at, &disk.file, slot.op, slot.iovecs.as_slice(), *durable) };
            Ok(())
        });
        if any {
            ring.submit();
        }
        (started, done)
    }

    /// Completes the requests the ring has done; how many.
    fn complete(&mut self) -> usize {
        let mut done = 0;
        let mut now = None;
        let mut ring = self.ring.lock().unwrap();
        for (at, result) in ring.completion() {
            let Some(slot) = self.slots.get_mut(at).and_then(Option::take) else {
                continue;
            };
            self.free.push(at);
            done += 1;
            let ok = usize::try_from(result) == Ok(slot.len);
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
        drop(ring);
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
        let mut ring = self.ring.lock().unwrap();
        while self.in_flight() {
            if let Err(e) = wait(&ring) {
                return warn!("disk: {e}");
            }
            for (at, _) in ring.completion() {
                if let Some(slot) = self.slots.get_mut(at) {
                    *slot = None;
                }
            }
        }
    }
}

/// Waits until a request in `ring` may be done. It may not be, if the kernel
/// is short of memory or has completions it could not yet deliver.
fn wait(ring: &Ring) -> io::Result<()> {
    match ring.wait() {
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(()),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EBUSY)) => {
            thread::sleep(Duration::from_millis(1));
            Ok(())
        }
        waited => waited,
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
        features: u64,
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
        // One with no guest memory to read or write.
        let slot = |vq: &Virtqueue, op| Slot {
            op,
            head: chain.head,
            status,
            used: 1,
            len: 0,
            iovecs: IoVecs::default(),
            _io: vq.mem.begin(),
            started,
        };
        let (write, len) = match kind {
            VIRTIO_BLK_T_IN => (false, writable),
            VIRTIO_BLK_T_OUT => (true, readable - HEADER),
            // Nothing was written, and the host may have no fsync for the file.
            VIRTIO_BLK_T_FLUSH if self.readonly => return done(vq, VIRTIO_BLK_S_OK, 1),
            VIRTIO_BLK_T_FLUSH => return Ok(Some(slot(vq, Op::Flush))),
            VIRTIO_BLK_T_DISCARD | VIRTIO_BLK_T_WRITE_ZEROES => {
                return match self.range(vq, chain, kind, features) {
                    Ok(Some(op)) => Ok(Some(slot(vq, op))),
                    Ok(None) => done(vq, VIRTIO_BLK_S_OK, 1),
                    Err(status) => done(vq, status, 1),
                };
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
        let refused = !len.is_multiple_of(SECTOR) || write && self.readonly;
        let offset = self.offset(sector, len).filter(|_| !refused);
        let Some(offset) = offset else {
            return done(vq, VIRTIO_BLK_S_IOERR, 1);
        };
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

    /// Where in bytes `len` bytes from `sector` on start, if the disk has
    /// them all.
    fn offset(&self, sector: u64, len: u64) -> Option<u64> {
        let offset = sector.checked_mul(SECTOR)?;
        (offset.checked_add(len)? <= self.bytes).then_some(offset)
    }

    /// What the discard or write zeroes request in `chain` has the ring do,
    /// if anything, or the status it fails with.
    fn range(
        &self,
        vq: &Virtqueue,
        chain: &DescriptorChain,
        kind: u32,
        features: u64,
    ) -> Result<Option<Op>, u32> {
        let (feature, known, max) = if kind == VIRTIO_BLK_T_DISCARD {
            (VIRTIO_BLK_F_DISCARD, 0, DISCARD_MAX)
        } else {
            let unmap = VIRTIO_BLK_WRITE_ZEROES_FLAG_UNMAP;
            (VIRTIO_BLK_F_WRITE_ZEROES, unmap, ZERO_MAX)
        };
        if features & bit(feature) == 0 {
            return Err(VIRTIO_BLK_S_UNSUPP);
        }
        let mut segment = [0; SEGMENT];
        if chain.readable_len() != HEADER + SEGMENT as u64
            || vq.read(chain, HEADER, &mut segment).is_err()
        {
            return Err(VIRTIO_BLK_S_IOERR);
        }
        let sector = u64::from_le_bytes(segment[..8].try_into().unwrap());
        let sectors = u32::from_le_bytes(segment[8..12].try_into().unwrap());
        let flags = u32::from_le_bytes(segment[12..].try_into().unwrap());
        if flags & !known != 0 {
            return Err(VIRTIO_BLK_S_UNSUPP);
        }
        let len = u64::from(sectors) * SECTOR;
        let offset = self.offset(sector, len).filter(|_| sectors <= max);
        let offset = offset.ok_or(VIRTIO_BLK_S_IOERR)?;
        Ok(if len == 0 {
            None
        } else if kind == VIRTIO_BLK_T_DISCARD {
            Some(Op::Discard { offset, len })
        } else {
            let free = flags != 0;
            Some(Op::Zero { offset, len, free })
        })
    }
}

impl Handler for Requests {
    fn start(&mut self, poll: &Poll) {
        poll.watch(&*self.vq.kick, KICK, EventSet::IN);
        poll.watch(&*self.ring.lock().unwrap(), DONE, EventSet::IN);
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
            let waited = wait(&self.ring.lock().unwrap());
            if let Err(e) = waited {
                return warn!("disk: {e}");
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
}
