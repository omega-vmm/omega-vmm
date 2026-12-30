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

/// How many descriptors go with one message: libvfio-user's servers take no
/// more, and Linux sends no more than 253.
const FDS_MAX: usize = 8;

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
        let mut client = self.lock();
        if fds.is_empty() {
            let flags = VFIO_IRQ_SET_DATA_NONE | VFIO_IRQ_SET_ACTION_TRIGGER;
            return client
                .set_irqs(index, flags, 0, 0, &[])
                .map_err(io::Error::other);
        }
        let flags = VFIO_IRQ_SET_DATA_EVENTFD | VFIO_IRQ_SET_ACTION_TRIGGER;
        let mut start = 0;
        for fds in fds.chunks(FDS_MAX) {
            let n = fds.len() as u32;
            client
                .set_irqs(index, flags, start, n, fds)
                .map_err(io::Error::other)?;
            start += n;
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::fd::AsFd;
    use vfio_bindings::bindings::vfio::VFIO_PCI_MSIX_IRQ_INDEX;
    use vfio_user::{DmaUnmapFlags, IrqInfo, Server, ServerBackend};

    /// The start, count and descriptors of each message that set interrupts.
    #[derive(Default)]
    struct Irqs(Vec<(u32, u32, usize)>);

    impl ServerBackend for Irqs {
        fn region_read(&mut self, _: u32, _: u64, _: &mut [u8]) -> io::Result<()> {
            Ok(())
        }

        fn region_write(&mut self, _: u32, _: u64, _: &[u8]) -> io::Result<()> {
            Ok(())
        }

        fn dma_map(
            &mut self,
            _: DmaMapFlags,
            _: u64,
            _: u64,
            _: u64,
            _: Option<File>,
        ) -> io::Result<()> {
            Ok(())
        }

        fn dma_unmap(&mut self, _: DmaUnmapFlags, _: u64, _: u64) -> io::Result<()> {
            Ok(())
        }

        fn reset(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn set_irqs(
            &mut self,
            _: u32,
            _: u32,
            start: u32,
            count: u32,
            fds: Vec<File>,
        ) -> io::Result<()> {
            self.0.push((start, count, fds.len()));
            Ok(())
        }
    }

    /// An `NVMe` controller of SPDK's has 512.
    #[test]
    fn a_device_may_have_more_interrupts_than_a_message_takes() {
        let path = std::env::temp_dir().join(format!("vfio-user-irqs-{}", std::process::id()));
        let msix = IrqInfo {
            index: VFIO_PCI_MSIX_IRQ_INDEX,
            flags: 0,
            count: 300,
        };
        let irqs = (0..=VFIO_PCI_MSIX_IRQ_INDEX).map(|index| IrqInfo { index, ..msix });
        let server = Server::new(&path, false, irqs.collect(), Vec::new()).unwrap();
        let thread = std::thread::spawn(move || {
            let mut irqs = Irqs::default();
            server.run(&mut irqs).unwrap();
            irqs.0
        });
        let mut client = Client::connect(&path).unwrap();
        let file = File::open("/dev/null").unwrap();
        let set = client.set_irqs(VFIO_PCI_MSIX_IRQ_INDEX, &[file.as_fd(); 300]);
        drop(client);
        let messages = thread.join().unwrap();
        set.unwrap();
        let expected = (0..300).step_by(FDS_MAX).map(|start| {
            let n = (300 - start).min(FDS_MAX as u32);
            (start, n, n as usize)
        });
        assert!(messages.into_iter().eq(expected));
    }
}
