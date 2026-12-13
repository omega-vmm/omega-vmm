//! A virtio PCI driver for device tests, and the tests every virtio
//! device passes, the chips' and the VMM's alike.

#[doc(hidden)]
#[macro_export]
macro_rules! tests {
    ($module:ident, $arg:expr; $($test:ident,)*) => {
        $(
            #[test]
            fn $test() {
                $crate::$module::$test($arg);
            }
        )*
    };
}

pub mod blk;
pub mod conformance;
pub mod net;

use pcie_bridge::chip::Chip;
use pcie_bridge::rc::{MSI_WINDOW, RootComplex};
pub use pcie_bridge::testing::{BAR0, HOST, HOST_SIZE, NOWHERE, PAGE, pattern};
use pcie_spec::virtio::{self, common};
use pcie_spec::{CAP_MSIX, CAP_VENDOR, CMD_BUS_MASTER, CMD_MEM, COMMAND, caps, find_cap, msix};
use virtio_bindings::virtio_config::{
    VIRTIO_CONFIG_S_ACKNOWLEDGE, VIRTIO_CONFIG_S_DRIVER, VIRTIO_CONFIG_S_DRIVER_OK,
    VIRTIO_CONFIG_S_FEATURES_OK,
};
use virtio_bindings::virtio_ring::{
    VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC, VRING_DESC_F_NEXT, VRING_DESC_F_WRITE,
};

/// Features this driver never negotiates, since it implements neither.
pub const UNSUPPORTED: u64 = 1 << VIRTIO_RING_F_EVENT_IDX | 1 << VIRTIO_RING_F_INDIRECT_DESC;

/// One PCI function as a host sees it out of reset, with RAM at `HOST`
/// and nothing else in memory. An access returns once the function has
/// done the work it starts.
pub trait Function {
    fn cfg_read(&mut self, reg: u16) -> u32;
    fn cfg_write(&mut self, reg: u16, be: u8, data: u32);
    fn mem_read(&mut self, addr: u64, be: u8) -> u32;
    fn mem_write(&mut self, addr: u64, be: u8, data: u32);
    fn ram_read(&mut self, addr: u64, data: &mut [u8]);
    fn ram_write(&mut self, addr: u64, data: &[u8]);
    /// The data of each MSI-X message sent since the last call.
    fn take_msis(&mut self) -> Vec<u32>;
}

/// The far end of a network device's wire.
pub trait Wire {
    /// Returns once the device has taken the frame or dropped it.
    fn arrive(&mut self, frame: &[u8]);
    /// The frames the device has sent since the last call.
    fn sent(&mut self) -> Vec<Vec<u8>>;
}

/// Chip `C`, as `Function` has it.
pub fn chip<C: Chip>() -> RootComplex<C> {
    let mut rc = RootComplex::new(C::new(None));
    rc.memory.map_ram(HOST, HOST_SIZE);
    rc
}

impl<C: Chip> Function for RootComplex<C> {
    fn cfg_read(&mut self, reg: u16) -> u32 {
        Self::cfg_read(self, reg)
    }

    fn cfg_write(&mut self, reg: u16, be: u8, data: u32) {
        Self::cfg_write(self, reg, be, data);
    }

    fn mem_read(&mut self, addr: u64, be: u8) -> u32 {
        Self::mem_read(self, addr, be)
    }

    fn mem_write(&mut self, addr: u64, be: u8, data: u32) {
        Self::mem_write(self, addr, be, data);
    }

    fn ram_read(&mut self, addr: u64, data: &mut [u8]) {
        self.memory.read(addr, data).unwrap();
    }

    fn ram_write(&mut self, addr: u64, data: &[u8]) {
        self.memory.write(addr, data).unwrap();
    }

    fn take_msis(&mut self) -> Vec<u32> {
        Self::take_msis(self)
    }
}

impl<C: Chip> Wire for RootComplex<C> {
    fn arrive(&mut self, frame: &[u8]) {
        self.link.push(frame.to_vec());
        self.run();
    }

    fn sent(&mut self) -> Vec<Vec<u8>> {
        self.link.take()
    }
}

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
pub struct Driver<F> {
    pub dev: F,
    pub vqs: Vec<Vq>,
    pub vectors: u32,
    features: u64,
    common: u64,
    notify: u64,
    notify_multiplier: u64,
    isr: u64,
    device: u64,
    next: u64,
}

