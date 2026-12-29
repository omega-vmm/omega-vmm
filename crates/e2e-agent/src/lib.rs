//! What a test on the host asks of its guest: a `Request` a line, as JSON,
//! each answered by a line, a `Reply`. The guest connects to the host's
//! vsock port `PORT` once it is up, and powers off once the host hangs up.
//!
//! The requests are what any test needs, and know nothing of one. What
//! takes code in the guest is a program of its own, for `Exec` to run.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const PORT: u32 = 9000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// The text of a file.
    Read(PathBuf),
    /// Writes text to a file, in place of what it has.
    Write(PathBuf, String),
    /// The names in a directory, sorted, a line each.
    List(PathBuf),
    /// A path without its symbolic links.
    Resolve(PathBuf),
    /// Runs a program, which must succeed; what it wrote to standard output.
    Exec(Vec<String>),
}

/// What was asked for, or why it could not be had.
pub type Reply = Result<String, String>;
