//! The kernel a bzImage has in it, `vmlinux`: an ELF program that starts as
//! it is, where a bzImage first decompresses itself, on the guest's time. It
//! goes where it was linked to: it is a bzImage's decompressor that would
//! pick another place, for KASLR.

use super::bzimage::{HEADER, INITRD_ADDR_MAX};
use crate::KernelError;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

pub(super) const MAGIC: [u8; 4] = *b"\x7fELF";
/// The file header, and the offsets of its fields.
const FILE_HEADER: usize = 64;
const CLASS: usize = 4;
const DATA: usize = 5;
const MACHINE: usize = 18;
const ENTRY: usize = 24;
const PHOFF: usize = 32;
const PHENTSIZE: usize = 54;
const PHNUM: usize = 56;
const CLASS_64: u8 = 2;
const LITTLE_ENDIAN: u8 = 1;
const X86_64: u16 = 62;
/// A program header, and the offsets of its fields.
const PROGRAM_HEADER: usize = 56;
const OFFSET: usize = 8;
const PADDR: usize = 24;
const FILESZ: usize = 32;
const MEMSZ: usize = 40;
const LOAD: u32 = 1;

/// The setup header that a `vmlinux` lacks: that it is one, and what Linux
/// has in a bzImage's for its alignment and for the initramfs.
const BOOT_FLAG: usize = 0x1fe;
const HDRS: usize = 0x202;
const KERNEL_ALIGNMENT: usize = 0x230;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Vmlinux {
    pub entry: u64,
    pub end: u64,
}

/// Loads the kernel in `file`, all of which must go at `lowest` or above.
/// Its BSS is left as it is, for Linux clears that itself.
pub(super) fn load(
    mem: &GuestMemoryMmap,
    file: &mut File,
    lowest: u64,
) -> Result<Vmlinux, KernelError> {
    let mut header = [0; FILE_HEADER];
    file.rewind()?;
    file.read_exact(&mut header)
        .map_err(|e| KernelError::Header("the ELF header", e))?;
    if !header.starts_with(&MAGIC)
        || header[CLASS] != CLASS_64
        || header[DATA] != LITTLE_ENDIAN
        || u16::from_le_bytes(field(&header, MACHINE)) != X86_64
        || usize::from(u16::from_le_bytes(field(&header, PHENTSIZE))) != PROGRAM_HEADER
    {
        return Err(KernelError::NotVmlinux);
    }
    let entry = u64::from_le_bytes(field(&header, ENTRY));
    let count = usize::from(u16::from_le_bytes(field(&header, PHNUM)));
    let mut programs = vec![0; count * PROGRAM_HEADER];
    file.seek(SeekFrom::Start(u64::from_le_bytes(field(&header, PHOFF))))?;
    file.read_exact(&mut programs)
        .map_err(|e| KernelError::Header("the program headers", e))?;

    let (mut end, mut entered) = (0, false);
    for program in programs.chunks_exact(PROGRAM_HEADER) {
        if u32::from_le_bytes(field(program, 0)) != LOAD {
            continue;
        }
        let [offset, start, len, size] =
            [OFFSET, PADDR, FILESZ, MEMSZ].map(|at| u64::from_le_bytes(field(program, at)));
        if start < lowest {
            return Err(KernelError::SegmentTooLow { start, lowest });
        }
        let segment = start
            ..start
                .checked_add(size.max(len))
                .ok_or(KernelError::SegmentWraps)?;
        file.seek(SeekFrom::Start(offset))?;
        mem.read_exact_volatile_from(GuestAddress(start), file, len as usize)
            .map_err(|source| KernelError::Segment { start, len, source })?;
        entered |= segment.contains(&entry);
        end = end.max(segment.end);
    }
    if !entered {
        return Err(KernelError::Entry(entry));
    }
    Ok(Vmlinux { entry, end })
}

pub(super) fn setup_header() -> [u8; HEADER.end - HEADER.start] {
    let mut header = [0; HEADER.end - HEADER.start];
    let mut set = |at: usize, value: &[u8]| {
        let at = at - HEADER.start;
        header[at..at + value.len()].copy_from_slice(value);
    };
    set(BOOT_FLAG, &0xaa55_u16.to_le_bytes());
    set(HDRS, b"HdrS");
    set(INITRD_ADDR_MAX, &0x7fff_ffff_u32.to_le_bytes());
    set(KERNEL_ALIGNMENT, &(16_u32 << 20).to_le_bytes());
    header
}

/// The field of `header` at `at`, one of the constants above.
fn field<const N: usize>(header: &[u8], at: usize) -> [u8; N] {
    header[at..at + N].try_into().unwrap()
}
