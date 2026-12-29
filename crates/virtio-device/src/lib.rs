//! Virtio devices the VMM implements itself, on the virtio 1.4 PCI
//! transport. Each runs its queues on worker threads from `DRIVER_OK` to
//! reset; a write to a queue's notify address signals its eventfd, which
//! KVM signals itself once the address is a `Doorbell`.

mod blk;
mod console;
mod iommu;
mod net;
mod queue;
mod vsock;
mod worker;

pub use blk::{Blk, BlkConfig};
pub use console::Console;
pub use iommu::{Endpoints, Iommu};
pub use net::Net;
pub use queue::Virtqueue;
pub(crate) use queue::{Broken, DescriptorChain, IoVecs, pieces};
pub use vsock::Vsock;
pub use worker::Workers;
pub(crate) use worker::{Handler, Poll, readable};

use event::eventfd::{EFD_NONBLOCK, EventFd};
use log::{debug, warn};
use metrics::{Count, Counter, Value};
use pci::config_space::{ConfigSpace, PciId, PortType};
use pci::dma::{self, Requester};
use pci::msix::{Location, Msix};
use pci::{Access, Bdf, ConfigRequest, Doorbell, MsiSender};
use pci_fabric::PciDevice;
use pci_spec as spec;
use seccomp::Seccomp;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU8, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use virtio_bindings::virtio_config::{
    VIRTIO_CONFIG_S_DRIVER_OK, VIRTIO_CONFIG_S_FEATURES_OK, VIRTIO_CONFIG_S_NEEDS_RESET,
};
use virtio_bindings::virtio_ring::{VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC};
use virtio_queue::{Queue, QueueT};
use virtio_spec::features::bit;
use virtio_spec::platform::REQUIRED;
use virtio_spec::transport::common::{
    CONFIG_GENERATION, CONFIG_MSIX_VECTOR, DEVICE_FEATURE, DEVICE_FEATURE_SELECT, DEVICE_STATUS,
    DRIVER_FEATURE, DRIVER_FEATURE_SELECT, LEN, NUM_QUEUES, QUEUE_DESC, QUEUE_DEVICE, QUEUE_DRIVER,
    QUEUE_ENABLE, QUEUE_MSIX_VECTOR, QUEUE_NOTIFY_OFF, QUEUE_SELECT, QUEUE_SIZE,
};
use virtio_spec::transport::{self, ISR_CONFIG, ISR_QUEUE, NO_VECTOR, VENDOR_ID, device_id};
use vm_memory::{GuestAddress, GuestMemoryMmap};

/// What every device offers: the features the platform requires, and the
/// ring features `Virtqueue` implements.
pub(crate) const COMMON_FEATURES: u64 =
    REQUIRED | bit(VIRTIO_RING_F_EVENT_IDX) | bit(VIRTIO_RING_F_INDIRECT_DESC);
const BAR_SIZE: u64 = 0x8000;
const COMMON: u64 = 0x0000;
const ISR: u64 = 0x1000;
const DEVICE: u64 = 0x2000;
const DEVICE_LEN: u64 = 0x1000;
const NOTIFY: u64 = 0x3000;
const NOTIFY_MULTIPLIER: u64 = 4;
const MSIX_TABLE: Location = Location {
    bar: 0,
    offset: 0x4000,
};
const MSIX_PBA: Location = Location {
    bar: 0,
    offset: 0x5000,
};

/// What a virtio device is beyond its transport.
pub trait VirtioDevice: Send + fmt::Debug {
    /// For the log and metrics: what it is, and what of the host's it is on.
    fn name(&self) -> String;
    /// `VIRTIO_ID_*`.
    fn device_type(&self) -> u32;
    /// PCI class code.
    fn class_code(&self) -> u32;
    fn features(&self) -> u64 {
        0
    }
    /// The most entries each queue takes.
    fn queue_max_sizes(&self) -> &[u16];
    /// Reads the device configuration space at `offset`.
    fn read_config(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }
    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}
    /// Starts the device on its queues, those the driver left disabled
    /// never having work; `workers` stop at reset.
    fn activate(
        &mut self,
        features: u64,
        queues: Vec<Virtqueue>,
        workers: &mut Workers,
    ) -> io::Result<()>;
    /// After the workers have stopped.
    fn reset(&mut self) {}
    /// Appends what it has counted.
    fn counts(&self, _out: &mut Vec<Count>) {}
}

