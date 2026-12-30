use log::debug;
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use vm_memory::{GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

pub(super) fn unnamed_file() -> io::Result<File> {
    let flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
    // SAFETY: memfd_create takes a NUL-terminated name and returns a new fd
    // or -1.
    let fd = unsafe { libc::memfd_create(c"guest-ram".as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Has `file`, from `unnamed_file`, keep its size: a process that shares it
/// could else shorten it, and what the VMM then reads kills the VMM.
pub(super) fn fix_size(file: &File) -> io::Result<()> {
    let seals = libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    // SAFETY: F_ADD_SEALS takes no pointers.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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

/// Shared memory goes from the file, and so from every mapping of it.
///
/// # Safety
///
/// The `len` bytes at `addr` are a mapping's, and nothing relies on what
/// they hold.
pub(super) unsafe fn discard(addr: *mut c_void, len: usize, shared: bool) -> io::Result<()> {
    let advice = if shared {
        libc::MADV_REMOVE
    } else {
        libc::MADV_DONTNEED
    };
    // SAFETY: as the caller says.
    if unsafe { libc::madvise(addr, len, advice) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
