//! A virtio device whose queues another process runs, over vhost-user.
//!
//! The PCI function, with its configuration space and MSI-X, stays here.
//! The backend maps all of guest RAM, is told of the driver's notifications
//! by the eventfds that doorbells signal, and signals others, on which the
//! device's worker interrupts the driver.
//!
//! No IOMMU stands between the backend and guest RAM: the device is not to
//! be behind one.
//!
//! A backend that hangs up, breaks the protocol or does not answer in time
//! is gone for good. The device then needs a reset, after which it does not
//! start again. It stays in its slot, for Linux 6.8 never lets go of a
//! virtio device that is gone from there: it waits for the status to read 0.

mod backend;
#[cfg(test)]
pub(crate) mod mock;
#[cfg(test)]
pub(crate) mod tests;

use super::{Handler, Interrupt, Poll, VirtioDevice, Virtqueue, Workers, read, readable};
use crate::device::RING_FEATURES;
use backend::{Backend, MemTable, Ring};
use event::epoll::EventSet;
use event::eventfd::{EFD_NONBLOCK, EventFd};
use log::warn;
use pci::dma::Memory;
use seccomp::Thread;
use std::io;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use virtio_queue::QueueT;
use vm_memory::{Bytes, GuestAddress, GuestMemory, GuestMemoryMmap, Permissions};

/// The most queues: the transport has room for the MSI-X vectors of no more.
const QUEUES_MAX: usize = 255;

/// The token of the connection; queue n's is n.
const CONNECTION: u64 = u64::MAX - 1;

/// What a device is, but for how its queues are run.
#[derive(Clone, Debug)]
pub struct VhostUserConfig {
    /// For the log and metrics.
    pub name: String,
    /// `VIRTIO_ID_*`.
    pub device_type: u32,
    /// PCI class code.
    pub class_code: u32,
    /// The features of its type that the driver may have, if the backend
    /// has them.
    pub features: u64,
    /// The most entries each queue takes.
    pub queue_sizes: Vec<u16>,
    /// The device configuration space, which the driver cannot write.
    pub space: Vec<u8>,
}

/// A virtio device served over vhost-user.
#[derive(Debug)]
pub struct VhostUser {
    config: VhostUserConfig,
    /// What the backend offers.
    offered: u64,
    table: MemTable,
    link: Arc<Link>,
}

/// The connection, which the device and its worker share.
#[derive(Debug)]
struct Link {
    name: String,
    /// None once it is gone.
    backend: Mutex<Option<Backend>>,
}

impl Link {
    /// Does `f` with the backend, which is gone if that fails; None if it
    /// is gone.
    fn with<R>(&self, f: impl FnOnce(&mut Backend) -> io::Result<R>) -> Option<R> {
        let mut backend = self.backend.lock().unwrap();
        match f(backend.as_mut()?) {
            Ok(done) => Some(done),
            Err(e) => {
                warn!("{}: {e}: gone until it is plugged in anew", self.name);
                *backend = None;
                None
            }
        }
    }
}

impl VhostUser {
    /// `config`, served by the backend that listens on `socket`, in a guest
    /// with `ram`, which must be shared.
    pub fn connect(
        socket: &Path,
        config: VhostUserConfig,
        ram: &GuestMemoryMmap,
    ) -> io::Result<Self> {
        let failed = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", socket.display()));
        let table = MemTable::new(ram).map_err(failed)?;
        let needed = config.queue_sizes.len();
        if needed > QUEUES_MAX {
            let e = format!("{needed} queues are more than {QUEUES_MAX}");
            return Err(io::Error::new(io::ErrorKind::InvalidInput, e));
        }
        let backend = Backend::connect(socket).map_err(failed)?;
        if backend.queues < needed as u64 {
            let has = backend.queues;
            let e = format!("the backend has {has} queues, and the device needs {needed}");
            return Err(failed(io::Error::other(e)));
        }
        Ok(Self {
            offered: backend.features,
            table,
            link: Arc::new(Link {
                name: config.name.clone(),
                backend: Mutex::new(Some(backend)),
            }),
            config,
        })
    }
}

impl VirtioDevice for VhostUser {
    fn name(&self) -> String {
        self.config.name.clone()
    }

    fn device_type(&self) -> u32 {
        self.config.device_type
    }

    fn class_code(&self) -> u32 {
        self.config.class_code
    }

    fn features(&self) -> u64 {
        self.config.features & self.offered
    }

    fn ring_features(&self) -> u64 {
        RING_FEATURES & self.offered
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.config.queue_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read(&self.config.space, offset, data);
    }

    fn activate(
        &mut self,
        features: u64,
        queues: Vec<Virtqueue>,
        workers: &mut Workers,
    ) -> io::Result<()> {
        if self.link.backend.lock().unwrap().is_none() {
            return Err(io::Error::other("the backend is gone"));
        }
        let queues = (queues.into_iter())
            .filter(|vq| vq.queue.ready())
            .map(Queue::new)
            .collect::<io::Result<_>>()?;
        let worker = Worker {
            link: Arc::clone(&self.link),
            features,
            table: self.table.clone(),
            queues,
        };
        workers.spawn(Thread::VhostUser, "vhost-user".into(), worker)
    }