/// How a device's workers interrupt the driver.
#[derive(Clone, Debug)]
pub(crate) struct Interrupt(Arc<Signals>);

#[derive(Debug)]
struct Signals {
    msix: Mutex<Msix>,
    isr: AtomicU8,
    needs_reset: AtomicU8,
    config_vector: AtomicU16,
    queue_vectors: Box<[AtomicU16]>,
    /// How often the device needed a reset, kept as it resets.
    resets_needed: Counter,
    queue_counts: Box<[QueueCounts]>,
}

/// What a virtqueue's worker counts, kept as the device resets. On a cache
/// line of its own, as others write other queues'.
#[derive(Debug, Default)]
#[repr(align(64))]
pub(crate) struct QueueCounts {
    /// Notifications from the driver, each an exit from the guest.
    pub(crate) notifications: Counter,
    /// Chains given back to the driver.
    pub(crate) used: Counter,
    pub(crate) interrupts: Counter,
    /// Interrupts that the driver had asked not to have.
    pub(crate) suppressed: Counter,
}

impl Interrupt {
    pub(crate) fn queue(&self, q: usize) {
        self.0.isr.fetch_or(ISR_QUEUE as u8, Ordering::AcqRel);
        self.send(self.0.queue_vectors[q].load(Ordering::Acquire));
    }

    pub(crate) fn counts(&self, q: usize) -> &QueueCounts {
        &self.0.queue_counts[q]
    }

    /// Sets `DEVICE_NEEDS_RESET` and says the configuration changed.
    pub(crate) fn needs_reset(&self) {
        let bit = VIRTIO_CONFIG_S_NEEDS_RESET as u8;
        if self.0.needs_reset.swap(bit, Ordering::AcqRel) == 0 {
            self.0.resets_needed.add(1);
            self.0.isr.fetch_or(ISR_CONFIG as u8, Ordering::AcqRel);
            self.send(self.0.config_vector.load(Ordering::Acquire));
        }
    }

    fn send(&self, vector: u16) {
        if vector != NO_VECTOR {
            self.0.msix.lock().unwrap().trigger(usize::from(vector));
        }
    }

    fn vectors(&self) -> u16 {
        self.0.msix.lock().unwrap().vectors() as u16
    }

    fn reset(&self) {
        self.0.isr.store(0, Ordering::Release);
        self.0.needs_reset.store(0, Ordering::Release);
        self.0.config_vector.store(NO_VECTOR, Ordering::Release);
        for v in &self.0.queue_vectors {
            v.store(NO_VECTOR, Ordering::Release);
        }
    }
}

/// A queue as the driver sets it up in the common configuration.
#[derive(Clone, Copy, Debug, Default)]
struct QueueRegs {
    size: u16,
    enable: bool,
    desc: u64,
    driver: u64,
    device: u64,
}

#[derive(Debug, Default)]
struct Regs {
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    status: u8,
    queue_select: u16,
}

/// A virtio device as a PCI function, with its structures in BAR0.
#[derive(Debug)]
pub struct VirtioPci {
    cfg: ConfigSpace,
    msix_cap: u16,
    /// The `VIRTIO_PCI_CAP_PCI_CFG` capability.
    pci_cfg: u16,
    irq: Interrupt,
    regs: Regs,
    queues: Vec<QueueRegs>,
    kicks: Vec<Arc<EventFd>>,
    dev: Box<dyn VirtioDevice>,
    mem: dma::Memory,
    workers: Workers,
    /// The ports above forward its requests.
    forwarded: bool,
}

