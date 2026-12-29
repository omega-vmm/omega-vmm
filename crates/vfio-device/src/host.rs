use crate::Vfio;
use pci_fabric::dma::{Mapper, Mapping};
use std::fs::File;
use std::io;
use std::os::fd::BorrowedFd;
use std::path::Path;
use std::sync::Arc;
use vfio_bindings::bindings::vfio::VFIO_PCI_CONFIG_REGION_INDEX as CONFIG;
use vfio_function::{DmaMapFlags, Function, FunctionError};
use vm_memory::Permissions;

/// A function on this host, bound to vfio-pci, without its VFs. Its DMA
/// reaches what the VMM maps into its I/O address space: all of RAM, or
/// what the guest's IOMMU maps.
#[derive(Clone, Debug)]
pub struct Host(Arc<Function>);

impl Host {
    /// Opens the function at `bdf`, DOMAIN:BUS:DEVICE.FUNCTION.
    pub fn open(bdf: &str) -> Result<Self, FunctionError> {
        let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
        let parts: Vec<_> = bdf.split([':', '.']).collect();
        let well_formed =
            matches!(parts[..], [d, b, s, f] if hex(d, 4) && hex(b, 2) && hex(s, 2) && hex(f, 1));
        if !well_formed {
            let e = "not DOMAIN:BUS:DEVICE.FUNCTION";
            return Err(io::Error::new(io::ErrorKind::InvalidInput, e).into());
        }
        let sysfs = Path::new("/sys/bus/pci/devices").join(bdf);
        let f = Function::open(&sysfs)?;
        Ok(Self(Arc::new(f)))
    }
}

impl Vfio for Host {
    fn region_size(&self, index: u32) -> u64 {
        self.0.device().get_region_size(index)
    }

    fn read(&mut self, index: u32, off: u64, data: &mut [u8]) -> io::Result<()> {
        if index == CONFIG {
            self.0.read_config(off, data);
        } else {
            self.0.device().region_read(index, data, off);
        }
        Ok(())
    }

    fn write(&mut self, index: u32, off: u64, data: &[u8]) -> io::Result<()> {
        self.0.device().region_write(index, data, off);
        Ok(())
    }

    fn set_irqs(&mut self, index: u32, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        self.0.set_irqs(index, fds).map_err(io::Error::other)
    }

    fn reset(&mut self) -> io::Result<()> {
        self.0.device().reset();
        Ok(())
    }

    fn mapper(&self) -> Box<dyn Mapper> {
        Box::new(self.clone())
    }
}

impl Mapper for Host {
    fn map(&mut self, m: &Mapping, file: &File, offset: u64) -> io::Result<()> {
        let flags = match m.perm {
            Permissions::Read => DmaMapFlags::READ,
            Permissions::Write => DmaMapFlags::WRITE,
            Permissions::No | Permissions::ReadWrite => DmaMapFlags::READ | DmaMapFlags::WRITE,
        };
        (self.0.map_file(m.iova, file, offset, m.len, flags)).map_err(io::Error::other)
    }

    fn unmap(&mut self, iova: u64, len: u64) -> io::Result<()> {
        self.0.unmap(iova, len).map_err(io::Error::other)
    }
}
