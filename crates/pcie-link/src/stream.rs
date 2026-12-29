use crate::Addr;
#[cfg(target_os = "macos")]
use crate::macos;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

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

    /// Has a write fail that finds no room for this long.
    pub(crate) fn set_write_timeout(&self, timeout: Duration) -> io::Result<()> {
        let set = match self {
            Self::Unix(s) => s.set_write_timeout(Some(timeout)),
            Self::Tcp(s) => s.set_write_timeout(Some(timeout)),
        };
        match set {
            // macOS has it that the far end has closed the connection: a
            // write fails at once, and a read says so.
            Err(e) if cfg!(target_os = "macos") && e.kind() == io::ErrorKind::InvalidInput => {
                Ok(())
            }
            set => set,
        }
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

    #[test]
    fn a_stream_whose_far_end_has_closed_takes_a_timeout() {
        let (near, far) = UnixStream::pair().unwrap();
        drop(far);
        let near = Stream::Unix(near);
        near.set_write_timeout(Duration::from_secs(1)).unwrap();
    }
}
