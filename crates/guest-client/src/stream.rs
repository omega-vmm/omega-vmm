use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

/// Between looks at a connection. A read cannot just wait for its deadline:
/// on macOS a blocking one can miss the end of a stream.
const TICK: Duration = Duration::from_millis(20);
/// The longest `OK <port>` line.
const REPLY_MAX: usize = 32;

/// A connection to a port of the guest's, whose reads and writes fail once
/// `deadline` is past.
#[derive(Debug)]
pub(crate) struct Stream {
    socket: UnixStream,
    deadline: Option<Instant>,
}

impl Stream {
    /// Connects to `port` through the VM's `vsock`.
    pub(crate) fn connect(vsock: &Path, port: u32, deadline: Option<Instant>) -> io::Result<Self> {
        let socket = UnixStream::connect(vsock)?;
        time_out(&socket, Some(TICK))?;
        let mut stream = Self { socket, deadline };
        stream.write_all(format!("CONNECT {port}\n").as_bytes())?;
        // A byte at a time, for what follows the line is the guest's.
        let mut reply = Vec::new();
        while !reply.ends_with(b"\n") && reply.len() < REPLY_MAX {
            let mut byte = [0];
            stream.read_exact(&mut byte)?;
            reply.extend(byte);
        }
        if reply.starts_with(b"OK ") && reply.ends_with(b"\n") {
            Ok(stream)
        } else {
            Err(ErrorKind::ConnectionRefused.into())
        }
    }

    /// The socket alone, whose reads and writes wait for ever.
    pub(crate) fn into_socket(self) -> io::Result<UnixStream> {
        time_out(&self.socket, None)?;
        Ok(self.socket)
    }

    /// Tries `io` until it is done or the deadline is past.
    fn until_deadline<F>(&self, mut io: F) -> io::Result<usize>
    where
        F: FnMut(&UnixStream) -> io::Result<usize>,
    {
        loop {
            // Each time, for a guest may send a little at a time for ever.
            if self.deadline.is_some_and(|d| Instant::now() > d) {
                return Err(io::Error::new(ErrorKind::TimedOut, "no answer in time"));
            }
            match io(&self.socket) {
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                done => return done,
            }
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.until_deadline(|mut socket| socket.read(buf))
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.until_deadline(|mut socket| socket.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn time_out(socket: &UnixStream, after: Option<Duration>) -> io::Result<()> {
    let set = (socket.set_read_timeout(after)).and_then(|()| socket.set_write_timeout(after));
    match set {
        // macOS has it that the far end has closed the connection: a write
        // fails at once, and a read says so.
        Err(e) if cfg!(target_os = "macos") && e.kind() == ErrorKind::InvalidInput => Ok(()),
        set => set,
    }
}
