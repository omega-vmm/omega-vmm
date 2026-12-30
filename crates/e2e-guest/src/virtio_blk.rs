//! virtio-blk, a chip's or the VMM's: through the kernel's driver, then
//! from here through VFIO to see the IOMMU keep the device to what is
//! mapped for it, then through the kernel's driver again.

use crate::check::{expect, ok, until};
use crate::disk::{self, Disk};
use crate::mem::Pages;
use crate::pci;
use crate::sys::{attr, set_attr};
use anyhow::{Context, Result, ensure};
use iommufd_ioctls::IommuFd;
use pci_spec::{CMD_BUS_MASTER, CMD_MEM, COMMAND};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{Ordering, fence};
use std::thread::sleep;
use std::time::Duration;
use vfio_bindings::bindings::vfio::VFIO_PCI_CONFIG_REGION_INDEX as CONFIG;
use vfio_ioctls::{VfioDevice, VfioIommufd};
use virtio_bindings::virtio_blk::{VIRTIO_BLK_ID_BYTES, VIRTIO_BLK_T_GET_ID};
use virtio_bindings::virtio_config::{
    VIRTIO_CONFIG_S_ACKNOWLEDGE, VIRTIO_CONFIG_S_DRIVER, VIRTIO_CONFIG_S_DRIVER_OK,
    VIRTIO_CONFIG_S_FEATURES_OK, VIRTIO_CONFIG_S_NEEDS_RESET,
};
use virtio_bindings::virtio_ids::VIRTIO_ID_BLOCK;
use virtio_bindings::virtio_ring::{VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};
use virtio_spec::platform::REQUIRED;
use virtio_spec::ring;
use virtio_spec::transport::common::{
    DEVICE_STATUS, DRIVER_FEATURE, DRIVER_FEATURE_SELECT, QUEUE_DESC, QUEUE_DEVICE, QUEUE_DRIVER,
    QUEUE_ENABLE, QUEUE_MSIX_VECTOR, QUEUE_NOTIFY_OFF, QUEUE_SELECT, QUEUE_SIZE, size,
};
use virtio_spec::transport::{self, COMMON_CFG, NO_VECTOR, NOTIFY_CFG};

/// Where the device finds the queue, and the buffer for the serial number.
pub(crate) const RING: u64 = 1 << 40;
pub(crate) const DATA: u64 = RING + 0x10_0000;

pub fn run(want: &Disk) -> Result<()> {
    let dev = pci::virtio(VIRTIO_ID_BLOCK)?;
    expect("driver", &pci::driver(&dev), "virtio-pci")?;
    linux(&dev, want, 1)?;
    iommu(&dev, &want.serial)?;
    pci::rebind(&dev, None)?;
    expect("driver given back", &pci::driver(&dev), "virtio-pci")?;
    linux(&dev, want, 2)
}

/// Through the kernel's virtio-blk driver.
fn linux(dev: &Path, want: &Disk, seed: u64) -> Result<()> {
    let mut disk = None;
    until("a block device", || {
        disk = pci::virtio_child(dev, "block");
        disk.is_some()
    })?;
    let disk = disk.unwrap_or_default();
    let sys = Path::new("/sys/block").join(&disk);
    expect("sectors", &attr(&sys, "size")?, &want.sectors.to_string())?;
    expect("serial", &attr(&sys, "serial")?, &want.serial)?;
    expect("cache", &attr(&sys, "queue/write_cache")?, "write back")?;
    disk::roundtrip(&Path::new("/dev").join(disk), seed)
}

