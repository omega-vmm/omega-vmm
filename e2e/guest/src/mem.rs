//! Memory for a device to reach by DMA: anonymous pages, or a device's own,
//! such as p2pmem.

use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::ptr::{self, NonNull};
use vfio_ioctls::{DmaMapFlags, VfioIommufd};

pub(crate) const PAGE: usize = 4096;

/// Pages mapped into this process, present from the start.
#[derive(Debug)]
pub(crate) struct Pages {
    ptr: NonNull<u8>,
    len: usize,
}

impl Pages {
    /// `n` anonymous pages.
    pub(crate) fn new(n: usize) -> Result<Self> {
        Self::map_pages(n, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1)
    }

    /// `n` pages of `file`, shared with whatever else maps it.
    pub(crate) fn of(file: &File, n: usize) -> Result<Self> {
        Self::map_pages(n, libc::MAP_SHARED, file.as_raw_fd())
    }

    fn map_pages(n: usize, flags: i32, fd: i32) -> Result<Self> {
        let len = n * PAGE;
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        // SAFETY: a new mapping, overlapping nothing.
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                prot,
                flags | libc::MAP_POPULATE,
                fd,
                0,
            )
        };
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

    /// The pages as a buffer for a system call to fill or take from, such as
    /// `O_DIRECT` I/O, which a device then reaches by DMA.
    pub(crate) const fn io_buf(&mut self) -> &mut [u8] {
        // SAFETY: the mapping, which lives as long as the borrow of `self`,
        // and which the caller only hands to the kernel.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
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
    /// is volatile; and 8 bytes wide where it can be, since each access to a
    /// device's own memory is a transaction.
    pub(crate) fn read(&self, at: usize, len: usize) -> Vec<u8> {
        assert!(at + len <= self.len);
        let base = self.ptr.as_ptr().wrapping_add(at);
        #[expect(clippy::cast_ptr_alignment, reason = "read so only if aligned")]
        let words = base.cast::<u64>();
        if !words.is_aligned() || !len.is_multiple_of(8) {
            // SAFETY: within the mapping, which lives as long as `self`.
            return (0..len)
                .map(|i| unsafe { base.wrapping_add(i).read_volatile() })
                .collect();
        }
        // SAFETY: aligned and within the mapping, which lives as long as
        // `self`.
        (0..len / 8)
            .flat_map(|i| unsafe { words.wrapping_add(i).read_volatile() }.to_ne_bytes())
            .collect()
    }

    pub(crate) fn write(&self, at: usize, data: &[u8]) {
        assert!(at + data.len() <= self.len);
        for (i, &b) in data.iter().enumerate() {
            // SAFETY: within the mapping, which lives as long as `self`.
            unsafe { self.ptr.as_ptr().wrapping_add(at + i).write_volatile(b) };
        }
    }

    /// The register at `at`, in one access.
    pub(crate) fn read32(&self, at: usize) -> u32 {
        // SAFETY: aligned and within the mapping, which lives as long as
        // `self`.
        unsafe { self.reg(at).read_volatile() }
    }

    /// Writes the register at `at`, in one access.
    pub(crate) fn write32(&self, at: usize, value: u32) {
        // SAFETY: aligned and within the mapping, which lives as long as
        // `self`.
        unsafe { self.reg(at).write_volatile(value) };
    }

    #[expect(clippy::cast_ptr_alignment, reason = "pages, at a multiple of 4")]
    fn reg(&self, at: usize) -> *mut u32 {
        assert!(at.is_multiple_of(4) && at + 4 <= self.len);
        self.ptr.as_ptr().wrapping_add(at).cast::<u32>()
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
