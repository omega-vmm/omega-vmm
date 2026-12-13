//! A virtio PCI driver for the sim tests, and the tests every virtio chip
//! passes.

pub mod conformance;

use pcie_bridge::cfg;
use pcie_bridge::chip::Chip;
use pcie_bridge::rc::RootComplex;
use pcie_bridge::testing::{self, BAR0, HOST, HOST_SIZE, PAGE};

pub const ACKNOWLEDGE: u8 = 1;
pub const DRIVER: u8 = 2;
pub const DRIVER_OK: u8 = 4;
pub const FEATURES_OK: u8 = 8;
pub const NEEDS_RESET: u8 = 0x40;

pub const VERSION_1: u64 = 1 << 32;
pub const NO_VECTOR: u32 = 0xffff;

pub const DESC_F_NEXT: u16 = 1;
pub const DESC_F_WRITE: u16 = 2;
pub const DESC_F_INDIRECT: u16 = 4;
pub const AVAIL_F_NO_INTERRUPT: u16 = 1;

pub const ISR_QUEUE: u32 = 1;
pub const ISR_CONFIG: u32 = 2;

/// struct virtio_pci_common_cfg: each field's offset and size.
pub mod common {
    pub type Field = (u64, u32);
    pub const DEVICE_FEATURE_SELECT: Field = (0x00, 4);
    pub const DEVICE_FEATURE: Field = (0x04, 4);
    pub const DRIVER_FEATURE_SELECT: Field = (0x08, 4);
    pub const DRIVER_FEATURE: Field = (0x0c, 4);
    pub const CONFIG_MSIX_VECTOR: Field = (0x10, 2);
    pub const NUM_QUEUES: Field = (0x12, 2);
    pub const DEVICE_STATUS: Field = (0x14, 1);
    pub const CONFIG_GENERATION: Field = (0x15, 1);
    pub const QUEUE_SELECT: Field = (0x16, 2);
    pub const QUEUE_SIZE: Field = (0x18, 2);
    pub const QUEUE_MSIX_VECTOR: Field = (0x1a, 2);
    pub const QUEUE_ENABLE: Field = (0x1c, 2);
    pub const QUEUE_NOTIFY_OFF: Field = (0x1e, 2);
    pub const QUEUE_DESC: Field = (0x20, 8);
    pub const QUEUE_DRIVER: Field = (0x28, 8);
    pub const QUEUE_DEVICE: Field = (0x30, 8);
}

const CAP_ID_VENDOR: u32 = 0x09;
const COMMON_CFG: u32 = 1;
const NOTIFY_CFG: u32 = 2;
const ISR_CFG: u32 = 3;
const DEVICE_CFG: u32 = 4;

#[derive(Clone, Copy, Debug)]
pub struct Buf {
    pub addr: u64,
    pub len: u32,
    pub write: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Vq {
    pub size: u16,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    pub next_desc: u16,
    pub avail_idx: u16,
    pub used_idx: u16,
}

#[derive(Debug)]
pub struct Driver<C: Chip> {
    pub rc: RootComplex<C>,
    pub vqs: Vec<Vq>,
    features: u64,
    common: u64,
    notify: u64,
    notify_multiplier: u64,
    isr: u64,
    device: u64,
    next: u64,
}

impl<C: Chip> Driver<C> {
    /// Not started; `features` are those `start` negotiates.
    pub fn new(features: u64) -> Self {
        let mut rc = testing::master();
        testing::enable_msix(&mut rc);

        let mut d = Driver {
            rc,
            vqs: Vec::new(),
            features,
            common: 0,
            notify: 0,
            notify_multiplier: 0,
            isr: 0,
            device: 0,
            next: HOST,
        };
        d.find_structures();
        let sizes: Vec<u16> = (0..d.common(common::NUM_QUEUES) as u16)
            .map(|q| {
                d.set_common(common::QUEUE_SELECT, u64::from(q));
                d.common(common::QUEUE_SIZE) as u16
            })
            .collect();
        d.set_common(common::QUEUE_SELECT, 0);
        d.vqs = sizes.into_iter().map(|size| d.ring(size)).collect();
        d
    }

    pub fn ready(features: u64) -> Self {
        let mut d = Driver::new(features);
        d.start();
        d
    }