    fn reset(&mut self) {
        self.link.with(Backend::stop);
    }
}

impl Drop for VhostUser {
    /// The guest may use its memory for something else from now on.
    fn drop(&mut self) {
        self.reset();
    }
}

/// A queue that the driver enabled.
struct Queue {
    ring: Ring,
    irq: Interrupt,
    mem: Memory,
    /// Where the used index is.
    used_index: GuestAddress,
    /// The used index as the driver was last interrupted for.
    signalled: u16,
}

impl Queue {
    /// Fails if a part of `vq` is not in RAM.
    fn new(vq: Virtqueue) -> io::Result<Self> {
        let (queue, mem) = (&vq.queue, &vq.mem);
        let size = usize::from(queue.size());
        // With the event index at the end of each ring.
        let desc = host_address(mem, queue.desc_table(), 16 * size, Permissions::Read)?;
        let avail = host_address(mem, queue.avail_ring(), 6 + 2 * size, Permissions::Read)?;
        let used = host_address(mem, queue.used_ring(), 6 + 8 * size, Permissions::ReadWrite)?;
        let mut q = Self {
            ring: Ring {
                index: vq.index as u32,
                size: queue.size(),
                base: 0,
                desc,
                used,
                avail,
                kick: vq.kick,
                call: EventFd::new(EFD_NONBLOCK)?,
            },
            used_index: GuestAddress(queue.used_ring() + 2),
            irq: vq.irq,
            mem: vq.mem,
            signalled: 0,
        };
        q.signalled = q.used();
        Ok(q)
    }

    fn used(&self) -> u16 {
        let index = self.mem.load(self.used_index, Ordering::Acquire);
        index.map_or(0, u16::from_le)
    }

    /// Interrupts the driver, for all that is used by now.
    fn interrupt(&mut self) {
        self.signalled = self.used();
        let index = self.ring.index as usize;
        self.irq.queue(index);
        self.irq.counts(index).interrupts.add(1);
    }
}

/// Where `len` bytes of guest memory at `addr` are in this process.
fn host_address(mem: &Memory, addr: u64, len: usize, access: Permissions) -> io::Result<u64> {
    let mut slices = (mem.get_slices(GuestAddress(addr), len, access)).map_err(io::Error::other)?;
    match (slices.next(), slices.next()) {
        (Some(Ok(all)), None) => Ok(all.ptr_guard().as_ptr() as u64),
        _ => Err(io::Error::other(format!(
            "a ring at {addr:#x} is not in RAM"
        ))),
    }
}

/// Starts and stops the backend's queues, and interrupts the driver for it.
struct Worker {
    link: Arc<Link>,
    /// Those the driver accepted.
    features: u64,
    table: MemTable,
    queues: Vec<Queue>,
}

impl Worker {
    /// Does `f` with the backend. If that fails the device needs a reset,
    /// for its driver to learn that nothing more is to come.
    fn with<R>(&self, f: impl FnOnce(&mut Backend) -> io::Result<R>) -> Option<R> {
        let done = self.link.with(f);
        if done.is_none()
            && let Some(q) = self.queues.first()
        {
            q.irq.needs_reset();
        }
        done
    }
}

impl Handler for Worker {
    fn start(&mut self, poll: &Poll) {
        for q in &self.queues {
            poll.watch(&q.ring.call, q.ring.index.into(), EventSet::IN);
        }
        self.with(|backend| {
            poll.watch(&backend.socket, CONNECTION, EventSet::IN);
            backend.configure(self.features, &self.table)?;
            backend.start(self.queues.iter().map(|q| &q.ring))
        });
    }

    fn event(&mut self, token: u64, _events: EventSet, _poll: &Poll) {
        if token == CONNECTION {
            self.with(|backend| backend.check());
        } else if let Some(q) = (self.queues.iter_mut()).find(|q| u64::from(q.ring.index) == token)
            && q.ring.call.read().is_ok()
        {
            q.interrupt();
        }
    }

    /// The driver has yet to hear of what the backend used but had not
    /// signalled as it stopped: that interrupt is for `resume` to send.
    fn finish(&mut self) {
        for (index, base) in self.with(Backend::stop).unwrap_or_default() {
            for q in self.queues.iter_mut().filter(|q| q.ring.index == index) {
                q.ring.base = base;
                if q.used() != q.signalled {
                    drop(q.ring.call.write(1));
                }
            }
        }
    }

    fn resume(&mut self) {
        self.with(|backend| backend.start(self.queues.iter().map(|q| &q.ring)));
    }

    fn idle(&self) -> bool {
        !self.queues.iter().any(|q| readable(&q.ring.call))
    }
}
