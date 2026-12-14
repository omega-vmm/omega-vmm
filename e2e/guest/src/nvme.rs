//! A controller with one namespace, as the kernel's nvme driver presents
//! it.

use crate::check::{expect, ok, until};
use crate::disk::{self, Disk};
use crate::pci;
use crate::sys::attr;
use anyhow::{Context, Result};
use std::path::Path;

pub(crate) fn run(model: &str, want: &Disk) -> Result<()> {
    let dev = pci::bound("nvme").into_iter().next();
    let dev = dev.context("nvme did not bind to any device")?;
    ok(format_args!("driver bound to {}", pci::bdf(&dev)));
    let disk = Path::new("/dev/nvme0n1");
    until("/dev/nvme0n1", || disk.exists())?;
    let ctrl = Path::new("/sys/class/nvme/nvme0");
    expect("model", &attr(ctrl, "model")?, model)?;
    expect("serial", &attr(ctrl, "serial")?, &want.serial)?;
    let block = Path::new("/sys/block/nvme0n1");
    expect("sectors", &attr(block, "size")?, &want.sectors.to_string())?;
    expect("block", &attr(block, "queue/logical_block_size")?, "512")?;
    disk::roundtrip(disk, 1)
}