impl VirtioPci {
    /// `kind` is `Integrated` on bus 0 and `Endpoint` below a port.
    pub fn new(
        dev: Box<dyn VirtioDevice>,
        kind: PortType,
        ram: &GuestMemoryMmap,
        msi_sender: MsiSender,
        seccomp: Seccomp,
    ) -> io::Result<Self> {
        let id = PciId {
            vendor: VENDOR_ID,
            device: device_id(dev.device_type()),
            class: dev.class_code(),
            revision: 1,
        };
        let mut cfg = ConfigSpace::endpoint(id, VENDOR_ID, id.device);
        cfg.pcie_cap(kind, 0, None);
        cfg.bar(spec::BAR0, BAR_SIZE, 0);
        let n = dev.queue_max_sizes().len();
        for (kind, off, len) in [
            (transport::COMMON_CFG, COMMON, LEN),
            (transport::NOTIFY_CFG, NOTIFY, NOTIFY_MULTIPLIER * n as u64),
            (transport::ISR_CFG, ISR, 4),
            (transport::DEVICE_CFG, DEVICE, DEVICE_LEN),
        ] {
            let notify = kind == transport::NOTIFY_CFG;
            let cap_len = if notify {
                transport::NOTIFY_CAP_LEN
            } else {
                transport::CAP_LEN
            };
            let c = cfg.cap(spec::CAP_VENDOR, cap_len);
            let header = cfg.u32(c) | u32::from(cap_len) << 16 | u32::from(kind) << 24;
            cfg.reg(c, header, 0);
            cfg.reg(c + transport::CAP_OFFSET, off as u32, 0);
            cfg.reg(c + transport::CAP_LENGTH, len as u32, 0);
            if notify {
                let m = NOTIFY_MULTIPLIER as u32;
                cfg.reg(c + transport::CAP_NOTIFY_MULTIPLIER, m, 0);
            }
        }
        let pci_cfg = cfg.cap(spec::CAP_VENDOR, transport::PCI_CAP_LEN);
        let header = cfg.u32(pci_cfg) | u32::from(transport::PCI_CAP_LEN) << 16;
        cfg.reg(pci_cfg, header | u32::from(transport::PCI_CFG) << 24, 0);
        cfg.reg(pci_cfg + transport::CAP_BAR, 0, 0xff);
        cfg.reg(pci_cfg + transport::CAP_OFFSET, 0, !0);
        cfg.reg(pci_cfg + transport::CAP_LENGTH, 0, !0);
        cfg.reg(pci_cfg + transport::PCI_CFG_DATA, 0, !0);
        let vectors = n as u16 + 1;
        let (table, pba) = (MSIX_TABLE.offset as u32, MSIX_PBA.offset as u32);
        let msix_cap = cfg.msix_cap(vectors, 0, table, pba);
        let irq = Interrupt(Arc::new(Signals {
            msix: Mutex::new(Msix::new(vectors, MSIX_TABLE, MSIX_PBA, msi_sender)),
            isr: AtomicU8::new(0),
            needs_reset: AtomicU8::new(0),
            config_vector: AtomicU16::new(NO_VECTOR),
            queue_vectors: (0..n).map(|_| AtomicU16::new(NO_VECTOR)).collect(),
            resets_needed: Counter::default(),
            queue_counts: (0..n).map(|_| QueueCounts::default()).collect(),
        }));
        let kicks = (0..n)
            .map(|_| EventFd::new(EFD_NONBLOCK).map(Arc::new))
            .collect::<io::Result<_>>()?;
        let mut d = Self {
            cfg,
            msix_cap,
            pci_cfg,
            irq,
            regs: Regs::default(),
            queues: Vec::new(),
            kicks,
            dev,
            mem: dma::memory(ram),
            workers: Workers::new(seccomp),
            forwarded: true,
        };
        d.reset_device();
        d.sync_bus_master();
        Ok(d)
    }

    /// Waits until every worker is idle.
    #[cfg(test)]
    pub(crate) fn settle(&self) {
        self.workers.settle();
    }

    fn reset_device(&mut self) {
        self.workers.stop();
        self.dev.reset();
        self.regs = Regs::default();
        self.queues = (self.dev.queue_max_sizes().iter())
            .map(|&size| QueueRegs {
                size,
                ..QueueRegs::default()
            })
            .collect();
        self.irq.reset();
    }

    /// Has the device make memory requests, which its MSI-X messages are
    /// too, only as a bus master below bus masters (PCI Express Base
    /// 7.5.1.1.3). What it has to do meanwhile waits.
    fn sync_bus_master(&mut self) {
        let control = self.cfg.u32(self.msix_cap);
        let master = self.cfg.u32(spec::COMMAND) & spec::CMD_BUS_MASTER != 0;
        if master && self.forwarded {
            self.irq.0.msix.lock().unwrap().set_control(control);
            self.workers.resume();
        } else {
            self.workers.pause();
            let held = control | spec::msix::FUNCTION_MASK;
            self.irq.0.msix.lock().unwrap().set_control(held);
        }
    }

