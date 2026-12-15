//! Memory for a device to reach by DMA.

use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::ptr::{self, NonNull};
use vfio_ioctls::{DmaMapFlags, VfioIommufd};

pub(crate) const PAGE: usize = 4096;

/// Anonymous pages, present from the start.
#[derive(Debug)]
pub(crate) struct Pages {
    ptr: NonNull<u8>,
    len: usize,
}

impl Pages {
    pub(crate) fn new(n: usize) -> Result<Self> {
        let len = n * PAGE;
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_POPULATE;
        // SAFETY: a new mapping, overlapping nothing.
        let p = unsafe { libc::mmap(ptr::null_mut(), len, prot, flags, -1, 0) };
        ensure!(
            p != libc::MAP_FAILED,
            "mmap: {}",
            io::Error::last_os_error()
        );
        let ptr = NonNull::new(p.cast()).context("mmap at 0")?;
        Ok(Self { ptr, len })
    }

    pub(crate) fn addr(&self) -> u64 {
        self.ptr.as_ptr() as u64
    }

    /// Lets the devices in `ioas` read and write these pages at `iova`.
    pub(crate) fn map(&self, ioas: &VfioIommufd, iova: u64) -> Result<()> {
        let flags = DmaMapFlags::READ | DmaMapFlags::WRITE;
        // SAFETY: every access to the pages is volatile, and the IOMMU keeps
        // them pinned while mapped, even past `self`.
        let mapped =
            unsafe { ioas.vfio_dma_map_with_flags(iova, self.len, self.ptr.as_ptr(), flags) };
        mapped.with_context(|| format!("map {iova:#x}"))
    }

    pub(crate) const fn len(&self) -> u64 {
        self.len as u64
    }

    /// The device writes these behind the compiler's back, so every access
    /// is volatile.
    pub(crate) fn read(&self, at: usize, len: usize) -> Vec<u8> {
        assert!(at + len <= self.len);
        // SAFETY: within the mapping, which lives as long as `self`.
        (at..at + len)
            .map(|i| unsafe { self.ptr.as_ptr().wrapping_add(i).read_volatile() })
            .collect()
    }

    pub(crate) fn write(&self, at: usize, data: &[u8]) {
        assert!(at + data.len() <= self.len);
        for (i, &b) in data.iter().enumerate() {
            // SAFETY: within the mapping, which lives as long as `self`.
            unsafe { self.ptr.as_ptr().wrapping_add(at + i).write_volatile(b) };
        }
    }

    pub(crate) fn zero(&self) {
        self.write(0, &vec![0; self.len]);
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.read(0, self.len).iter().all(|&b| b == 0)
    }

    /// Where the first page is in guest physical memory.
    pub(crate) fn phys(&self) -> Result<u64> {
        let pagemap = File::open("/proc/self/pagemap")?;
        let mut entry = [0; 8];
        pagemap.read_exact_at(&mut entry, self.addr() / PAGE as u64 * 8)?;
        let entry = u64::from_le_bytes(entry);
        ensure!(entry >> 63 == 1, "page not present");
        let pfn = entry & ((1 << 55) - 1);
        ensure!(pfn != 0, "no PFN: pagemap hides it from all but root");
        Ok(pfn * PAGE as u64)
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        // SAFETY: the mapping `new` made, which nothing uses past here.
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}
