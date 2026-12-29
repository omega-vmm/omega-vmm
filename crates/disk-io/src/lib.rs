//! Reads and writes of a disk in place, many requests at a time: a [`Ring`]
//! is an `io_uring` on Linux, threads on macOS. And [`LEN_MAX`], which the
//! system calls for any vectored I/O differ in.

#![deny(missing_docs)]

#[cfg(target_os = "macos")]
mod threads;
#[cfg(target_os = "linux")]
mod uring;

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
#[cfg(target_os = "macos")]
use threads as host;
#[cfg(target_os = "linux")]
use uring as host;

pub use host::{LEN_MAX, Ring, direct_block};

/// What the offset and length of a request are multiples of, at least.
pub const SECTOR: u32 = 512;

/// What a request asks of a disk, at an offset in bytes.
#[derive(Clone, Copy, Debug)]
pub enum Op {
    /// Fills the request's memory.
    Read(u64),
    /// Writes what is in the request's memory.
    Write(u64),
    /// Has the disk itself keep what was written.
    Flush,
}

/// The disk at `path`; `direct` if [`direct_block`] is to be asked of it.
/// Fails if the host has no `Ring` for such a file.
pub fn open(path: &Path, readonly: bool, direct: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(!readonly)
        .custom_flags(if direct { host::O_DIRECT } else { 0 })
        .open(path)?;
    host::check(&file)?;
    Ok(file)
}
