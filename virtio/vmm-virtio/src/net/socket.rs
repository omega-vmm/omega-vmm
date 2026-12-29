//! A Unix datagram socket for a wire, a frame a datagram: what gvproxy
//! serves with `--listen-vfkit`, and vmnet-helper with `--socket`.
//!
//! Their end is bound to a path before this connects to it, and sends to
//! the path this end is bound to.

use super::VNET_HDR_LEN;
use crate::IoVecs;
use log::warn;
use std::fmt;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io;
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The first datagram, by which gvproxy knows the address to send to.
/// vmnet-helper drops it, and what else takes it for a frame finds it too
/// short.
const HELLO: &[u8] = b"VFKT";
const ETHERNET_HDR_LEN: usize = 14;
/// How often to look whether an end that went away is back.
const RECONNECT: Duration = Duration::from_secs(1);
/// Room for frames while the worker sleeps, as vfkit has; the host may
/// give less.
const SEND_BUFFER: usize = 1 << 20;
const RECEIVE_BUFFER: usize = 4 << 20;
/// The longest path of a socket.
const PATH_MAX: usize =
    size_of::<libc::sockaddr_un>() - std::mem::offset_of!(libc::sockaddr_un, sun_path) - 1;

#[derive(Debug)]
pub(super) struct Socket {
    fd: UnixDatagram,
    /// The other end's.
    path: PathBuf,
    /// While the other end is gone, when this last tried to connect.
    gone: Mutex<Option<Instant>>,
}

/// The path a `Socket` is bound to, removed when this drops.
#[derive(Debug)]
pub(super) struct OwnPath(PathBuf);

impl Drop for OwnPath {
    fn drop(&mut self) {
        drop(std::fs::remove_file(&self.0));
    }
}

impl Socket {
    /// Connects to `path`, from a path beside it that no other has.
    pub(super) fn connect(path: &Path) -> io::Result<(Self, OwnPath)> {
        let at = |path: &Path| {
            let path = path.display().to_string();
            move |e: io::Error| io::Error::new(e.kind(), format!("{path}: {e}"))
        };
        // A hasher's keys are random.
        let random = RandomState::new().build_hasher().finish() as u32;
        let own = path.with_file_name(format!("omega-{random:08x}.sock"));
        for path in [path, &own] {
            if path.as_os_str().len() > PATH_MAX {
                let e = format!(
                    "{}: longer than the {PATH_MAX} bytes of a socket's path; \
                     use a shorter directory",
                    path.display()
                );
                return Err(io::Error::new(io::ErrorKind::InvalidInput, e));
            }
        }
        let socket = UnixDatagram::bind(&own).map_err(at(&own))?;
        let own = OwnPath(own);
        socket.set_nonblocking(true)?;
        let options = socket2::SockRef::from(&socket);
        drop(options.set_send_buffer_size(SEND_BUFFER));
        drop(options.set_recv_buffer_size(RECEIVE_BUFFER));
        let new = Self {
            fd: socket,
            path: path.to_owned(),
            gone: Mutex::new(None),
        };
        new.greet().map_err(at(path))?;
        Ok((new, own))
    }

    fn greet(&self) -> io::Result<()> {
        self.fd.connect(&self.path)?;
        // Not std's `send`, which does not say what system call it makes.
        socket2::SockRef::from(&self.fd).send(HELLO).map(|_| ())
    }

    /// Reads a frame into `buffers`, which have room for the longest,
    /// behind an empty virtio header: how long both are. None if there was
    /// no whole frame, but there may be another. `rest` is for its use.
    pub(super) fn receive(&self, buffers: &IoVecs, rest: &mut IoVecs) -> io::Result<Option<usize>> {
        buffers.after(VNET_HDR_LEN, rest);
        let received = rest.recvmsg(self.fd.as_fd());
        rest.clear();
        match received {
            Ok((len, whole)) if whole && len >= ETHERNET_HDR_LEN => {
                buffers.zero(VNET_HDR_LEN);
                Ok(Some(VNET_HDR_LEN + len))
            }
            Ok(_) => Ok(None),
            Err(e) if self.lost(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Sends `frame`, which has no virtio header; its length with one, or 0
    /// if it is empty.
    pub(super) fn send(&self, frame: &IoVecs) -> io::Result<usize> {
        if frame.len() == 0 {
            return Ok(0);
        }
        if !self.reconnected() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let sent = frame.writev(self.fd.as_fd());
        if let Err(e) = &sent {
            self.lost(e);
        }
        sent.map(|n| VNET_HDR_LEN + n)
    }

    /// Clears the error that has the socket report one.
    pub(super) fn take_error(&self) {
        if let Ok(Some(e)) = self.fd.take_error() {
            self.lost(&e);
        }
    }

    /// Whether `e` is that the other end is gone.
    fn lost(&self, e: &io::Error) -> bool {
        let lost = matches!(
            e.raw_os_error(),
            Some(libc::ECONNREFUSED | libc::ECONNRESET | libc::ENOTCONN | libc::EDESTADDRREQ)
        );
        let mut gone = self.gone.lock().unwrap();
        if lost && gone.is_none() {
            warn!("{self}: the other end is gone");
            *gone = Some(Instant::now());
        }
        lost
    }

    /// Whether there is another end, which may have come back.
    fn reconnected(&self) -> bool {
        let mut gone = self.gone.lock().unwrap();
        let Some(tried) = *gone else {
            return true;
        };
        if tried.elapsed() < RECONNECT {
            return false;
        }
        *gone = Some(Instant::now());
        if self.greet().is_ok() {
            warn!("{self}: the other end is back");
            *gone = None;
        }
        gone.is_none()
    }
}

impl fmt::Display for Socket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "net on socket {}", self.path.display())
    }
}

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}
