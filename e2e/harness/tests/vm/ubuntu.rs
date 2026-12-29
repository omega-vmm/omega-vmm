//! A distribution as it comes: Ubuntu's cloud image, its own kernel and
//! initrd, and cloud-init from a seed disk.

use anyhow::Result;
use e2e_harness::Vm;

#[test]
#[ignore = "needs Ubuntu's cloud image: cargo xtask e2e ubuntu"]
fn ubuntu_boots_from_its_disk() -> Result<()> {
    let vm = Vm::boot_ubuntu()?;
    let root = vm.exec("findmnt -no SOURCE /")?;
    let disk = vm.exec(&format!("lsblk -no PKNAME {root}"))?;
    let driver = vm.resolve(&format!("/sys/block/{}/device/driver", disk.trim()))?;
    assert!(driver.ends_with("/virtio_blk"), "{root} is on {driver}");
    // The disk has the modules of the kernel it was booted with.
    let kernel = vm.read("/proc/sys/kernel/osrelease")?;
    vm.list(&format!("/lib/modules/{kernel}/kernel"))?;
    vm.power_off()
}
