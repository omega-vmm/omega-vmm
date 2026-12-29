//! A PCI function bound to vfio-pci, as a guest gets it: alone in an
//! iommufd I/O address space, and without its VFs.
//!
//! [`vfio_ioctls`] does the VFIO and iommufd work. This adds what a VMM
//! or device server needs beyond it: configuration space without the
//! SR-IOV capabilities, DMA mappings of memory shared as a file, and
//! interrupts signalled on eventfds it does not own.

#![cfg(target_os = "linux")]
#![deny(missing_docs)]

mod caps;

use iommufd_ioctls::IommuFd;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};
use vfio_bindings::bindings::vfio::VFIO_PCI_CONFIG_REGION_INDEX as CONFIG;
use vfio_ioctls::VfioIommufd;
pub use vfio_ioctls::{DmaMapFlags, VfioDevice, VfioError};
use vmm_sys_util::eventfd::EventFd;

/// What failed, and why.
#[derive(Debug)]
#[non_exhaustive]
pub enum FunctionError {
    /// A VFIO or iommufd operation failed.
    Vfio(VfioError),
    /// Opening `/dev/iommu` failed.
    Iommufd(iommufd_ioctls::IommufdError),
    /// Mapping a file into this process, or duplicating an eventfd, failed.
    Io(io::Error),
}

impl fmt::Display for FunctionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vfio(e) => e.fmt(f),
            Self::Iommufd(e) => e.fmt(f),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for FunctionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Vfio(e) => Some(e),
            Self::Iommufd(e) => Some(e),
            Self::Io(e) => Some(e),
        }
    }
}

impl From<VfioError> for FunctionError {
    fn from(e: VfioError) -> Self {
        Self::Vfio(e)
    }
}

impl From<io::Error> for FunctionError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// The result of this crate's operations.
pub type Result<T> = std::result::Result<T, FunctionError>;

/// A PCI function, alone in an I/O address space of its own, and without
/// its VFs: configuration space skips its SR-IOV and VF Resizable BAR
/// capabilities.
pub struct Function {
    device: VfioDevice,
    iommufd: Arc<VfioIommufd>,
    /// The extended capability headers that skip the hidden capabilities.
    headers: BTreeMap<u16, u32>,
    /// What `map_file` mapped into this process, by IOVA.
    mmaps: Mutex<BTreeMap<u64, Mmap>>,
}

impl fmt::Debug for Function {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Function")
            .field("ioas", &self.iommufd.ioas().id())
            .finish_non_exhaustive()
    }
}

impl Function {
    /// Opens the function at sysfs path `sysfs`, such as
    /// `/sys/bus/pci/devices/0000:01:00.0`, with its DMA in a new, empty
    /// address space.
    pub fn open(sysfs: &Path) -> Result<Self> {
        let iommufd = Arc::new(IommuFd::new().map_err(FunctionError::Iommufd)?);
        let iommufd = Arc::new(VfioIommufd::new(iommufd, None, None)?);
        let device = VfioDevice::new(sysfs, Arc::<VfioIommufd>::clone(&iommufd), true)?;
        let mut config = [0; 4096];
        device.region_read(CONFIG, &mut config, 0);
        let headers = caps::unlinked(|reg| {
            let at = usize::from(reg);
            u32::from_le_bytes(config[at..at + 4].try_into().unwrap())
        });
        Ok(Self {
            device,
            iommufd,
            headers,
            mmaps: Mutex::default(),
        })
    }

    /// The function's VFIO device.
    pub const fn device(&self) -> &VfioDevice {
        &self.device
    }

    /// Reads configuration space at `offset`.
    pub fn read_config(&self, offset: u64, data: &mut [u8]) {
        self.device.region_read(CONFIG, data, offset);
        caps::overlay(&self.headers, offset, data);
    }

    /// The DW of configuration space at `reg`.
    pub fn config_u32(&self, reg: u16) -> u32 {
        let mut b = [0; 4];
        self.read_config(u64::from(reg), &mut b);
        u32::from_le_bytes(b)
    }

    /// Signals interrupt `n` of `index`, as `VFIO_PCI_*_IRQ_INDEX` numbers
    /// them, on eventfd `fds[n]`; none disables them.
    pub fn set_irqs(&self, index: u32, fds: &[BorrowedFd<'_>]) -> Result<()> {
        if fds.is_empty() {
            return Ok(self.device.disable_irq(index)?);
        }
        let fds = fds
            .iter()
            .map(|fd| {
                let fd = fd.try_clone_to_owned()?;
                // SAFETY: a new descriptor for the caller's eventfd, which
                // the `EventFd` owns.
                Ok(unsafe { EventFd::from_raw_fd(fd.into_raw_fd()) })
            })
            .collect::<io::Result<Vec<_>>>()?;
        Ok(self.device.enable_irq(index, fds.iter().collect())?)
    }

    /// Maps `len` bytes of `file` from `offset` to `iova`, sharing them
    /// with whoever else maps the file.
    pub fn map_file(
        &self,
        iova: u64,
        file: &File,
        offset: u64,
        len: u64,
        flags: DmaMapFlags,
    ) -> Result<()> {
        let mmap = Mmap::new(file, offset, len, flags)?;
        // SAFETY: the file stays mapped, as shared memory, until `unmap`
        // takes it out of `mmaps`.
        unsafe {
            self.iommufd
                .vfio_dma_map_with_flags(iova, mmap.len, mmap.addr.as_ptr(), flags)
        }?;
        self.mmaps.lock().unwrap().insert(iova, mmap);
        Ok(())
    }

    /// Unmaps `iova..iova + len`, which must cover whole mappings.
    pub fn unmap(&self, iova: u64, len: u64) -> Result<()> {
        let size = usize::try_from(len).map_err(io::Error::other)?;
        self.iommufd.vfio_dma_unmap(iova, size)?;
        let end = iova.saturating_add(len);
        let mut mmaps = self.mmaps.lock().unwrap();
        mmaps.retain(|&at, _| !(iova..end).contains(&at));
        Ok(())
    }
}

/// A shared mapping of part of a file.
#[derive(Debug)]
struct Mmap {
    addr: NonNull<u8>,
    len: usize,
}

// SAFETY: the mapping is only an address range; nothing aliases it as a
// Rust reference.
unsafe impl Send for Mmap {}

impl Mmap {
    fn new(file: &File, offset: u64, len: u64, flags: DmaMapFlags) -> io::Result<Self> {
        let prot = if flags.contains(DmaMapFlags::WRITE) {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_READ
        };
        let len = usize::try_from(len).map_err(io::Error::other)?;
        let offset = libc::off_t::try_from(offset).map_err(io::Error::other)?;
        // SAFETY: a new shared mapping, at an address the kernel chooses,
        // of a file that the mapping keeps open.
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                prot,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                offset,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let addr = NonNull::new(addr.cast()).ok_or_else(|| io::Error::other("mmap at 0"))?;
        Ok(Self { addr, len })
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        // SAFETY: the mapping `new` made, which nothing uses any more.
        unsafe { libc::munmap(self.addr.as_ptr().cast(), self.len) };
    }
}
