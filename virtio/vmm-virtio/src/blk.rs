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
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use virtio_bindings::virtio_blk::{
    VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_F_MQ, VIRTIO_BLK_F_RO, VIRTIO_BLK_F_SEG_MAX,
    VIRTIO_BLK_ID_BYTES, VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK, VIRTIO_BLK_S_UNSUPP,
    VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_GET_ID, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT, virtio_blk_config,
};
use virtio_bindings::virtio_ids::VIRTIO_ID_BLOCK;
use virtio_spec::features::bit;
use vm_memory::{Address, Bytes, GuestAddress, Permissions};
use vmm_api::config;
use vmm_seccomp::Thread;
use vmm_sys_util::epoll::EventSet;
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

pub(super) const QUEUE_SIZE: u16 = 128;
pub(super) const FEATURES: u64 = bit(VIRTIO_BLK_F_FLUSH) | bit(VIRTIO_BLK_F_SEG_MAX);
const SECTOR: u64 = 512;
const HEADER: u64 = 16;
const KICK: u64 = 0;
const DONE: u64 = 1;

#[derive(Debug)]
pub struct Blk {
    config: config::Disk,
    disk: Disk,
    /// Each queue's.
    rings: Vec<Arc<Mutex<Ring>>>,
    queue_max_sizes: Vec<u16>,
}

/// A ring, and the eventfd it signals completions on.
struct Ring {
    uring: IoUring,
    done: Arc<EventFd>,
}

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
        let done = Arc::new(EventFd::new(EFD_NONBLOCK)?);
        let submitter = uring.submitter();
        submitter.register_eventfd(done.as_raw_fd())?;
        submitter.register_restrictions(&mut [
            Restriction::sqe_op(opcode::Readv::CODE),
            Restriction::sqe_op(opcode::Writev::CODE),
            Restriction::sqe_op(opcode::Fsync::CODE),
        ])?;
        submitter.register_enable_rings()?;
        Ok(Self { uring, done })
    }
}

/// What a request needs of the disk.
#[derive(Clone, Debug)]
struct Disk {
    file: Arc<File>,
    readonly: bool,
    bytes: u64,
    serial: [u8; VIRTIO_BLK_ID_BYTES as usize],
}

impl Blk {
    pub fn new(config: &config::Disk) -> io::Result<Self> {
        let path = &config.path;
        let failed = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
        let mut file = OpenOptions::new()
            .read(true)
            .write(!config.readonly)
            .open(path)
            .map_err(failed)?;
        // A block device's metadata has no length.
        let len = file.seek(SeekFrom::End(0)).map_err(failed)?;
        let mut serial = [0; VIRTIO_BLK_ID_BYTES as usize];
        let id = config.serial.as_deref().unwrap_or_default().as_bytes();
        let n = id.len().min(serial.len());
        serial[..n].copy_from_slice(&id[..n]);
        let disk = Disk {
            bytes: len / SECTOR * SECTOR,
            file: Arc::new(file),
            readonly: config.readonly,
            serial,
        };
        let rings = (0..config.queues.get())
            .map(|_| Ring::new().map(Mutex::new).map(Arc::new))
            .collect::<io::Result<_>>()?;
        Ok(Self {
            disk,
            rings,
            queue_max_sizes: vec![QUEUE_SIZE; usize::from(config.queues.get())],
            config: config.clone(),
        })
    }
}

impl VirtioDevice for Blk {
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
        for (vq, ring) in queues.into_iter().zip(&self.rings) {
            let name = format!("blk{}", vq.index);
            let requests = Requests {
                vq,
                disk: self.disk.clone(),
                write_flags,
                done: Arc::clone(&ring.lock().unwrap().done),
                ring: Arc::clone(ring),
                slots: Vec::new(),
                free: Vec::new(),
            };
            workers.spawn(Thread::Blk, name, requests)?;
        }
        Ok(())
    }

    fn device_config(&self) -> Option<config::Device> {
        Some(config::Device::Disk(self.config.clone()))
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
}

struct Requests {
    vq: Virtqueue,
    disk: Disk,
    /// `RWF_*` for every write.
    write_flags: i32,
    ring: Arc<Mutex<Ring>>,
    done: Arc<EventFd>,
    slots: Vec<Option<Slot>>,
    free: Vec<usize>,
}

