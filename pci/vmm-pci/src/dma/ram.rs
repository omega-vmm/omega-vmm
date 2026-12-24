use log::debug;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::FromRawFd;
use std::sync::Arc;
use vm_memory::{FileOffset, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

/// Guest RAM at `ranges`, all in one memfd, so vfio-user devices can map
/// it for DMA.
pub fn ram(ranges: &[Range<u64>]) -> io::Result<GuestMemoryMmap> {
    // SAFETY: memfd_create takes a NUL-terminated name and returns a new fd
    // or -1.
    let fd = unsafe { libc::memfd_create(c"guest-ram".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a new descriptor that nothing else owns.
    let file = Arc::new(unsafe { File::from_raw_fd(fd) });
    let mut offset = 0;
    let mut regions = Vec::new();
    for r in ranges {
        let len = r.end - r.start;
        let at = FileOffset::from_arc(Arc::clone(&file), offset);
        regions.push((GuestAddress(r.start), len as usize, Some(at)));
        offset += len;
    }
    file.set_len(offset)?;
    let ram = GuestMemoryMmap::from_ranges_with_files(&regions).map_err(io::Error::other)?;
    advise_huge_pages(&ram);
    Ok(ram)
}

/// Guest RAM at `ranges` that no other process can map, nor a `Mapper`: the
/// kernel gives it huge pages by default, as it does not to a memfd.
pub fn private_ram(ranges: &[Range<u64>]) -> io::Result<GuestMemoryMmap> {
    let regions: Vec<_> = (ranges.iter())
        .map(|r| (GuestAddress(r.start), (r.end - r.start) as usize))
        .collect();
    let ram = GuestMemoryMmap::from_ranges(&regions).map_err(io::Error::other)?;
    advise_huge_pages(&ram);
    Ok(ram)
}

fn advise_huge_pages(ram: &GuestMemoryMmap) {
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
