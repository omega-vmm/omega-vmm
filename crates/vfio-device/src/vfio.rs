use crate::DmaBuf;
use log::warn;
use pci::dma::Mapper;
use std::fmt;
use std::io;
use std::os::fd::BorrowedFd;
use vfio_bindings::bindings::vfio::VFIO_PCI_CONFIG_REGION_INDEX as CONFIG;

/// A VFIO device, over vfio-user or on this host, as a function needs it.
pub trait Vfio: Send + fmt::Debug {
    /// Size of region `index`; 0 if the device has none.
    fn region_size(&self, index: u32) -> u64;
    fn read(&mut self, index: u32, off: u64, data: &mut [u8]) -> io::Result<()>;
    fn write(&mut self, index: u32, off: u64, data: &[u8]) -> io::Result<()>;
    /// Signals interrupt `n` of `index`, MSI or MSI-X, on `fds[n]`; none
    /// to stop.
    fn set_irqs(&mut self, index: u32, fds: &[BorrowedFd<'_>]) -> io::Result<()>;
    fn reset(&mut self) -> io::Result<()>;
    /// Tells the device of each mapping its DMA may use.
    fn mapper(&self) -> Box<dyn Mapper>;
    /// The parts of BAR `index` that the DMA of others can be given.
    fn dma_bufs(&self, _index: u32) -> Vec<DmaBuf> {
        Vec::new()
    }

    /// The DW of configuration space at `reg`; all ones if it cannot be read.
    fn config_u32(&mut self, reg: u16) -> u32 {
        let mut b = [0; 4];
        match self.read(CONFIG, u64::from(reg), &mut b) {
            Ok(()) => u32::from_le_bytes(b),
            Err(e) => {
                warn!("config read at {reg:#x}: {e}");
                !0
            }
        }
    }

    fn config_write(&mut self, off: u16, data: &[u8]) {
        if let Err(e) = self.write(CONFIG, u64::from(off), data) {
            warn!("config write at {off:#x}: {e}");
        }
    }
}
