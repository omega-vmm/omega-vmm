//! A PCI Express link between processes, over a Unix socket or TCP: TLPs
//! both ways, and the fundamental reset PERST# signals.
//!
//! Each message is a header DW, its kind in bits 31:24 and the DWs after
//! it in 23:0, then those DWs; every DW is big-endian, byte 0 first on the
//! wire as for a TLP. A device answers `Reset` with `Reset` once out of
//! reset.

#![deny(missing_docs)]

pub mod ats;
mod downstream_port;
mod host;
#[cfg(target_os = "macos")]
mod macos;
pub mod tlp;

pub use downstream_port::DownstreamPort;
pub use host::{Host, Route, serve};

use pci_spec::Bdf;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// The root complex's Requester and Completer ID.
pub const ROOT: Bdf = Bdf::new(0, 0, 0);

const TLP: u32 = 0;
const RESET: u32 = 1;
/// More than any TLP: 4 header DWs, 1024 of data and a prefix or two.
const MAX_DWS: usize = 1100;

/// A message on the link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    /// A TLP.
    Tlp(Vec<u32>),
    /// The fundamental reset, from the port; from the device, the end of it.
    Reset,
}

impl Message {
    /// None if the far end closed the link between messages.
    pub fn read(s: &mut Stream) -> io::Result<Option<Self>> {
        let mut header = [0; 4];
        let n = s.read(&mut header)?;
        if n == 0 {
            return Ok(None);
        }
        s.read_exact(&mut header[n..])?;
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
            _ => return Err(bad()),
        }))
    }

    /// In one write, so that writers sharing a stream do not interleave.
    pub fn write(&self, s: &mut Stream) -> io::Result<()> {
        let (kind, dws): (u32, &[u32]) = match self {
            Self::Tlp(dws) => (TLP, dws),
            Self::Reset => (RESET, &[]),
        };
        let mut bytes = Vec::with_capacity(4 + 4 * dws.len());
        bytes.extend((kind << 24 | dws.len() as u32).to_be_bytes());
        bytes.extend(dws.iter().flat_map(|d| d.to_be_bytes()));
        s.write_all(&bytes)
    }
}

/// Where a device listens: `unix:PATH` or `tcp:HOST:PORT`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Addr {
    /// A Unix socket's path.
    Unix(PathBuf),
    /// A TCP `HOST:PORT`.
    Tcp(String),
}

/// A string that is not `unix:PATH` or `tcp:HOST:PORT`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddrParseError(String);

impl fmt::Display for AddrParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not unix:PATH or tcp:HOST:PORT", self.0)
    }
}

impl std::error::Error for AddrParseError {}

impl FromStr for Addr {
    type Err = AddrParseError;

    fn from_str(s: &str) -> Result<Self, AddrParseError> {
        match s.split_once(':') {
            Some(("unix", path)) if !path.is_empty() => Ok(Self::Unix(path.into())),
            Some(("tcp", addr)) if addr.contains(':') => Ok(Self::Tcp(addr.into())),
            _ => Err(AddrParseError(s.into())),
        }
    }
}

impl TryFrom<String> for Addr {
    type Error = AddrParseError;

    fn try_from(s: String) -> Result<Self, AddrParseError> {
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
    /// Listens on it, replacing a stale Unix socket.
    pub fn listen(&self) -> io::Result<Listener> {
        Ok(match self {
            Self::Unix(path) => {
                remove_stale_socket(path)?;
                Listener::Unix(UnixListener::bind(path)?)
            }
            Self::Tcp(addr) => Listener::Tcp(TcpListener::bind(addr)?),
        })
    }

    /// Connects to it.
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

/// A listening socket of an `Addr`.
#[derive(Debug)]
pub enum Listener {
    /// On a Unix socket.
    Unix(UnixListener),
    /// On TCP.
    Tcp(TcpListener),
}

impl Listener {
    /// Accepts a connection.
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

/// A connection of an `Addr`.
#[derive(Debug)]
pub enum Stream {
    /// On a Unix socket.
    Unix(UnixStream),
    /// On TCP.
    Tcp(TcpStream),
}

impl Stream {
    /// Another handle to the same connection.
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

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Unix(s) => macos::read(s, buf),
            #[cfg(not(target_os = "macos"))]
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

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
        drop(tx);
        assert_eq!(Message::read(&mut rx).unwrap(), Some(Message::Tlp(tlp)));
        assert_eq!(Message::read(&mut rx).unwrap(), Some(Message::Reset));
        assert_eq!(Message::read(&mut rx).unwrap(), None);
    }

    /// Whenever it comes: many times, each a little later into the read.
    #[test]
    fn a_shutdown_ends_a_read_at_either_end() {
        for n in 0..20_000_u32 {
            let (mut a, far) = pair();
            // In turn, the reader's own end, as when a port drops, and the
            // far one.
            let end = if n % 2 == 0 {
                a.try_clone().unwrap()
            } else {
                far.try_clone().unwrap()
            };
            let reading = Arc::new(AtomicBool::new(false));
            let (tx, ended) = mpsc::channel();
            let reader = std::thread::spawn({
                let reading = Arc::clone(&reading);
                move || {
                    reading.store(true, Ordering::Release);
                    let read = a.read(&mut [0; 4]);
                    tx.send(read.unwrap()).unwrap();
                }
            });
            while !reading.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }
            (0..n % 1000).for_each(|_| std::hint::spin_loop());
            end.shutdown().unwrap();
            let read = ended.recv_timeout(Duration::from_secs(5));
            assert_eq!(read, Ok(0), "time {n}");
            reader.join().unwrap();
        }
    }

    #[test]
    fn rejects_bad_headers() {
        for header in [[0, 0, 0, 0], [1, 0, 0, 1], [2, 0, 0, 0], [3, 0, 0, 5]] {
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
