use crate::Vfio;
use pci::dma::{Mapper, Mapping};
use std::error::Error;
use std::fmt;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vfio_bindings::bindings::vfio::{
    VFIO_IRQ_SET_ACTION_TRIGGER, VFIO_IRQ_SET_DATA_EVENTFD, VFIO_IRQ_SET_DATA_NONE,
};
use vfio_user::DmaMapFlags;
use vm_memory::{FileOffset, Permissions};

/// How long a device server may take to start listening.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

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
    pub fn connect(socket: &Path) -> io::Result<Self> {
        let failed = |e: vfio_user::Error| {
            let why = e
                .source()
                .map_or_else(|| e.to_string(), ToString::to_string);
            io::Error::other(format!("{}: {why}", socket.display()))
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

    fn set_irqs(&mut self, index: u32, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        let fds: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
        let data = if fds.is_empty() {
            VFIO_IRQ_SET_DATA_NONE
        } else {
            VFIO_IRQ_SET_DATA_EVENTFD
        };
        let flags = data | VFIO_IRQ_SET_ACTION_TRIGGER;
        let n = fds.len() as u32;
        self.lock()
            .set_irqs(index, flags, 0, n, &fds)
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
    fn map(&mut self, m: &Mapping, at: FileOffset) -> io::Result<()> {
        let flags = match m.perm {
            Permissions::Read => DmaMapFlags::READ,
            Permissions::Write => DmaMapFlags::WRITE,
            Permissions::ReadWrite => DmaMapFlags::READ_WRITE,
            Permissions::No => return Ok(()),
        };
        let fd = at.file().as_raw_fd();
        self.lock()
            .dma_map_with_flags(at.start(), m.iova, m.len, fd, flags)
            .map_err(io::Error::other)
    }

    fn unmap(&mut self, iova: u64, len: u64) -> io::Result<()> {
        self.lock().dma_unmap(iova, len).map_err(io::Error::other)
    }
}
