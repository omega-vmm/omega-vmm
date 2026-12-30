//! The kernels x86-64 Linux builds: a bzImage, a real-mode part with a setup
//! header, and then the kernel (Linux's Documentation/arch/x86/boot.rst).

use anyhow::{Context, Result, ensure};
use std::ops::Range;

/// The setup header, by its place in a bzImage and the zero page alike.
pub(super) const HEADER: Range<usize> = 0x1f1..0x26c;
/// The highest address that the initramfs may have.
pub(super) const INITRD_ADDR_MAX: usize = 0x22c;
const SETUP_SECTS: usize = 0x1f1;
const MAGIC: usize = 0x202;
/// The version of the boot protocol, the major one in its high byte.
const VERSION: usize = 0x206;
const LOADFLAGS: usize = 0x211;
const CODE32_START: usize = 0x214;

const KERNEL_ALIGNMENT: usize = 0x230;
const RELOCATABLE_KERNEL: usize = 0x234;
const XLOADFLAGS: usize = 0x236;
const CMDLINE_SIZE: usize = 0x238;
const PREF_ADDRESS: usize = 0x258;
const INIT_SIZE: usize = 0x260;

const LOADED_HIGH: u8 = 1 << 0;
/// The kernel has a 64-bit entry point, which `XLOADFLAGS` says from
/// version 2.12 on.
const KERNEL_64: u8 = 1 << 0;
const VERSION_2_12: u16 = 0x020c;
const SECTOR: usize = 512;

#[derive(Debug)]
pub(super) struct BzImage<'a> {
    pub header: [u8; HEADER.end - HEADER.start],
    /// The protected-mode kernel, and where it goes.
    pub code: &'a [u8],
    pub start: u64,
    /// Where the memory ends that the kernel takes until it has read the
    /// memory map: it unpacks itself, to where it may not start.
    pub end: u64,
    /// The longest command line it takes, without the NUL at its end.
    pub cmdline_max: usize,
}

impl<'a> BzImage<'a> {
    /// The kernel in `file`, which must go at `lowest` or above.
    pub(super) fn parse(file: &'a [u8], lowest: u64) -> Result<Self> {
        // What a file that ends within the header lacks of it is zero.
        let mut header = [0; HEADER.end - HEADER.start];
        for (to, from) in header.iter_mut().zip(file.iter().skip(HEADER.start)) {
            *to = *from;
        }
        let mut image = Self {
            header,
            code: &[],
            start: 0,
            end: 0,
            cmdline_max: 0,
        };
        let version = u16::from_le_bytes(image.field(VERSION));
        ensure!(
            image.field(MAGIC) == *b"HdrS"
                && version >= 0x0200
                && image.field::<1>(LOADFLAGS)[0] & LOADED_HIGH != 0,
            "not a bzImage"
        );
        let sectors = match image.field(SETUP_SECTS) {
            [0] => 4,
            [n] => usize::from(n),
        };
        // At most 256 sectors.
        image.code = file.get((sectors + 1) * SECTOR..).context("truncated")?;
        ensure!(
            version >= VERSION_2_12 && image.field::<1>(XLOADFLAGS)[0] & KERNEL_64 != 0,
            "not a 64-bit kernel of Linux 3.8 or later"
        );
        image.start = u32_at(&image.header, CODE32_START).into();
        ensure!(image.start >= lowest, "it starts below {lowest:#x}");
        image.cmdline_max = u32_at(&image.header, CMDLINE_SIZE) as usize;
        let loaded = image.start + image.code.len() as u64;
        image.end = loaded.max(image.unpacked_end().context("it has no place to unpack")?);
        Ok(image)
    }

    /// The end of the memory it unpacks itself in, as its `startup_64` finds
    /// it.
    fn unpacked_end(&self) -> Option<u64> {
        let preferred = u64::from_le_bytes(self.field(PREF_ADDRESS));
        let at = if self.field(RELOCATABLE_KERNEL) == [0] {
            preferred
        } else {
            let alignment = u64::from(u32_at(&self.header, KERNEL_ALIGNMENT));
            (self.start.checked_next_multiple_of(alignment)?).max(preferred)
        };
        at.checked_add(u32_at(&self.header, INIT_SIZE).into())
    }

    /// The field of the header at `at`, one of the constants above.
    fn field<const N: usize>(&self, at: usize) -> [u8; N] {
        field(&self.header, at)
    }
}

pub(super) fn u32_at(header: &[u8; HEADER.end - HEADER.start], at: usize) -> u32 {
    u32::from_le_bytes(field(header, at))
}

fn field<const N: usize>(header: &[u8; HEADER.end - HEADER.start], at: usize) -> [u8; N] {
    let at = at - HEADER.start;
    header[at..at + N].try_into().unwrap()
}
