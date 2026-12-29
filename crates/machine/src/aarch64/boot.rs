//! Direct boot of an Image, at its primary entry point (Linux's
//! Documentation/arch/arm64/booting.rst), with what its EFI stub would have
//! passed on: a device tree of `/chosen` alone, which has the command line,
//! the initramfs and EFI's tables. Linux then uses ACPI.

use super::efi::{self, DESCRIPTOR, DESCRIPTOR_VERSION};
use super::image::{self, Image};
use super::layout::{FDT, FIRMWARE, KERNEL};
use crate::initramfs::Initramfs;
use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::{Read, Seek};
use std::ops::Range;
use std::path::Path;
use vm_fdt::FdtWriter;
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};
use vmm_api::config::Vm;

/// Linux's `COMMAND_LINE_SIZE`, which has room for a NUL.
const CMDLINE_MAX: usize = 2048;
/// Where the initramfs may start: from the largest page's boundary.
const INITRAMFS_ALIGN: u64 = 0x1_0000;
/// Ubuntu's and Debian's kernels ignore EFI's tables unless told whether
/// Secure Boot is on, as their stub does: 2 is off.
const SECURE_BOOT_OFF: u32 = 2;

/// Loads the kernel at `path` into RAM that ends at `end`; returns what it
/// takes of it.
fn load_kernel(mem: &GuestMemoryMmap, path: &Path, end: u64) -> Result<Range<u64>> {
    let name = || path.display().to_string();
    let loading = || format!("loading {}", path.display());
    let limit = end.saturating_sub(KERNEL);
    let place = |offset, size: u64| {
        let at = KERNEL + offset;
        ensure!(
            end.checked_sub(at).is_some_and(|room| size <= room),
            "{} does not fit in the VM's memory",
            name()
        );
        Ok(at..at + size)
    };
    let mut file = File::open(path).with_context(name)?;
    let metadata = file.metadata().with_context(name)?;
    // A pipe can be read only once.
    if metadata.is_file() && metadata.len() >= image::HEADER as u64 {
        let mut header = [0; image::HEADER];
        file.read_exact(&mut header).with_context(name)?;
        if Image::is_plain(&header) {
            // To the guest's memory without a copy between.
            let len = metadata.len();
            let (offset, size) = image::place(&header, len, limit).with_context(loading)?;
            let at = place(offset, size)?;
            file.rewind()?;
            mem.read_exact_volatile_from(GuestAddress(at.start), &mut file, len as usize)
                .with_context(loading)?;
            return Ok(at);
        }
    }
    let file = std::fs::read(path).with_context(name)?;
    let kernel = Image::parse(&file, limit).with_context(loading)?;
    let at = place(kernel.offset, kernel.size)?;
    mem.write_slice(&kernel.data, GuestAddress(at.start))?;
    Ok(at)
}

/// Loads the kernel, initramfs and what they are told; returns the entry
/// point, to enter with `FDT.start` in X0.
pub(super) fn load(mem: &GuestMemoryMmap, vm: &Vm, rsdp: u64) -> Result<u64> {
    let ram: Vec<Range<u64>> = mem
        .iter()
        .map(|r| r.start_addr().0..r.start_addr().0 + r.len())
        .collect();
    let end = ram.first().map_or(0, |r| r.end);
    let Range {
        start: at,
        end: kernel_end,
    } = load_kernel(mem, &vm.kernel, end)?;

    let initramfs = if vm.initramfs.is_empty() {
        None
    } else {
        let initramfs = Initramfs::open(&vm.initramfs)?;
        let start = kernel_end.next_multiple_of(INITRAMFS_ALIGN);
        let range = start..start + initramfs.len;
        ensure!(
            range.end <= end,
            "the initramfs does not fit in the VM's memory"
        );
        initramfs.load(mem, start)?;
        Some(range)
    };

    let tables = efi::write(mem, &ram, rsdp)?;
    // CPUs need have no random number instructions, so the guest gets a
    // seed for its addresses, and one for its random numbers.
    let mut seed = [0; 72];
    (File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut seed)))
        .context("/dev/urandom")?;
    let fdt = fdt(&vm.cmdline, initramfs.as_ref(), &tables, &seed)?;
    ensure!(
        fdt.len() as u64 <= FDT.end - FDT.start,
        "the device tree overflows"
    );
    mem.write_slice(&fdt, GuestAddress(FDT.start))?;
    Ok(at)
}

