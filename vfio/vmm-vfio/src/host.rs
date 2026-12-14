use crate::Vfio;
use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io;
use std::os::fd::BorrowedFd;
use std::path::Path;
use std::sync::Arc;
use vfio_bindings::bindings::vfio::VFIO_PCI_CONFIG_REGION_INDEX as CONFIG;
use vfio_cdev::{Access, Function};
use vm_memory::Permissions;
use vmm_pci::dma::{Mapper, Mapping};

/// A function on this host, bound to vfio-pci, without its VFs. Its DMA
/// reaches what the VMM maps into its I/O address space: all of RAM, or
/// what the guest's IOMMU maps.
#[derive(Clone, Debug)]
pub struct Host(Arc<Function>);

impl Host {
    /// Opens the function at `bdf`, DOMAIN:BUS:DEVICE.FUNCTION.
    pub fn open(bdf: &str) -> Result<Self> {
        let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
        let parts: Vec<_> = bdf.split([':', '.']).collect();
        let well_formed =
            matches!(parts[..], [d, b, s, f] if hex(d, 4) && hex(b, 2) && hex(s, 2) && hex(f, 1));
        ensure!(well_formed, "{bdf}: not DOMAIN:BUS:DEVICE.FUNCTION");
        let sysfs = Path::new("/sys/bus/pci/devices").join(bdf);
        let f = Function::open(&sysfs).with_context(|| bdf.to_owned())?;
        Ok(Self(Arc::new(f)))
    }
}

impl Vfio for Host {
    fn region_size(&self, index: u32) -> u64 {
        self.0.device().region(index).size
    }

    fn read(&mut self, index: u32, off: u64, data: &mut [u8]) -> io::Result<()> {
        let read = if index == CONFIG {
            self.0.read_config(off, data)
        } else {
            self.0.device().read(index, off, data)
        };
        read.map_err(io::Error::other)
    }

    fn write(&mut self, index: u32, off: u64, data: &[u8]) -> io::Result<()> {
        let dev = self.0.device();
        dev.write(index, off, data).map_err(io::Error::other)
    }

    fn set_irqs(&mut self, index: u32, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        let dev = self.0.device();
        dev.set_irqs(index, fds).map_err(io::Error::other)
    }

    fn reset(&mut self) -> io::Result<()> {
        if !self.0.device().reset().map_err(io::Error::other)? {
            log::warn!("the function cannot be reset alone");
        }
        Ok(())
    }

    fn mapper(&self) -> Box<dyn Mapper> {
        Box::new(self.clone())
    }
}

impl Mapper for Host {
    fn map(&mut self, m: &Mapping, file: &File, offset: u64) -> io::Result<()> {
        let access = match m.perm {
            Permissions::Read => Access::Read,
            Permissions::Write => Access::Write,
            Permissions::No | Permissions::ReadWrite => Access::ReadWrite,
        };
        let ioas = self.0.ioas();
        ioas.map_file(m.iova, file, offset, m.len, access)
            .map_err(io::Error::other)
    }

    fn unmap(&mut self, iova: u64, len: u64) -> io::Result<()> {
        self.0.ioas().unmap(iova, len).map_err(io::Error::other)
    }
}
