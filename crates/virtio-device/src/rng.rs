//! virtio-rng: random bytes from the host's `/dev/urandom`.

use super::{Handler, Poll, VirtioDevice, Virtqueue, Workers};
use event::epoll::EventSet;
use log::warn;
use seccomp::Thread;
use std::fs::File;
use std::io::{self, Read};
use std::sync::Arc;
use virtio_bindings::virtio_ids::VIRTIO_ID_RNG;

const QUEUE_SIZES: [u16; 1] = [256];
/// The most bytes a request gets, however long its chain: 5.4.6.2 lets the
/// device write fewer than there is room for.
pub(super) const CHUNK: u64 = 4096;

/// A virtio entropy device.
#[derive(Debug)]
pub struct Rng {
    source: Arc<File>,
}

impl Rng {
    /// Opens the host's source, for the worker may open nothing.
    pub fn new() -> io::Result<Self> {
        let source = Arc::new(File::open("/dev/urandom")?);
        Ok(Self { source })
    }
}

impl VirtioDevice for Rng {
    fn name(&self) -> String {
        "virtio-rng".to_owned()
    }

    fn device_type(&self) -> u32 {
        VIRTIO_ID_RNG
    }

    /// Of no class that PCI defines.
    fn class_code(&self) -> u32 {
        0xff_0000
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &QUEUE_SIZES
    }

    fn activate(
        &mut self,
        _features: u64,
        queues: Vec<Virtqueue>,
        workers: &mut Workers,
    ) -> io::Result<()> {
        let [requests] = <[Virtqueue; 1]>::try_from(queues).expect("one queue");
        let source = Arc::clone(&self.source);
        let worker = Worker { requests, source };
        workers.spawn(Thread::Rng, "rng".into(), worker)
    }
}

struct Worker {
    requests: Virtqueue,
    source: Arc<File>,
}

impl Worker {
    fn fill(&mut self) {
        let mut source = &*self.source;
        self.requests.drain(|vq, chain| {
            let mut buf = vec![0; chain.writable_len().min(CHUNK) as usize];
            let n = match source.read_exact(&mut buf) {
                Ok(()) => vq.write(&chain, 0, &buf)?,
                Err(e) => {
                    warn!("/dev/urandom: {e}");
                    0
                }
            };
            vq.add_used(chain.head, n as u32)
        });
    }
}

impl Handler for Worker {
    fn start(&mut self, poll: &Poll) {
        poll.watch(&*self.requests.kick, 0, EventSet::IN);
        self.fill();
    }

    fn event(&mut self, _token: u64, _events: EventSet, _poll: &Poll) {
        self.fill();
    }

    fn idle(&self) -> bool {
        !self.requests.kicked()
    }
}
