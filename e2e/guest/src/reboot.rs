//! A reboot, across which only the disk remembers.

use crate::check::ok;
use anyhow::{Context, Result, bail};
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::FileExt;

const DISK: &str = "/dev/vda";
const MARK: [u8; 512] = [0xa5; 512];

pub fn run() -> Result<()> {
    let disk = (OpenOptions::new().read(true).write(true).open(DISK)).context(DISK)?;
    let mut sector = [0; 512];
    disk.read_exact_at(&mut sector, 0)?;
    if sector == MARK {
        ok("the guest booted again, with its disk");
        return Ok(());
    }
    disk.write_all_at(&MARK, 0)?;
    disk.sync_all()?;
    // SAFETY: a system call without pointers.
    unsafe { libc::reboot(libc::RB_AUTOBOOT) };
    bail!("reboot: {}", io::Error::last_os_error())
}
