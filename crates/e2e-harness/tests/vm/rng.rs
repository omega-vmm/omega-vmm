//! virtio-rng, through Linux's driver.

use anyhow::{Result, ensure};
use e2e_harness::Vm;

const CURRENT: &str = "/sys/class/misc/hw_random/rng_current";

#[test]
fn the_guest_reads_random_bytes() -> Result<()> {
    let vm = Vm::boot("--root-port id=rp0,iommu=on --rng bus=rp0")?;
    reads_random_bytes(&vm)?;
    vm.power_off()
}

#[test]
fn an_rng_comes_and_goes() -> Result<()> {
    let vm = Vm::boot("--root-port id=rp0")?;
    vm.remote("plug rp0 --rng")?;
    vm.eventually(|| has_rng(&vm));
    reads_random_bytes(&vm)?;
    vm.remote("unplug rp0")?;
    vm.eventually(|| {
        let current = vm.read(CURRENT)?;
        ensure!(!current.starts_with("virtio_rng"), "still {current}");
        Ok(())
    });
    vm.power_off()
}

fn has_rng(vm: &Vm) -> Result<()> {
    let current = vm.read(CURRENT)?;
    ensure!(current.starts_with("virtio_rng"), "the source is {current}");
    Ok(())
}

/// More than the device gives a request, twice, and not the same.
fn reads_random_bytes(vm: &Vm) -> Result<()> {
    has_rng(vm)?;
    let sum = || {
        vm.sh("dd if=/dev/hwrng bs=64 count=128 iflag=fullblock 2>/dev/null | tee /tmp/rng | md5sum; wc -c </tmp/rng")
    };
    let (first, second) = (sum()?, sum()?);
    for read in [&first, &second] {
        ensure!(read.trim_end().ends_with("8192"), "read {read}");
    }
    ensure!(first != second, "the same bytes twice");
    Ok(())
}
