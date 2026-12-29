use std::fs::File;
use std::io;

fn unsupported<T>() -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "macOS has no taps: give a network device a socket",
    ))
}

/// Fails.
pub fn open(_name: &str) -> io::Result<File> {
    unsupported()
}

/// Fails.
pub fn open_virtio(_name: &str, _queues: usize) -> io::Result<Vec<File>> {
    unsupported()
}

/// Fails.
pub fn set_offload(_tap: &File, _flags: u32) -> io::Result<()> {
    unsupported()
}

/// Fails.
pub fn set_queue(_tap: &File, _attach: bool) -> io::Result<()> {
    unsupported()
}
