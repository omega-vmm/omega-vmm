//! Direct boot of a bzImage in 64-bit mode (Linux boot protocol 2.12+).

use super::layout::{
    ACPI_SHUTDOWN, BOOT_STACK, CMDLINE, CMDLINE_MAX, EBDA, ECAM, GDT, HIMEM, PD, PDPT, PML4,
    RESET_VECTOR, ZERO_PAGE,
};
use super::power::RESET_VALUE;
use anyhow::{Context, Result, bail, ensure};
use linux_loader::cmdline::Cmdline;
use linux_loader::configurator::linux::LinuxBootConfigurator;
use linux_loader::configurator::{BootConfigurator, BootParams};
use linux_loader::loader::bootparam::boot_params;
use linux_loader::loader::{KernelLoader, bzimage::BzImage, load_cmdline};
use std::fs::File;
use std::ops::Range;
use vm_memory::{
    Address, Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion,
};
use vmm_api::config::Vm;

const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;
/// The 64-bit entry point, from the start of the protected-mode kernel.
const STARTUP_64: u64 = 0x200;

/// Loads the kernel, initramfs and command line; returns the entry point.
pub(crate) fn load(mem: &GuestMemoryMmap, vm: &Vm, rsdp: u64) -> Result<u64> {
    let (kernel, cmdline) = (&vm.kernel, vm.cmdline.as_str());
    let ram: Vec<Range<u64>> = mem
        .iter()
        .map(|r| r.start_addr().0..r.start_addr().0 + r.len())
        .collect();
    let mut image = File::open(kernel).with_context(|| kernel.display().to_string())?;
    let loaded = BzImage::load(mem, None, &mut image, Some(GuestAddress(HIMEM)))
        .with_context(|| format!("loading {}", kernel.display()))?;
    let Some(hdr) = loaded.setup_header else {
        bail!("{} has no setup header", kernel.display());
    };

    let mut line = Cmdline::new(CMDLINE_MAX)?;
    line.insert_str(cmdline)?;
    load_cmdline(mem, GuestAddress(CMDLINE), &line)?;

    let mut params = boot_params {
        hdr,
        acpi_rsdp_addr: rsdp,
        ..Default::default()
    };
    params.hdr.type_of_loader = 0xff;
    params.hdr.cmd_line_ptr = CMDLINE as u32;
    params.hdr.cmdline_size = cmdline.len() as u32 + 1;
    if !vm.initramfs.is_empty() {
        let data = crate::initramfs::read(&vm.initramfs)?;
        let top = ram[0].end.min(u64::from(hdr.initrd_addr_max) + 1);
        let at = top
            .checked_sub(data.len() as u64)
            .filter(|a| *a >= loaded.kernel_end)
            .context("initramfs does not fit in low memory")?
            & !0xfff;
        mem.write_slice(&data, GuestAddress(at))?;
        params.hdr.ramdisk_image = at as u32;
        params.hdr.ramdisk_size = data.len() as u32;
    }

    let mut e820 = vec![(0, EBDA, E820_RAM), (EBDA, HIMEM - EBDA, E820_RESERVED)];
    e820.push((HIMEM, ram[0].end - HIMEM, E820_RAM));
    e820.extend(
        ram[1..]
            .iter()
            .map(|r| (r.start, r.end - r.start, E820_RAM)),
    );
    e820.push((ECAM.start, ECAM.end - ECAM.start, E820_RESERVED));
    ensure!(e820.len() <= params.e820_table.len());
    for (entry, &(addr, size, type_)) in params.e820_table.iter_mut().zip(&e820) {
        entry.addr = addr;
        entry.size = size;
        entry.r#type = type_;
    }
    params.e820_entries = e820.len() as u8;
    LinuxBootConfigurator::write_bootparams::<GuestMemoryMmap>(
        &BootParams::new(&params, GuestAddress(ZERO_PAGE)),
        mem,
    )?;

    mem.write_slice(&reset_code(), GuestAddress(RESET_VECTOR))?;
    write_page_tables(mem)?;
    mem.write_slice(&gdt().map(u64::to_le_bytes).concat(), GuestAddress(GDT))?;
    Ok(loaded.kernel_load.raw_value() + STARTUP_64)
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
pub(crate) struct Segment {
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
pub(crate) struct Registers {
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
pub(crate) const fn registers(entry: u64) -> Registers {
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
mod tests {
    use super::*;

    #[test]
    fn page_tables_identity_map() {
        let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 0x10_0000)]).unwrap();
        write_page_tables(&mem).unwrap();
        let pd3: u64 = mem.read_obj(GuestAddress(PDPT + 24)).unwrap();
        assert_eq!(pd3 & !0xfff, PD + 0x3000);
        let last: u64 = mem.read_obj(GuestAddress(PD + 0x3000 + 511 * 8)).unwrap();
        assert_eq!(last & !0xfff, 0xffe0_0000);
    }
}
