//! Peer-to-peer DMA: a disk that reaches the Controller Memory Buffer (CMB)
//! of another device, an `NVMe` controller. The CPU looks at what is there.

use crate::check::{ok, until};
use crate::mem::{PAGE, Pages};
use crate::pci;
use crate::sys::{names, set_attr};
use crate::virtio_blk::{Blk, DATA, RING, Regs};
use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use pci_spec::{BAR0, CMD_MEM, COMMAND};
use pci_testing::pattern;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vfio_bindings::bindings::vfio::VFIO_PCI_CONFIG_REGION_INDEX as CONFIG;
use vfio_ioctls::{VfioContainer, VfioDevice, VfioOps};
use virtio_bindings::virtio_blk::VIRTIO_BLK_ID_BYTES;
use virtio_bindings::virtio_ids::VIRTIO_ID_BLOCK;

/// The BAR that ohm's controller has its CMB in, all of it.
const CMB_BAR: u16 = 2;

/// The disk of the `NVMe` controller at `bdf` reads into and writes from the
/// CMB of the one at `peer`, which Linux gives as p2pmem.
pub fn p2pmem(bdf: &str, peer: &str) -> Result<()> {
    const PAGES: usize = 8;
    let mut disk = None;
    until("the disk", || {
        disk = namespace(bdf);
        disk.is_some()
    })?;
    let provider = pci::at(peer).join("p2pmem/allocate");
    until("p2pmem", || provider.exists())?;
    let open = |path: &Path, flags| {
        let mut options = OpenOptions::new();
        let file = options
            .read(true)
            .write(true)
            .custom_flags(flags)
            .open(path);
        file.with_context(|| path.display().to_string())
    };
    let disk = open(&disk.unwrap_or_default(), libc::O_DIRECT)?;
    let mut peer = Pages::of(&open(&provider, 0)?, PAGES)?;
    let mut ram = Pages::new(PAGES)?;
    let len = PAGES * PAGE;

    let data = pattern(21, len);
    ram.write(0, &data);
    disk.write_all_at(ram.io_buf(), 0).context("write")?;
    peer.zero();
    disk.read_exact_at(peer.io_buf(), 0)
        .context("read into the peer")?;
    ensure!(peer.read(0, len) == data, "the peer has other data");
    ok(format_args!("{bdf} read into its peer's memory"));

    let data = pattern(22, len);
    peer.write(0, &data);
    disk.write_all_at(peer.io_buf(), len as u64)
        .context("write from the peer")?;
    disk.read_exact_at(ram.io_buf(), len as u64)
        .context("read")?;
    ensure!(ram.read(0, len) == data, "the disk has other data");
    ok(format_args!("{bdf} wrote from its peer's memory"));
    Ok(())
}