    fn device_features(&self) -> u64 {
        self.dev.features() | COMMON_FEATURES
    }

    fn status(&self) -> u8 {
        self.regs.status | self.irq.0.needs_reset.load(Ordering::Acquire)
    }

    fn set_status(&mut self, status: u8) {
        if status == 0 {
            return self.reset_device();
        }
        let new = status & !self.regs.status;
        let mut status = status;
        if new & VIRTIO_CONFIG_S_FEATURES_OK as u8 != 0 {
            let features = self.regs.driver_features;
            if features & REQUIRED != REQUIRED || features & !self.device_features() != 0 {
                status &= !(VIRTIO_CONFIG_S_FEATURES_OK as u8);
            }
        }
        self.regs.status = status;
        let ok = VIRTIO_CONFIG_S_DRIVER_OK as u8 | VIRTIO_CONFIG_S_FEATURES_OK as u8;
        if new & VIRTIO_CONFIG_S_DRIVER_OK as u8 != 0 && status & ok == ok {
            self.activate();
        }
    }

    fn activate(&mut self) {
        let features = self.regs.driver_features;
        let mut vqs = Vec::new();
        for (index, r) in self.queues.iter().enumerate() {
            let max = self.dev.queue_max_sizes()[index];
            let mut queue = Queue::new(max).expect("a power of two");
            let valid = !r.enable
                || queue.try_set_size(r.size).is_ok()
                    && queue
                        .try_set_desc_table_address(GuestAddress(r.desc))
                        .is_ok()
                    && queue
                        .try_set_avail_ring_address(GuestAddress(r.driver))
                        .is_ok()
                    && queue
                        .try_set_used_ring_address(GuestAddress(r.device))
                        .is_ok();
            if !valid {
                warn!("queue {index}: invalid size or alignment");
                return self.irq.needs_reset();
            }
            queue.set_event_idx(features & bit(VIRTIO_RING_F_EVENT_IDX) != 0);
            queue.set_ready(r.enable);
            let kick = Arc::clone(&self.kicks[index]);
            let irq = self.irq.clone();
            vqs.push(Virtqueue::new(
                queue,
                self.mem.for_thread(),
                kick,
                irq,
                index,
            ));
        }
        debug!("{}: driver ok, features {features:#x}", self.dev.name());
        if let Err(e) = self.dev.activate(features, vqs, &mut self.workers) {
            warn!("{}: {e}", self.dev.name());
            self.workers.stop();
            self.irq.needs_reset();
        }
    }

    fn queue(&mut self) -> Option<&mut QueueRegs> {
        self.queues.get_mut(usize::from(self.regs.queue_select))
    }

    fn common_read(&self, off: u64, data: &mut [u8]) {
        let r = &self.regs;
        let half = |features: u64, select: u32| match select {
            0 | 1 => (features >> (32 * select)) as u32,
            _ => 0,
        };
        let mut b = [0_u8; LEN as usize];
        let mut put = |field: u64, v: &[u8]| {
            let at = field as usize;
            b[at..at + v.len()].copy_from_slice(v);
        };
        put(
            DEVICE_FEATURE_SELECT,
            &r.device_feature_select.to_le_bytes(),
        );
        let device = half(self.device_features(), r.device_feature_select);
        put(DEVICE_FEATURE, &device.to_le_bytes());
        put(
            DRIVER_FEATURE_SELECT,
            &r.driver_feature_select.to_le_bytes(),
        );
        let driver = half(r.driver_features, r.driver_feature_select);
        put(DRIVER_FEATURE, &driver.to_le_bytes());
        let config_vector = self.irq.0.config_vector.load(Ordering::Acquire);
        put(CONFIG_MSIX_VECTOR, &config_vector.to_le_bytes());
        put(NUM_QUEUES, &(self.queues.len() as u16).to_le_bytes());
        put(DEVICE_STATUS, &[self.status()]);
        put(CONFIG_GENERATION, &[0]);
        put(QUEUE_SELECT, &r.queue_select.to_le_bytes());
        let i = usize::from(r.queue_select);
        if let Some(q) = self.queues.get(i) {
            let vector = self.irq.0.queue_vectors[i].load(Ordering::Acquire);
            put(QUEUE_SIZE, &q.size.to_le_bytes());
            put(QUEUE_MSIX_VECTOR, &vector.to_le_bytes());
            put(QUEUE_ENABLE, &u16::from(q.enable).to_le_bytes());
            put(QUEUE_NOTIFY_OFF, &r.queue_select.to_le_bytes());
            put(QUEUE_DESC, &q.desc.to_le_bytes());
            put(QUEUE_DRIVER, &q.driver.to_le_bytes());
            put(QUEUE_DEVICE, &q.device.to_le_bytes());
        }
        read(&b, off, data);
    }

