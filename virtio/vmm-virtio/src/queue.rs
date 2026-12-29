use super::{Interrupt, QueueCounts, readable};
use event::eventfd::EventFd;
use libc::c_int;
use log::warn;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::Arc;
use std::sync::atomic::{Ordering, fence};
use virtio_bindings::virtio_ring::VRING_AVAIL_F_NO_INTERRUPT;
use virtio_queue::desc::split::Descriptor;
use virtio_queue::{Queue, QueueOwnedT, QueueT};
use vm_memory::{Address, Bytes, GuestAddress, GuestMemory, Permissions};
use vmm_pci::dma::{InFlight, Memory, View};

/// Where the available and used rings keep their index, and their entries
/// after it.
const RING_INDEX: u64 = 2;
const AVAIL_RING: u64 = 4;
const USED_RING: u64 = 4;
const USED_ELEMENT: u64 = 8;
const DESCRIPTOR: u64 = size_of::<Descriptor>() as u64;

/// The driver broke the ring: the device needs a reset.
#[derive(Debug)]
pub(crate) struct Broken;

/// A descriptor chain the driver made available.
#[derive(Clone, Debug, Default)]
pub(crate) struct DescriptorChain {
    pub(crate) head: u16,
    /// Readable descriptors, then writable ones.
    pub(crate) descs: Vec<Descriptor>,
}

impl DescriptorChain {
    pub(crate) fn readable(&self) -> impl Iterator<Item = &Descriptor> {
        self.descs.iter().take_while(|d| !d.is_write_only())
    }

    pub(crate) fn writable(&self) -> impl Iterator<Item = &Descriptor> {
        self.descs.iter().skip_while(|d| !d.is_write_only())
    }

    pub(crate) fn readable_len(&self) -> u64 {
        self.readable().map(|d| u64::from(d.len())).sum()
    }

    pub(crate) fn writable_len(&self) -> u64 {
        self.writable().map(|d| u64::from(d.len())).sum()
    }
}

fn descriptor(addr: u64, rest: u64) -> Descriptor {
    Descriptor::new(addr, rest as u32, (rest >> 32) as u16, (rest >> 48) as u16)
}

/// `at` bytes into the ring or table at `base`, which the driver may put
/// anywhere.
fn offset(base: u64, at: u64) -> Result<GuestAddress, Broken> {
    base.checked_add(at).map(GuestAddress).ok_or(Broken)
}

/// The descriptors of the chain at `head`, up to where it breaks off. An
/// indirect table is read at once, with one access to guest memory. The
/// queue's table is aligned to its descriptors, so loads read them, at a
/// quarter of a copy's cost.
fn descriptors(
    mem: &impl GuestMemory,
    queue: &Queue,
    head: u16,
) -> Result<Vec<Descriptor>, Broken> {
    let read = |i: u16| -> Result<Descriptor, Broken> {
        let at = u64::from(i) * DESCRIPTOR;
        let load = |at| {
            let at = offset(queue.desc_table(), at)?;
            mem.load(at, Ordering::Relaxed).map_err(|_| Broken)
        };
        let (lo, hi): (u64, u64) = (load(at)?, load(at + 8)?);
        Ok(descriptor(u64::from_le(lo), u64::from_le(hi)))
    };
    let mut descs = Vec::new();
    let mut next = head;
    while next < queue.size() && descs.len() < queue.size().into() {
        let desc = read(next)?;
        if desc.refers_to_indirect_table() {
            indirect(mem, &desc, &mut descs)?;
            break;
        }
        descs.push(desc);
        if !desc.has_next() {
            break;
        }
        next = desc.next();
    }
    Ok(descs)
}

/// Adds to `descs` the chain in the indirect table that `desc` refers to.
fn indirect(
    mem: &impl GuestMemory,
    desc: &Descriptor,
    descs: &mut Vec<Descriptor>,
) -> Result<(), Broken> {
    let len = u64::from(desc.len());
    // Drivers do make them longer than the queue's size.
    if !len.is_multiple_of(DESCRIPTOR) || len > DESCRIPTOR * u64::from(u16::MAX) {
        return Err(Broken);
    }
    let mut table = vec![[[0; 8]; 2]; (len / DESCRIPTOR) as usize];
    mem.read_slice(table.as_flattened_mut().as_flattened_mut(), desc.addr())
        .map_err(|_| Broken)?;
    let mut next = 0;
    for _ in 0..table.len() {
        let Some(&[addr, rest]) = table.get(usize::from(next)) else {
            break;
        };
        let d = descriptor(u64::from_le_bytes(addr), u64::from_le_bytes(rest));
        if d.refers_to_indirect_table() {
            return Err(Broken);
        }
        descs.push(d);
        if !d.has_next() {
            break;
        }
        next = d.next();
    }
    Ok(())
}