fn fdt(
    cmdline: &str,
    initramfs: Option<&Range<u64>>,
    efi: &efi::Tables,
    seed: &[u8; 72],
) -> Result<Vec<u8>> {
    ensure!(
        cmdline.len() < CMDLINE_MAX,
        "a command line of {} bytes: Linux takes up to {}",
        cmdline.len(),
        CMDLINE_MAX - 1
    );
    let mut fdt = FdtWriter::new()?;
    let root = fdt.begin_node("")?;
    fdt.property_u32("#address-cells", 2)?;
    fdt.property_u32("#size-cells", 2)?;
    // Another node, and Linux would use the device tree in place of ACPI.
    let chosen = fdt.begin_node("chosen")?;
    fdt.property_string("bootargs", cmdline)
        .context("the command line")?;
    if let Some(r) = initramfs {
        fdt.property_u64("linux,initrd-start", r.start)?;
        fdt.property_u64("linux,initrd-end", r.end)?;
    }
    let map = &efi.memory_map;
    fdt.property_u64("linux,uefi-system-table", efi.system_table)?;
    fdt.property_u64("linux,uefi-mmap-start", map.start)?;
    fdt.property_u32("linux,uefi-mmap-size", (map.end - map.start) as u32)?;
    fdt.property_u32("linux,uefi-mmap-desc-size", DESCRIPTOR)?;
    fdt.property_u32("linux,uefi-mmap-desc-ver", DESCRIPTOR_VERSION)?;
    fdt.property_u32("linux,uefi-secure-boot", SECURE_BOOT_OFF)?;
    let (kaslr, rng) = seed.split_at(8);
    fdt.property("kaslr-seed", kaslr)?;
    fdt.property("rng-seed", rng)?;
    fdt.end_node(chosen)?;
    fdt.end_node(root)?;
    Ok(fdt.finish()?)
}

const _: () = assert!(FIRMWARE.end == KERNEL && KERNEL.is_multiple_of(2 << 20));

#[cfg(test)]
mod tests {
    use super::super::layout::{self, RAM};
    use super::*;
    use std::path::PathBuf;
    use vmm_api::config::{Cpus, Iommu, Size};

    const TABLES: efi::Tables = efi::Tables {
        system_table: 0x1234,
        memory_map: 0x2000..0x2050,
    };

    fn find(fdt: &[u8], bytes: &[u8]) -> bool {
        fdt.windows(bytes.len()).any(|w| w == bytes)
    }

    #[test]
    fn the_device_tree_is_chosen_alone() {
        let tree = fdt("a=b", Some(&(0x8800_0000..0x8800_1000)), &TABLES, &[7; 72]).unwrap();
        assert_eq!(tree[..4], [0xd0, 0x0d, 0xfe, 0xed]);
        assert!(find(&tree, b"a=b\0"));
        assert!(find(&tree, &0x8800_1000_u64.to_be_bytes()));
        assert!(find(&tree, &[0, 0, 0, 80]));
        let chosen = tree.windows(8).filter(|w| *w == b"chosen\0\0").count();
        assert_eq!(chosen, 1);
        assert!(!find(&fdt("", None, &TABLES, &[0; 72]).unwrap(), b"initrd"));
    }

    #[test]
    fn a_command_line_linux_would_cut_short_is_refused() {
        let line = |n| fdt(&"x".repeat(n), None, &TABLES, &[0; 72]);
        assert!(line(CMDLINE_MAX - 1).is_ok());
        assert!(line(CMDLINE_MAX).is_err());
    }

    #[test]
    fn kernel_then_initramfs_must_fit() {
        let dir = std::env::temp_dir().join(format!("vmm-boot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (kernel, initramfs) = (dir.join("Image"), dir.join("cpio"));
        let mut image = vec![0; 64];
        image[16..24].copy_from_slice(&(1_u64 << 20).to_le_bytes());
        image[56..60].copy_from_slice(b"ARM\x64");
        std::fs::write(&kernel, image).unwrap();
        std::fs::write(&initramfs, [9; 100]).unwrap();
        let load = |mib: u64, initramfs: Vec<PathBuf>| {
            let ranges = layout::ram(mib << 20).into_iter();
            let ranges: Vec<_> = ranges
                .map(|r| (GuestAddress(r.start), (r.end - r.start) as usize))
                .collect();
            let mem = GuestMemoryMmap::from_ranges(&ranges).unwrap();
            let vm = Vm {
                kernel: kernel.clone(),
                initramfs,
                cmdline: String::new(),
                memory: Size(mib << 20),
                shared_memory: false,
                cpus: Cpus::cores(std::num::NonZeroU8::MIN),
                nested: None,
                numa: Vec::new(),
                iommu: Iommu::Virtio,
                pci: Vec::new(),
            };
            load(&mem, &vm, 0).map(|entry| (entry, mem))
        };
        let (entry, mem) = load(4, vec![initramfs.clone()]).unwrap();
        assert_eq!(entry, RAM + (2 << 20));
        let byte: u8 = mem.read_obj(GuestAddress(entry + (1 << 20))).unwrap();
        assert_eq!(byte, 9, "the initramfs is past the kernel's BSS");
        assert!(load(3, Vec::new()).is_ok());
        assert!(load(3, vec![initramfs]).is_err());
        for too_small in [1, 2] {
            assert!(load(too_small, Vec::new()).is_err());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
