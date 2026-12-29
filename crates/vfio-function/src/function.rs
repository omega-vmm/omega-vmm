use crate::mmap::Mmap;
use crate::{DmaMapFlags, FunctionError, Result, VfioDevice, caps};
use iommufd_ioctls::IommuFd;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{BorrowedFd, FromRawFd, IntoRawFd};
use std::path::Path;
use std::sync::{Arc, Mutex};
use vfio_bindings::bindings::vfio::VFIO_PCI_CONFIG_REGION_INDEX as CONFIG;
use vfio_ioctls::VfioIommufd;
use vmm_sys_util::eventfd::EventFd;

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
