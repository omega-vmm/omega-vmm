//! What a guest starts with below 1 MiB, in `golden/boot-x86_64.txt`, and
//! above it. Every input is here.

use super::super::layout;
use super::*;
use crate::golden::{check, hex};
use std::path::PathBuf;
use vm_config::{Cpus, Iommu, Size};

const GIB: u64 = 1 << 30;
const RSDP: u64 = 0xe0000;
/// The page directories, too long for the golden.
const PDS: Range<usize> = 0xb000..0xf000;

/// Files that go when the test ends.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("vmm-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str, data: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, data).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

/// A bzImage of two sectors, whose setup header has a byte of its own in
/// each field that is not set here, and then a kernel of 0x300 bytes.
fn bzimage() -> Vec<u8> {
    let mut image: Vec<u8> = (0..0x400_u32).map(|n| (n * 7 % 251) as u8 | 1).collect();
    let mut set = |at: usize, field: &[u8]| image[at..at + field.len()].copy_from_slice(field);
    set(0x1f1, &[1]); // setup_sects
    set(0x202, b"HdrS");
    set(0x206, &0x020f_u16.to_le_bytes()); // version
    set(0x211, &[1]); // loadflags: LOADED_HIGH
    set(0x214, &0x10_0000_u32.to_le_bytes()); // code32_start
    set(0x22c, &0x7fff_ffff_u32.to_le_bytes()); // initrd_addr_max
    image.extend((0..0x300_u32).map(|n| (n % 253) as u8));
    image
}

fn config(kernel: PathBuf, initramfs: Vec<PathBuf>, cmdline: &str) -> vm_config::Vm {
    vm_config::Vm {
        kernel,
        initramfs,
        cmdline: cmdline.into(),
        memory: Size(GIB),
        shared_memory: false,
        cpus: Cpus::cores(std::num::NonZeroU8::MIN),
        nested: None,
        numa: Vec::new(),
        iommu: Iommu::Virtio,
        pci: Vec::new(),
    }
}

/// RAM of `size` bytes, where the address map has it.
fn ram(size: u64) -> GuestMemoryMmap {
    let ranges: Vec<_> = (layout::ram(size).iter())
        .map(|r| (GuestAddress(r.start), (r.end - r.start) as usize))
        .collect();
    GuestMemoryMmap::from_ranges(&ranges).unwrap()
}

fn read(mem: &GuestMemoryMmap, at: u64, len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    mem.read_slice(&mut data, GuestAddress(at)).unwrap();
    data
}

#[test]
fn what_the_guest_starts_with() {
    let dir = Dir::new("bzimage");
    let kernel = dir.file("bzImage", &bzimage());
    let part = vec![dir.file("a", &[0xaa; 8001]), dir.file("b", &[0xbb; 1191])];
    let whole = vec![dir.file("c", &[0xcc; 0x3000])];
    // RAM, the initramfs, of part of 3 pages or all, the command line, and
    // where the initramfs goes.
    let vms = [
        ("16 MiB", 16 << 20, vec![], "", None),
        ("1 GiB", GIB, part, "console=ttyS0", Some(0x3fff_d000)),
        (
            "5 GiB",
            5 * GIB,
            whole,
            "console=ttyS0 root=/dev/vda",
            Some(0x7fff_d000),
        ),
    ];
    let mut low = Vec::new();
    for (name, size, initramfs, cmdline, at) in vms {
        let mem = ram(size);
        let mut data = Vec::new();
        for archive in &initramfs {
            data.resize(data.len().next_multiple_of(4), 0);
            data.extend(std::fs::read(archive).unwrap());
        }
        let vm = config(kernel.clone(), initramfs, cmdline);
        assert_eq!(load(&mem, &vm, RSDP).unwrap(), 0x10_0200, "the entry");

        let mut below = read(&mem, 0, 0x10_0000);
        for (n, entry) in (0_u64..).zip(below[PDS].chunks(8)) {
            assert_eq!(entry, (n << 21 | 0x83).to_le_bytes(), "2 MiB page {n}");
        }
        below[PDS].fill(0);
        low.push((name.to_owned(), hex(&below)));

        let above = read(&mem, 0x10_0000, 0x400);
        assert_eq!(above[..0x300], bzimage()[0x400..]);
        assert_eq!(above[0x300..], [0; 0x100]);
        if let Some(at) = at {
            assert_eq!(read(&mem, at, data.len()), data, "the initramfs");
            assert_eq!(read(&mem, at - 0x1000, 0x1000), [0; 0x1000]);
        }
    }
    check(include_str!("../../golden/boot-x86_64.txt"), &low);
}

