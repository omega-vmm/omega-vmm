use crate::{DmaBuf, Vfio, caps, dma_buf};
use iommufd_bindings::{
    iommu_ioas_map_file, iommufd_ioas_map_flags_IOMMU_IOAS_MAP_FIXED_IOVA as FIXED_IOVA,
    iommufd_ioas_map_flags_IOMMU_IOAS_MAP_READABLE as READABLE,
    iommufd_ioas_map_flags_IOMMU_IOAS_MAP_WRITEABLE as WRITEABLE,
};
use iommufd_ioctls::IommuFd;
use pci::dma::{Mapper, Mapping};
use pci_spec as spec;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;
use vfio_bindings::bindings::vfio::VFIO_PCI_CONFIG_REGION_INDEX as CONFIG;
use vfio_ioctls::{DmaMapFlags, VfioDevice, VfioIommufd};
use vm_memory::{FileOffset, MmapRegion, Permissions};
use vmm_sys_util::eventfd::EventFd;

/// `_IO` of VFIO's request 11, which `vfio_bindings` leaves out.
const VFIO_DEVICE_RESET: libc::Ioctl = 0x3b6f;

/// A function on this host, bound to vfio-pci, without its VFs.
///
/// Configuration space skips its SR-IOV and VF Resizable BAR capabilities.
/// Its DMA reaches what the VMM maps into its I/O address space: all of RAM
/// and the BARs of others like it, or what the guest's IOMMU maps of them.
pub struct Host {
    device: VfioDevice,
    /// `device`'s own, for `VfioDevice` tells of no error in using it.
    file: File,
    iommufd: Arc<VfioIommufd>,
    /// The extended capability headers that skip the hidden capabilities.
    headers: BTreeMap<u16, u32>,
}

impl fmt::Debug for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Host")
            .field("ioas", &self.iommufd.ioas().id())
            .finish_non_exhaustive()
    }
}

impl Host {
    /// Opens the function at `bdf`, DOMAIN:BUS:DEVICE.FUNCTION, with its DMA
    /// in a new, empty address space.
    pub fn open(bdf: &str) -> io::Result<Self> {
        let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
        let parts: Vec<_> = bdf.split([':', '.']).collect();
        let well_formed =
            matches!(parts[..], [d, b, s, f] if hex(d, 4) && hex(b, 2) && hex(s, 2) && hex(f, 1));
        if !well_formed {
            let e = "not DOMAIN:BUS:DEVICE.FUNCTION";
            return Err(io::Error::new(io::ErrorKind::InvalidInput, e));
        }
        let sysfs = Path::new("/sys/bus/pci/devices").join(bdf);
        let iommufd = Arc::new(IommuFd::new().map_err(io::Error::other)?);
        let iommufd = VfioIommufd::new(iommufd, None, None).map_err(io::Error::other)?;
        let iommufd = Arc::new(iommufd);
        let device = VfioDevice::new(&sysfs, Arc::<VfioIommufd>::clone(&iommufd), true)
            .map_err(io::Error::other)?;
        // SAFETY: the device keeps its descriptor open.
        let file = unsafe { BorrowedFd::borrow_raw(device.as_raw_fd()) };
        let file = File::from(file.try_clone_to_owned()?);
        let mut config = [0; 4096];
        // One that is not PCI Express has the first 256 bytes alone.
        let len = config.len().min(device.get_region_size(CONFIG) as usize);
        file.read_exact_at(&mut config[..len], device.get_region_offset(CONFIG))?;
        let headers = caps::unlinked(|reg| {
            let at = usize::from(reg);
            u32::from_le_bytes(config[at..at + 4].try_into().unwrap())
        });
        Ok(Self {
            device,
            file,
            iommufd,
            headers,
        })
    }

    /// Where in `file` the `len` bytes at `off` of region `index` are.
    fn place(&self, index: u32, off: u64, len: usize) -> io::Result<u64> {
        let end = off.checked_add(len as u64);
        if end.is_none_or(|end| end > self.device.get_region_size(index)) {
            let e = format!("region {index} has no {len} bytes at {off:#x}");
            return Err(io::Error::new(io::ErrorKind::InvalidInput, e));
        }
        Ok(self.device.get_region_offset(index) + off)
    }
}

impl Vfio for Host {
    fn region_size(&self, index: u32) -> u64 {
        self.device.get_region_size(index)
    }

    fn read(&mut self, index: u32, off: u64, data: &mut [u8]) -> io::Result<()> {
        if index == CONFIG && off >= self.region_size(CONFIG) {
            // No extended capabilities, where there is no space for any.
            data.fill(0);
            return Ok(());
        }
        let at = self.place(index, off, data.len())?;
        self.file.read_exact_at(data, at)?;
        if index == CONFIG {
            caps::overlay(&self.headers, off, data);
        }
        Ok(())
    }

