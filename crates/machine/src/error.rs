use crate::numa::NumaError;
use linux_loader::{cmdline, loader};
use std::path::PathBuf;
use std::{fmt, io};
use vm_config::Cpus;
use vm_device::bus;
use vm_memory::GuestMemoryError;

/// Why there can be no such machine, or it cannot boot.
///
/// It says all of why when displayed, and has no `source`.
#[derive(Debug)]
#[non_exhaustive]
pub enum MachineError {
    /// Their APIC IDs do not fit in 8 bits.
    ApicIds(Cpus),
    Numa(NumaError),
    /// Two devices are in one place.
    Bus(bus::Error),

    /// A file cannot be read.
    File(PathBuf, io::Error),
    Kernel(PathBuf, KernelError),
    /// The kernel is larger than the RAM there is for it.
    KernelTooBig(PathBuf),
    /// An initramfs cannot be read to the guest's memory.
    Initramfs(PathBuf, GuestMemoryError),
    InitramfsTooBig,
    /// There is no room above the kernel that is as low as it needs.
    InitramfsTooHigh,
    CmdlineTooLong {
        len: usize,
        max: usize,
    },
    Cmdline(cmdline::Error),
    LoadCmdline(loader::Error),
    /// The command line cannot be in a device tree.
    FdtCmdline(vm_fdt::Error),
    Fdt(vm_fdt::Error),

    AcpiOverflows,
    EfiOverflows,
    FdtOverflows,
    Memory(GuestMemoryError),
}

impl fmt::Display for MachineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApicIds(cpus) => write!(
                f,
                "{cpus}: APIC IDs, with each level rounded up to a power of 2, go past 254"
            ),
            Self::Numa(e) => e.fmt(f),
            Self::Bus(e) => e.fmt(f),
            Self::File(path, e) => write!(f, "{}: {e}", path.display()),
            Self::Kernel(path, e) => write!(f, "loading {}: {e}", path.display()),
            Self::KernelTooBig(path) => {
                write!(f, "{} does not fit in the VM's memory", path.display())
            }
            Self::Initramfs(path, e) => write!(f, "{}: {e}", path.display()),
            Self::InitramfsTooBig => f.write_str("the initramfs does not fit in the VM's memory"),
            Self::InitramfsTooHigh => f.write_str("initramfs does not fit in low memory"),
            Self::CmdlineTooLong { len, max } => {
                write!(f, "a command line of {len} bytes: Linux takes up to {max}")
            }
            Self::Cmdline(e) => e.fmt(f),
            Self::LoadCmdline(e) => e.fmt(f),
            Self::FdtCmdline(e) => write!(f, "the command line: {e}"),
            Self::Fdt(e) => e.fmt(f),
            Self::AcpiOverflows => f.write_str("ACPI tables overflow"),
            Self::EfiOverflows => f.write_str("EFI's tables overflow"),
            Self::FdtOverflows => f.write_str("the device tree overflows"),
            Self::Memory(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for MachineError {}

impl From<NumaError> for MachineError {
    fn from(e: NumaError) -> Self {
        Self::Numa(e)
    }
}

impl From<bus::Error> for MachineError {
    fn from(e: bus::Error) -> Self {
        Self::Bus(e)
    }
}

impl From<vm_fdt::Error> for MachineError {
    fn from(e: vm_fdt::Error) -> Self {
        Self::Fdt(e)
    }
}

impl From<cmdline::Error> for MachineError {
    fn from(e: cmdline::Error) -> Self {
        Self::Cmdline(e)
    }
}

impl From<GuestMemoryError> for MachineError {
    fn from(e: GuestMemoryError) -> Self {
        Self::Memory(e)
    }
}

/// Why a file is no kernel that can boot.
#[derive(Debug)]
#[non_exhaustive]
pub enum KernelError {
    Io(io::Error),
    /// It cannot be read to the guest's memory.
    Memory(GuestMemoryError),

    /// It is neither an arm64 Image nor one compressed.
    NotImage,
    BigEndian,
    /// It is from before Images said what memory they take.
    TooOld,
    TextOffset(u64),
    TooBig(u64),
    /// It is compressed by another program than gzip.
    Compression(String),
    Truncated,
    Decompress(io::Error),
    DecompressedTooBig,

    NotVmlinux,
    /// The part named cannot be read.
    Header(&'static str, io::Error),
    SegmentTooLow {
        start: u64,
        lowest: u64,
    },
    SegmentWraps,
    Segment {
        start: u64,
        len: u64,
        source: GuestMemoryError,
    },
    /// Its entry point is in no segment.
    Entry(u64),

    /// It is no bzImage, for the reason that `linux-loader` would give.
    BzImage(&'static str),
    BzImageStart,
}

impl fmt::Display for KernelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Memory(e) => e.fmt(f),
            Self::NotImage => f.write_str("not an arm64 Image, nor one gzip compressed"),
            Self::BigEndian => f.write_str("a big-endian kernel"),
            Self::TooOld => f.write_str("a kernel from before Linux 3.17"),
            Self::TextOffset(offset) => write!(f, "a text offset of {offset:#x}"),
            Self::TooBig(size) => write!(f, "{size} bytes do not fit in the VM's memory"),
            Self::Compression(by) => write!(f, "compressed by {by}: only gzip is supported"),
            Self::Truncated => f.write_str("truncated"),
            Self::Decompress(e) => write!(f, "decompressing: {e}"),
            Self::DecompressedTooBig => {
                f.write_str("decompressed, it does not fit in the VM's memory")
            }
            Self::NotVmlinux => f.write_str("not an x86-64 vmlinux"),
            Self::Header(part, e) => write!(f, "{part}: {e}"),
            Self::SegmentTooLow { start, lowest } => {
                write!(f, "a segment at {start:#x}, below {lowest:#x}")
            }
            Self::SegmentWraps => f.write_str("a segment past 2^64"),
            Self::Segment { start, len, source } => {
                write!(f, "the segment at {start:#x}, of {len:#x} bytes: {source}")
            }
            Self::Entry(entry) => write!(f, "its entry, {entry:#x}, is in no segment"),
            Self::BzImage(why) => write!(
                f,
                "Kernel Loader: failed to load bzImage kernel image: Kernel Loader: {why}: \
                 Kernel Loader: {why}"
            ),
            Self::BzImageStart => f.write_str("Kernel Loader: invalid kernel start address"),
        }
    }
}

impl std::error::Error for KernelError {}

impl From<io::Error> for KernelError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// The result of making a machine or booting it.
pub type Result<T> = std::result::Result<T, MachineError>;
