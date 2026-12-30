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
use std::fmt::Debug;
use std::io;
use std::ops::Range;
use std::sync::Arc;
use vm_memory::{FileOffset, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

/// What the vCPUs reach of memory that is there for a hot-plug region, a
/// block at a time: at first none.
pub trait HotplugBlocks: Debug + Send + Sync {
    /// Has the vCPUs reach the block at `gpa`.
    fn map(&self, gpa: u64) -> io::Result<()>;
    /// Has them reach nothing there: once this returns, none does.
    fn unmap(&self, gpa: u64) -> io::Result<()>;
}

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
    host::fix_size(&file)?;
    let ram = GuestMemoryMmap::from_ranges_with_files(&regions).map_err(io::Error::other)?;
    host::advise_huge_pages(&ram);
    host::exclude_from_core_dumps(&ram)?;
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
    host::exclude_from_core_dumps(&ram)?;
    Ok(ram)
}

/// Gives `range`, whole host pages in one piece of `ram`, back to the host.
///
/// It then reads as zeros, until it is written again. Neither a VM nor a
/// device may have it mapped, which would keep the old pages. On macOS, only
/// private memory: nothing takes pages out of a shared
/// memory object that is still open.
pub fn discard(ram: &GuestMemoryMmap, range: &Range<u64>) -> io::Result<()> {
    let len = range.end - range.start;
    let missing = || io::Error::from(io::ErrorKind::InvalidInput);
    let region = ram.find_region(GuestAddress(range.start));
    let region = region.ok_or_else(missing)?;
    let at = range.start - region.start_addr().0;
    if len > region.len() - at {
        return Err(missing());
    }
    let addr = region.as_ptr().wrapping_add(at as usize);
    let shared = region.file_offset().is_some();
    // SAFETY: the range is within the region's own mapping. Its bytes are
    // the guest's, of which the VMM keeps no reference.
    unsafe { host::discard(addr.cast(), len as usize, shared) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm_memory::Bytes;

    const LEN: u64 = 8 << 20;
    const BASE: u64 = 1 << 30;

    /// How much of the memory `ram` has at `BASE` is resident.
    fn resident(ram: &GuestMemoryMmap) -> u64 {
        let region = ram.find_region(GuestAddress(BASE)).unwrap();
        // SAFETY: it only asks, and returns a positive number.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.cast_unsigned();
        let mut pages = vec![0; (region.len() / page) as usize];
        // SAFETY: `pages` has a byte for each page of the mapping.
        let ok = unsafe {
            libc::mincore(
                region.as_ptr().cast(),
                region.len() as usize,
                pages.as_mut_ptr(),
            )
        };
        assert_eq!(ok, 0);
        pages.iter().filter(|p| **p & 1 != 0).count() as u64 * page
    }

    #[test]
    fn a_discard_frees_the_memory() {
        let ranges = [0..LEN, BASE..BASE + LEN];
        let shared = shared(&ranges).unwrap();
        for ram in [private(&ranges).unwrap(), shared] {
            for base in [0, BASE] {
                ram.write_slice(&vec![1; LEN as usize], GuestAddress(base))
                    .unwrap();
            }
            assert_eq!(resident(&ram), LEN);
            let half = BASE + LEN / 4..BASE + LEN * 3 / 4;
            let shared = ram.iter().all(|r| r.file_offset().is_some());
            let discarded = discard(&ram, &half);
            if cfg!(target_os = "macos") && shared {
                assert_eq!(discarded.unwrap_err().kind(), io::ErrorKind::Unsupported);
                continue;
            }
            discarded.unwrap();
            assert_eq!(resident(&ram), LEN / 2);
            let read = |at| ram.read_obj::<u8>(GuestAddress(at)).unwrap();
            assert_eq!(
                [half.start - 1, half.start, half.end - 1, half.end].map(read),
                [1, 0, 0, 1]
            );
            assert_eq!(read(half.start - BASE), 1, "of other memory");
        }
    }

    #[test]
    fn no_other_process_can_resize_shared_memory() {
        let ram = shared(&[0..LEN, BASE..BASE + LEN]).unwrap();
        let region = ram.find_region(GuestAddress(0)).unwrap();
        let file = region.file_offset().unwrap().file();
        for len in [0, LEN, LEN * 4] {
            assert!(file.set_len(len).is_err(), "{len}");
        }
        assert_eq!(file.metadata().unwrap().len(), LEN * 2);
    }

    #[test]
    fn a_discard_is_within_one_piece() {
        let ram = private(&[0..LEN, BASE..BASE + LEN]).unwrap();
        for range in [LEN..LEN + 0x4000, LEN - 0x4000..LEN + 0x4000, 0..BASE + LEN] {
            assert!(discard(&ram, &range).is_err(), "{range:x?}");
        }
    }
}
