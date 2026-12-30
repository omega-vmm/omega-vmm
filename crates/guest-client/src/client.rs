use crate::ClientError;
use crate::stream::Stream;
use guest_agent::frame::{self, DATA_MAX, Frame};
use guest_agent::{Answer, Call, PORT, Reply, Request, Start, Status, VERSION};
use std::io::{self, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, ClientError>;

/// The most of a file, or of what a process wrote, that is taken to memory.
const LEN_MAX: usize = 64 << 20;

/// Asks the agent of one guest. Each request is a connection of its own, so
/// a client can be made before its guest is up, and used by many threads.
#[derive(Clone, Debug)]
pub struct Client {
    vsock: PathBuf,
    timeout: Option<Duration>,
}

/// What a process wrote, and how it ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub status: Status,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Client {
    /// Of the guest whose VM has its vsock at the Unix socket `vsock`.
    pub fn new(vsock: &Path) -> Self {
        Self {
            vsock: vsock.to_owned(),
            timeout: None,
        }
    }

    /// Gives the guest `timeout` to answer each request in full, or
    /// for ever if None, as at first.
    pub const fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }

    /// The ID of the guest's boot, once its agent is up.
    pub fn boot_id(&self) -> Result<String> {
        let Reply::Hello { boot_id } = self.ask(Request::Hello)? else {
            return Err(unasked());
        };
        Ok(boot_id)
    }

    /// Starts a process; its number, by which the others know it.
    pub fn start(&self, start: Start) -> Result<u64> {
        let Reply::Started { process } = self.ask(Request::Start(start))? else {
            return Err(unasked());
        };
        Ok(process)
    }

    /// Runs a process until it is done. It is `attached`: once this follows
    /// its output, it does not outlast it.
    pub fn run(&self, start: Start) -> Result<Output> {
        let start = Start {
            attached: true,
            ..start
        };
        let process = self.start(start)?;
        let (mut stdout, mut stderr) = (Limited::default(), Limited::default());
        let status = self.follow(process, [0, 0], &mut stdout, &mut stderr);
        if stdout.full || stderr.full {
            return Err(ClientError::TooLong(LEN_MAX));
        }
        Ok(Output {
            status: status?,
            stdout: stdout.data,
            stderr: stderr.data,
        })
    }

    /// Writes what `process` does to `stdout` and `stderr` as it does, until
    /// it is done. It starts from the byte of each in `from`: how much a
    /// call that was cut short had written, to go on from there.
    pub fn follow(
        &self,
        process: u64,
        from: [u64; 2],
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> Result<Status> {
        self.output(process, from, true, stdout, stderr)
    }

    /// As `follow`, but of what there is for now.
    pub fn peek(
        &self,
        process: u64,
        from: [u64; 2],
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> Result<Status> {
        self.output(process, from, false, stdout, stderr)
    }

    fn output(
        &self,
        process: u64,
        [from_stdout, from_stderr]: [u64; 2],
        follow: bool,
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> Result<Status> {
        let mut stream = self.call(Request::Output {
            process,
            stdout: from_stdout,
            stderr: from_stderr,
            follow,
        })?;
        loop {
            match Frame::read(&mut stream)? {
                Frame::Data(data) => stdout.write_all(&data)?,
                Frame::Stderr(data) => stderr.write_all(&data)?,
                Frame::Message(message) => {
                    let Reply::Status(status) = answer(&message)? else {
                        return Err(unasked());
                    };
                    return Ok(status);
                }
            }
        }
    }

    /// The input of `process`, if it was started with one.
    pub fn input(&self, process: u64) -> Result<Input> {
        self.call(Request::Input { process }).map(Input)
    }

    /// Sends signal `signal`, by Linux's number, to `process` and those it
    /// started.
    pub fn signal(&self, process: u64, signal: i32) -> Result<()> {
        self.ask(Request::Signal { process, signal })
            .and_then(|reply| done(&reply))
    }

    /// What the file at `path` has.
    pub fn read(&self, path: &Path) -> Result<Vec<u8>> {
        let mut stream = self.call(Request::Read(path.to_owned()))?;
        let mut file = Limited::default();
        loop {
            match Frame::read(&mut stream)? {
                Frame::Data(data) => {
                    if file.write_all(&data).is_err() {
                        return Err(ClientError::TooLong(LEN_MAX));
                    }
                }
                Frame::Message(message) => {
                    return answer(&message)
                        .and_then(|reply| done(&reply))
                        .map(|()| file.data);
                }
                Frame::Stderr(_) => return Err(malformed("a file has no standard error")),
            }
        }
    }

    /// Writes `data` to the file at `path` in place of what it has, and
    /// makes it if it is not there. If given, `mode` is its permissions.
    pub fn write(&self, path: &Path, mode: Option<u32>, data: &[u8]) -> Result<()> {
        let path = path.to_owned();
        let mut stream = self.call(Request::Write { path, mode })?;
        let sent = (data.chunks(DATA_MAX).chain([&[][..]]))
            .try_for_each(|data| frame::write_data(&mut stream, data));
        finish(stream, sent)
    }

    /// The names in the directory `path`, sorted.
    pub fn list(&self, path: &Path) -> Result<Vec<String>> {
        let Reply::Names(names) = self.ask(Request::List(path.to_owned()))? else {
            return Err(unasked());
        };
        Ok(names)
    }

    /// `path` in the guest, without symbolic links.
    pub fn resolve(&self, path: &Path) -> Result<PathBuf> {
        let Reply::Path(path) = self.ask(Request::Resolve(path.to_owned()))? else {
            return Err(unasked());
        };
        Ok(path)
    }

    /// A connection to the TCP address `addr`, `HOST:PORT`, as the guest
    /// reaches it.
    pub fn forward(&self, addr: &str) -> Result<UnixStream> {
        let mut stream = self.call(Request::Forward(addr.to_owned()))?;
        reply(&mut stream).and_then(|reply| done(&reply))?;
        Ok(stream.into_socket()?)
    }

    fn ask(&self, request: Request) -> Result<Reply> {
        reply(&mut self.call(request)?)
    }

    fn call(&self, request: Request) -> Result<Stream> {
        let deadline = self.timeout.and_then(|t| Instant::now().checked_add(t));
        let mut stream = Stream::connect(&self.vsock, PORT, deadline)?;
        let version = VERSION;
        frame::write_message(&mut stream, &Call { version, request })?;
        Ok(stream)
    }
}

/// A process's input. Dropped, it leaves the input open, for another to go
/// on with.
#[derive(Debug)]
pub struct Input(Stream);

impl Input {
    /// Ends the input, once the process has taken what was written.
    pub fn close(mut self) -> Result<()> {
        let sent = frame::write_data(&mut self.0, &[]);
        finish(self.0, sent)
    }
}

impl Write for Input {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let data = &buf[..buf.len().min(DATA_MAX)];
        // An empty frame would close it.
        if !data.is_empty() {
            frame::write_data(&mut self.0, data)?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The answer to what was `sent`. The agent may have refused it before it
/// had it all, which says more than that the rest could not be sent.
fn finish(mut stream: Stream, sent: io::Result<()>) -> Result<()> {
    match (reply(&mut stream), sent) {
        (Err(ClientError::Lost(_)), Err(e)) => Err(e.into()),
        (reply, _) => reply.and_then(|reply| done(&reply)),
    }
}

fn reply(stream: &mut Stream) -> Result<Reply> {
    match Frame::read(stream)? {
        Frame::Message(message) => answer(&message),
        Frame::Data(_) | Frame::Stderr(_) => Err(malformed("data, and not an answer")),
    }
}

fn answer(message: &[u8]) -> Result<Reply> {
    let answer: Answer = serde_json::from_slice(message).map_err(io::Error::from)?;
    answer.map_err(ClientError::Refused)
}

fn done(reply: &Reply) -> Result<()> {
    if *reply == Reply::Done {
        Ok(())
    } else {
        Err(unasked())
    }
}

fn unasked() -> ClientError {
    malformed("an answer to another request")
}

fn malformed(what: &str) -> ClientError {
    ClientError::Lost(io::Error::new(ErrorKind::InvalidData, what.to_owned()))
}

/// At most `LEN_MAX` bytes, past which writes fail.
#[derive(Default)]
struct Limited {
    data: Vec<u8>,
    full: bool,
}

impl Write for Limited {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > LEN_MAX - self.data.len() {
            self.full = true;
            return Err(ErrorKind::StorageFull.into());
        }
        self.data.extend(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
