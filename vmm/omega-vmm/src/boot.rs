//! Direct boot of a bzImage in 64-bit mode (Linux boot protocol 2.12+).

use crate::devices::acpi::RESET_VALUE;
use crate::layout::{
    ACPI_SHUTDOWN, BOOT_STACK, CMDLINE, CMDLINE_MAX, EBDA, ECAM, GDT, HIMEM, PD, PDPT, PML4,
    RESET_VECTOR, ZERO_PAGE,
};
use anyhow::{Context, Result, bail, ensure};
use kvm_bindings::{kvm_fpu, kvm_regs, kvm_segment};
use kvm_ioctls::VcpuFd;
use linux_loader::cmdline::Cmdline;
use linux_loader::configurator::linux::LinuxBootConfigurator;
use linux_loader::configurator::{BootConfigurator, BootParams};
use linux_loader::loader::bootparam::boot_params;
use linux_loader::loader::{KernelLoader, bzimage::BzImage, load_cmdline};
use std::fs::File;
use std::ops::Range;
use std::path::PathBuf;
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
        let data = initramfs(&vm.initramfs)?;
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

/// The archives one after another, each from a 4-byte boundary as the
/// kernel's unpacker needs.
fn initramfs(paths: &[PathBuf]) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    for path in paths {
        data.resize(data.len().next_multiple_of(4), 0);
        let file = std::fs::read(path).with_context(|| path.display().to_string())?;
        data.extend(file);
    }
    Ok(data)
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

fn segment(selector: u16) -> kvm_segment {
    let entry = gdt()[usize::from(selector / 8)];
    let bit = |n: u32| (entry >> n & 1) as u8;
    kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector,
        type_: (entry >> 40 & 0xf) as u8,
        present: bit(47),
        dpl: (entry >> 45 & 3) as u8,
        db: bit(54),
        s: bit(44),
        l: bit(53),
        g: bit(55),
        avl: bit(52),
        ..Default::default()
    }
}

/// Puts the boot CPU in long mode at `entry`, with the zero page in RSI.
pub(crate) fn setup_boot_cpu(vcpu: &VcpuFd, entry: u64) -> Result<()> {
    let mut sregs = vcpu.get_sregs()?;
    sregs.gdt.base = GDT;
    sregs.gdt.limit = (gdt().len() * 8 - 1) as u16;
    sregs.idt.base = 0;
    sregs.idt.limit = 0;
    let code = segment(0x08);
    let data = segment(0x10);
    sregs.cs = code;
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    sregs.tr = segment(0x18);
    sregs.cr3 = PML4;
    sregs.cr4 |= 1 << 5; // PAE
    sregs.cr0 |= 1 | 1 << 31; // PE, PG
    sregs.efer |= 1 << 8 | 1 << 10; // LME, LMA
    vcpu.set_sregs(&sregs)?;

    vcpu.set_regs(&kvm_regs {
        rflags: 0x2,
        rip: entry,
        rsp: BOOT_STACK,
        rbp: BOOT_STACK,
        rsi: ZERO_PAGE,
        ..Default::default()
    })?;
    vcpu.set_fpu(&kvm_fpu {
        fcw: 0x37f,
        mxcsr: 0x1f80,
        ..Default::default()
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdt_segments_decode() {
        let cs = segment(0x08);
        assert_eq!((cs.type_, cs.l, cs.db, cs.present, cs.s), (0xb, 1, 0, 1, 1));
        let ds = segment(0x10);
        assert_eq!((ds.type_, ds.l, ds.db, ds.g), (0x3, 0, 1, 1));
        let tr = segment(0x18);
        assert_eq!((tr.type_, tr.s), (0xb, 0));
    }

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
