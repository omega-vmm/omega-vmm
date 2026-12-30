//! The processes the agent has started. What one writes goes to files that
//! have no name, from which any connection can read it.

use crate::frame::DATA_MAX;
use crate::{Start, Status};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How many of those that are done are kept, the last to be, for who has yet to read their
/// output.
const DONE_MAX: usize = 64;

#[derive(Debug, Default)]
pub(crate) struct Processes(Mutex<Table>);

#[derive(Debug, Default)]
struct Table {
    last: u64,
    processes: BTreeMap<u64, Arc<Process>>,
}

impl Processes {
    pub(crate) fn start(&self, start: &Start) -> io::Result<u64> {
        let process = Process::start(start)?;
        let mut table = lock(&self.0);
        table.last += 1;
        let id = table.last;
        table.processes.insert(id, process);
        let mut done: Vec<(Instant, u64)> = (table.processes.iter())
            .filter_map(|(id, p)| Some((p.state().ended?, *id)))
            .collect();
        done.sort_unstable();
        for (_, id) in done.iter().take(done.len().saturating_sub(DONE_MAX)) {
            table.processes.remove(id);
        }
        Ok(id)
    }

    pub(crate) fn get(&self, id: u64) -> Option<Arc<Process>> {
        lock(&self.0).processes.get(&id).map(Arc::clone)
    }
}

#[derive(Debug)]
pub(crate) struct Process {
    /// Its process group's too.
    pid: libc::pid_t,
    pub attached: bool,
    /// None once it is closed.
    pub stdin: Mutex<Option<ChildStdin>>,
    stdout: File,
    stderr: File,
    state: Mutex<State>,
    changed: Condvar,
}

/// How much there is of each stream, and whether there may be more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct State {
    pub stdout: u64,
    pub stderr: u64,
    pub status: Status,
    /// When it was done, if it is.
    pub ended: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

impl Process {
    fn start(start: &Start) -> io::Result<Arc<Self>> {
        let Start {
            command,
            cwd,
            env,
            user,
            stdin,
            attached,
            timeout_ms,
        } = start;
        let (program, args) = (command.split_first())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no program to run"))?;
        let (stdout, stderr) = (unnamed()?, unnamed()?);
        let mut command = Command::new(program);
        (command.args(args).envs(env).process_group(0))
            .stdin(if *stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        if let Some(user) = user {
            // This leaves the agent's other groups too.
            command.uid(user.uid).gid(user.gid);
        }
        let mut child = command.spawn()?;
        let process = Arc::new(Self {
            pid: child.id().cast_signed(),
            attached: *attached,
            stdin: Mutex::new(child.stdin.take()),
            stdout,
            stderr,
            state: Mutex::new(State {
                stdout: 0,
                stderr: 0,
                status: Status::Running,
                ended: None,
            }),
            changed: Condvar::new(),
        });
        let readers = [
            child
                .stdout
                .take()
                .map(|from| process.keep(Stream::Stdout, from)),
            child
                .stderr
                .take()
                .map(|from| process.keep(Stream::Stderr, from)),
        ];
        let waiting = Arc::clone(&process);
        thread::spawn(move || {
            for reader in readers.into_iter().flatten() {
                drop(reader.join());
            }
            waiting.reap(child);
        });
        if let Some(ms) = timeout_ms {
            let (timed, timeout) = (Arc::clone(&process), Duration::from_millis(*ms));
            thread::spawn(move || timed.kill_after(timeout));
        }
        Ok(process)
    }

    /// Keeps what comes `from` the process, until it ends.
    fn keep<R: Read + Send + 'static>(
        self: &Arc<Self>,
        stream: Stream,
        mut from: R,
    ) -> thread::JoinHandle<()> {
        let process = Arc::clone(self);
        thread::spawn(move || {
            let mut data = vec![0; DATA_MAX];
            let mut at = 0;
            while let Ok(n @ 1..) = from.read(&mut data) {
                // With no room for it the pipe closes, as a full disk would
                // stop the process too.
                if process.file(stream).write_all_at(&data[..n], at).is_err() {
                    break;
                }
                at += n as u64;
                let mut state = process.state();
                match stream {
                    Stream::Stdout => state.stdout = at,
                    Stream::Stderr => state.stderr = at,
                }
                process.changed.notify_all();
            }
        })
    }