/// `Virtqueue::pop` from a queue that is ready, whose available index was
/// `available` when last read.
fn next_chain(
    mem: &impl GuestMemory,
    queue: &mut Queue,
    available: &mut u16,
) -> Result<Option<DescriptorChain>, Broken> {
    let ring = queue.avail_ring();
    let load = |at: u64| -> Result<u16, Broken> {
        let value = mem.load(offset(ring, at)?, Ordering::Acquire);
        value.map(u16::from_le).map_err(|_| Broken)
    };
    let next = queue.next_avail();
    let in_flight = next.wrapping_sub(queue.next_used());
    if *available == next {
        *available = load(RING_INDEX)?;
    }
    match available.wrapping_sub(next) {
        0 => return Ok(None),
        n if n > queue.size() => return Err(Broken),
        _ => {}
    }
    let head = load(AVAIL_RING + 2 * u64::from(next % queue.size()))?;
    queue.set_next_avail(next.wrapping_add(1));
    let descs = descriptors(mem, queue, head)?;
    let complete = descs.last().is_some_and(|d| !d.has_next());
    let ordered = descs.is_sorted_by_key(Descriptor::is_write_only);
    let addressable = (descs.iter()).all(|d| d.addr().checked_add(u64::from(d.len())).is_some());
    if complete && ordered && addressable && in_flight < queue.size() {
        Ok(Some(DescriptorChain { head, descs }))
    } else {
        Err(Broken)
    }
}

/// `Virtqueue::add_used_together` to `queue`; how many there were.
fn add_used(
    mem: &impl GuestMemory,
    queue: &mut Queue,
    chains: impl IntoIterator<Item = (u16, u32)>,
) -> Result<u16, Broken> {
    let ring = queue.used_ring();
    let store = |value: u32, at| {
        mem.store(value.to_le(), offset(ring, at)?, Ordering::Relaxed)
            .map_err(|_| Broken)
    };
    let first = queue.next_used();
    let mut index = first;
    for (head, len) in chains {
        let at = USED_RING + USED_ELEMENT * u64::from(index % queue.size());
        store(head.into(), at)?;
        store(len, at + 4)?;
        index = index.wrapping_add(1);
    }
    queue.set_next_used(index);
    let at = offset(ring, RING_INDEX)?;
    mem.store(index.to_le(), at, Ordering::Release)
        .map_err(|_| Broken)?;
    Ok(index.wrapping_sub(first))
}

/// Adds the host memory behind `pieces` to `out`.
fn add_iovecs(
    mem: &impl GuestMemory,
    pieces: impl Iterator<Item = (GuestAddress, u64)>,
    access: Permissions,
    out: &mut IoVecs,
) -> Result<(), Broken> {
    for (addr, len) in pieces {
        let slices = mem.get_slices(addr, len as usize, access);
        for slice in slices.map_err(|_| Broken)? {
            let slice = slice.map_err(|_| Broken)?;
            out.0.push(libc::iovec {
                iov_base: slice.ptr_guard_mut().as_ptr().cast(),
                iov_len: slice.len(),
            });
        }
    }
    Ok(())
}

/// The guest memory of bytes `skip..skip + len` of `descs`.
pub(crate) fn pieces<'a>(
    descs: impl Iterator<Item = &'a Descriptor>,
    mut skip: u64,
    mut len: u64,
) -> impl Iterator<Item = (GuestAddress, u64)> {
    descs.filter_map(move |d| {
        let dlen = u64::from(d.len());
        let piece = (skip < dlen && len > 0).then(|| {
            let n = (dlen - skip).min(len);
            len -= n;
            (d.addr().unchecked_add(skip), n)
        });
        skip = skip.saturating_sub(dlen);
        piece
    })
}