    fn common_write(&mut self, off: u64, data: &[u8]) {
        let mut bytes = [0; 8];
        let n = data.len().min(8);
        bytes[..n].copy_from_slice(&data[..n]);
        let v = u64::from_le_bytes(bytes);
        let vectors = self.irq.vectors();
        let vector = |v: u64| {
            if v < u64::from(vectors) {
                v as u16
            } else {
                NO_VECTOR
            }
        };
        let regs = &mut self.regs;
        match off {
            DEVICE_FEATURE_SELECT => regs.device_feature_select = v as u32,
            DRIVER_FEATURE_SELECT => regs.driver_feature_select = v as u32,
            DRIVER_FEATURE => {
                if let Some(shift) = [0, 32].get(regs.driver_feature_select as usize) {
                    let mask = 0xffff_ffff << shift;
                    regs.driver_features = regs.driver_features & !mask | v << shift & mask;
                }
            }
            CONFIG_MSIX_VECTOR => self.irq.0.config_vector.store(vector(v), Ordering::Release),
            DEVICE_STATUS => self.set_status(v as u8),
            QUEUE_SELECT => regs.queue_select = v as u16,
            QUEUE_MSIX_VECTOR => {
                let i = usize::from(regs.queue_select);
                if let Some(qv) = self.irq.0.queue_vectors.get(i) {
                    qv.store(vector(v), Ordering::Release);
                }
            }
            _ => {
                let Some(q) = self.queue() else { return };
                let shift = 8 * (off & 7);
                let mask = ((1_u128 << (8 * n)) - 1) as u64;
                let set = |reg: &mut u64| *reg = *reg & !(mask << shift) | (v & mask) << shift;
                match off & !7 {
                    QUEUE_DESC => set(&mut q.desc),
                    QUEUE_DRIVER => set(&mut q.driver),
                    QUEUE_DEVICE => set(&mut q.device),
                    _ => match off {
                        QUEUE_SIZE => q.size = v as u16,
                        QUEUE_ENABLE if v == 1 => q.enable = true,
                        _ => {}
                    },
                }
            }
        }
    }

    /// An access through BAR0, wherever it is.
    fn bar0(&mut self, off: u64, mut access: Access<'_>) {
        let msix = &self.irq.0.msix;
        if !msix.lock().unwrap().bar_access(0, off, access.reborrow()) {
            self.bar(off, access);
        }
    }

    /// 4.1.4.9: the access `VIRTIO_PCI_CAP_PCI_CFG` describes, between
    /// `pci_cfg_data` and BAR `cap.bar`; none for another BAR or a length
    /// not 1, 2 or 4.
    fn pci_cfg_access(&mut self, write: bool) {
        let c = self.pci_cfg;
        let bar = self.cfg.u32(c + transport::CAP_BAR) & 0xff;
        let off = u64::from(self.cfg.u32(c + transport::CAP_OFFSET));
        let len = self.cfg.u32(c + transport::CAP_LENGTH) as usize;
        if bar != 0 || !matches!(len, 1 | 2 | 4) {
            return;
        }
        let mut data = self.cfg.u32(c + transport::PCI_CFG_DATA).to_le_bytes();
        if write {
            self.bar0(off, Access::Write(&data[..len]));
        } else {
            self.bar0(off, Access::Read(&mut data[..len]));
            let value = u32::from_le_bytes(data);
            self.cfg.set_u32(c + transport::PCI_CFG_DATA, value);
        }
    }

