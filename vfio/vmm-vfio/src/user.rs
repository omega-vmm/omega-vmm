use anyhow::{Result, anyhow};
use log::warn;
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vfio_bindings::bindings::vfio::{
    VFIO_IRQ_SET_ACTION_TRIGGER, VFIO_IRQ_SET_DATA_EVENTFD, VFIO_IRQ_SET_DATA_NONE,
    VFIO_PCI_CONFIG_REGION_INDEX, VFIO_PCI_MSIX_IRQ_INDEX,
};
use vfio_user::DmaMapFlags;
use vm_memory::Permissions;
use vmm_pci::dma::{Mapper, Mapping};

const CONFIG: u32 = VFIO_PCI_CONFIG_REGION_INDEX;
/// How long a device server may take to start listening.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// A vfio-user device, as a function needs it.
pub trait Vfio: Send + fmt::Debug {
    /// Size of region `index`; 0 if the device has none.
    fn region_size(&self, index: u32) -> u64;
    fn read(&mut self, index: u32, off: u64, data: &mut [u8]) -> io::Result<()>;
    fn write(&mut self, index: u32, off: u64, data: &[u8]) -> io::Result<()>;
    /// Signals MSI-X vector `n` on `fds[n]`; none to stop.
    fn set_msix(&mut self, fds: &[RawFd]) -> io::Result<()>;
    fn reset(&mut self) -> io::Result<()>;
    /// Tells the device of each mapping its DMA may use.
    fn mapper(&self) -> Box<dyn Mapper>;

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

/// One connection, which the function and its DMA mappings share.
#[derive(Clone)]
pub struct Client(Arc<Mutex<vfio_user::Client>>);

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("vfio_user::Client")
    }
}

impl Client {
    /// Connects, waiting a while for a server that is still starting.
    pub fn connect(socket: &Path) -> Result<Self> {
        let failed = |e: vfio_user::Error| {
            let why = e
                .source()
                .map_or_else(|| e.to_string(), ToString::to_string);
            anyhow!("{}: {why}", socket.display())
        };
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let c = loop {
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
        Ok(Self(Arc::new(Mutex::new(c))))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, vfio_user::Client> {
        self.0.lock().unwrap()
    }
}

impl Vfio for Client {
    fn region_size(&self, index: u32) -> u64 {
        self.lock().region(index).map_or(0, |r| r.size)
    }

    fn read(&mut self, index: u32, off: u64, data: &mut [u8]) -> io::Result<()> {
        self.lock()
            .region_read(index, off, data)
            .map_err(io::Error::other)
    }

    fn write(&mut self, index: u32, off: u64, data: &[u8]) -> io::Result<()> {
        self.lock()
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
        self.lock()
            .set_irqs(VFIO_PCI_MSIX_IRQ_INDEX, flags, 0, n, fds)
            .map_err(io::Error::other)
    }

    fn reset(&mut self) -> io::Result<()> {
        self.lock().reset().map_err(io::Error::other)
    }

    fn mapper(&self) -> Box<dyn Mapper> {
        Box::new(self.clone())
    }
}

impl Mapper for Client {
    fn map(&mut self, m: &Mapping, file: &File, offset: u64) -> io::Result<()> {
        let flags = match m.perm {
            Permissions::Read => DmaMapFlags::READ,
            Permissions::Write => DmaMapFlags::WRITE,
            Permissions::No | Permissions::ReadWrite => DmaMapFlags::READ_WRITE,
        };
        let fd = file.as_raw_fd();
        self.lock()
            .dma_map_with_flags(offset, m.iova, m.len, fd, flags)
            .map_err(io::Error::other)
    }

    fn unmap(&mut self, iova: u64, len: u64) -> io::Result<()> {
        self.lock().dma_unmap(iova, len).map_err(io::Error::other)
    }
}
