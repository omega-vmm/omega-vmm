//! A virtio PCI driver for device tests, and the tests every virtio device
//! passes, the chips' and the VMM's alike: `transport` and `ring` for what
//! any device on the PCI transport owes, `blk` and `net` for each type. Each
//! test names the section of virtio 1.4 (cs01) it checks.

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
pub mod features;
pub mod net;
pub mod ring;
pub mod transport;

use pcie_bridge::chip::Chip;
use pcie_bridge::rc::{MSI_WINDOW, RootComplex};
pub use pcie_bridge::testing::{BAR0, HOST, HOST_SIZE, NOWHERE, PAGE, pattern};
use pcie_spec::virtio::{self, NO_VECTOR, common};
use pcie_spec::{CAP_MSIX, CAP_VENDOR, CMD_BUS_MASTER, CMD_MEM, COMMAND, caps, find_cap, msix};
use virtio_bindings::virtio_config::{
    VIRTIO_CONFIG_S_ACKNOWLEDGE, VIRTIO_CONFIG_S_DRIVER, VIRTIO_CONFIG_S_DRIVER_OK,
    VIRTIO_CONFIG_S_FEATURES_OK,
};
use virtio_bindings::virtio_ring::{
    VIRTIO_RING_F_EVENT_IDX, VRING_AVAIL_F_NO_INTERRUPT, VRING_DESC_F_INDIRECT, VRING_DESC_F_NEXT,
    VRING_DESC_F_WRITE,
};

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

/// A virtio structure capability (4.1.4) as the device presents it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cap {
    /// Where it is in configuration space.
    pub at: u16,
    pub cap_len: u8,
    pub cfg_type: u8,
    pub bar: u8,
    pub offset: u32,
    pub length: u32,
    /// `notify_off_multiplier`, after a `NOTIFY_CFG` capability's.
    pub multiplier: u32,
}

fn cfg_byte<F: Function>(dev: &mut F, reg: u16) -> u8 {
    (dev.cfg_read(reg & !3) >> (8 * (reg & 3))) as u8
}

