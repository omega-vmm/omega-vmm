use super::{Interrupt, readable};
use libc::c_int;
use log::warn;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use virtio_bindings::virtio_ring::VRING_AVAIL_F_NO_INTERRUPT;
use virtio_queue::desc::split::Descriptor;
use virtio_queue::{Queue, QueueOwnedT, QueueT};
use vm_memory::{Address, Bytes, GuestAddress, GuestMemory, Permissions};
use vmm_pci::dma::Memory;
use vmm_sys_util::eventfd::EventFd;

/// The driver broke the ring: the device needs a reset.
#[derive(Debug)]
pub(crate) struct Broken;

/// A descriptor chain the driver made available.
#[derive(Debug, Default)]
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
    /// Chains used since the last interrupt.
    used: bool,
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
            used: false,
        }
    }

    /// The next available chain, which must hold a readable descriptor
    /// after no writable one and end where its last descriptor says.
    pub(crate) fn pop(&mut self) -> Result<Option<DescriptorChain>, Broken> {
        if !self.queue.ready() {
            return Ok(None);
        }
        let mut iter = self.queue.iter(&self.mem).map_err(|_| Broken)?;
        let Some(chain) = iter.next() else {
            return Ok(None);
        };
        let head = chain.head_index();
        let descs: Vec<Descriptor> = chain.collect();
        let complete = descs.last().is_some_and(|d| !d.has_next());
        let ordered = descs.is_sorted_by_key(Descriptor::is_write_only);
        if complete && ordered {
            Ok(Some(DescriptorChain { head, descs }))
        } else {
            Err(Broken)
        }
    }

    /// Makes the chain last popped available again.
    pub(crate) fn unpop(&mut self) {
        self.queue.go_to_previous_position();
    }

    pub(crate) fn add_used(&mut self, head: u16, len: u32) -> Result<(), Broken> {
        self.used = true;
        self.queue
            .add_used(&self.mem, head, len)
            .map_err(|_| Broken)
    }

    /// Whether the driver has notified since the queue was last drained.
    pub(crate) fn kicked(&self) -> bool {
        !self.broken && readable(&*self.kick)
    }

    /// Sends the queue's interrupt for what `add_used` added, unless the
    /// driver asked for none.
    pub(crate) fn signal(&mut self) -> Result<(), Broken> {
        if !std::mem::take(&mut self.used) {
            return Ok(());
        }
        let wanted = if self.queue.event_idx_enabled() {
            self.queue
                .needs_notification(&self.mem)
                .map_err(|_| Broken)?
        } else {
            let flags: u16 = self
                .mem
                .load(GuestAddress(self.queue.avail_ring()), Ordering::Acquire)
                .map_err(|_| Broken)?;
            u32::from(flags) & VRING_AVAIL_F_NO_INTERRUPT == 0
        };
        if wanted {
            self.irq.queue(self.index);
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
        drop(self.kick.read());
        self.guard(|vq| {
            loop {
                vq.notifications(false)?;
                while let Some(chain) = vq.pop()? {
                    work(vq, chain)?;
                }
                if !vq.notifications(true)? {
                    return vq.signal();
                }
            }
        });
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
    /// `access`.
    pub(crate) fn iovecs(
        &self,
        pieces: impl Iterator<Item = (GuestAddress, u64)>,
        access: Permissions,
        out: &mut IoVecs,
    ) -> Result<(), Broken> {
        for (addr, len) in pieces {
            let slices = self.mem.get_slices(addr, len as usize, access);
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
}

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

impl IoVecs {
    /// For a request that reads or writes them later.
    pub(crate) const fn raw(&self) -> (*const libc::iovec, u32) {
        (self.0.as_ptr(), self.0.len() as u32)
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    pub(crate) fn extend(&mut self, from: &Self) {
        self.0.extend_from_slice(&from.0);
    }

    pub(crate) fn bytes(&self) -> usize {
        self.0.iter().map(|v| v.iov_len).sum()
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
