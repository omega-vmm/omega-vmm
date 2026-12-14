//! A PCI Express link between processes, over a Unix socket or TCP: TLPs
//! both ways, and the fundamental reset PERST# signals.
//!
//! Each message is a header DW, its kind in bits 31:24 and the DWs after
//! it in 23:0, then those DWs; every DW is big-endian, byte 0 first on the
//! wire as for a TLP. A device answers `Reset` with `Reset` once out of
//! reset.
//!
//! Over a Unix socket the root also sends `Map` and `Unmap`: memory that a
//! function may reach directly instead of by TLPs, as a real device behind
//! an IOMMU does. A device whose DMA is TLPs ignores `Map`; every device
//! answers `Unmap` with `Unmap` once the memory is out of its reach.

mod downstream_port;
mod host;
pub mod tlp;

pub use downstream_port::DownstreamPort;
pub use host::{Host, serve};

use pci_spec::Bdf;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use vmm_sys_util::sock_ctrl_msg::ScmSocket;

/// The root complex's Requester and Completer ID.
pub const ROOT: Bdf = Bdf::new(0, 0, 0);

const TLP: u32 = 0;
const RESET: u32 = 1;
const MAP: u32 = 2;
const UNMAP: u32 = 3;
/// More than any TLP: 4 header DWs, 1024 of data and a prefix or two.
const MAX_DWS: usize = 1100;

#[derive(Debug)]
pub enum Message {
    Tlp(Vec<u32>),
    Reset,
    Map(Map),
    Unmap(Unmap),
}

/// `len` bytes of `memory` from `offset`, at `iova` in what `function`
/// reaches by DMA.
#[derive(Debug)]
pub struct Map {
    pub function: u8,
    pub iova: u64,
    pub len: u64,
    pub read: bool,
    pub write: bool,
    pub memory: File,
    pub offset: u64,
}

/// `iova..iova + len`, which covers whole `Map`s, out of `function`'s reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unmap {
    pub function: u8,
    pub iova: u64,
    pub len: u64,
}

const fn split(v: u64) -> [u32; 2] {
    [(v >> 32) as u32, v as u32]
}

fn join(hi: u32, lo: u32) -> u64 {
    u64::from(hi) << 32 | u64::from(lo)
}

impl Message {
    /// None if the far end closed the link between messages.
    pub fn read(s: &mut Stream) -> io::Result<Option<Self>> {
        let mut header = [0; 4];
        let Some(fd) = s.read_with_fd(&mut header)? else {
            return Ok(None);
        };
        let header = u32::from_be_bytes(header);
        let len = (header & 0xff_ffff) as usize;
        if len > MAX_DWS {
            return Err(io::Error::other(format!("message of {len} DWs")));
        }
        let mut bytes = vec![0; 4 * len];
        s.read_exact(&mut bytes)?;
        let dws: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
            .collect();
        let bad = || io::Error::other(format!("bad message header {header:#010x}"));
        Ok(Some(match (header >> 24, dws.as_slice()) {
            (TLP, [_, ..]) => Self::Tlp(dws),
            (RESET, []) => Self::Reset,
            (MAP, &[flags, iova_hi, iova_lo, len_hi, len_lo, off_hi, off_lo]) => Self::Map(Map {
                function: flags as u8,
                iova: join(iova_hi, iova_lo),
                len: join(len_hi, len_lo),
                read: flags & 1 << 8 != 0,
                write: flags & 1 << 9 != 0,
                memory: fd.ok_or_else(|| io::Error::other("Map without memory"))?,
                offset: join(off_hi, off_lo),
            }),
            (UNMAP, &[function, iova_hi, iova_lo, len_hi, len_lo]) => Self::Unmap(Unmap {
                function: function as u8,
                iova: join(iova_hi, iova_lo),
                len: join(len_hi, len_lo),
            }),
            _ => return Err(bad()),
        }))
    }

