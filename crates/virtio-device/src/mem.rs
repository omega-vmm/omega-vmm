//! virtio-mem (virtio 1.4, 5.15): memory that the driver plugs in and out in
//! blocks, as the VMM requests a size.
//!
//! A block that is not plugged in is not there for anyone: no vCPU or device
//! has it mapped, those that an IOMMU translates for included. The guest
//! gets no more of the host's memory than was requested, whatever it does.
//! It may keep what it has when less is requested, for which there is no
//! remedy but to stop it.
//!
//! To plug a block in, every device has it mapped, then the vCPUs, and then
//! the driver has its answer. If one cannot, none does, and the driver tries
//! again later. A block goes in the other order: no device may have it
//! mapped, which pins its pages, and no I/O to it be in flight, by the time
//! it is given back to the host, or the device would go on using pages that
//! are no longer the guest's. If one still does, the block stays plugged in.
//!
//! What is plugged in stays so as the driver resets the device, or lets go
//! of it, for the guest still uses that. When the VM resets, all goes, and
//! the size requested stays, for the driver to plug it in as it next boots.

use super::{Handler, Interrupt, Poll, VirtioDevice, Virtqueue, Workers, read};
use event::epoll::EventSet;
use guest_ram::HotplugBlocks;
use log::warn;
use metrics::{Count, Value};
use pci::dma::Ram;
use seccomp::Thread;
use std::io;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use virtio_bindings::virtio_ids::VIRTIO_ID_MEM;
use virtio_spec::features::bit;
use virtio_spec::mem::{
    F_ACPI_PXM, F_UNPLUGGED_INACCESSIBLE, REQ_ADDR, REQ_LEN, REQ_NB_BLOCKS, REQ_PLUG, REQ_STATE,
    REQ_UNPLUG, REQ_UNPLUG_ALL, RESP_ACK, RESP_BUSY, RESP_ERROR, RESP_LEN, RESP_NACK, RESP_STATE,
    STATE_MIXED, STATE_PLUGGED, STATE_UNPLUGGED, config,
};

const QUEUE_SIZES: [u16; 1] = [128];
const FEATURES: u64 = bit(F_ACPI_PXM) | bit(F_UNPLUGGED_INACCESSIBLE);

/// A virtio memory device.
#[derive(Debug)]
pub struct Mem(Arc<HotplugMemory>);

/// The memory that a [`Mem`] plugs in and out.
#[derive(Debug)]
pub struct HotplugMemory {
    ram: Ram,
    region: Range<u64>,
    block_size: u64,
    vcpus: Arc<dyn HotplugBlocks>,
    /// The NUMA node, as ACPI's tables have it.
    node: u16,
    requested: Mutex<Requested>,
}

#[derive(Debug, Default)]
struct Requested {
    size: u64,
    /// Changes with `size`, which a driver reads in halves.
    generation: u8,
    /// Of the driver, while it runs.
    irq: Option<Interrupt>,
}

impl HotplugMemory {
    /// The hot-plug region of `ram`, which is at `region` and of blocks of
    /// `block_size`; `vcpus` is of the same.
    pub fn new(
        ram: Ram,
        region: Range<u64>,
        block_size: u64,
        vcpus: Arc<dyn HotplugBlocks>,
        node: u16,
    ) -> Self {
        Self {
            ram,
            region,
            block_size,
            vcpus,
            node,
            requested: Mutex::default(),
        }
    }

    /// In bytes, as is every size.
    pub const fn block_size(&self) -> u64 {
        self.block_size
    }

    /// How much is plugged in.
    pub fn plugged(&self) -> u64 {
        self.ram.plugged()
    }

    /// How much the driver is to have plugged in.
    pub fn requested(&self) -> u64 {
        self.requested.lock().unwrap().size
    }

