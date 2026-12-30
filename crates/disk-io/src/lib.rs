//! Reads and writes of a disk in place, many requests at a time: a [`Ring`]
//! is an `io_uring` on Linux, threads on macOS. It frees and zeroes ranges of
//! the disk too. And [`LEN_MAX`], which the system calls for any vectored I/O
//! differ in.

#![deny(missing_docs)]

#[cfg(target_os = "macos")]
mod threads;
#[cfg(target_os = "linux")]
mod uring;

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::AtomicU64;
#[cfg(target_os = "macos")]
use threads as host;
#[cfg(target_os = "linux")]
use uring as host;

pub use host::{LEN_MAX, Ring, direct_block};

/// What the offset and length of a request are multiples of, at least.
pub const SECTOR: u32 = 512;

/// What a request asks of a disk, at an offset in bytes.
#[derive(Clone, Copy, Debug)]
pub enum Op {
    /// Fills the request's memory.
    Read(u64),
    /// Writes what is in the request's memory.
    Write(u64),
    /// Has the disk itself keep what was written.
    Flush,
    /// Frees the blocks wholly in the range, if the disk can. What is then
    /// read from any of it is undefined.
    Discard {
        /// Where the range starts.
        offset: u64,
        /// Its length in bytes, not 0.
        len: u64,
    },
    /// Zeroes the range, by writing if the disk has no faster way.
    Zero {
        /// Where the range starts.
        offset: u64,
        /// Its length in bytes, not 0.
        len: u64,
        /// Whether its blocks may be freed.
        free: bool,
    },
}

/// Zeroes to write, at an address that direct I/O takes. Being atomic, they
/// are not in the binary.
#[repr(align(4096))]
struct Zeroes([AtomicU64; 1 << 17]);

static ZEROES: Zeroes = Zeroes([const { AtomicU64::new(0) }; 1 << 17]);

/// The zeroes to write next, for `len` bytes more; nothing changes them.
fn zeroes(len: u64) -> (*const u8, usize) {
    let most = size_of::<Zeroes>();
    let n = usize::try_from(len).map_or(most, |len| len.min(most));
    (ZEROES.0.as_ptr().cast(), n)
}

/// The disk at `path`; `direct` if [`direct_block`] is to be asked of it.
/// Fails if the host has no `Ring` for such a file.
pub fn open(path: &Path, readonly: bool, direct: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(!readonly)
        .custom_flags(if direct { host::O_DIRECT } else { 0 })
        .open(path)?;
    host::check(&file)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{FileExt, MetadataExt};
    use std::sync::Arc;

    const LEN: usize = 3 << 20;

    /// Runs `op`, which has no memory; its result.
    fn run(ring: &mut Ring, file: &Arc<File>, op: Op, durable: bool) -> i32 {
        // SAFETY: the file outlives the request.
        unsafe { ring.push(7, file, op, &[], durable) };
        ring.submit();
        loop {
            ring.wait().unwrap();
            let done = ring.completion().next();
            if let Some((at, result)) = done {
                assert_eq!(at, 7);
                return result;
            }
        }
    }

    /// An unlinked file of `LEN` bytes, none of them 0.
    fn full() -> Arc<File> {
        let name = format!(
            "disk-io-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let path = std::env::temp_dir().join(name);
        let mut options = File::options();
        let options = options.read(true).write(true).create_new(true);
        let file = options.open(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        file.write_all_at(&vec![0xa5; LEN], 0).unwrap();
        file.sync_all().unwrap();
        Arc::new(file)
    }

    fn contents(file: &File) -> Vec<u8> {
        let mut data = vec![0; LEN + 1];
        assert_eq!(file.read_at(&mut data, 0).unwrap(), LEN, "its size changed");
        data.truncate(LEN);
        data
    }

    /// Ranges with and without whole blocks in them, and more than is
    /// written at once.
    const RANGES: [(usize, usize); 6] = [
        (0, LEN),
        (0, 4096),
        (512, 512),
        (512, 8192),
        (4096 + 1024, (2 << 20) + 512),
        (LEN - 512, 512),
    ];

    pub(crate) fn zeroes_the_range_alone(file: &Arc<File>) {
        let mut ring = Ring::new(8).unwrap();
        for (at, n) in RANGES {
            for (free, durable) in [(false, false), (true, false), (false, true), (true, true)] {
                file.write_all_at(&vec![0xa5; LEN], 0).unwrap();
                let (offset, len) = (at as u64, n as u64);
                let op = Op::Zero { offset, len, free };
                assert_eq!(run(&mut ring, file, op, durable), 0);
                let mut want = vec![0xa5; LEN];
                want[at..at + n].fill(0);
                assert!(contents(file) == want, "{op:?}, durable: {durable}");
            }
        }
    }

    #[test]
    fn a_range_is_zeroed() {
        zeroes_the_range_alone(&full());
    }

    #[test]
    fn a_discard_spares_the_rest() {
        let file = full();
        let mut ring = Ring::new(8).unwrap();
        for (at, n) in RANGES {
            file.write_all_at(&vec![0xa5; LEN], 0).unwrap();
            let (offset, len) = (at as u64, n as u64);
            let op = Op::Discard { offset, len };
            assert_eq!(run(&mut ring, &file, op, false), 0);
            let data = contents(&file);
            assert!(data[..at].iter().all(|&b| b == 0xa5), "before {op:?}");
            assert!(data[at + n..].iter().all(|&b| b == 0xa5), "after {op:?}");
        }
    }

    #[test]
    fn blocks_are_freed_only_if_they_may_be() {
        const HALF: u64 = LEN as u64 / 2;
        let zero = |free| Op::Zero {
            offset: 0,
            len: HALF,
            free,
        };
        let discard = Op::Discard {
            offset: 0,
            len: HALF,
        };
        let mut ring = Ring::new(8).unwrap();
        for (op, frees) in [(zero(false), false), (zero(true), true), (discard, true)] {
            let file = full();
            assert!(ring.can_free(&file, LEN as u64));
            let blocks = || file.metadata().unwrap().blocks();
            let before = blocks();
            assert_eq!(run(&mut ring, &file, op, true), 0);
            file.sync_all().unwrap();
            let freed = before.saturating_sub(blocks()) * 512;
            assert_eq!(freed >= HALF / 2, frees, "{op:?} freed {freed}");
        }
    }

    #[test]
    fn asking_what_a_file_can_do_leaves_it_alone() {
        let mut ring = Ring::new(8).unwrap();
        let file = full();
        let before = file.metadata().unwrap().blocks();
        ring.can_free(&file, LEN as u64 - 512);
        assert_eq!(file.metadata().unwrap().blocks(), before);
        assert!(contents(&file).iter().all(|&b| b == 0xa5));
    }

    #[test]
    fn a_range_of_a_file_only_read_is_not_zeroed() {
        let mut ring = Ring::new(8).unwrap();
        let file = Arc::new(File::open("/dev/null").unwrap());
        for free in [false, true] {
            let op = Op::Zero {
                offset: 0,
                len: 4096,
                free,
            };
            assert_eq!(run(&mut ring, &file, op, false), -libc::EBADF);
        }
    }
}