/// A virtqueue as a worker owns it once the driver is running.
#[derive(Debug)]
pub struct Virtqueue {
    pub(crate) queue: Queue,
    /// At the addresses the driver gives.
    pub(crate) mem: Memory,
    pub(crate) kick: Arc<EventFd>,
    pub(crate) irq: Interrupt,
    pub(crate) index: usize,
    broken: bool,
    /// The available index as last read.
    available: u16,
    /// The used index as `signal` last left it.
    signalled: u16,
}

impl Virtqueue {
    pub(crate) const fn new(
        queue: Queue,
        mem: Memory,
        kick: Arc<EventFd>,
        irq: Interrupt,
        index: usize,
    ) -> Self {
        Self {
            queue,
            mem,
            kick,
            irq,
            index,
            broken: false,
            available: 0,
            signalled: 0,
        }
    }

    /// The next available chain, which must hold a readable descriptor
    /// after no writable one and end where its last descriptor says; the
    /// device has no more than the queue's size at once.
    pub(crate) fn pop(&mut self) -> Result<Option<DescriptorChain>, Broken> {
        let io = self.mem.begin();
        self.pop_during(&io)
    }

    /// `pop`, with `io` of `mem` in flight.
    pub(crate) fn pop_during(&mut self, io: &InFlight) -> Result<Option<DescriptorChain>, Broken> {
        if !self.queue.ready() {
            return Ok(None);
        }
        let (queue, available) = (&mut self.queue, &mut self.available);
        match self.mem.during(io) {
            View::Ram(mem) => next_chain(mem, queue, available),
            View::Translated(mem) => next_chain(mem, queue, available),
        }
    }

    /// Makes the chain last popped available again.
    pub(crate) fn unpop(&mut self) {
        self.queue.go_to_previous_position();
    }

    pub(crate) fn add_used(&mut self, head: u16, len: u32) -> Result<(), Broken> {
        self.add_used_together([(head, len)])
    }

    /// Adds each chain's head and length at once: the driver sees all of
    /// them or none.
    pub(crate) fn add_used_together(
        &mut self,
        chains: impl IntoIterator<Item = (u16, u32)>,
    ) -> Result<(), Broken> {
        let io = self.mem.begin();
        let used = match self.mem.during(&io) {
            View::Ram(mem) => add_used(mem, &mut self.queue, chains),
            View::Translated(mem) => add_used(mem, &mut self.queue, chains),
        }?;
        self.counts().used.add(used.into());
        Ok(())
    }

    /// Runs `work` on up to `max` available chains, asking the driver not to
    /// notify of more until `rest`; whether there were any.
    pub(crate) fn serve(
        &mut self,
        max: usize,
        mut work: impl FnMut(&mut Self, DescriptorChain) -> Result<(), Broken>,
    ) -> bool {
        let mut any = false;
        self.guard(|vq| {
            for _ in 0..max {
                let Some(chain) = vq.pop()? else {
                    break;
                };
                if !any {
                    any = true;
                    vq.notifications(false)?;
                }
                work(vq, chain)?;
            }
            Ok(())
        });
        any
    }

    /// Asks the driver to notify of new chains; false if some are available.
    pub(crate) fn rest(&mut self) -> bool {
        let mut available = false;
        self.guard(|vq| {
            available = vq.notifications(true)?;
            Ok(())
        });
        !available
    }

    fn counts(&self) -> &QueueCounts {
        self.irq.counts(self.index)
    }

    /// Has `kick` wait for the driver's next notification.
    pub(crate) fn take_notifications(&self) {
        // An error is that there were none.
        self.counts()
            .notifications
            .add(self.kick.read().unwrap_or(0));
    }

    /// Whether the driver has notified since the queue was last drained.
    pub(crate) fn kicked(&self) -> bool {
        !self.broken && readable(&*self.kick)
    }

    /// Sends the queue's interrupt for what `add_used` added, unless the
    /// driver asked for none.
    pub(crate) fn signal(&mut self) -> Result<(), Broken> {
        let used = self.queue.next_used();
        let before = std::mem::replace(&mut self.signalled, used);
        if used == before {
            return Ok(());
        }
        // The driver sees the used index before this reads what it wants.
        fence(Ordering::SeqCst);
        let load = |at: u64| -> Result<u16, Broken> {
            let at = offset(self.queue.avail_ring(), at)?;
            let value = self.mem.load(at, Ordering::Relaxed).map_err(|_| Broken)?;
            Ok(u16::from_le(value))
        };
        let wanted = if self.queue.event_idx_enabled() {
            // 2.7.10: whether the index passed `used_event`.
            let event = load(AVAIL_RING + 2 * u64::from(self.queue.size()))?;
            used.wrapping_sub(event).wrapping_sub(1) < used.wrapping_sub(before)
        } else {
            u32::from(load(0)?) & VRING_AVAIL_F_NO_INTERRUPT == 0
        };
        if wanted {
            self.irq.queue(self.index);
            self.counts().interrupts.add(1);
        } else {
            self.counts().suppressed.add(1);
        }
        Ok(())
    }