#[test]
fn what_is_refused() {
    const INVALID: &str = "Invalid bzImage";
    const UNDERFLOW: &str = "Underflow occurred during an arithmetic operation";
    const UNREADABLE: &str = "Unable to read bzImage compressed kernel";

    let dir = Dir::new("bzimage-refused");
    let error = |image: Option<&[u8]>, mib: u64, initramfs: &[u8], cmdline: &str| {
        let kernel = image.map_or_else(|| dir.0.join("none"), |i| dir.file("bzImage", i));
        let initramfs = if initramfs.is_empty() {
            Vec::new()
        } else {
            vec![dir.file("cpio", initramfs)]
        };
        let mem = ram(mib << 20);
        let e = load(&mem, &config(kernel, initramfs, cmdline), RSDP).unwrap_err();
        format!("{e:#}").replace(&dir.0.display().to_string(), "DIR")
    };
    let with = |at: usize, field: &[u8]| {
        let mut image = bzimage();
        image[at..at + field.len()].copy_from_slice(field);
        image
    };
    for (image, why) in [
        (vec![], INVALID),
        (bzimage()[..0x201].to_vec(), INVALID),
        // Within the header, before and after all that says it is one.
        (bzimage()[..0x202].to_vec(), INVALID),
        (bzimage()[..0x211].to_vec(), INVALID),
        (bzimage()[..0x212].to_vec(), UNDERFLOW),
        (bzimage()[..0x216].to_vec(), UNDERFLOW),
        (bzimage()[..0x26b].to_vec(), UNDERFLOW),
        (bzimage()[..0x300].to_vec(), UNDERFLOW),
        (bzimage()[..0x3ff].to_vec(), UNDERFLOW),
        (with(0x202, b"HdrX"), INVALID),
        // Version 1.255 of the protocol, and a zImage.
        (with(0x206, &[0xff, 1]), INVALID),
        (with(0x211, &[0]), INVALID),
        // No sectors means 4.
        (with(0x1f1, &[0]), UNDERFLOW),
        (with(0x1f1, &[0xff]), UNDERFLOW),
        // Loaded past RAM, and larger than it.
        (with(0x214, &(16_u32 << 20).to_le_bytes()), UNREADABLE),
        (with(0x214, &[0xff; 4]), UNREADABLE),
        ([bzimage(), vec![1; 16 << 20]].concat(), UNREADABLE),
    ] {
        let loading = "loading DIR/bzImage: Kernel Loader: failed to load bzImage kernel image";
        let why = format!("{loading}: Kernel Loader: {why}: Kernel Loader: {why}");
        assert_eq!(error(Some(&image), 16, &[], ""), why);
    }
    let low = with(0x214, &0xf_ffff_u32.to_le_bytes());
    assert_eq!(
        error(Some(&low), 16, &[], ""),
        "loading DIR/bzImage: Kernel Loader: invalid kernel start address"
    );
    assert_eq!(
        error(None, 16, &[], ""),
        "DIR/none: No such file or directory (os error 2)"
    );
    let bzimage = bzimage();
    let error =
        |mib, initramfs: &[u8], cmdline: &str| error(Some(&bzimage), mib, initramfs, cmdline);
    assert_eq!(
        error(2, &vec![1; 1 << 20], ""),
        "initramfs does not fit in low memory"
    );
    assert_eq!(
        error(16, &[], &"x".repeat(4096)),
        "Inserting string would make command line too long."
    );
    assert_eq!(
        error(16, &[], "a\nb"),
        "String contains a non-printable ASCII character."
    );
}

/// A vmlinux of two segments and a note, the first with a BSS.
fn vmlinux() -> Vec<u8> {
    let mut image = vec![0; 0x400];
    let mut set = |at: usize, field: &[u8]| image[at..at + field.len()].copy_from_slice(field);
    set(0, b"\x7fELF\x02\x01\x01");
    set(18, &[62]); // e_machine
    set(24, &0x100_0090_u64.to_le_bytes()); // e_entry
    set(32, &[64]); // e_phoff
    set(54, &[56]); // e_phentsize
    set(56, &[3]); // e_phnum
    for (n, (type_, offset, paddr, filesz, memsz)) in (0..).zip([
        (1, 0x200_u64, 0x100_0000_u64, 0x100_u64, 0x3000_u64),
        (4, 0x3f0, 0, 0x10, 0x10),
        (1, 0x300, 0x120_0000, 0x80, 0x80),
    ]) {
        let at = 64 + n * 56;
        set(at, &[type_]);
        set(at + 8, &offset.to_le_bytes());
        set(at + 24, &paddr.to_le_bytes());
        set(at + 32, &filesz.to_le_bytes());
        set(at + 40, &memsz.to_le_bytes());
    }
    set(0x200, &[0xaa; 0x100]);
    set(0x300, &[0xbb; 0x100]);
    image
}

