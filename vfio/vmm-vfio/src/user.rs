use anyhow::{Result, anyhow};
use log::warn;
use std::error::Error;
use std::fmt;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::time::{Duration, Instant};
use vfio_bindings::bindings::vfio::{
    VFIO_IRQ_SET_ACTION_TRIGGER, VFIO_IRQ_SET_DATA_EVENTFD, VFIO_IRQ_SET_DATA_NONE,
    VFIO_PCI_CONFIG_REGION_INDEX, VFIO_PCI_MSIX_IRQ_INDEX,
};
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

const CONFIG: u32 = VFIO_PCI_CONFIG_REGION_INDEX;
/// How long a device server may take to start listening.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// A vfio-user device, as a function needs it.
pub(crate) trait Vfio: Send + fmt::Debug {
    /// Size of region `index`; 0 if the device has none.
    fn region_size(&self, index: u32) -> u64;
    fn read(&mut self, index: u32, off: u64, data: &mut [u8]) -> io::Result<()>;
    fn write(&mut self, index: u32, off: u64, data: &[u8]) -> io::Result<()>;
    /// Signals MSI-X vector `n` on `fds[n]`; none to stop.
    fn set_msix(&mut self, fds: &[RawFd]) -> io::Result<()>;
    fn reset(&mut self) -> io::Result<()>;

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

pub(crate) struct Client(vfio_user::Client);

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("vfio_user::Client")
    }
}

impl Client {
    /// Connects, waiting a while for a server that is still starting, and
    /// lets the device reach all of guest RAM by DMA.
    pub(crate) fn connect(socket: &Path, mem: &GuestMemoryMmap) -> Result<Self> {
        let failed = |e: vfio_user::Error| {
            let why = e
                .source()
                .map_or_else(|| e.to_string(), ToString::to_string);
            anyhow!("{}: {why}", socket.display())
        };
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut c = loop {
            match vfio_user::Client::new(socket) {
                Err(vfio_user::Error::Connect(e))
                    if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused)
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                c => break c.map_err(failed)?,
            }
        };
        for r in mem.iter() {
            let file = r.file_offset().expect("guest RAM is a file");
            let addr = r.start_addr().0;
            c.dma_map(file.start(), addr, r.len(), file.file().as_raw_fd())
                .map_err(failed)?;
        }
        Ok(Self(c))
    }
}

impl Vfio for Client {
    fn region_size(&self, index: u32) -> u64 {
        self.0.region(index).map_or(0, |r| r.size)
    }

    fn read(&mut self, index: u32, off: u64, data: &mut [u8]) -> io::Result<()> {
        self.0
            .region_read(index, off, data)
            .map_err(io::Error::other)
    }

    fn write(&mut self, index: u32, off: u64, data: &[u8]) -> io::Result<()> {
        self.0
            .region_write(index, off, data)
            .map_err(io::Error::other)
    }

    fn set_msix(&mut self, fds: &[RawFd]) -> io::Result<()> {
        let data = if fds.is_empty() {
            VFIO_IRQ_SET_DATA_NONE
        } else {
            VFIO_IRQ_SET_DATA_EVENTFD
        };
        let flags = data | VFIO_IRQ_SET_ACTION_TRIGGER;
        let n = fds.len() as u32;
        self.0
            .set_irqs(VFIO_PCI_MSIX_IRQ_INDEX, flags, 0, n, fds)
            .map_err(io::Error::other)
    }

    fn reset(&mut self) -> io::Result<()> {
        self.0.reset().map_err(io::Error::other)
    }
}
