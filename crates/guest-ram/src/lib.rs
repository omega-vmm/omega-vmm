//! Guest RAM: memory of the host's, with huge pages where it has them.

#![deny(missing_docs)]

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use linux as host;
#[cfg(target_os = "macos")]
use macos as host;
use std::io;
use std::ops::Range;
use std::sync::Arc;
use vm_memory::{FileOffset, GuestAddress, GuestMemoryMmap};

/// Guest RAM at `ranges`, all in one file without a name, so vfio-user
/// devices can map it for DMA. Each range must be of whole host pages.
pub fn shared(ranges: &[Range<u64>]) -> io::Result<GuestMemoryMmap> {
    let file = Arc::new(host::unnamed_file()?);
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
    host::advise_huge_pages(&ram);
    Ok(ram)
}

/// Guest RAM at `ranges` that no other process can map, nor a device
/// server: Linux gives it huge pages by default, as it does not to a memfd.
pub fn private(ranges: &[Range<u64>]) -> io::Result<GuestMemoryMmap> {
    let regions: Vec<_> = (ranges.iter())
        .map(|r| (GuestAddress(r.start), (r.end - r.start) as usize))
        .collect();
    let ram = GuestMemoryMmap::from_ranges(&regions).map_err(io::Error::other)?;
    host::advise_huge_pages(&ram);
    Ok(ram)
}