#[test]
fn a_vmlinux_goes_where_it_was_linked_to() {
    let dir = Dir::new("vmlinux");
    let kernel = dir.file("vmlinux", &vmlinux());
    let initramfs = vec![dir.file("cpio", &[0xcc; 0x1000])];
    let mem = ram(32 << 20);
    let vm = config(kernel, initramfs, "quiet");
    assert_eq!(load(&mem, &vm, RSDP).unwrap(), 0x100_0090);
    assert_eq!(
        read(&mem, 0x100_0000, 0x101),
        [&[0xaa; 0x100][..], &[0]].concat()
    );
    assert_eq!(
        read(&mem, 0x120_0000, 0x81),
        [&[0xbb; 0x80][..], &[0]].concat()
    );
    assert_eq!(read(&mem, 0x1ff_f000, 0x1000), [0xcc; 0x1000]);
    let page = read(&mem, 0x7000, 0x1000);
    assert_eq!(page[0x1fe..0x200], [0x55, 0xaa]);
    assert_eq!(page[0x202..0x206], *b"HdrS");
    assert_eq!(page[0x210], 0xff);
    assert_eq!(page[0x218..0x220], [0, 0xf0, 0xff, 1, 0, 0x10, 0, 0]);
    assert_eq!(page[0x228..0x22c], [0, 0, 2, 0]);
}

#[test]
fn what_vmlinux_is_refused() {
    let dir = Dir::new("vmlinux-refused");
    let error = |image: &[u8]| {
        let kernel = dir.file("vmlinux", image);
        let e = load(&ram(32 << 20), &config(kernel, Vec::new(), ""), RSDP).unwrap_err();
        format!("{e:#}")
    };
    let with = |at: usize, field: &[u8]| {
        let mut image = vmlinux();
        image[at..at + field.len()].copy_from_slice(field);
        image
    };
    for (image, why) in [
        (vmlinux()[..63].to_vec(), "the ELF header"),
        (vmlinux()[..100].to_vec(), "the program headers"),
        (vmlinux()[..0x310].to_vec(), "the segment at 0x1200000"),
        (with(4, &[1]), "not an x86-64 vmlinux"),
        (with(5, &[2]), "not an x86-64 vmlinux"),
        (with(18, &[183]), "not an x86-64 vmlinux"),
        (with(54, &[32]), "not an x86-64 vmlinux"),
        (with(56, &[0]), "is in no segment"),
        (with(24, &[0; 8]), "is in no segment"),
        (with(32, &[0xff; 8]), "loading"),
        (with(64 + 24, &[0; 8]), "below 0x100000"),
        (
            with(64 + 24, &(32_u64 << 20).to_le_bytes()),
            "the segment at 0x2000000",
        ),
        (with(64 + 32, &[0xff; 8]), "past 2^64"),
        (with(64 + 40, &[0xff; 8]), "past 2^64"),
    ] {
        let e = error(&image);
        assert!(e.contains(why), "{e}: not {why}");
    }
}

#[test]
fn the_initramfs_keeps_off_the_kernel() {
    let dir = Dir::new("bzimage-tight");
    let kernel = dir.file("bzImage", &bzimage());
    // The kernel ends 0x300 into a page: the initramfs has those after it.
    let room = 0xf_f000;
    for (len, fits) in [(room, true), (room + 1, false), (room + 0xd00, false)] {
        let initramfs = vec![dir.file("cpio", &vec![0xcc; len])];
        let mem = ram(2 << 20);
        let loaded = load(&mem, &config(kernel.clone(), initramfs, ""), RSDP);
        assert_eq!(loaded.is_ok(), fits, "{len:#x} bytes: {loaded:?}");
        assert_eq!(read(&mem, 0x10_0000, 0x300), bzimage()[0x400..]);
    }
}

#[test]
fn the_longest_command_line() {
    let dir = Dir::new("bzimage-cmdline");
    let kernel = dir.file("bzImage", &bzimage());
    let line = "x".repeat(4095);
    let mem = ram(16 << 20);
    load(&mem, &config(kernel, Vec::new(), &line), RSDP).unwrap();
    assert_eq!(read(&mem, 0x20000, 4096), [line.as_bytes(), b"\0"].concat());
}
