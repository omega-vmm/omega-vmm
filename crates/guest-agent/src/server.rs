//! What the agent does with a connection.

use crate::frame::{self, DATA_MAX, Frame};
use crate::process::{Process, Processes, Stream, feed, hung_up, lock};
use crate::{Answer, Call, Reply, Request, Status, VERSION};
use serde_json::Value;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// How often who follows a silent process is looked for.
const LOOK: Duration = Duration::from_secs(1);

/// The agent, and the processes it has started.
#[derive(Clone, Debug, Default)]
pub struct Agent {
    processes: Arc<Processes>,
}

impl Agent {
    /// Does what `connection` asks. It may be of any kind of socket. An
    /// error is of the connection; any other is the client's answer.
    pub fn serve(&self, mut connection: UnixStream) -> io::Result<()> {
        let answer = match call(&mut connection)? {
            Ok(Request::Forward(addr)) => match TcpStream::connect(&addr) {
                Ok(tcp) => {
                    frame::write_message(&mut connection, &Answer::Ok(Reply::Done))?;
                    return join(&tcp, &connection);
                }
                Err(e) => Err(format!("{addr}: {e}")),
            },
            Ok(request) => self.answer(request, &mut connection)?,
            Err(refused) => Err(refused),
        };
        frame::write_message(&mut connection, &answer)
    }

    fn answer(&self, request: Request, connection: &mut UnixStream) -> io::Result<Answer> {
        Ok(match request {
            Request::Hello => Ok(Reply::Hello { boot_id: boot_id() }),
            Request::Start(start) => match self.processes.start(&start) {
                Ok(process) => Ok(Reply::Started { process }),
                Err(e) => Err(format!("{}: {e}", start.command.join(" "))),
            },
            Request::Output {
                process,
                stdout,
                stderr,
                follow,
            } => match self.process(process) {
                Ok(process) => {
                    let sent = output(&process, [stdout, stderr], follow, connection);
                    if sent.is_err() && follow && process.attached {
                        // It may be done by now.
                        drop(process.signal(libc::SIGKILL));
                    }
                    Ok(Reply::Status(sent?))
                }
                Err(e) => Err(e),
            },
            Request::Input { process } => match self.process(process) {
                Ok(process) => input(&process, connection)?,
                Err(e) => Err(e),
            },
            Request::Signal { process, signal } => self.process(process).and_then(|p| {
                let sent = p.signal(signal);
                sent.map(|()| Reply::Done).map_err(|e| e.to_string())
            }),
            Request::Read(path) => match File::open(&path) {
                Ok(file) => read(file, &path, connection)?,
                Err(e) => Err(at(&path, &e)),
            },
            Request::Write { path, mode } => write(&path, mode, connection)?,
            Request::List(path) => list(&path).map(Reply::Names).map_err(|e| at(&path, &e)),
            Request::Resolve(path) => {
                (fs::canonicalize(&path).map(Reply::Path)).map_err(|e| at(&path, &e))
            }
            // `serve` has it.
            Request::Forward(_) => Err("it is no request to answer".to_owned()),
        })
    }

    fn process(&self, id: u64) -> Result<Arc<Process>, String> {
        self.processes
            .get(id)
            .ok_or_else(|| format!("no process {id}"))
    }
}

/// The request a connection begins with, or why there is none.
fn call(connection: &mut UnixStream) -> io::Result<Result<Request, String>> {
    let Frame::Message(message) = Frame::read(connection)? else {
        return Ok(Err("a connection begins with a message".to_owned()));
    };
    let value: Value = match serde_json::from_slice(&message) {
        Ok(value) => value,
        Err(e) => return Ok(Err(e.to_string())),
    };
    // First, for the rest may be what only another version has.
    let version = &value["version"];
    if *version != VERSION {
        return Ok(Err(format!(
            "the guest's agent is of version {VERSION}, and its client of {version}"
        )));
    }
    let call: Result<Call, _> = serde_json::from_value(value);
    Ok(call.map(|c| c.request).map_err(|e| e.to_string()))
}

fn at(path: &Path, e: &io::Error) -> String {
    format!("{}: {e}", path.display())
}