/// The block device of the controller at `bdf`.
fn namespace(bdf: &str) -> Option<PathBuf> {
    let dir = pci::at(bdf).join("nvme");
    let ctrl = names(&dir).into_iter().next()?;
    let mut disks = names(&dir.join(ctrl)).into_iter();
    disks.find_map(|n| {
        let dev = Path::new("/dev").join(&n);
        (n.starts_with("nvme") && dev.exists()).then_some(dev)
    })
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum Want {
    /// The disk reaches the CMB, but not while its memory is off, or where the
    /// IOMMU, if there is one, does not map it. Then waits for /tmp/gone, once
    /// the controller has left, and has the disk write to where it was.
    ReachedUntilGone,
    /// The CMB is as `ReachedUntilGone` left it.
    Intact,
    /// The disk does not reach the CMB.
    Unreached,
}

pub fn peer_dma(peer: &str, want: Want) -> Result<()> {
    let peer = Peer::new(peer)?;
    if matches!(want, Want::Intact) {
        return peer.check_intact("once it left");
    }
    let dev = pci::virtio(VIRTIO_ID_BLOCK)?;
    let ring = Pages::new(1)?;
    let iommu = dev.join("iommu_group").exists();
    if !iommu {
        pci::rebind(&dev, Some("none"))?;
        set_attr(&dev, "enable", "1")?;
        let regs = Sysfs::new(&dev)?;
        let blk = Blk::new(&regs, &ring, ring.phys()?)?;
        return peer.reach(&blk, peer.at, want);
    }

    let params = Path::new("/sys/module/vfio_iommu_type1/parameters");
    set_attr(params, "allow_unsafe_interrupts", "1")?;
    pci::rebind(&dev, Some("vfio-pci"))?;
    // iommufd maps no device's memory by its address here.
    let space = Arc::new(VfioContainer::new(None)?);
    let vfio = VfioDevice::new(&dev, Arc::<VfioContainer>::clone(&space), true)?;
    ring.map_in(&*space, RING)?;
    let blk = Blk::new(&vfio, &ring, RING)?;
    if !matches!(want, Want::Unreached) {
        peer.reset();
        blk.get_id(DATA)?;
        peer.check_intact("before it is mapped")?;
        blk.get_id(peer.at)?;
        peer.check_intact("at its physical address")?;
        peer.cmb.map_in(&*space, DATA)?;
        ensure!(blk.get_id(DATA)?, "no reply to GET_ID");
        peer.check_reached()?;
        VfioOps::vfio_dma_unmap(&*space, DATA, PAGE)?;
        peer.reset();
        blk.get_id(DATA)?;
        peer.check_intact("once unmapped")?;
    }
    peer.cmb.map_in(&*space, DATA)?;
    peer.reach(&blk, DATA, want)
}

/// The controller with a CMB.
struct Peer {
    dev: PathBuf,
    /// The CMB's first page, and where that is in guest physical memory.
    cmb: Pages,
    at: u64,
}

impl Peer {
    fn new(bdf: &str) -> Result<Self> {
        let dev = pci::at(bdf);
        until("the controller", || dev.exists())?;
        pci::rebind(&dev, Some("none"))?;
        set_attr(&dev, "enable", "1")?;
        command(&dev, true)?;
        let config = fs::read(dev.join("config"))?;
        let reg = BAR0 + 4 * CMB_BAR;
        let [low, high] = [reg, reg + 4].map(|r| u64::from(pci::config_dw(&config, r)));
        let at = high << 32 | low & !0xf;
        let cmb = bar(&dev, CMB_BAR)?;
        Ok(Self { dev, cmb, at })
    }

    fn reset(&self) {
        self.cmb.write(0, &intact());
    }

    fn check_intact(&self, when: &str) -> Result<()> {
        ensure!(
            self.cmb.read(0, PAGE) == intact(),
            "the disk reached the CMB {when}"
        );
        ok(format_args!("the CMB is out of reach {when}"));
        Ok(())
    }

    /// The serial number and the zeros after it are there, and only they.
    fn check_reached(&self) -> Result<()> {
        let (got, was) = (self.cmb.read(0, PAGE), intact());
        let id = VIRTIO_BLK_ID_BYTES as usize;
        ensure!(
            got[..4] == *b"0001",
            "not the serial number: {:x?}",
            &got[..id]
        );
        ensure!(got[id..] == was[id..], "the disk wrote past its buffer");
        ok("the disk reached the CMB");
        Ok(())
    }

    /// Has the disk write to `addr`, which should be the CMB.
    fn reach(&self, blk: &Blk<'_>, addr: u64, want: Want) -> Result<()> {
        self.reset();
        if matches!(want, Want::Unreached) {
            blk.get_id(addr)?;
            return self.check_intact("on this host");
        }
        ensure!(blk.get_id(addr)?, "no reply to GET_ID");
        self.check_reached()?;

        self.reset();
        command(&self.dev, false)?;
        blk.get_id(addr)?;
        command(&self.dev, true)?;
        self.check_intact("while its memory is off")?;
        ensure!(blk.get_id(addr)?, "no reply to GET_ID");
        self.check_reached()?;

        self.reset();
        fs::write("/tmp/waits", "")?;
        // Its directory goes before its slot is off.
        until("the controller to leave", || {
            Path::new("/tmp/gone").exists()
        })?;
        blk.get_id(addr)?;
        ok("wrote to where the CMB was");
        Ok(())
    }
}

fn intact() -> Vec<u8> {
    pattern(23, PAGE)
}

/// Turns the memory of `dev` on or off.
fn command(dev: &Path, on: bool) -> Result<()> {
    let path = dev.join("config");
    let config = OpenOptions::new().read(true).write(true).open(path)?;
    let mut command = [0; 2];
    config.read_exact_at(&mut command, COMMAND.into())?;
    let mem = CMD_MEM as u16;
    let was = u16::from_le_bytes(command) & !mem;
    let command = if on { was | mem } else { was };
    config.write_all_at(&command.to_le_bytes(), COMMAND.into())?;
    Ok(())
}

/// The first page of a BAR of `dev`.
fn bar(dev: &Path, index: u16) -> Result<Pages> {
    let path = dev.join(format!("resource{index}"));
    let file = OpenOptions::new().read(true).write(true).open(&path);
    Pages::of(&file.with_context(|| path.display().to_string())?, 1)
}

/// Reads or writes registers, as wide as `data`, 1, 2, 4 or 8 bytes.
fn access(regs: &Pages, at: usize, data: &mut [u8], write: bool) {
    macro_rules! as_type {
        ($t:ty) => {{
            let p = std::ptr::with_exposed_provenance_mut::<$t>(regs.addr() as usize + at);
            let bytes: &mut [u8; size_of::<$t>()] = data.try_into().unwrap();
            assert!((at + bytes.len()) as u64 <= regs.size() && p.is_aligned());
            // SAFETY: aligned and within the mapping, which `regs` keeps.
            unsafe {
                if write {
                    p.write_volatile(<$t>::from_le_bytes(*bytes));
                } else {
                    *bytes = p.read_volatile().to_le_bytes();
                }
            }
        }};
    }
    match data.len() {
        1 => as_type!(u8),
        2 => as_type!(u16),
        4 => as_type!(u32),
        8 => as_type!(u64),
        n => panic!("{n} bytes wide"),
    }
}

/// The registers of a function without an IOMMU, or a driver.
struct Sysfs {
    dev: PathBuf,
    config: File,
}

impl Sysfs {
    fn new(dev: &Path) -> Result<Self> {
        let config = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dev.join("config"))?;
        Ok(Self {
            dev: dev.to_owned(),
            config,
        })
    }

    fn bar(&self, index: u32, at: u64) -> (Pages, usize) {
        let path = self.dev.join(format!("resource{index}"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let pages = at as usize / PAGE + 1;
        (Pages::of(&file, pages).unwrap(), at as usize)
    }
}

impl Regs for Sysfs {
    fn region_read(&self, index: u32, data: &mut [u8], at: u64) {
        if index == CONFIG {
            return self.config.read_exact_at(data, at).unwrap();
        }
        let (bar, at) = self.bar(index, at);
        access(&bar, at, data, false);
    }

    fn region_write(&self, index: u32, data: &[u8], at: u64) {
        if index == CONFIG {
            return self.config.write_all_at(data, at).unwrap();
        }
        let (bar, at) = self.bar(index, at);
        access(&bar, at, &mut data.to_vec(), true);
    }
}