    /// Waits for the process to exit. Until it is reaped, with the state
    /// locked, no other process can have its ID, for `signal` to hit.
    fn reap(&self, mut child: Child) {
        // SAFETY: siginfo_t is plain data, valid zeroed.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let id = child.id();
        // SAFETY: waitid writes to `info`, and with WNOWAIT reaps nothing.
        while unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        } < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
        let mut state = self.state();
        state.status = child.wait().map_or(Status::Exited(-1), |status| {
            (status.code().map(Status::Exited))
                .or_else(|| status.signal().map(Status::Killed))
                .unwrap_or(Status::Exited(-1))
        });
        state.ended = Some(Instant::now());
        self.changed.notify_all();
    }

    fn kill_after(&self, timeout: Duration) {
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return;
        };
        let mut state = self.state();
        while state.status == Status::Running {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                drop(self.kill(libc::SIGKILL));
                return;
            }
            let waited = self.changed.wait_timeout(state, left);
            state = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    pub(crate) fn signal(&self, signal: i32) -> io::Result<()> {
        let state = self.state();
        if state.status == Status::Running {
            self.kill(signal)
        } else {
            Err(io::Error::other("it is done"))
        }
    }

    /// `signal`, with the state locked and the process not reaped.
    fn kill(&self, signal: i32) -> io::Result<()> {
        // SAFETY: kill takes no pointers.
        match unsafe { libc::kill(-self.pid, signal) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// The state once it is other than `seen`, or after `timeout`.
    pub(crate) fn wait(&self, seen: State, timeout: Duration) -> State {
        let state = self.state();
        let waited = self
            .changed
            .wait_timeout_while(state, timeout, |now| *now == seen);
        *waited.unwrap_or_else(PoisonError::into_inner).0
    }

    /// Reads what it wrote to `stream` from byte `at` on.
    pub(crate) fn read(&self, stream: Stream, at: u64, data: &mut [u8]) -> io::Result<usize> {
        self.file(stream).read_at(data, at)
    }

    const fn file(&self, stream: Stream) -> &File {
        match stream {
            Stream::Stdout => &self.stdout,
            Stream::Stderr => &self.stderr,
        }
    }
}

/// A new file that goes once it is closed.
fn unnamed() -> io::Result<File> {
    static NEXT: Mutex<u64> = Mutex::new(0);
    let n = {
        let mut next = lock(&NEXT);
        *next += 1;
        *next
    };
    let name = format!("guest-agent.{}.{n}", std::process::id());
    let path = std::env::temp_dir().join(name);
    let file = (File::options().read(true).write(true))
        .create_new(true)
        .open(&path)?;
    fs::remove_file(path)?;
    Ok(file)
}

/// Whether the far end of `socket` has closed it.
pub(crate) fn hung_up<S: AsRawFd>(socket: &S) -> bool {
    let mut byte = 0_u8;
    let flags = libc::MSG_PEEK | libc::MSG_DONTWAIT;
    // SAFETY: recv writes at most the one byte.
    let n = unsafe { libc::recv(socket.as_raw_fd(), (&raw mut byte).cast(), 1, flags) };
    n == 0 || n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Writes `data` to the process's input; an error if it is closed.
pub(crate) fn feed(stdin: &mut Option<ChildStdin>, data: &[u8]) -> io::Result<()> {
    let closed = || io::Error::new(io::ErrorKind::BrokenPipe, "its input is closed");
    stdin.as_mut().ok_or_else(closed)?.write_all(data)
}