    pub(crate) const fn broken(&self) -> bool {
        self.broken
    }

    /// Stops the queue until a reset, and asks the driver for one.
    pub(crate) fn fail(&mut self) {
        if !self.broken {
            warn!("queue {}: the driver broke the ring", self.index);
            self.broken = true;
            self.irq.needs_reset();
        }
    }

    /// Runs `work` unless the ring is broken, and checks its outcome.
    pub(crate) fn guard(&mut self, work: impl FnOnce(&mut Self) -> Result<(), Broken>) {
        if !self.broken && work(self).is_err() {
            self.fail();
        }
    }

    /// Runs `work` on each chain until the driver adds no more, asking it
    /// not to notify meanwhile, then signals.
    pub(crate) fn drain(
        &mut self,
        mut work: impl FnMut(&mut Self, DescriptorChain) -> Result<(), Broken>,
    ) {
        self.take_notifications();
        loop {
            self.serve(usize::MAX, &mut work);
            if self.rest() {
                return self.guard(Self::signal);
            }
        }
    }

    /// Asks the driver to notify on new chains, or not to; true if some are
    /// available.
    pub(crate) fn notifications(&mut self, on: bool) -> Result<bool, Broken> {
        if !self.queue.ready() {
            Ok(false)
        } else if on {
            self.queue
                .enable_notification(&self.mem)
                .map_err(|_| Broken)
        } else {
            self.queue
                .disable_notification(&self.mem)
                .map_err(|_| Broken)?;
            Ok(false)
        }
    }

    /// Reads `buf` from the readable bytes of `chain` from `skip` on; how
    /// many there were.
    pub(crate) fn read(
        &self,
        chain: &DescriptorChain,
        skip: u64,
        buf: &mut [u8],
    ) -> Result<usize, Broken> {
        let mut at = 0;
        for (addr, n) in pieces(chain.readable(), skip, buf.len() as u64) {
            let n = n as usize;
            self.mem
                .read_slice(&mut buf[at..at + n], addr)
                .map_err(|_| Broken)?;
            at += n;
        }
        Ok(at)
    }

    /// Writes `data` to the writable bytes of `chain` from `skip` on; how
    /// many there were room for.
    pub(crate) fn write(
        &self,
        chain: &DescriptorChain,
        skip: u64,
        data: &[u8],
    ) -> Result<usize, Broken> {
        let mut at = 0;
        for (addr, n) in pieces(chain.writable(), skip, data.len() as u64) {
            let n = n as usize;
            self.mem
                .write_slice(&data[at..at + n], addr)
                .map_err(|_| Broken)?;
            at += n;
        }
        Ok(at)
    }

    /// Adds to `out` the host memory behind `pieces`, which the device will
    /// `access` before `io` drops.
    pub(crate) fn iovecs(
        &self,
        io: &InFlight,
        pieces: impl Iterator<Item = (GuestAddress, u64)>,
        access: Permissions,
        out: &mut IoVecs,
    ) -> Result<(), Broken> {
        match self.mem.during(io) {
            View::Ram(mem) => add_iovecs(mem, pieces, access, out),
            View::Translated(mem) => add_iovecs(mem, pieces, access, out),
        }
    }
}

/// The most iovecs a system call takes, on Linux and macOS.
const IOV_MAX: usize = 1024;

/// Guest memory, as the host sees it, for vectored I/O.
#[derive(Clone, Debug, Default)]
pub(crate) struct IoVecs(Vec<libc::iovec>);

#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "the pointers are the point"
)]
// SAFETY: the iovecs point into guest memory, which stays mapped while the
// VM lives, longer than any worker.
unsafe impl Send for IoVecs {}

#[cfg(test)]
impl From<&mut [u8]> for IoVecs {
    fn from(buf: &mut [u8]) -> Self {
        Self(vec![libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        }])
    }
}

