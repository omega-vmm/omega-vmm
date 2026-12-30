//! Direct boot of a bzImage in 64-bit mode (Linux boot protocol 2.12+).

use super::bzimage::{self, BzImage, HEADER, INITRD_ADDR_MAX};
use super::layout::{
    ACPI_SHUTDOWN, BOOT_STACK, CMDLINE, CMDLINE_MAX, EBDA, ECAM, GDT, HIMEM, PD, PDPT, PML4,
    RESET_VECTOR, ZERO_PAGE,
};
use super::power::RESET_VALUE;
use crate::Linux;
use crate::initramfs::Initramfs;
use anyhow::{Context, Result, ensure};
use std::ops::Range;
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;
/// The 64-bit entry point, from the start of the protected-mode kernel.
const STARTUP_64: u64 = 0x200;

/// The zero page (Linux's Documentation/arch/x86/zero-page.rst): what it has
/// besides a kernel's setup header.
const ACPI_RSDP_ADDR: usize = 0x70;
const E820_ENTRIES: usize = 0x1e8;
const E820_TABLE: usize = 0x2d0;
const E820_ENTRY: usize = 20;
const E820_MAX: usize = 128;
/// The fields of the header that a boot loader sets.
const TYPE_OF_LOADER: usize = 0x210;
const RAMDISK_IMAGE: usize = 0x218;
const RAMDISK_SIZE: usize = 0x21c;
const CMD_LINE_PTR: usize = 0x228;

/// Loads the kernel, initramfs and command line; returns the entry point.
pub(super) fn load(mem: &GuestMemoryMmap, linux: Linux<'_>, rsdp: u64) -> Result<u64> {
    let cmdline = linux.cmdline.trim();
    let ram: Vec<Range<u64>> = mem
        .iter()
        .map(|r| r.start_addr().0..r.start_addr().0 + r.len())
        .collect();
    let path = linux.kernel.display();
    let file = std::fs::read(linux.kernel).with_context(|| path.to_string())?;
    let kernel = BzImage::parse(&file, HIMEM).with_context(|| format!("loading {path}"))?;
    ensure!(
        kernel.end <= ram[0].end
            && mem
                .write_slice(kernel.code, GuestAddress(kernel.start))
                .is_ok(),
        "{path} does not fit in the VM's memory"
    );

    ensure!(
        cmdline.bytes().all(|b| matches!(b, b' '..=b'~')),
        "the command line has more than printable ASCII"
    );
    let cmdline_max = kernel.cmdline_max.min(CMDLINE_MAX - 1);
    ensure!(
        cmdline.len() <= cmdline_max,
        "a command line of {} bytes: Linux takes up to {cmdline_max}",
        cmdline.len()
    );
    mem.write_slice(&[cmdline.as_bytes(), b"\0"].concat(), GuestAddress(CMDLINE))?;

    let mut page = [0; 0x1000];
    let mut set = |at: usize, value: &[u8]| page[at..at + value.len()].copy_from_slice(value);
    set(HEADER.start, &kernel.header);
    set(ACPI_RSDP_ADDR, &rsdp.to_le_bytes());
    set(TYPE_OF_LOADER, &[0xff]);
    set(CMD_LINE_PTR, &(CMDLINE as u32).to_le_bytes());
    if !linux.initramfs.is_empty() {
        let initramfs = Initramfs::open(linux.initramfs)?;
        let len = initramfs.len;
        let highest = bzimage::u32_at(&kernel.header, INITRD_ADDR_MAX);
        let top = ram[0].end.min(u64::from(highest) + 1);
        let at = top
            .checked_sub(len)
            .map(|at| at & !0xfff)
            .filter(|at| *at >= kernel.end)
            .context("initramfs does not fit in low memory")?;
        initramfs.load(mem, at)?;
        set(RAMDISK_IMAGE, &(at as u32).to_le_bytes());
        set(RAMDISK_SIZE, &(len as u32).to_le_bytes());
    }

    let mut e820 = vec![(0, EBDA, E820_RAM), (EBDA, HIMEM - EBDA, E820_RESERVED)];
    e820.push((HIMEM, ram[0].end - HIMEM, E820_RAM));
    e820.extend(
        ram[1..]
            .iter()
            .map(|r| (r.start, r.end - r.start, E820_RAM)),
    );
    e820.push((ECAM.start, ECAM.end - ECAM.start, E820_RESERVED));
    assert!(e820.len() <= E820_MAX, "RAM is in few pieces");
    set(E820_ENTRIES, &[e820.len() as u8]);
    for (n, &(addr, size, type_)) in e820.iter().enumerate() {
        let at = E820_TABLE + n * E820_ENTRY;
        set(at, &addr.to_le_bytes());
        set(at + 8, &size.to_le_bytes());
        set(at + 16, &type_.to_le_bytes());
    }
    mem.write_slice(&page, GuestAddress(ZERO_PAGE))?;

    mem.write_slice(&reset_code(), GuestAddress(RESET_VECTOR))?;
    write_page_tables(mem)?;
    mem.write_slice(&gdt().map(u64::to_le_bytes).concat(), GuestAddress(GDT))?;
    Ok(kernel.start + STARTUP_64)
}

