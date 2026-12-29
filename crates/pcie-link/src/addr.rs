use crate::{Listener, Stream};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::str::FromStr;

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
                unix_socket::remove_stale(path)?;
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
