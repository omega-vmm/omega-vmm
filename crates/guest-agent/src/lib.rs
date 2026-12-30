//! `guest-agent`, which does in a guest what a program on the host asks: it
//! runs programs, reads and writes files, and connects to TCP ports. It
//! knows nothing of who asks, nor what for; `guest-client` is the host's
//! side.
//!
//! The agent listens on the guest's vsock port `PORT`. Each connection asks
//! one thing, in `frame`s: a `Call` first, then what the `Request` says
//! follows, and an `Answer` last. Nothing but a connection's own request
//! ends with it: a process goes on, and another connection can take up its
//! output where the last left off, unless it was started `attached`.
//!
//! What the guest can reach through the agent is nothing: it only answers.

pub mod frame;
mod process;
mod server;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub use server::Agent;

pub const PORT: u32 = 9000;

/// The version of all this. The agent refuses a client of another: it may be
/// in an image older than the client.
pub const VERSION: u32 = 2;

/// How a connection begins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    pub version: u32,
    pub request: Request,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Whether the agent is there; `Reply::Hello`.
    Hello,
    /// Starts a process; `Reply::Started`.
    Start(Start),
    /// What a process wrote, from the byte `stdout` of its standard output
    /// and `stderr` of its standard error on: data frames of each, then
    /// `Reply::Status`. With `follow` that is once the process is done, else
    /// once there is no more for now.
    Output {
        process: u64,
        stdout: u64,
        stderr: u64,
        follow: bool,
    },
    /// The data frames that follow are for the process's standard input,
    /// which an empty one closes; then `Reply::Done`. A connection that ends
    /// before leaves it open for another.
    Input { process: u64 },
    /// Sends a signal, by Linux's number, to the process and those it
    /// started, but for any that left its process group; `Reply::Done`.
    Signal { process: u64, signal: i32 },
    /// A file, in data frames; then `Reply::Done`.
    Read(PathBuf),
    /// The data frames that follow, up to an empty one, are what the file is
    /// to have in place of what it has. If given, `mode` is its permissions
    /// before it has any of them; `Reply::Done`.
    Write { path: PathBuf, mode: Option<u32> },
    /// The names in a directory, sorted; `Reply::Names`.
    List(PathBuf),
    /// A path without its symbolic links; `Reply::Path`.
    Resolve(PathBuf),
    /// Connects to a TCP address, `HOST:PORT`, as the guest reaches it;
    /// `Reply::Done`, after which the connection is that one, without frames.
    Forward(String),
}

/// A process to start: a program and its arguments, in a process group of
/// its own.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    pub command: Vec<String>,
    /// The agent's if not given.
    pub cwd: Option<PathBuf>,
    /// Besides the agent's own variables.
    pub env: BTreeMap<String, String>,
    /// The agent's, which is root, if not given.
    pub user: Option<User>,
    /// Whether it has an input, for `Request::Input`, or an empty one.
    pub stdin: bool,
    /// Whether to kill it, and those it started, once a connection that
    /// follows its output ends before it does: as when a terminal closes.
    pub attached: bool,
    /// When to kill it and those it started.
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub uid: u32,
    pub gid: u32,
}

/// What was asked for, or why it could not be had.
pub type Answer = Result<Reply, String>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    /// Processes are numbered anew each time the guest boots, of which this
    /// is Linux's ID.
    Hello {
        boot_id: String,
    },
    Started {
        process: u64,
    },
    Status(Status),
    Names(Vec<String>),
    Path(PathBuf),
    Done,
}

/// Whether a process is done: it has exited, and none that it started has
/// its output open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Running,
    /// With this exit status.
    Exited(i32),
    /// By this signal.
    Killed(i32),
}