impl Requests {
    fn submit(&mut self) {
        let Self {
            vq,
            disk,
            write_flags,
            ring,
            slots,
            free,
            ..
        } = self;
        let ring = &mut ring.lock().unwrap().uring;
        vq.drain(|vq, chain| {
            let Some(slot) = disk.start(vq, &chain)? else {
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
        if let Err(e) = ring.submit() {
            warn!("io_uring: {e}");
        }
    }

    fn complete(&mut self) {
        drop(self.done.read());
        let mut finished = Vec::new();
        for cqe in self.ring.lock().unwrap().uring.completion() {
            let at = cqe.user_data() as usize;
            if let Some(slot) = self.slots.get_mut(at).and_then(Option::take) {
                let ok = usize::try_from(cqe.result()).is_ok_and(|n| n == slot.len);
                finished.push((slot, ok));
                self.free.push(at);
            }
        }
        if finished.is_empty() {
            return;
        }
        self.vq.guard(|vq| {
            for (slot, ok) in finished {
                let (status, used) = if ok {
                    (VIRTIO_BLK_S_OK, slot.used)
                } else {
                    (VIRTIO_BLK_S_IOERR, 1)
                };
                finish(vq, slot.head, slot.status, status, used)?;
            }
            vq.signal()
        });
    }
}

impl Drop for Requests {
    /// Waits for the requests in flight: once reset, the device leaves guest
    /// memory and the disk alone, and the ring is empty for the next worker.
    fn drop(&mut self) {
        let ring = &mut self.ring.lock().unwrap().uring;
        while self.slots.iter().any(Option::is_some) {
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
    fn start(&self, vq: &mut Virtqueue, chain: &DescriptorChain) -> Result<Option<Slot>, Broken> {
        let Some(last) = chain.writable().last().filter(|d| d.len() > 0) else {
            vq.add_used(chain.head, 0)?;
            return Ok(None);
        };
        let status = last.addr().unchecked_add(u64::from(last.len()) - 1);
        let done = |vq: &mut Virtqueue, s: u32, used: u32| {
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
        let data: Vec<_> = match kind {
            VIRTIO_BLK_T_IN => pieces(chain.writable(), 0, writable).collect(),
            VIRTIO_BLK_T_OUT => pieces(chain.readable(), HEADER, readable - HEADER).collect(),
            VIRTIO_BLK_T_FLUSH => {
                let slot = Slot {
                    op: Op::Flush,
                    head: chain.head,
                    status,
                    used: 1,
                    len: 0,
                    iovecs: IoVecs::default(),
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
        let len: u64 = data.iter().map(|(_, n)| n).sum();
        let end = sector.checked_mul(SECTOR).and_then(|s| s.checked_add(len));
        let write = kind == VIRTIO_BLK_T_OUT;
        if !len.is_multiple_of(SECTOR)
            || end.is_none_or(|e| e > self.bytes)
            || (write && self.readonly)
        {
            return done(vq, VIRTIO_BLK_S_IOERR, 1);
        }
        let access = if write {
            Permissions::Read
        } else {
            Permissions::Write
        };
        let mut iovecs = IoVecs::default();
        for &(addr, n) in &data {
            if vq.iovecs(addr, n as u32, access, &mut iovecs).is_none() {
                return done(vq, VIRTIO_BLK_S_IOERR, 1);
            }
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
        }))
    }
}

impl Handler for Requests {
    fn start(&mut self, poll: &Poll) {
        poll.watch(&*self.vq.kick, KICK, EventSet::IN);
        poll.watch(&*self.done, DONE, EventSet::IN);
        self.submit();
    }

    fn event(&mut self, token: u64, _events: EventSet, _poll: &Poll) {
        if token == DONE {
            self.complete();
        } else {
            self.submit();
        }
    }

    fn idle(&self) -> bool {
        self.slots.iter().all(Option::is_none) && !self.vq.kicked()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ring_only_reads_writes_and_flushes() {
        let mut ring = Ring::new().unwrap().uring;
        let socket = opcode::Socket::new(libc::AF_INET, libc::SOCK_STREAM, 0).build();
        // SAFETY: the entry points to nothing.
        unsafe { ring.submission().push(&socket) }.unwrap();
        ring.submit_and_wait(1).unwrap();
        let result = ring.completion().next().unwrap().result();
        assert_eq!(result, -libc::EACCES);
    }
}