    fn find_structures(&mut self) {
        let mut ptr = self.rc.cfg_read(cfg::CAP_PTR) & 0xfc;
        while ptr != 0 {
            let dw = ptr as u16 / 4;
            let head = self.rc.cfg_read(dw);
            if head & 0xff == CAP_ID_VENDOR {
                assert_eq!(self.rc.cfg_read(dw + 1) & 0xff, 0, "in BAR0");
                let offset = u64::from(self.rc.cfg_read(dw + 2));
                match head >> 24 {
                    COMMON_CFG => self.common = offset,
                    NOTIFY_CFG => {
                        self.notify = offset;
                        self.notify_multiplier = u64::from(self.rc.cfg_read(dw + 4));
                    }
                    ISR_CFG => self.isr = offset,
                    DEVICE_CFG => self.device = offset,
                    t => panic!("virtio structure of type {t}"),
                }
            }
            ptr = head >> 8 & 0xfc;
        }
    }

    /// Configuration changes on vector 0, queue q on vector q + 1, as Linux.
    pub fn start(&mut self) {
        self.set_status(ACKNOWLEDGE | DRIVER);
        assert!(self.negotiate(self.features));
        self.set_common(common::CONFIG_MSIX_VECTOR, 0);
        for q in 0..self.vqs.len() as u16 {
            self.set_queue(q, u32::from(q) + 1);
        }
        self.set_status(ACKNOWLEDGE | DRIVER | FEATURES_OK | DRIVER_OK);
        self.rc.take_msis();
    }

    pub fn alloc(&mut self, len: u64, align: u64) -> u64 {
        let at = self.next.next_multiple_of(align);
        self.next = at + len;
        assert!(self.next <= HOST + HOST_SIZE, "out of host memory");
        at
    }

    pub fn ring(&mut self, size: u16) -> Vq {
        Vq {
            size,
            desc: self.alloc(PAGE, PAGE),
            avail: self.alloc(PAGE, PAGE),
            used: self.alloc(PAGE, PAGE),
            next_desc: 0,
            avail_idx: 0,
            used_idx: 0,
        }
    }

    fn bar(&mut self, offset: u64, size: u32) -> u64 {
        if size == 8 {
            return self.bar(offset, 4) | self.bar(offset + 4, 4) << 32;
        }
        let dw = self.rc.mem_read(BAR0 + (offset & !3), 0xf);
        let v = dw >> (8 * (offset & 3));
        u64::from(if size == 4 {
            v
        } else {
            v & ((1 << (8 * size)) - 1)
        })
    }

    fn set_bar(&mut self, offset: u64, size: u32, value: u64) {
        if size == 8 {
            self.set_bar(offset, 4, value & 0xffff_ffff);
            return self.set_bar(offset + 4, 4, value >> 32);
        }
        let lane = offset & 3;
        let be = ((1u8 << size) - 1) << lane;
        self.rc
            .mem_write(BAR0 + (offset & !3), be, (value as u32) << (8 * lane));
    }

    pub fn common(&mut self, (offset, size): common::Field) -> u64 {
        self.bar(self.common + offset, size)
    }

    pub fn set_common(&mut self, (offset, size): common::Field, value: u64) {
        self.set_bar(self.common + offset, size, value);
    }

    pub fn device_cfg(&mut self, offset: u64, size: u32) -> u64 {
        self.bar(self.device + offset, size)
    }

    pub fn isr(&mut self) -> u32 {
        self.bar(self.isr, 4) as u32
    }

    pub fn status(&mut self) -> u8 {
        self.common(common::DEVICE_STATUS) as u8
    }

    pub fn set_status(&mut self, status: u8) {
        self.set_common(common::DEVICE_STATUS, u64::from(status));
    }

    pub fn reset(&mut self) {
        self.set_status(0);
        assert_eq!(self.status(), 0, "reset done");
    }

    pub fn restart(&mut self) {
        self.reset();
        for q in 0..self.vqs.len() {
            self.vqs[q] = self.ring(self.vqs[q].size);
        }
        self.start();
    }

    pub fn device_features(&mut self) -> u64 {
        let mut features = 0;
        for sel in [1, 0] {
            self.set_common(common::DEVICE_FEATURE_SELECT, sel);
            features = features << 32 | self.common(common::DEVICE_FEATURE);
        }
        features
    }

    /// Whether the device keeps FEATURES_OK.
    pub fn negotiate(&mut self, features: u64) -> bool {
        for sel in 0..2 {
            self.set_common(common::DRIVER_FEATURE_SELECT, sel);
            self.set_common(common::DRIVER_FEATURE, features >> (32 * sel) & 0xffff_ffff);
        }
        let status = self.status();
        self.set_status(status | FEATURES_OK);
        self.status() & FEATURES_OK != 0
    }