    /// Asks the driver to have `size` plugged in, of whole blocks and no
    /// more than the region. Asked for the same again, it tries again now:
    /// Linux waits for up to 5 minutes after it could not take blocks out.
    pub fn request(&self, size: u64) -> io::Result<()> {
        if !size.is_multiple_of(self.block_size) || size > self.region.end - self.region.start {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut requested = self.requested.lock().unwrap();
        requested.size = size;
        requested.generation = requested.generation.wrapping_add(1);
        if let Some(irq) = &requested.irq {
            irq.config_changed();
        }
        Ok(())
    }

    /// Takes all that is plugged in away, as the driver asks, or when the VM
    /// resets.
    pub fn unplug_all(&self) -> io::Result<()> {
        self.ram
            .plugged_ranges()
            .iter()
            .try_for_each(|r| self.unplug(r))
    }

    /// Whole blocks of which none is plugged in.
    fn plug(&self, range: &Range<u64>) -> io::Result<()> {
        let plugged = (self.ram.plug(range))
            .and_then(|()| self.blocks(range).try_for_each(|b| self.vcpus.map(b)));
        if plugged.is_err() {
            // Errors for what had not been mapped yet.
            drop(self.ram.unplug(range));
            self.blocks(range).for_each(|b| drop(self.vcpus.unmap(b)));
            if self.ram.plugged_in(range) == 0 {
                // A device that did have it mapped has had its pages made.
                drop(guest_ram::discard(self.ram.all(), range));
            }
        }
        plugged
    }

    /// Whole blocks that are all plugged in.
    fn unplug(&self, range: &Range<u64>) -> io::Result<()> {
        self.ram.unplug(range)?;
        let unplugged = (self.blocks(range).try_for_each(|b| self.vcpus.unmap(b)))
            .and_then(|()| guest_ram::discard(self.ram.all(), range));
        if unplugged.is_err() {
            self.ram.plug(range)?;
            // An error if it still is.
            self.blocks(range).for_each(|b| drop(self.vcpus.map(b)));
        }
        unplugged
    }

    fn blocks(&self, range: &Range<u64>) -> impl Iterator<Item = u64> + use<> {
        range.clone().step_by(self.block_size as usize)
    }

    /// Serves the request whose device-readable bytes are `req`.
    ///
    /// The driver takes `ERROR` to say that the request made no sense, and
    /// gives up; for what may work later it is `BUSY`.
    fn answer(&self, req: &[u8]) -> [u8; RESP_LEN] {
        let mut state = 0;
        let kind = self.serve(req, &mut state);
        let mut resp = [0; RESP_LEN];
        resp[..2].copy_from_slice(&kind.to_le_bytes());
        resp[RESP_STATE..].copy_from_slice(&state.to_le_bytes());
        resp
    }

    fn serve(&self, req: &[u8], state: &mut u16) -> u16 {
        let Ok(req) = <&[u8; REQ_LEN]>::try_from(req) else {
            return RESP_ERROR;
        };
        let u16_at = |at: usize| u16::from_le_bytes([req[at], req[at + 1]]);
        let done = |what: &str, result: io::Result<()>| match result {
            Ok(()) => RESP_ACK,
            Err(e) => {
                warn!("virtio-mem: {what}: {e}");
                RESP_BUSY
            }
        };
        let kind = u16_at(0);
        if kind == REQ_UNPLUG_ALL {
            return done("unplugging all memory", self.unplug_all());
        }
        let start = u64::from_le_bytes(req[REQ_ADDR..REQ_ADDR + 8].try_into().unwrap());
        let len = u64::from(u16_at(REQ_NB_BLOCKS)) * self.block_size;
        let within = (start.checked_sub(self.region.start))
            .is_some_and(|at| at.is_multiple_of(self.block_size))
            && (self.region.end.checked_sub(start)).is_some_and(|left| len <= left);
        if len == 0 || !within {
            return RESP_ERROR;
        }
        let range = start..start + len;
        let plugged = self.ram.plugged_in(&range);
        match kind {
            REQ_PLUG if plugged == 0 => {
                if self.plugged() + len > self.requested() {
                    return RESP_NACK;
                }
                done("plugging memory in", self.plug(&range))
            }
            REQ_UNPLUG if plugged == len => done("unplugging memory", self.unplug(&range)),
            REQ_STATE => {
                *state = match plugged {
                    0 => STATE_UNPLUGGED,
                    n if n == len => STATE_PLUGGED,
                    _ => STATE_MIXED,
                };
                RESP_ACK
            }
            _ => RESP_ERROR,
        }
    }
}

impl Mem {
    pub const fn new(memory: Arc<HotplugMemory>) -> Self {
        Self(memory)
    }
}

impl VirtioDevice for Mem {
    fn name(&self) -> String {
        "virtio-mem".to_owned()
    }

