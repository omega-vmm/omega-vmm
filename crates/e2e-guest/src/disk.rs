//! Block I/O through a kernel driver, read back past the page cache.

use crate::check::ok;
use anyhow::{Context, Result, ensure};
use clap::Args;
use pci_testing::pattern;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Linux's sector, the unit of block device sizes.
pub const SECTOR: usize = 512;

/// The disk a block device should present.
#[derive(Args, Debug)]
pub struct Disk {
    #[arg(long)]
    pub serial: String,
    /// Its size in 512-byte sectors, at least 2048.
    #[arg(long)]
    pub sectors: u64,
}

/// Writes 1 MiB to block device `dev` and reads it back, then 5 sectors at
/// sector 7; `seed` makes the data differ from an earlier round's.
pub fn roundtrip(dev: &Path, seed: u64) -> Result<()> {
    let disk = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dev)
        .with_context(|| dev.display().to_string())?;
    let data = pattern(seed, 1 << 20);
    disk.write_all_at(&data, 0).context("write")?;
    ensure!(
        reread(&disk, 0, data.len())? == data,
        "read back differs from what was written"
    );
    ok("1 MiB written and read back");

    let small = pattern(!seed, 5 * SECTOR);
    let at = 7 * SECTOR as u64;
    disk.write_all_at(&small, at).context("small write")?;
    ensure!(
        reread(&disk, at, small.len())? == small,
        "unaligned write differs"
    );
    ok("5 sectors at sector 7");
    Ok(())
}

/// Has the driver zero `len` bytes of block device `dev` at `offset`, and
/// free them if `free`: without a request of the device's for it, the first
/// writes them and the second fails.
pub fn zero(dev: &Path, offset: i64, len: i64, free: bool) -> Result<()> {
    let disk = OpenOptions::new()
        .write(true)
        .open(dev)
        .with_context(|| dev.display().to_string())?;
    let mode = libc::FALLOC_FL_KEEP_SIZE
        | if free {
            libc::FALLOC_FL_PUNCH_HOLE
        } else {
            libc::FALLOC_FL_ZERO_RANGE
        };
    // SAFETY: fallocate takes no pointers.
    if unsafe { libc::fallocate(disk.as_raw_fd(), mode, offset, len) } < 0 {
        return Err(io::Error::last_os_error()).context("fallocate");
    }
    Ok(())
}

fn reread(disk: &File, at: u64, len: usize) -> Result<Vec<u8>> {
    disk.sync_all().context("sync")?;
    fs::write("/proc/sys/vm/drop_caches", "3")?;
    let mut back = vec![0; len];
    disk.read_exact_at(&mut back, at).context("read")?;
    Ok(back)
}