    /// In one write, so that writers sharing a stream do not interleave.
    pub fn write(&self, s: &mut Stream) -> io::Result<()> {
        let (kind, dws) = match self {
            Self::Tlp(dws) => (TLP, dws.clone()),
            Self::Reset => (RESET, Vec::new()),
            Self::Map(m) => {
                let flags =
                    u32::from(m.function) | u32::from(m.read) << 8 | u32::from(m.write) << 9;
                let mut dws = vec![flags];
                dws.extend([m.iova, m.len, m.offset].into_iter().flat_map(split));
                (MAP, dws)
            }
            Self::Unmap(u) => {
                let mut dws = vec![u32::from(u.function)];
                dws.extend([u.iova, u.len].into_iter().flat_map(split));
                (UNMAP, dws)
            }
        };
        let mut bytes = Vec::with_capacity(4 + 4 * dws.len());
        bytes.extend((kind << 24 | dws.len() as u32).to_be_bytes());
        bytes.extend(dws.iter().flat_map(|d| d.to_be_bytes()));
        match (self, s) {
            (Self::Map(m), Stream::Unix(s)) => {
                let sent = s.send_with_fd(bytes.as_slice(), m.memory.as_raw_fd());
                match sent.map_err(io::Error::from)? {
                    n if n == bytes.len() => Ok(()),
                    _ => Err(io::ErrorKind::WriteZero.into()),
                }
            }
            (Self::Map(_), Stream::Tcp(_)) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "memory cannot be shared over TCP",
            )),
            (_, s) => s.write_all(&bytes),
        }
    }
}

/// Where a device listens: `unix:PATH` or `tcp:HOST:PORT`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Addr {
    Unix(PathBuf),
    Tcp(String),
}

impl FromStr for Addr {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.split_once(':') {
            Some(("unix", path)) if !path.is_empty() => Ok(Self::Unix(path.into())),
            Some(("tcp", addr)) if addr.contains(':') => Ok(Self::Tcp(addr.into())),
            _ => Err(format!("{s:?} is not unix:PATH or tcp:HOST:PORT")),
        }
    }
}

impl TryFrom<String> for Addr {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
}

impl From<Addr> for String {
    fn from(a: Addr) -> Self {
        a.to_string()
    }
}

impl fmt::Display for Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix(path) => write!(f, "unix:{}", path.display()),
            Self::Tcp(addr) => write!(f, "tcp:{addr}"),
        }
    }
}

impl Addr {
    pub fn listen(&self) -> io::Result<Listener> {
        Ok(match self {
            Self::Unix(path) => {
                remove_stale_socket(path)?;
                Listener::Unix(UnixListener::bind(path)?)
            }
            Self::Tcp(addr) => Listener::Tcp(TcpListener::bind(addr)?),
        })
    }

    pub fn connect(&self) -> io::Result<Stream> {
        Ok(match self {
            Self::Unix(path) => Stream::Unix(UnixStream::connect(path)?),
            Self::Tcp(addr) => {
                let s = TcpStream::connect(addr)?;
                s.set_nodelay(true)?;
                Stream::Tcp(s)
            }
        })
    }
}

/// Fails if something other than a socket is at `path`.
pub fn remove_stale_socket(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(path),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a socket", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[derive(Debug)]
pub enum Listener {
    Unix(UnixListener),
    Tcp(TcpListener),
}

impl Listener {
    pub fn accept(&self) -> io::Result<Stream> {
        Ok(match self {
            Self::Unix(l) => Stream::Unix(l.accept()?.0),
            Self::Tcp(l) => {
                let s = l.accept()?.0;
                s.set_nodelay(true)?;
                Stream::Tcp(s)
            }
        })
    }

    /// The address it listens on, with the port a `tcp:HOST:0` was given.
    pub fn addr(&self) -> io::Result<Addr> {
        Ok(match self {
            Self::Unix(l) => {
                let a = l.local_addr()?;
                let path = a.as_pathname().ok_or(io::ErrorKind::AddrNotAvailable)?;
                Addr::Unix(path.into())
            }
            Self::Tcp(l) => Addr::Tcp(l.local_addr()?.to_string()),
        })
    }
}

#[derive(Debug)]
pub enum Stream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Stream {
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(match self {
            Self::Unix(s) => Self::Unix(s.try_clone()?),
            Self::Tcp(s) => Self::Tcp(s.try_clone()?),
        })
    }

    /// Ends a read of the stream, in any thread, as the far end closing it
    /// would.
    pub fn shutdown(&self) -> io::Result<()> {
        match self {
            Self::Unix(s) => s.shutdown(Shutdown::Both),
            Self::Tcp(s) => s.shutdown(Shutdown::Both),
        }
    }
}

