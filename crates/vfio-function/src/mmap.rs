use crate::DmaMapFlags;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;

/// A shared mapping of part of a file.
#[derive(Debug)]
pub(crate) struct Mmap {
    pub(crate) addr: NonNull<u8>,
    pub(crate) len: usize,
}

// SAFETY: the mapping is only an address range; nothing aliases it as a
// Rust reference.
unsafe impl Send for Mmap {}

impl Mmap {
    pub(crate) fn new(file: &File, offset: u64, len: u64, flags: DmaMapFlags) -> io::Result<Self> {
        let prot = if flags.contains(DmaMapFlags::WRITE) {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_READ
        };
        let len = usize::try_from(len).map_err(io::Error::other)?;
        let offset = libc::off_t::try_from(offset).map_err(io::Error::other)?;
        // SAFETY: a new shared mapping, at an address the kernel chooses,
        // of a file that the mapping keeps open.
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                prot,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                offset,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let addr = NonNull::new(addr.cast()).ok_or_else(|| io::Error::other("mmap at 0"))?;
        Ok(Self { addr, len })
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        // SAFETY: the mapping `new` made, which nothing uses any more.
        unsafe { libc::munmap(self.addr.as_ptr().cast(), self.len) };
    }
}