/// Through VFIO, in I/O address spaces A and B, each with the queue: the
/// serial number reaches a buffer mapped in A, but not at the buffer's
/// physical address, nor once unmapped, nor when mapped only in B until
/// the device moves to B.
fn iommu(dev: &Path, want: &str) -> Result<()> {
    // The virtio-iommu does not remap interrupts; these tests use none.
    let iommufd_params = Path::new("/sys/module/iommufd/parameters");
    set_attr(iommufd_params, "allow_unsafe_interrupts", "1")?;
    pci::rebind(dev, Some("vfio-pci"))?;
    expect("driver", &pci::driver(dev), "vfio-pci")?;

    let iommufd = Arc::new(IommuFd::new()?);
    let space = || VfioIommufd::new(Arc::clone(&iommufd), None, None).map(Arc::new);
    let (a, b) = (space()?, space()?);
    let (ring, data) = (Pages::new(1)?, Pages::new(1)?);
    ring.map(&a, RING)?;
    ring.map(&b, RING)?;
    data.map(&a, DATA)?;
    let vfio = VfioDevice::new(dev, Arc::<VfioIommufd>::clone(&a), true)?;
    let blk = Blk::new(&vfio, &ring, RING)?;

    ensure!(blk.get_id(DATA)?, "no reply to GET_ID");
    expect("serial through the IOMMU", &serial(&data), want)?;

    data.zero();
    blk.get_id(data.phys()?)?;
    ensure!(
        data.is_zero(),
        "the device reached the buffer's physical address"
    );
    ok("the buffer's physical address reaches nothing");

    a.vfio_dma_unmap(DATA, data.size() as usize)?;
    blk.get_id(DATA)?;
    ensure!(data.is_zero(), "the device reached an unmapped buffer");
    ok("unmapped, the buffer is out of reach");

    data.map(&b, DATA)?;
    blk.get_id(DATA)?;
    ensure!(
        data.is_zero(),
        "the device reached a buffer in another space"
    );
    ok("mapped in another address space, the buffer is out of reach");
    vfio.detach_hwpt()?;
    vfio.attach_hwpt(b.ioas().id())?;
    ensure!(blk.get_id(DATA)?, "no reply to GET_ID");
    expect("serial once moved to that space", &serial(&data), want)
}

fn serial(data: &Pages) -> String {
    let id = data.read(0, VIRTIO_BLK_ID_BYTES as usize);
    let serial = id.split(|&b| b == 0).next().unwrap_or_default();
    String::from_utf8_lossy(serial).into_owned()
}

/// Its queue in `ring`: 4 descriptors, then the available and
/// used rings, then the request's header and status.
const QSIZE: u16 = 4;
const AVAIL: usize = 0x100;
const USED: usize = 0x200;
const HEADER: usize = 0x400;
const STATUS: usize = 0x500;

/// A function's registers: region `index` is a BAR or `CONFIG`.
pub(crate) trait Regs {
    fn region_read(&self, index: u32, data: &mut [u8], at: u64);
    fn region_write(&self, index: u32, data: &[u8], at: u64);
}

impl Regs for VfioDevice {
    fn region_read(&self, index: u32, data: &mut [u8], at: u64) {
        self.region_read(index, data, at);
    }

    fn region_write(&self, index: u32, data: &[u8], at: u64) {
        self.region_write(index, data, at);
    }
}

/// virtio-blk driven from here, one request at a time.
pub(crate) struct Blk<'a> {
    regs: &'a dyn Regs,
    ring: &'a Pages,
    /// Where the device finds `ring`.
    at: u64,
    /// BAR and offset of the common configuration.
    common: (u8, u64),
    /// BAR, offset and `notify_off_multiplier` of the notifications.
    notify: (u8, u64, u64),
}

impl<'a> Blk<'a> {
    pub(crate) fn new(regs: &'a dyn Regs, ring: &'a Pages, at: u64) -> Result<Self> {
        let mut cfg = [0; 256];
        regs.region_read(CONFIG, &mut cfg, 0);
        let dw = |reg| pci::config_dw(&cfg, reg);
        let caps = transport::caps(dw);
        let common = transport::first(&caps, COMMON_CFG).context("no common configuration")?;
        let notify = transport::first(&caps, NOTIFY_CFG).context("no notification structure")?;
        let command = dw(COMMAND) as u16 | (CMD_MEM | CMD_BUS_MASTER) as u16;
        regs.region_write(CONFIG, &command.to_le_bytes(), COMMAND.into());
        Ok(Self {
            regs,
            ring,
            at,
            common: (common.bar, common.offset.into()),
            notify: (notify.bar, notify.offset.into(), notify.multiplier.into()),
        })
    }

