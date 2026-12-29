//! macOS has no taps.

use std::fs::File;
use std::io;

fn unsupported<T>() -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "macOS has no taps: give a network device a socket",
    ))
}

pub(super) fn open(_name: &str, _queues: usize) -> io::Result<Vec<File>> {
    unsupported()
}

pub(super) fn set_features(_tap: &File, _features: u64) -> io::Result<()> {
    unsupported()
}

pub(super) fn set_queue(_tap: &File, _attach: bool) -> io::Result<()> {
    unsupported()
}