    fn device_type(&self) -> u32 {
        VIRTIO_ID_MEM
    }

    /// Of no class that PCI defines.
    fn class_code(&self) -> u32 {
        0xff_0000
    }

    fn features(&self) -> u64 {
        FEATURES
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &QUEUE_SIZES
    }

    fn config_generation(&self) -> u8 {
        self.0.requested.lock().unwrap().generation
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let m = &self.0;
        let mut c = [0; config::LEN];
        let len = m.region.end - m.region.start;
        for (at, value) in [
            (config::BLOCK_SIZE, m.block_size),
            (config::NODE_ID, m.node.into()),
            (config::ADDR, m.region.start),
            (config::REGION_SIZE, len),
            (config::USABLE_REGION_SIZE, len),
            (config::PLUGGED_SIZE, m.plugged()),
            (config::REQUESTED_SIZE, m.requested()),
        ] {
            c[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        read(&c, offset, data);
    }

    /// Fails for a driver that would read memory that is not plugged in, as
    /// Linux before 5.16 does.
    fn activate(
        &mut self,
        features: u64,
        queues: Vec<Virtqueue>,
        workers: &mut Workers,
    ) -> io::Result<()> {
        if features & bit(F_UNPLUGGED_INACCESSIBLE) == 0 {
            let e = "the driver lacks VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE";
            return Err(io::Error::new(io::ErrorKind::Unsupported, e));
        }
        let [requests] = <[Virtqueue; 1]>::try_from(queues).expect("one queue");
        self.0.requested.lock().unwrap().irq = Some(requests.irq.clone());
        let memory = Arc::clone(&self.0);
        workers.spawn(Thread::Mem, "mem".into(), Worker { requests, memory })
    }

    fn reset(&mut self) {
        self.0.requested.lock().unwrap().irq = None;
    }

    fn counts(&self, out: &mut Vec<Count>) {
        let count = |name, bytes| Count {
            name,
            labels: Vec::new(),
            value: Value::Level(bytes),
        };
        out.extend([
            count("virtio_mem_requested_bytes", self.0.requested()),
            count("virtio_mem_plugged_bytes", self.0.plugged()),
        ]);
    }
}

struct Worker {
    requests: Virtqueue,
    memory: Arc<HotplugMemory>,
}

impl Worker {
    fn serve(&mut self) {
        self.requests.drain(|vq, chain| {
            let mut req = [0; REQ_LEN];
            let n = vq.read(&chain, 0, &mut req)?;
            // Without room for the answer there is no telling the driver
            // what was done, so nothing is.
            let n = if chain.writable_len() < RESP_LEN as u64 {
                0
            } else {
                vq.write(&chain, 0, &self.memory.answer(&req[..n]))?
            };
            vq.add_used(chain.head, n as u32)
        });
    }
}

impl Handler for Worker {
    fn start(&mut self, poll: &Poll) {
        poll.watch(&*self.requests.kick, 0, EventSet::IN);
        self.serve();
    }

    fn event(&mut self, _token: u64, _events: EventSet, _poll: &Poll) {
        self.serve();
    }

    fn idle(&self) -> bool {
        !self.requests.kicked()
    }
}

#[cfg(test)]
mod tests;