    fn bar(&mut self, off: u64, access: Access<'_>) {
        match (off, access) {
            (COMMON..ISR, Access::Read(data)) => self.common_read(off - COMMON, data),
            (COMMON..ISR, Access::Write(data)) => self.common_write(off - COMMON, data),
            (ISR, Access::Read(data)) => {
                read(&[self.irq.0.isr.swap(0, Ordering::AcqRel)], 0, data);
            }
            (DEVICE..NOTIFY, Access::Read(data)) => {
                self.dev.read_config(off - DEVICE, data);
            }
            (DEVICE..NOTIFY, Access::Write(data)) => self.dev.write_config(off - DEVICE, data),
            (NOTIFY.., Access::Write(_)) => {
                let q = (off - NOTIFY) / NOTIFY_MULTIPLIER;
                if let Some(kick) = self.kicks.get(q as usize) {
                    drop(kick.write(1));
                }
            }
            (_, Access::Read(data)) => data.fill(0),
            (_, Access::Write(_)) => {}
        }
    }
}

/// Reads `data` from `src` at `off`, zeros past its end.
pub(crate) fn read(src: &[u8], off: u64, data: &mut [u8]) {
    for (i, b) in data.iter_mut().enumerate() {
        *b = src.get(off as usize + i).copied().unwrap_or(0);
    }
}

/// A device configuration structure from `virtio_bindings`.
///
/// # Safety
///
/// The type is `repr(C, packed)`, so it has no padding.
pub(crate) unsafe trait DeviceConfig: Sized {
    fn as_bytes(&self) -> &[u8] {
        // SAFETY: with no padding, every byte is initialized.
        unsafe { std::slice::from_raw_parts(std::ptr::from_ref(self).cast(), size_of::<Self>()) }
    }
}

// SAFETY: both are `repr(C, packed)`.
unsafe impl DeviceConfig for virtio_bindings::virtio_blk::virtio_blk_config {}
// SAFETY: as above.
unsafe impl DeviceConfig for virtio_bindings::virtio_net::virtio_net_config {}

impl PciDevice for VirtioPci {
    fn config_request(&mut self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool {
        if !matches!(to, ConfigRequest::Type0 { function: 0, .. }) {
            return false;
        }
        let write = access.is_write();
        let data = self.pci_cfg + transport::PCI_CFG_DATA;
        let window = (data..data + 4).contains(&off);
        if window && !write {
            self.pci_cfg_access(false);
        }
        self.cfg.access(off, access);
        if window && write {
            self.pci_cfg_access(true);
        }
        if write {
            self.sync_bus_master();
        }
        true
    }

    fn memory_request(&mut self, addr: u64, access: Access<'_>) -> bool {
        let Some(off) = self.cfg.decode(spec::BAR0, BAR_SIZE, addr, access.size()) else {
            return false;
        };
        self.bar0(off, access);
        true
    }

    fn reset(&mut self) {
        self.reset_device();
        self.cfg.reset();
        self.irq.0.msix.lock().unwrap().reset();
        self.sync_bus_master();
    }

    fn set_forwarded(&mut self, forwarded: bool) {
        if self.forwarded != forwarded {
            self.forwarded = forwarded;
            self.sync_bus_master();
        }
    }

    fn counts(&self, out: &mut Vec<Count>) {
        let device = ("device", self.dev.name());
        out.push(Count {
            name: "virtio_device_needs_reset_total",
            labels: vec![device.clone()],
            value: Value::Total(self.irq.0.resets_needed.get()),
        });
        for (n, c) in self.irq.0.queue_counts.iter().enumerate() {
            let counts = [
                ("virtio_queue_notifications_total", &c.notifications),
                ("virtio_queue_used_total", &c.used),
                ("virtio_queue_interrupts_total", &c.interrupts),
                ("virtio_queue_interrupts_suppressed_total", &c.suppressed),
            ];
            out.extend(counts.map(|(name, counter)| Count {
                name,
                labels: vec![device.clone(), ("virtqueue", n.to_string())],
                value: Value::Total(counter.get()),
            }));
        }
        self.dev.counts(out);
    }

    fn requesters(&self, at: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        out.push((at, Arc::clone(self.mem.iommu())));
    }

    fn doorbells(&self, out: &mut Vec<Doorbell>) {
        let base = self.cfg.bar_address(spec::BAR0);
        if !self.cfg.mem_enabled() || base == 0 {
            return;
        }
        out.extend(self.kicks.iter().enumerate().map(|(q, fd)| Doorbell {
            addr: base + NOTIFY + q as u64 * NOTIFY_MULTIPLIER,
            fd: Arc::clone(fd),
        }));
    }
}

#[cfg(test)]
mod tests;
