use log::debug;
use std::fs::File;
use std::io;
use std::os::fd::FromRawFd;
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

pub(super) fn unnamed_file() -> io::Result<File> {
    // SAFETY: memfd_create takes a NUL-terminated name and returns a new fd
    // or -1.
    let fd = unsafe { libc::memfd_create(c"guest-ram".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) fn advise_huge_pages(ram: &GuestMemoryMmap) {
    for r in ram.iter() {
        // SAFETY: the advice is for a region's own mapping, and changes none
        // of its contents.
        let failed =
            unsafe { libc::madvise(r.as_ptr().cast(), r.len() as usize, libc::MADV_HUGEPAGE) != 0 };
        if failed {
            debug!("no huge pages: {}", io::Error::last_os_error());
        }
    }
}