    fn common(&self, field: u64) -> u64 {
        let mut b = [0; 8];
        let (bar, at) = self.common;
        self.regs
            .region_read(bar.into(), &mut b[..size(field)], at + field);
        u64::from_le_bytes(b)
    }

    /// 4.1.3.1: a 64-bit field as two 32-bit writes.
    fn set_common(&self, field: u64, value: u64) {
        let (bar, at) = self.common;
        let b = value.to_le_bytes();
        let size = size(field);
        for (i, half) in (0..).zip(b[..size].chunks(4)) {
            self.regs.region_write(bar.into(), half, at + field + 4 * i);
        }
    }

    fn status(&self) -> u32 {
        self.common(DEVICE_STATUS) as u32
    }

    fn set_status(&self, status: u32) {
        self.set_common(DEVICE_STATUS, status.into());
    }

    /// Asks the device to write its serial number at `data`, and whether it
    /// finished. Each request starts from a reset, since a device whose DMA
    /// failed may need one.
    pub(crate) fn get_id(&self, data: u64) -> Result<bool> {
        // 4.1.4.3.2: the device is reset once device_status reads 0, which
        // may be after DMA it has in flight is done.
        self.set_status(0);
        until("the device to reset", || self.status() == 0)?;
        let driver = VIRTIO_CONFIG_S_ACKNOWLEDGE | VIRTIO_CONFIG_S_DRIVER;
        self.set_status(driver);
        for sel in 0..2 {
            self.set_common(DRIVER_FEATURE_SELECT, sel);
            self.set_common(DRIVER_FEATURE, REQUIRED >> (32 * sel) & 0xffff_ffff);
        }
        let ready = driver | VIRTIO_CONFIG_S_FEATURES_OK;
        self.set_status(ready);
        ensure!(self.status() == ready, "features refused");

        self.ring.zero();
        self.ring.write(HEADER, &VIRTIO_BLK_T_GET_ID.to_le_bytes());
        let chain = [
            (self.at + HEADER as u64, 16, 0),
            (data, VIRTIO_BLK_ID_BYTES, VRING_DESC_F_WRITE),
            (self.at + STATUS as u64, 1, VRING_DESC_F_WRITE),
        ];
        for (i, (addr, len, flags)) in (0_u16..).zip(chain) {
            let next = if usize::from(i) + 1 < chain.len() {
                VRING_DESC_F_NEXT
            } else {
                0
            };
            let desc = ring::descriptor(addr, len, (flags | next) as u16, i + 1);
            self.ring.write(ring::desc(0, i) as usize, &desc);
        }
        // The available ring's first entry, head 0, is already in place.
        let avail_idx = AVAIL + ring::IDX as usize;
        self.ring.write(avail_idx, &1_u16.to_le_bytes());

        self.set_common(QUEUE_SELECT, 0);
        self.set_common(QUEUE_SIZE, QSIZE.into());
        self.set_common(QUEUE_MSIX_VECTOR, NO_VECTOR.into());
        self.set_common(QUEUE_DESC, self.at);
        self.set_common(QUEUE_DRIVER, self.at + AVAIL as u64);
        self.set_common(QUEUE_DEVICE, self.at + USED as u64);
        self.set_common(QUEUE_ENABLE, 1);
        self.set_status(ready | VIRTIO_CONFIG_S_DRIVER_OK);
        fence(Ordering::SeqCst);
        let (bar, at, multiplier) = self.notify;
        let off = self.common(QUEUE_NOTIFY_OFF);
        self.regs
            .region_write(bar.into(), &0_u16.to_le_bytes(), at + off * multiplier);

        let mut done = false;
        for _ in 0..100 {
            done = self.ring.read(USED + ring::IDX as usize, 2) == [1, 0];
            if done || self.status() & VIRTIO_CONFIG_S_NEEDS_RESET != 0 {
                break;
            }
            sleep(Duration::from_millis(10));
        }
        self.set_status(0);
        Ok(done)
    }
}
