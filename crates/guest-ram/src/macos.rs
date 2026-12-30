use std::ffi::{CString, c_void};
use std::fs::File;
use std::io;
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicU32, Ordering};
use vm_memory::GuestMemoryMmap;

/// A shared memory object, whose name goes as soon as it is open.
pub(super) fn unnamed_file() -> io::Result<File> {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let name = CString::new(format!("/omega-{}-{n}", std::process::id()))?;
    let flags = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL;
    let mode: libc::c_uint = 0o600;
    // SAFETY: shm_open takes a NUL-terminated name and returns a new fd,
    // closed on exec, or -1.
    let fd = unsafe { libc::shm_open(name.as_ptr(), flags, mode) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a new descriptor that nothing else owns.
    let file = unsafe { File::from_raw_fd(fd) };
    // SAFETY: shm_unlink takes a NUL-terminated name.
    if unsafe { libc::shm_unlink(name.as_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

/// macOS gives a shared memory object a size only once.
#[expect(clippy::unnecessary_wraps, reason = "Linux has to be asked")]
pub(super) const fn fix_size(_file: &File) -> io::Result<()> {
    Ok(())
}

/// macOS picks the size of the pages itself.
pub(super) const fn advise_huge_pages(_ram: &GuestMemoryMmap) {}

/// macOS has no such advice; it dumps core only if asked to.
#[expect(clippy::unnecessary_wraps, reason = "Linux may refuse")]
pub(super) const fn exclude_from_core_dumps(_ram: &GuestMemoryMmap) -> io::Result<()> {
    Ok(())
}

/// Maps new memory in its place: `madvise` leaves pages that a VM has had
/// mapped as they are.
///
/// # Safety
///
/// The `len` bytes at `addr` are a mapping's, and nothing relies on what
/// they hold.
pub(super) unsafe fn discard(addr: *mut c_void, len: usize, shared: bool) -> io::Result<()> {
    if shared {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let flags = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE | libc::MAP_FIXED;
    let prot = libc::PROT_READ | libc::PROT_WRITE;
    // SAFETY: it replaces only what the caller says it may.
    if unsafe { libc::mmap(addr, len, prot, flags, -1, 0) } == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
