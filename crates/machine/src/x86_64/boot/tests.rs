//! What a guest starts with below 1 MiB, in `golden/boot-x86_64.txt`, and
//! above it. Every input is here.

use super::super::layout;
use super::*;
use crate::golden::{check, hex};
use std::path::{Path, PathBuf};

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
    set(0x230, &0x1000_u32.to_le_bytes()); // kernel_alignment
    set(0x234, &[1]); // relocatable_kernel
    set(0x236, &[1]); // xloadflags: XLF_KERNEL_64
    set(0x238, &2047_u32.to_le_bytes()); // cmdline_size
    set(0x258, &0x10_0000_u64.to_le_bytes()); // pref_address
    set(0x260, &0x300_u32.to_le_bytes()); // init_size
    image.extend((0..0x300_u32).map(|n| (n % 253) as u8));
    image
}

const fn linux<'a>(kernel: &'a Path, initramfs: &'a [PathBuf], cmdline: &'a str) -> Linux<'a> {
    Linux {
        kernel,
        initramfs,
        cmdline,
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
        let linux = linux(&kernel, &initramfs, cmdline);
        assert_eq!(load(&mem, linux, RSDP).unwrap(), 0x10_0200, "the entry");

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
    const INVALID: &str = "loading DIR/bzImage: not a bzImage";
    const TRUNCATED: &str = "loading DIR/bzImage: truncated";
    const NOT_64_BIT: &str = "loading DIR/bzImage: not a 64-bit kernel of Linux 3.8 or later";
    const TOO_BIG: &str = "DIR/bzImage does not fit in the VM's memory";

    let dir = Dir::new("bzimage-refused");
    let error = |image: Option<&[u8]>, mib: u64, initramfs: &[u8], cmdline: &str| {
        let kernel = image.map_or_else(|| dir.0.join("none"), |i| dir.file("bzImage", i));
        let initramfs = if initramfs.is_empty() {
            Vec::new()
        } else {
            vec![dir.file("cpio", initramfs)]
        };
        let mem = ram(mib << 20);
        let e = load(&mem, linux(&kernel, &initramfs, cmdline), RSDP).unwrap_err();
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
        (bzimage()[..0x212].to_vec(), TRUNCATED),
        (bzimage()[..0x216].to_vec(), TRUNCATED),
        (bzimage()[..0x26b].to_vec(), TRUNCATED),
        (bzimage()[..0x300].to_vec(), TRUNCATED),
        (bzimage()[..0x3ff].to_vec(), TRUNCATED),
        (with(0x202, b"HdrX"), INVALID),
        // Version 1.255 of the protocol, and a zImage.
        (with(0x206, &[0xff, 1]), INVALID),
        (with(0x211, &[0]), INVALID),
        (with(0x206, &[0x0b, 2]), NOT_64_BIT),
        (with(0x236, &[0x7e]), NOT_64_BIT),
        // Unpacked past RAM, at the address it prefers or the next that it
        // may be at.
        (with(0x260, &(15_u32 << 20 | 1).to_le_bytes()), TOO_BIG),
        (with(0x258, &(16_u64 << 20).to_le_bytes()), TOO_BIG),
        (with(0x230, &(16_u32 << 20).to_le_bytes()), TOO_BIG),
        // No sectors means 4.
        (with(0x1f1, &[0]), TRUNCATED),
        (with(0x1f1, &[0xff]), TRUNCATED),
        // Loaded past RAM, and larger than it.
        (with(0x214, &(16_u32 << 20).to_le_bytes()), TOO_BIG),
        (with(0x214, &[0xff; 4]), TOO_BIG),
        ([bzimage(), vec![1; 16 << 20]].concat(), TOO_BIG),
    ] {
        assert_eq!(error(Some(&image), 16, &[], ""), why);
    }
    let low = with(0x214, &0xf_ffff_u32.to_le_bytes());
    assert_eq!(
        error(Some(&low), 16, &[], ""),
        "loading DIR/bzImage: it starts below 0x100000"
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
        error(16, &[], &"x".repeat(2048)),
        "a command line of 2048 bytes: Linux takes up to 2047"
    );
    assert_eq!(
        error(16, &[], "a\nb"),
        "the command line has more than printable ASCII"
    );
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
        let loaded = load(&mem, linux(&kernel, &initramfs, ""), RSDP);
        assert_eq!(loaded.is_ok(), fits, "{len:#x} bytes: {loaded:?}");
        assert_eq!(read(&mem, 0x10_0000, 0x300), bzimage()[0x400..]);
    }
}

/// Which it unpacks itself to, larger than the file.
#[test]
fn the_initramfs_keeps_off_the_unpacked_kernel() {
    let dir = Dir::new("bzimage-unpacked");
    let mut image = bzimage();
    image[0x258..0x260].copy_from_slice(&(4_u64 << 20).to_le_bytes());
    image[0x260..0x264].copy_from_slice(&(8_u32 << 20).to_le_bytes());
    let kernel = dir.file("bzImage", &image);
    for (len, fits) in [(4 << 20, true), ((4 << 20) + 1, false)] {
        let initramfs = vec![dir.file("cpio", &vec![0xcc; len])];
        let loaded = load(&ram(16 << 20), linux(&kernel, &initramfs, ""), RSDP);
        assert_eq!(loaded.is_ok(), fits, "{len:#x} bytes: {loaded:?}");
    }
}

#[test]
fn the_longest_command_line() {
    let dir = Dir::new("bzimage-cmdline");
    let kernel = dir.file("bzImage", &bzimage());
    let line = "x".repeat(2047);
    let mem = ram(16 << 20);
    load(&mem, linux(&kernel, &[], &line), RSDP).unwrap();
    assert_eq!(read(&mem, 0x20000, 2048), [line.as_bytes(), b"\0"].concat());
}