impl<F: Function> Driver<F> {
    /// With BAR0, bus mastering and MSI-X on, vector n sending data n; not
    /// started. `features` are those `start` negotiates.
    pub fn new(mut dev: F, features: u64) -> Self {
        dev.cfg_write(pcie_spec::BAR0, 0xf, BAR0 as u32);
        dev.cfg_write(COMMAND, 0x3, CMD_MEM | CMD_BUS_MASTER);
        let cap = find_cap(|reg| dev.cfg_read(reg), CAP_MSIX).expect("an MSI-X capability");
        let table = dev.cfg_read(cap + msix::TABLE);
        assert_eq!(table & 7, 0, "the MSI-X table in BAR0");
        let table = BAR0 + u64::from(table);
        let vectors = (dev.cfg_read(cap) >> 16 & 0x7ff) + 1;
        for v in 0..vectors {
            let entry = table + 16 * u64::from(v);
            dev.mem_write(entry, 0xf, MSI_WINDOW.start as u32);
            dev.mem_write(entry + 4, 0xf, (MSI_WINDOW.start >> 32) as u32);
            dev.mem_write(entry + 8, 0xf, v);
            dev.mem_write(entry + 12, 0xf, 0);
        }
        dev.cfg_write(cap, 0x8, msix::ENABLE);

        let mut d = Self {
            dev,
            vqs: Vec::new(),
            vectors,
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

    pub fn ready(dev: F, features: u64) -> Self {
        let mut d = Self::new(dev, features);
        d.start();
        d
    }

    fn find_structures(&mut self) {
        let structures: Vec<u16> = caps(|reg| self.dev.cfg_read(reg))
            .filter(|&(id, _)| id == CAP_VENDOR)
            .map(|(_, at)| at)
            .collect();
        for at in structures {
            let field = |dev: &mut F, off: u16| {
                let reg = at + off;
                dev.cfg_read(reg & !3) >> (8 * (reg & 3))
            };
            assert_eq!(field(&mut self.dev, virtio::CAP_BAR) as u8, 0, "in BAR0");
            let offset = u64::from(field(&mut self.dev, virtio::CAP_OFFSET));
            match field(&mut self.dev, virtio::CAP_CFG_TYPE) as u8 {
                virtio::COMMON_CFG => self.common = offset,
                virtio::NOTIFY_CFG => {
                    self.notify = offset;
                    let multiplier = field(&mut self.dev, virtio::CAP_NOTIFY_MULTIPLIER);
                    self.notify_multiplier = u64::from(multiplier);
                }
                virtio::ISR_CFG => self.isr = offset,
                virtio::DEVICE_CFG => self.device = offset,
                t => panic!("virtio structure of type {t}"),
            }
        }
    }

    /// Configuration changes on vector 0, queue q on vector q + 1, as Linux.
    pub fn start(&mut self) {
        self.set_status(VIRTIO_CONFIG_S_ACKNOWLEDGE | VIRTIO_CONFIG_S_DRIVER);
        assert!(self.negotiate(self.features));
        self.set_common(common::CONFIG_MSIX_VECTOR, 0);
        for q in 0..self.vqs.len() as u16 {
            self.set_queue(q, u32::from(q) + 1);
        }
        self.set_status(
            VIRTIO_CONFIG_S_ACKNOWLEDGE
                | VIRTIO_CONFIG_S_DRIVER
                | VIRTIO_CONFIG_S_FEATURES_OK
                | VIRTIO_CONFIG_S_DRIVER_OK,
        );
        self.dev.take_msis();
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

    fn bar(&mut self, offset: u64, size: usize) -> u64 {
        if size == 8 {
            return self.bar(offset, 4) | self.bar(offset + 4, 4) << 32;
        }
        let dw = self.dev.mem_read(BAR0 + (offset & !3), 0xf);
        let v = dw >> (8 * (offset & 3));
        u64::from(if size == 4 {
            v
        } else {
            v & ((1 << (8 * size)) - 1)
        })
    }

    fn set_bar(&mut self, offset: u64, size: usize, value: u64) {
        if size == 8 {
            self.set_bar(offset, 4, value & 0xffff_ffff);
            return self.set_bar(offset + 4, 4, value >> 32);
        }
        let lane = offset & 3;
        let be = ((1_u8 << size) - 1) << lane;
        self.dev
            .mem_write(BAR0 + (offset & !3), be, (value as u32) << (8 * lane));
    }

    pub fn common(&mut self, field: u64) -> u64 {
        self.bar(self.common + field, common::size(field))
    }

    pub fn set_common(&mut self, field: u64, value: u64) {
        self.set_bar(self.common + field, common::size(field), value);
    }

    pub fn device_cfg(&mut self, offset: u64, size: usize) -> u64 {
        self.bar(self.device + offset, size)
    }

    pub fn isr(&mut self) -> u32 {
        self.bar(self.isr, 4) as u32
    }

    pub fn status(&mut self) -> u32 {
        self.common(common::DEVICE_STATUS) as u32
    }

    pub fn set_status(&mut self, status: u32) {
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

    /// Whether the device keeps `VIRTIO_CONFIG_S_FEATURES_OK`.
    pub fn negotiate(&mut self, features: u64) -> bool {
        for sel in 0..2 {
            self.set_common(common::DRIVER_FEATURE_SELECT, sel);
            self.set_common(common::DRIVER_FEATURE, features >> (32 * sel) & 0xffff_ffff);
        }
        let status = self.status();
        self.set_status(status | VIRTIO_CONFIG_S_FEATURES_OK);
        self.status() & VIRTIO_CONFIG_S_FEATURES_OK != 0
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
        self.dev.ram_read(addr, &mut b);
        b
    }

    pub fn set_mem(&mut self, addr: u64, data: &[u8]) {
        self.dev.ram_write(addr, data);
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

    pub fn set_desc(&mut self, q: u16, i: u16, buf: Buf, flags: u32, next: u16) {
        let mut d = Vec::with_capacity(16);
        d.extend(buf.addr.to_le_bytes());
        d.extend(buf.len.to_le_bytes());
        let write = if buf.write { VRING_DESC_F_WRITE } else { 0 };
        d.extend(((flags | write) as u16).to_le_bytes());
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

    pub fn set_avail_flags(&mut self, q: u16, flags: u32) {
        let avail = self.vqs[usize::from(q)].avail;
        self.set_mem(avail, &(flags as u16).to_le_bytes());
    }

    pub fn add(&mut self, q: u16, bufs: &[Buf]) -> u16 {
        let vq = self.vqs[usize::from(q)];
        let head = vq.next_desc;
        for (i, &buf) in bufs.iter().enumerate() {
            let at = (head + i as u16) % vq.size;
            let flags = if i + 1 == bufs.len() {
                0
            } else {
                VRING_DESC_F_NEXT
            };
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
