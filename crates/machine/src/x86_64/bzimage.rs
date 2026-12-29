//! The kernels x86-64 Linux builds: a bzImage, a real-mode part with a setup
//! header, and then the kernel (Linux's Documentation/arch/x86/boot.rst).
//! What is refused, and why, is in the words of `linux-loader`, whose own
//! parser is for x86-64 hosts alone.

use anyhow::{Error, Result, anyhow, ensure};
use std::ops::Range;

/// The setup header, by its place in a bzImage and the zero page alike.
pub(super) const HEADER: Range<usize> = 0x1f1..0x26c;
/// The highest address that the initramfs may have.
pub(super) const INITRD_ADDR_MAX: usize = 0x22c;
const SETUP_SECTS: usize = 0x1f1;
const MAGIC: usize = 0x202;
/// The major version of the boot protocol.
const VERSION: usize = 0x207;
const LOADFLAGS: usize = 0x211;
const CODE32_START: usize = 0x214;

const LOADED_HIGH: u8 = 1 << 0;
const SECTOR: usize = 512;

#[derive(Debug)]
pub(super) struct BzImage<'a> {
    pub header: [u8; HEADER.end - HEADER.start],
    /// The protected-mode kernel, and where it goes.
    pub kernel: &'a [u8],
    pub start: u64,
    pub end: u64,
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
            kernel: &[],
            start: 0,
            end: 0,
        };
        ensure!(
            image.field(MAGIC) == *b"HdrS"
                && image.field::<1>(VERSION)[0] >= 2
                && image.field::<1>(LOADFLAGS)[0] & LOADED_HIGH != 0,
            refused("Invalid bzImage")
        );
        let sectors = match image.field(SETUP_SECTS) {
            [0] => 4,
            [n] => usize::from(n),
        };
        // At most 256 sectors.
        image.kernel = file
            .get((sectors + 1) * SECTOR..)
            .ok_or_else(|| refused("Underflow occurred during an arithmetic operation"))?;
        image.start = u32_at(&image.header, CODE32_START).into();
        ensure!(
            image.start >= lowest,
            "Kernel Loader: invalid kernel start address"
        );
        image.end = (image.start)
            .checked_add(image.kernel.len() as u64)
            .ok_or_else(|| refused("Overflow occurred during an arithmetic operation"))?;
        Ok(image)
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

pub(super) fn refused(why: &str) -> Error {
    anyhow!(
        "Kernel Loader: failed to load bzImage kernel image: Kernel Loader: {why}: \
         Kernel Loader: {why}"
    )
}