/// The function's virtio structure capabilities, in list order.
#[expect(
    clippy::needless_collect,
    reason = "the list walk borrows the function its fields are read from"
)]
pub fn virtio_caps<F: Function>(dev: &mut F) -> Vec<Cap> {
    let vendor: Vec<u16> = caps(|reg| dev.cfg_read(reg))
        .filter(|&(id, _)| id == CAP_VENDOR)
        .map(|(_, at)| at)
        .collect();
    vendor
        .into_iter()
        .map(|at| {
            let cfg_type = cfg_byte(dev, at + virtio::CAP_CFG_TYPE);
            Cap {
                at,
                cap_len: cfg_byte(dev, at + 2),
                cfg_type,
                bar: cfg_byte(dev, at + virtio::CAP_BAR),
                offset: dev.cfg_read(at + virtio::CAP_OFFSET),
                length: dev.cfg_read(at + virtio::CAP_LENGTH),
                multiplier: if cfg_type == virtio::NOTIFY_CFG {
                    dev.cfg_read(at + virtio::CAP_NOTIFY_MULTIPLIER)
                } else {
                    0
                },
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
pub struct Buf {
    pub addr: u64,
    pub len: u32,
    pub write: bool,
}

impl Buf {
    /// `len` bytes from `addr` that the device writes.
    pub const fn writable(addr: u64, len: u32) -> Self {
        Self {
            addr,
            len,
            write: true,
        }
    }

    /// The same bytes in pieces of `n`, the last perhaps shorter.
    pub fn pieces(self, n: u32) -> Vec<Self> {
        (0..self.len)
            .step_by(n as usize)
            .map(|at| Self {
                addr: self.addr + u64::from(at),
                len: n.min(self.len - at),
                write: self.write,
            })
            .collect()
    }
}

/// A split virtqueue as the driver keeps it (2.7).
#[derive(Clone, Copy, Debug)]
pub struct Vq {
    pub size: u16,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    pub next_desc: u16,
    pub avail_idx: u16,
    pub used_idx: u16,
    /// The driver asked for no used buffer notifications.
    pub quiet: bool,
}

impl Vq {
    /// `used_event`, after the available ring.
    pub fn used_event(&self) -> u64 {
        self.avail + 4 + 2 * u64::from(self.size)
    }

    /// `avail_event`, after the used ring.
    pub fn avail_event(&self) -> u64 {
        self.used + 4 + 8 * u64::from(self.size)
    }
}

/// Whether a ring's event index asks for a notification when its index
/// moves from `old` to `new`: `vring_need_event` (2.7.10).
pub const fn need_event(event: u16, new: u16, old: u16) -> bool {
    new.wrapping_sub(event).wrapping_sub(1) < new.wrapping_sub(old)
}

#[derive(Debug)]
pub struct Driver<F> {
    pub dev: F,
    pub vqs: Vec<Vq>,
    pub vectors: u32,
    /// What `start` last negotiated.
    pub features: u64,
    msix: u16,
    table: u64,
    pba: u64,
    common: u64,
    notify: u64,
    notify_multiplier: u64,
    isr: u64,
    device: u64,
    device_len: u64,
    pci_cfg: Option<u16>,
    next: u64,
}

impl<F: Function> Driver<F> {
    /// With BAR0, bus mastering and MSI-X on, vector n sending data n; not
    /// started. Uses the first structure of each type (4.1.4.1), ignoring
    /// types it does not know.
    pub fn new(mut dev: F) -> Self {
        dev.cfg_write(pcie_spec::BAR0, 0xf, BAR0 as u32);
        dev.cfg_write(COMMAND, 0x3, CMD_MEM | CMD_BUS_MASTER);
        let cap = find_cap(|reg| dev.cfg_read(reg), CAP_MSIX).expect("an MSI-X capability");
        let in_bar0 = |v: u32| {
            assert_eq!(v & 7, 0, "MSI-X structures in BAR0");
            BAR0 + u64::from(v)
        };
        let table = in_bar0(dev.cfg_read(cap + msix::TABLE));
        let pba = in_bar0(dev.cfg_read(cap + msix::PBA));
        let vectors = (dev.cfg_read(cap) >> 16 & 0x7ff) + 1;
        let mut d = Self {
            dev,
            vqs: Vec::new(),
            vectors,
            features: 0,
            msix: cap,
            table,
            pba,
            common: 0,
            notify: 0,
            notify_multiplier: 0,
            isr: 0,
            device: 0,
            device_len: 0,
            pci_cfg: None,
            next: HOST,
        };
        for v in 0..vectors {
            let entry = table + 16 * u64::from(v);
            d.dev.mem_write(entry, 0xf, MSI_WINDOW.start as u32);
            d.dev
                .mem_write(entry + 4, 0xf, (MSI_WINDOW.start >> 32) as u32);
            d.dev.mem_write(entry + 8, 0xf, v);
            d.dev.mem_write(entry + 12, 0xf, 0);
        }
        d.set_msix(true);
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

    /// Started with `features`.
    pub fn ready(dev: F, features: u64) -> Self {
        let mut d = Self::new(dev);
        d.start(features);
        d
    }

    fn find_structures(&mut self) {
        let mut seen = 0_u32;
        for cap in virtio_caps(&mut self.dev) {
            if seen & 1 << cap.cfg_type != 0 {
                continue;
            }
            seen |= 1 << cap.cfg_type;
            if cap.cfg_type == virtio::PCI_CFG {
                self.pci_cfg = Some(cap.at);
                continue;
            }
            let offset = u64::from(cap.offset);
            match cap.cfg_type {
                virtio::COMMON_CFG => self.common = offset,
                virtio::NOTIFY_CFG => {
                    self.notify = offset;
                    self.notify_multiplier = u64::from(cap.multiplier);
                }
                virtio::ISR_CFG => self.isr = offset,
                virtio::DEVICE_CFG => {
                    self.device = offset;
                    self.device_len = u64::from(cap.length);
                }
                _ => continue,
            }
            assert_eq!(cap.bar, 0, "structure {} in BAR0", cap.cfg_type);
        }
    }

    /// Negotiates `features`, configuration changes on vector 0 and queue q
    /// on vector q + 1, as Linux does.
    pub fn start(&mut self, features: u64) {
        self.set_status(VIRTIO_CONFIG_S_ACKNOWLEDGE | VIRTIO_CONFIG_S_DRIVER);
        assert!(self.negotiate(features), "FEATURES_OK for {features:#x}");
        self.features = features;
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

    /// Whether `feature` was negotiated.
    pub const fn has(&self, feature: u32) -> bool {
        self.features & 1 << feature != 0
    }

    pub fn set_msix(&mut self, on: bool) {
        let enable = if on { msix::ENABLE } else { 0 };
        self.dev.cfg_write(self.msix, 0x8, enable);
    }

    /// Masks or unmasks MSI-X vector `v`.
    pub fn mask(&mut self, v: u32, masked: bool) {
        let control = self.table + 16 * u64::from(v) + msix::ENTRY_CONTROL as u64;
        self.dev
            .mem_write(control, 0xf, u32::from(masked) * msix::ENTRY_MASKED);
    }

    /// Whether vector `v`'s Pending Bit is set.
    pub fn pending(&mut self, v: u32) -> bool {
        let dw = self.dev.mem_read(self.pba + 4 * u64::from(v / 32), 0xf);
        dw & 1 << (v % 32) != 0
    }

    pub fn alloc(&mut self, len: u64, align: u64) -> u64 {
        let at = self.next.next_multiple_of(align);
        self.next = at + len;
        assert!(self.next <= HOST + HOST_SIZE, "out of host memory");
        at
    }

    /// Zeroed, each part on a page of its own.
    pub fn ring(&mut self, size: u16) -> Vq {
        let mut page = || {
            let at = self.alloc(PAGE, PAGE);
            self.dev.ram_write(at, &[0; PAGE as usize]);
            at
        };
        Vq {
            size,
            desc: page(),
            avail: page(),
            used: page(),
            next_desc: 0,
            avail_idx: 0,
            used_idx: 0,
            quiet: false,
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

    /// A field of `size` bytes, read as one access.
    pub fn device_cfg(&mut self, offset: u64, size: usize) -> u64 {
        self.bar(self.device + offset, size)
    }

    pub fn isr(&mut self) -> u32 {
        self.bar(self.isr, 1) as u32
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

    /// Reset, then started again with the same features on new rings.
    pub fn restart(&mut self) {
        self.reset();
        for q in 0..self.vqs.len() {
            self.vqs[q] = self.ring(self.vqs[q].size);
        }
        self.start(self.features);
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

    /// Queue `q`'s vector, `NO_VECTOR` for none.
    pub fn set_vector(&mut self, q: u16, vector: u16) {
        self.set_common(common::QUEUE_SELECT, u64::from(q));
        self.set_common(common::QUEUE_MSIX_VECTOR, u64::from(vector));
    }

    pub fn mem(&mut self, addr: u64, len: usize) -> Vec<u8> {
        let mut b = vec![0; len];
        self.dev.ram_read(addr, &mut b);
        b
    }

    pub fn set_mem(&mut self, addr: u64, data: &[u8]) {
        self.dev.ram_write(addr, data);
    }

    pub fn mem16(&mut self, addr: u64) -> u16 {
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
        let at = self.vqs[usize::from(q)].desc + 16 * u64::from(i);
        self.set_mem(at, &descriptor(buf, flags, next));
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

    pub fn set_used_event(&mut self, q: u16, idx: u16) {
        let at = self.vqs[usize::from(q)].used_event();
        self.set_mem(at, &idx.to_le_bytes());
    }

    /// Asks for no used buffer notifications on queue `q`, or for one on
    /// each, by `flags` or `used_event` as negotiated (2.7.7).
    pub fn quiet(&mut self, q: u16, quiet: bool) {
        self.vqs[usize::from(q)].quiet = quiet;
        if self.has(VIRTIO_RING_F_EVENT_IDX) {
            let used = self.vqs[usize::from(q)].used_idx;
            let event = if quiet { used.wrapping_sub(1) } else { used };
            self.set_used_event(q, event);
        } else {
            let flags = if quiet { VRING_AVAIL_F_NO_INTERRUPT } else { 0 };
            self.set_avail_flags(q, flags);
        }
    }

    /// The device's `flags` and `idx` in the used ring.
    pub fn used_ring(&mut self, q: u16) -> (u16, u16) {
        let used = self.vqs[usize::from(q)].used;
        (self.mem16(used), self.mem16(used + 2))
    }

    pub fn avail_event(&mut self, q: u16) -> u16 {
        let at = self.vqs[usize::from(q)].avail_event();
        self.mem16(at)
    }

    /// A chain of `descs`, each with its flags, in the queue's next free
    /// descriptors, made available.
    pub fn chain(&mut self, q: u16, descs: &[(Buf, u32)]) -> u16 {
        let vq = self.vqs[usize::from(q)];
        let head = vq.next_desc;
        for (i, &(buf, flags)) in descs.iter().enumerate() {
            let at = (head + i as u16) % vq.size;
            let next = if i + 1 == descs.len() {
                0
            } else {
                VRING_DESC_F_NEXT
            };
            self.set_desc(q, at, buf, flags | next, (at + 1) % vq.size);
        }
        self.vqs[usize::from(q)].next_desc = (head + descs.len() as u16) % vq.size;
        self.publish(q, head);
        head
    }

    pub fn add(&mut self, q: u16, bufs: &[Buf]) -> u16 {
        let descs: Vec<_> = bufs.iter().map(|&b| (b, 0)).collect();
        self.chain(q, &descs)
    }

    /// `direct` in the ring, then a descriptor with `flags` besides
    /// `VRING_DESC_F_INDIRECT` that points to a table of `table` (2.7.5.3).
    pub fn add_indirect(&mut self, q: u16, direct: &[Buf], table: &[Buf], flags: u32) -> u16 {
        let len = 16 * table.len() as u32;
        let at = self.alloc(u64::from(len), 16);
        for (i, &buf) in table.iter().enumerate() {
            let (flags, next) = if i + 1 == table.len() {
                (0, 0)
            } else {
                (VRING_DESC_F_NEXT, i as u16 + 1)
            };
            self.set_mem(at + 16 * i as u64, &descriptor(buf, flags, next));
        }
        let mut descs: Vec<_> = direct.iter().map(|&b| (b, 0)).collect();
        let pointer = Buf {
            addr: at,
            len,
            write: false,
        };
        descs.push((pointer, VRING_DESC_F_INDIRECT | flags));
        self.chain(q, &descs)
    }

    pub fn kick(&mut self, q: u16) {
        let at = self.notify_offset(q);
        self.set_bar(at, 2, u64::from(q));
    }

    /// Where in BAR0 queue `q` is notified (4.1.4.4).
    pub fn notify_offset(&mut self, q: u16) -> u64 {
        self.set_common(common::QUEUE_SELECT, u64::from(q));
        let off = self.common(common::QUEUE_NOTIFY_OFF);
        self.notify + off * self.notify_multiplier
    }

    /// The next used element: (id, len). With `VIRTIO_RING_F_EVENT_IDX`,
    /// asks for a notification on the next unless quiet.
    pub fn take_used(&mut self, q: u16) -> Option<(u32, u32)> {
        let vq = self.vqs[usize::from(q)];
        if self.mem16(vq.used + 2) == vq.used_idx {
            return None;
        }
        let at = vq.used + 4 + 8 * u64::from(vq.used_idx % vq.size);
        let e = self.mem(at, 8);
        let used_idx = vq.used_idx.wrapping_add(1);
        self.vqs[usize::from(q)].used_idx = used_idx;
        if self.has(VIRTIO_RING_F_EVENT_IDX) && !vq.quiet {
            self.set_used_event(q, used_idx);
        }
        Some((
            u32::from_le_bytes(e[..4].try_into().unwrap()),
            u32::from_le_bytes(e[4..].try_into().unwrap()),
        ))
    }

    /// Every used element there is.
    pub fn drain(&mut self, q: u16) -> Vec<(u32, u32)> {
        std::iter::from_fn(|| self.take_used(q)).collect()
    }

    pub fn run(&mut self, q: u16, bufs: &[Buf]) -> u32 {
        let head = self.add(q, bufs);
        self.kick(q);
        let (id, len) = self.take_used(q).expect("a used element");
        assert_eq!(id, u32::from(head));
        len
    }

    fn pci_cfg_window(&mut self, offset: u64, len: u8) -> u16 {
        let at = self.pci_cfg.expect("a PCI configuration access capability");
        self.dev.cfg_write(at + virtio::CAP_BAR, 0x1, 0);
        self.dev
            .cfg_write(at + virtio::CAP_OFFSET, 0xf, offset as u32);
        self.dev
            .cfg_write(at + virtio::CAP_LENGTH, 0xf, u32::from(len));
        at + virtio::CAP_LEN
    }

    /// `len` bytes at `offset` in BAR0, through `pci_cfg_data` (4.1.4.9).
    pub fn pci_cfg_read(&mut self, offset: u64, len: u8) -> u32 {
        let data = self.pci_cfg_window(offset, len);
        let mask = (1_u64 << (8 * len)) - 1;
        (u64::from(self.dev.cfg_read(data)) & mask) as u32
    }

    pub fn pci_cfg_write(&mut self, offset: u64, len: u8, value: u32) {
        let data = self.pci_cfg_window(offset, len);
        self.dev.cfg_write(data, (1 << len) - 1, value);
    }

    /// The length of the device configuration structure.
    pub const fn device_len(&self) -> u64 {
        self.device_len
    }

    /// The common configuration's offset in BAR0.
    pub const fn common_offset(&self) -> u64 {
        self.common
    }

    /// Whether `vector` is one the device has.
    pub fn valid_vector(&self, vector: u16) -> bool {
        vector != NO_VECTOR && u32::from(vector) < self.vectors
    }
}

fn descriptor(buf: Buf, flags: u32, next: u16) -> Vec<u8> {
    let mut d = Vec::with_capacity(16);
    d.extend(buf.addr.to_le_bytes());
    d.extend(buf.len.to_le_bytes());
    let write = if buf.write { VRING_DESC_F_WRITE } else { 0 };
    d.extend(((flags | write) as u16).to_le_bytes());
    d.extend(next.to_le_bytes());
    d
}