impl IoVecs {
    /// For a request that reads or writes them later.
    pub(crate) const fn raw(&self) -> (*const libc::iovec, u32) {
        (self.0.as_ptr(), self.0.len() as u32)
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    pub(crate) fn remove_first(&mut self, n: usize) {
        self.0.drain(..n);
    }

    pub(crate) const fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the host takes them in one system call: a driver may give more
    /// of them, and macOS fails, where Linux does less, with 2 GiB or more.
    pub(crate) fn fit_one_call(&self) -> bool {
        let len = self.0.iter().map(|v| v.iov_len as u64).sum::<u64>();
        self.0.len() <= IOV_MAX && (cfg!(target_os = "linux") || i32::try_from(len).is_ok())
    }

    /// Has `out` be these but for their first `skip` bytes.
    pub(crate) fn after(&self, mut skip: usize, out: &mut Self) {
        out.clear();
        for v in &self.0 {
            let n = skip.min(v.iov_len);
            skip -= n;
            if n < v.iov_len {
                out.0.push(libc::iovec {
                    iov_base: v.iov_base.wrapping_byte_add(n),
                    iov_len: v.iov_len - n,
                });
            }
        }
    }

    /// Zeroes the first `len` bytes.
    pub(crate) fn zero(&self, mut len: usize) {
        for v in &self.0 {
            let n = len.min(v.iov_len);
            // SAFETY: the iovecs are guest memory, mapped while the VM lives.
            unsafe { v.iov_base.cast::<u8>().write_bytes(0, n) };
            len -= n;
        }
    }

    /// Receives a datagram: how much of it, and whether that is all.
    pub(crate) fn recvmsg(&mut self, fd: BorrowedFd<'_>) -> io::Result<(usize, bool)> {
        // Its type differs among C libraries.
        fn count<T: TryFrom<usize>>(n: usize) -> io::Result<T> {
            T::try_from(n).map_err(|_| io::ErrorKind::InvalidInput.into())
        }
        let mut msg = MaybeUninit::<libc::msghdr>::zeroed();
        // SAFETY: all zeroes is a msghdr, one with no buffers.
        let msg = unsafe { msg.assume_init_mut() };
        msg.msg_iov = self.0.as_mut_ptr();
        msg.msg_iovlen = count(self.0.len())?;
        // SAFETY: the iovecs are guest memory, mapped while the VM lives.
        let received = unsafe { libc::recvmsg(fd.as_raw_fd(), msg, 0) };
        let len = usize::try_from(received).map_err(|_| io::Error::last_os_error())?;
        Ok((len, msg.msg_flags & libc::MSG_TRUNC == 0))
    }

    pub(crate) fn readv(&self, fd: BorrowedFd<'_>) -> io::Result<usize> {
        let n = c_int::try_from(self.0.len()).map_err(io::Error::other)?;
        // SAFETY: the iovecs are guest memory, mapped while the VM lives.
        let read = unsafe { libc::readv(fd.as_raw_fd(), self.0.as_ptr(), n) };
        usize::try_from(read).map_err(|_| io::Error::last_os_error())
    }

    pub(crate) fn writev(&self, fd: BorrowedFd<'_>) -> io::Result<usize> {
        let n = c_int::try_from(self.0.len()).map_err(io::Error::other)?;
        // SAFETY: the iovecs are guest memory, mapped while the VM lives.
        let written = unsafe { libc::writev(fd.as_raw_fd(), self.0.as_ptr(), n) };
        usize::try_from(written).map_err(|_| io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_memory::GuestMemoryMmap;

    /// Rings that go past the last address do not go on from the first.
    #[test]
    fn rings_past_the_last_address_break() {
        let ram = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 0x1000)]).unwrap();
        let mut queue = Queue::new(16).unwrap();
        queue.set_size(16);
        let high = |align: u32| Some(!0 << align.ilog2());
        queue.set_avail_ring_address(high(2), Some(!0));
        assert!(next_chain(&ram, &mut queue, &mut 0).is_err());
        queue.set_used_ring_address(high(4), Some(!0));
        assert!(add_used(&ram, &mut queue, [(0, 0)]).is_err());
        queue.set_desc_table_address(high(16), Some(!0));
        assert!(descriptors(&ram, &queue, 1).is_err());
    }
}
