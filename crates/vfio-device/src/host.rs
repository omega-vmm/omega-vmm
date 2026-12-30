use crate::{DmaBuf, Vfio, caps, dma_buf};
use iommufd_bindings::{
    iommu_ioas_map_file, iommufd_ioas_map_flags_IOMMU_IOAS_MAP_FIXED_IOVA as FIXED_IOVA,
    iommufd_ioas_map_flags_IOMMU_IOAS_MAP_READABLE as READABLE,
    iommufd_ioas_map_flags_IOMMU_IOAS_MAP_WRITEABLE as WRITEABLE,
};
use iommufd_ioctls::IommuFd;
use log::warn;
use pci::dma::{Mapper, Mapping};
use pci_spec as spec;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;
use vfio_bindings::bindings::vfio::{
    VFIO_IRQ_SET_ACTION_TRIGGER, VFIO_IRQ_SET_DATA_EVENTFD, VFIO_PCI_CONFIG_REGION_INDEX as CONFIG,
    vfio_irq_set,
};
use vfio_ioctls::{DmaMapFlags, VfioDevice, VfioIommufd};
use vm_memory::{FileOffset, MmapRegion, Permissions};
use vmm_sys_util::ioctl::ioctl_with_ptr;

/// `_IO` of VFIO's requests 10 and 11, which `vfio_bindings` leaves out.
const VFIO_DEVICE_SET_IRQS: libc::c_ulong = 0x3b6e;
const VFIO_DEVICE_RESET: libc::Ioctl = 0x3b6f;

/// A function on this host, bound to vfio-pci, without its VFs.
///
/// Configuration space skips its SR-IOV and Resizable BAR capabilities.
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
        let given = as_many_as_there_are(fds, |fds| enable_irqs(&self.device, index, fds))?;
        if given < fds.len() {
            let wanted = fds.len();
            warn!("the host has {given} of {wanted} interrupts to give: the rest are lost");
        }
        Ok(())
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

/// Has `device` signal `fds`, one for each vector of interrupt `index`. If the
/// host has fewer vectors to give, none is enabled, and this is how many it
/// has; otherwise 0.
fn enable_irqs(device: &VfioDevice, index: u32, fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
    // A `vfio_irq_set`, and the descriptors after it.
    let head = size_of::<vfio_irq_set>() as u32;
    let mut set = vec![
        head + size_of_val(fds) as u32,
        VFIO_IRQ_SET_DATA_EVENTFD | VFIO_IRQ_SET_ACTION_TRIGGER,
        index,
        0,
        fds.len() as u32,
    ];
    set.extend(fds.iter().map(|fd| fd.as_raw_fd().cast_unsigned()));
    // SAFETY: the kernel reads as many bytes as the first field says, which
    // `set` has, and keeps no descriptor.
    let result = unsafe { ioctl_with_ptr(device, VFIO_DEVICE_SET_IRQS, set.as_ptr()) };
    usize::try_from(result).map_err(|_| io::Error::last_os_error())
}

/// Has `enable`, which is as `enable_irqs`, enable the most of `all` that it
/// can; how many.
fn as_many_as_there_are<T>(
    all: &[T],
    mut enable: impl FnMut(&[T]) -> io::Result<usize>,
) -> io::Result<usize> {
    let mut n = all.len();
    loop {
        match enable(&all[..n])? {
            0 => return Ok(n),
            fewer if fewer < n => n = fewer,
            _ => return Err(io::Error::other("the host enables no interrupts")),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// How many of `wanted` vectors a host enables that has as many to give
    /// as `has` says, each time it is asked.
    fn enabled(wanted: usize, has: &[usize]) -> io::Result<usize> {
        let mut has = has.iter();
        as_many_as_there_are(&vec![(); wanted], |asked| {
            let has = *has.next().unwrap();
            Ok(if asked.len() <= has { 0 } else { has })
        })
    }

    #[test]
    fn a_host_short_of_vectors_gives_what_it_has() {
        assert_eq!(enabled(8, &[8]).unwrap(), 8);
        assert_eq!(enabled(8, &[4, 4]).unwrap(), 4);
        // Another device took some in between.
        assert_eq!(enabled(8, &[4, 2, 2]).unwrap(), 2);
        let refuses = |_: &[()]| Err(io::ErrorKind::InvalidInput.into());
        assert!(as_many_as_there_are(&[(); 8], refuses).is_err());
    }
}