    pub fn set_queue(&mut self, q: u16, vector: u32) {
        let vq = self.vqs[usize::from(q)];
        self.set_common(common::QUEUE_SELECT, u64::from(q));
        self.set_common(common::QUEUE_SIZE, u64::from(vq.size));
        self.set_common(common::QUEUE_MSIX_VECTOR, u64::from(vector));
        self.set_common(common::QUEUE_DESC, vq.desc);
        self.set_common(common::QUEUE_DRIVER, vq.avail);
        self.set_common(common::QUEUE_DEVICE, vq.used);
        self.set_common(common::QUEUE_ENABLE, 1);
    }

    pub fn mem(&mut self, addr: u64, len: usize) -> Vec<u8> {
        let mut b = vec![0; len];
        self.rc.memory.read(addr, &mut b).unwrap();
        b
    }

    pub fn set_mem(&mut self, addr: u64, data: &[u8]) {
        self.rc.memory.write(addr, data).unwrap();
    }

    fn mem16(&mut self, addr: u64) -> u16 {
        u16::from_le_bytes(self.mem(addr, 2).try_into().unwrap())
    }

    pub fn buffer(&mut self, len: usize, write: bool) -> Buf {
        Buf {
            addr: self.alloc(len as u64, 4),
            len: len as u32,
            write,
        }
    }

    /// At `offset` bytes past a DW.
    pub fn data(&mut self, data: &[u8], offset: u64) -> Buf {
        let addr = self.alloc(offset + data.len() as u64, 4) + offset;
        self.set_mem(addr, data);
        Buf {
            addr,
            len: data.len() as u32,
            write: false,
        }
    }

    pub fn set_desc(&mut self, q: u16, i: u16, buf: Buf, flags: u16, next: u16) {
        let mut d = Vec::with_capacity(16);
        d.extend(buf.addr.to_le_bytes());
        d.extend(buf.len.to_le_bytes());
        let write = if buf.write { DESC_F_WRITE } else { 0 };
        d.extend((flags | write).to_le_bytes());
        d.extend(next.to_le_bytes());
        let at = self.vqs[usize::from(q)].desc + 16 * u64::from(i);
        self.set_mem(at, &d);
    }

    /// Without notifying.
    pub fn publish(&mut self, q: u16, head: u16) {
        let vq = self.vqs[usize::from(q)];
        let slot = vq.avail + 4 + 2 * u64::from(vq.avail_idx % vq.size);
        self.set_mem(slot, &head.to_le_bytes());
        let idx = vq.avail_idx.wrapping_add(1);
        self.vqs[usize::from(q)].avail_idx = idx;
        self.set_mem(vq.avail + 2, &idx.to_le_bytes());
    }

    pub fn set_avail_flags(&mut self, q: u16, flags: u16) {
        let avail = self.vqs[usize::from(q)].avail;
        self.set_mem(avail, &flags.to_le_bytes());
    }

    pub fn add(&mut self, q: u16, bufs: &[Buf]) -> u16 {
        let vq = self.vqs[usize::from(q)];
        let head = vq.next_desc;
        for (i, &buf) in bufs.iter().enumerate() {
            let at = (head + i as u16) % vq.size;
            let flags = if i + 1 == bufs.len() { 0 } else { DESC_F_NEXT };
            self.set_desc(q, at, buf, flags, (at + 1) % vq.size);
        }
        self.vqs[usize::from(q)].next_desc = (head + bufs.len() as u16) % vq.size;
        self.publish(q, head);
        head
    }

    pub fn kick(&mut self, q: u16) {
        let at = self.notify_addr(q);
        self.set_bar(at, 2, u64::from(q));
    }

    fn notify_addr(&mut self, q: u16) -> u64 {
        self.set_common(common::QUEUE_SELECT, u64::from(q));
        let off = self.common(common::QUEUE_NOTIFY_OFF);
        self.notify + off * self.notify_multiplier
    }

    /// The next used element: (id, len).
    pub fn take_used(&mut self, q: u16) -> Option<(u32, u32)> {
        let vq = self.vqs[usize::from(q)];
        if self.mem16(vq.used + 2) == vq.used_idx {
            return None;
        }
        let at = vq.used + 4 + 8 * u64::from(vq.used_idx % vq.size);
        let e = self.mem(at, 8);
        self.vqs[usize::from(q)].used_idx = vq.used_idx.wrapping_add(1);
        Some((
            u32::from_le_bytes(e[..4].try_into().unwrap()),
            u32::from_le_bytes(e[4..].try_into().unwrap()),
        ))
    }

    pub fn run(&mut self, q: u16, bufs: &[Buf]) -> u32 {
        let head = self.add(q, bufs);
        self.kick(q);
        let (id, len) = self.take_used(q).expect("a used element");
        assert_eq!(id, u32::from(head));
        len
    }
}