    fn write(&mut self, index: u32, off: u64, data: &[u8]) -> io::Result<()> {
        let at = self.place(index, off, data.len())?;
        self.file.write_all_at(data, at)
    }

    fn set_irqs(&mut self, index: u32, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        if fds.is_empty() {
            return self.device.disable_irq(index).map_err(io::Error::other);
        }
        let fds = (fds.iter())
            .map(|fd| {
                let fd = fd.try_clone_to_owned()?;
                // SAFETY: a new descriptor for the caller's eventfd, which
                // the `EventFd` owns.
                Ok(unsafe { EventFd::from_raw_fd(fd.into_raw_fd()) })
            })
            .collect::<io::Result<Vec<_>>>()?;
        (self.device.enable_irq(index, fds.iter().collect())).map_err(io::Error::other)
    }

    /// Its DMA stops first: not every function can be reset, and Linux gives
    /// one that can its Command register back.
    fn reset(&mut self) -> io::Result<()> {
        let stopped = self.write(CONFIG, spec::COMMAND.into(), &[0; 2]);
        // SAFETY: the request takes no argument.
        let reset = unsafe { libc::ioctl(self.file.as_raw_fd(), VFIO_DEVICE_RESET) };
        if reset < 0 {
            return Err(io::Error::last_os_error());
        }
        stopped
    }

    fn mapper(&self) -> Box<dyn Mapper> {
        Box::new(Dma {
            iommufd: Arc::clone(&self.iommufd),
            mmaps: BTreeMap::new(),
        })
    }

    fn dma_bufs(&self, index: u32) -> Vec<DmaBuf> {
        dma_buf::export(&self.device, index)
    }
}

/// A function's I/O address space.
struct Dma {
    iommufd: Arc<VfioIommufd>,
    /// What it maps, as this process maps it, by IOVA.
    mmaps: BTreeMap<u64, MmapRegion>,
}

impl fmt::Debug for Dma {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dma")
            .field("mmaps", &self.mmaps)
            .finish_non_exhaustive()
    }
}

impl Mapper for Dma {
    fn map(&mut self, m: &Mapping, at: FileOffset) -> io::Result<()> {
        let (read, write) = (DmaMapFlags::READ, DmaMapFlags::WRITE);
        let (flags, prot) = match m.perm {
            Permissions::Read => (read, libc::PROT_READ),
            Permissions::Write => (write, libc::PROT_READ | libc::PROT_WRITE),
            Permissions::ReadWrite => (read | write, libc::PROT_READ | libc::PROT_WRITE),
            Permissions::No => return Ok(()),
        };
        let len = usize::try_from(m.len).map_err(io::Error::other)?;
        let mmap =
            MmapRegion::build(Some(at), len, prot, libc::MAP_SHARED).map_err(io::Error::other)?;
        // SAFETY: the file stays mapped, as shared memory, until `unmap`
        // takes it out of `mmaps`.
        unsafe {
            self.iommufd
                .vfio_dma_map_with_flags(m.iova, len, mmap.as_ptr(), flags)
        }
        .map_err(io::Error::other)?;
        self.mmaps.insert(m.iova, mmap);
        Ok(())
    }

    fn unmap(&mut self, iova: u64, len: u64) -> io::Result<()> {
        let size = usize::try_from(len).map_err(io::Error::other)?;
        (self.iommufd.vfio_dma_unmap(iova, size)).map_err(io::Error::other)?;
        let end = iova.saturating_add(len);
        self.mmaps.retain(|at, _| !(iova..end).contains(at));
        Ok(())
    }

    fn maps_bars(&self) -> bool {
        true
    }

    /// The kernel takes the memory away again, for good, when the device it
    /// is of is reset, turns its memory off or is closed; `unmap` is still to
    /// follow.
    fn map_bar(&mut self, m: &Mapping, dma_buf: &File, offset: u64) -> io::Result<()> {
        let access = match m.perm {
            Permissions::Read => READABLE,
            Permissions::Write => WRITEABLE,
            Permissions::ReadWrite => READABLE | WRITEABLE,
            Permissions::No => return Ok(()),
        };
        let map = iommu_ioas_map_file {
            size: size_of::<iommu_ioas_map_file>() as u32,
            flags: FIXED_IOVA | access,
            ioas_id: self.iommufd.ioas().id(),
            fd: dma_buf.as_raw_fd(),
            start: offset,
            length: m.len,
            iova: m.iova,
        };
        (self.iommufd.iommufd().map_iommu_ioas_file(&map)).map_err(io::Error::other)
    }
}