/// Linux's, or nothing elsewhere.
fn boot_id() -> String {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id");
    id.unwrap_or_default().trim().to_owned()
}

/// Sends what `process` wrote, from the byte of each stream in `from` on.
fn output(
    process: &Process,
    from: [u64; 2],
    follow: bool,
    connection: &mut UnixStream,
) -> io::Result<Status> {
    let [mut stdout, mut stderr] = from;
    let mut data = vec![0; DATA_MAX];
    let mut state = *process.state();
    loop {
        // All that there was once it was done, or is there for now.
        while stdout < state.stdout {
            let n = process.read(Stream::Stdout, stdout, &mut data)?;
            frame::write_data(connection, &data[..n])?;
            stdout += n as u64;
        }
        while stderr < state.stderr {
            let n = process.read(Stream::Stderr, stderr, &mut data)?;
            frame::write_stderr(connection, &data[..n])?;
            stderr += n as u64;
        }
        if state.status != Status::Running || !follow {
            return Ok(state.status);
        }
        state = process.wait(state, LOOK);
        if hung_up(connection) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
    }
}

fn input(process: &Process, connection: &mut UnixStream) -> io::Result<Answer> {
    let mut stdin = lock(&process.stdin);
    loop {
        match Frame::read(connection)? {
            Frame::Data(data) if data.is_empty() => {
                *stdin = None;
                return Ok(Ok(Reply::Done));
            }
            Frame::Data(data) => {
                if let Err(e) = feed(&mut stdin, &data) {
                    return Ok(Err(e.to_string()));
                }
            }
            Frame::Message(_) | Frame::Stderr(_) => return Ok(Err(not_data())),
        }
    }
}

fn read(mut file: File, path: &Path, connection: &mut UnixStream) -> io::Result<Answer> {
    let mut data = vec![0; DATA_MAX];
    loop {
        match file.read(&mut data) {
            Ok(0) => return Ok(Ok(Reply::Done)),
            Ok(n) => frame::write_data(connection, &data[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Ok(Err(at(path, &e))),
        }
    }
}

/// Writes the frames that follow to `path`, each in one write if it can be,
/// as an attribute in sysfs takes its value. It has `mode` before any data,
/// for no one to read what they may not.
fn write(path: &Path, mode: Option<u32>, connection: &mut UnixStream) -> io::Result<Answer> {
    let mut options = File::options();
    options.write(true).create(true).truncate(true);
    if let Some(mode) = mode {
        options.mode(mode);
    }
    let created = options.open(path).and_then(|file| {
        // The umask may have taken some, or the file have been there.
        if let Some(mode) = mode {
            file.set_permissions(Permissions::from_mode(mode))?;
        }
        Ok(file)
    });
    let mut file = match created {
        Ok(file) => file,
        Err(e) => return Ok(Err(at(path, &e))),
    };
    loop {
        let written = match Frame::read(connection)? {
            Frame::Data(data) if data.is_empty() => {
                return Ok(Ok(Reply::Done));
            }
            Frame::Data(data) => file.write_all(&data),
            Frame::Message(_) | Frame::Stderr(_) => return Ok(Err(not_data())),
        };
        if let Err(e) = written {
            return Ok(Err(at(path, &e)));
        }
    }
}

fn not_data() -> String {
    "data was to follow".to_owned()
}

fn list(path: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(path)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

/// Copies each stream to the other, until both end.
fn join(tcp: &TcpStream, connection: &UnixStream) -> io::Result<()> {
    let (from, to) = (connection.try_clone()?, tcp.try_clone()?);
    let sending = thread::spawn(move || {
        drop(copy(&from, &to));
        drop(to.shutdown(Shutdown::Write));
    });
    drop(copy(tcp, connection));
    drop(connection.shutdown(Shutdown::Write));
    drop(sending.join());
    Ok(())
}

fn copy<R: Read, W: Write>(mut from: R, mut to: W) -> io::Result<()> {
    let mut data = vec![0; DATA_MAX];
    loop {
        let n = from.read(&mut data)?;
        if n == 0 {
            return Ok(());
        }
        to.write_all(&data[..n])?;
    }
}
