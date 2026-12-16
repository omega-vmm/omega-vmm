//! Block I/O through a kernel driver, read back past the page cache.

use crate::check::ok;
use anyhow::{Context, Result, ensure};
use clap::Args;
use pci_host::pattern;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Linux's sector, the unit of block device sizes.
pub(crate) const SECTOR: usize = 512;

/// The disk a block device should present.
#[derive(Args, Debug)]
pub(crate) struct Disk {
    #[arg(long)]
    pub(crate) serial: String,
    /// Its size in 512-byte sectors, at least 2048.
    #[arg(long)]
    pub(crate) sectors: u64,
}

/// Writes 1 MiB to block device `dev` and reads it back, then 5 sectors at
/// sector 7; `seed` makes the data differ from an earlier round's.
pub(crate) fn roundtrip(dev: &Path, seed: u64) -> Result<()> {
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

fn reread(disk: &File, at: u64, len: usize) -> Result<Vec<u8>> {
    disk.sync_all().context("sync")?;
    fs::write("/proc/sys/vm/drop_caches", "3")?;
    let mut back = vec![0; len];
    disk.read_exact_at(&mut back, at).context("read")?;
    Ok(back)
}