/// Writes ACPI's reset register. Linux without EFI reboots through the BIOS
/// on hardware-reduced ACPI, and never uses the register itself.
const fn reset_code() -> [u8; 9] {
    let [lo, hi] = (ACPI_SHUTDOWN.start + 2).to_le_bytes();
    [
        0xba,
        lo,
        hi, // mov dx, port
        0xb0,
        RESET_VALUE, // mov al, RESET_VALUE
        0xee,        // out dx, al
        0xf4,        // hlt
        0xeb,
        0xfd, // jmp to the hlt
    ]
}

/// Identity-maps the first 4 GiB with 2 MiB pages.
fn write_page_tables(mem: &GuestMemoryMmap) -> Result<()> {
    mem.write_obj(PDPT | 0x3, GuestAddress(PML4))?;
    for i in 0..4_u64 {
        let pd = PD + i * 0x1000;
        mem.write_obj(pd | 0x3, GuestAddress(PDPT + i * 8))?;
        for j in 0..512_u64 {
            let page = (i << 30 | j << 21) | 0x83;
            mem.write_obj(page, GuestAddress(pd + j * 8))?;
        }
    }
    Ok(())
}

const fn gdt() -> [u64; 4] {
    [
        0,
        0x00af_9b00_0000_ffff,
        0x00cf_9300_0000_ffff,
        0x008f_8b00_0000_ffff,
    ]
}

/// A segment register, loaded with an entry of the GDT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub selector: u16,
    pub descriptor: u64,
}

const fn segment(selector: u16) -> Segment {
    Segment {
        selector,
        descriptor: gdt()[selector as usize / 8],
    }
}

/// The registers the boot CPU starts with. The rest are as a reset leaves
/// them, the bits that `cr0`, `cr4` and `efer` lack too, but for the general
/// ones and the FPU's, which are zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Registers {
    pub rip: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub rsi: u64,
    pub cr0: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub efer: u64,
    pub gdt: u64,
    pub gdt_limit: u16,
    pub cs: Segment,
    /// In DS, ES, FS, GS and SS.
    pub data: Segment,
    pub tr: Segment,
    pub fcw: u16,
    pub mxcsr: u32,
}

/// Has the boot CPU in long mode at `entry`, with the zero page in RSI and
/// no IDT.
pub const fn registers(entry: u64) -> Registers {
    Registers {
        rip: entry,
        rflags: 0x2,
        rsp: BOOT_STACK,
        rbp: BOOT_STACK,
        rsi: ZERO_PAGE,
        cr0: 1 | 1 << 31, // PE, PG
        cr3: PML4,
        cr4: 1 << 5,            // PAE
        efer: 1 << 8 | 1 << 10, // LME, LMA
        gdt: GDT,
        gdt_limit: (gdt().len() * 8 - 1) as u16,
        cs: segment(0x08),
        data: segment(0x10),
        tr: segment(0x18),
        fcw: 0x37f,
        mxcsr: 0x1f80,
    }
}

#[cfg(test)]
mod tests;