impl Stream {
    /// Fills `buf`, and returns the file sent with its first byte, if any;
    /// None if the far end closed the stream first.
    #[expect(clippy::option_option, reason = "closed, or a file or not")]
    fn read_with_fd(&mut self, buf: &mut [u8]) -> io::Result<Option<Option<File>>> {
        let (n, fd) = match self {
            Self::Unix(s) => s.recv_with_fd(buf).map_err(io::Error::from)?,
            Self::Tcp(s) => (s.read(buf)?, None),
        };
        if n == 0 {
            return Ok(None);
        }
        self.read_exact(&mut buf[n..])?;
        Ok(Some(fd))
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Unix(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    fn pair() -> (Stream, Stream) {
        let (a, b) = UnixStream::pair().unwrap();
        (Stream::Unix(a), Stream::Unix(b))
    }

    #[test]
    fn messages_round_trip() {
        let (mut tx, mut rx) = pair();
        let tlp = vec![0x4000_0001, 0x0000_000f, 0xfee0_0000, 0x1234_5678];
        Message::Tlp(tlp.clone()).write(&mut tx).unwrap();
        Message::Reset.write(&mut tx).unwrap();
        let unmap = Unmap {
            function: 3,
            iova: 0x1_0000_0000,
            len: 0x2000,
        };
        Message::Unmap(unmap).write(&mut tx).unwrap();
        drop(tx);
        assert!(matches!(Message::read(&mut rx).unwrap(), Some(Message::Tlp(t)) if t == tlp));
        assert!(matches!(
            Message::read(&mut rx).unwrap(),
            Some(Message::Reset)
        ));
        assert!(matches!(Message::read(&mut rx).unwrap(), Some(Message::Unmap(u)) if u == unmap));
        assert!(Message::read(&mut rx).unwrap().is_none());
    }

    #[test]
    fn maps_carry_memory() {
        let (mut tx, mut rx) = pair();
        let memory = tempfile();
        memory.write_all_at(b"shared", 0x10).unwrap();
        let map = Map {
            function: 1,
            iova: 0xfff0_0000_0000,
            len: 0x1000,
            read: true,
            write: false,
            memory,
            offset: 0x10,
        };
        Message::Map(map).write(&mut tx).unwrap();
        Message::Reset.write(&mut tx).unwrap();
        let Some(Message::Map(m)) = Message::read(&mut rx).unwrap() else {
            panic!("not a Map");
        };
        assert_eq!(
            (m.function, m.iova, m.len, m.read, m.write, m.offset),
            (1, 0xfff0_0000_0000, 0x1000, true, false, 0x10)
        );
        let mut b = [0; 6];
        m.memory.read_exact_at(&mut b, m.offset).unwrap();
        assert_eq!(&b, b"shared");
        assert!(matches!(
            Message::read(&mut rx).unwrap(),
            Some(Message::Reset)
        ));
    }

    #[test]
    fn maps_need_a_unix_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut tx = Stream::Tcp(TcpStream::connect(listener.local_addr().unwrap()).unwrap());
        let map = Map {
            function: 0,
            iova: 0,
            len: 0x1000,
            read: true,
            write: true,
            memory: tempfile(),
            offset: 0,
        };
        let e = Message::Map(map).write(&mut tx).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
    }

    fn tempfile() -> File {
        let path = std::env::temp_dir().join(format!("pcie-link-{}", std::process::id()));
        let f = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(path).unwrap();
        f
    }

    #[test]
    fn rejects_bad_headers() {
        for header in [
            [0, 0, 0, 0],
            [1, 0, 0, 1],
            [2, 0, 0, 7],
            [3, 0, 0, 0],
            [4, 0, 0, 0],
        ] {
            let (mut tx, mut rx) = pair();
            tx.write_all(&header).unwrap();
            tx.write_all(&[0; 28]).unwrap();
            assert!(Message::read(&mut rx).is_err(), "{header:x?}");
        }
    }

    #[test]
    fn parses_addresses() {
        let unix: Addr = "unix:/tmp/a.sock".parse().unwrap();
        assert_eq!(unix, Addr::Unix("/tmp/a.sock".into()));
        let tcp: Addr = "tcp:127.0.0.1:5000".parse().unwrap();
        assert_eq!(tcp.to_string(), "tcp:127.0.0.1:5000");
        for bad in ["/tmp/a.sock", "unix:", "tcp:5000", "udp:h:1"] {
            assert!(bad.parse::<Addr>().is_err(), "{bad}");
        }
    }
}
