//! Guests of a guest. But for `--nested off` these need a host that allows
//! them, and build/nested.cpio over the guest image, which `cargo xtask e2e
//! nested` makes: omega-vmm, and in /nested what it boots.

use anyhow::{Context, Result};
use e2e_harness::{TempFile, Vm, build};

#[test]
fn off_hides_virtualization() -> Result<()> {
    let vm = Vm::boot("--nested off")?;
    if cfg!(target_arch = "x86_64") {
        let cpus = vm.read("/proc/cpuinfo")?;
        assert!(!cpus.split_whitespace().any(|w| w == "svm" || w == "vmx"));
    } else {
        // An arm64 kernel has KVM built in, for when it starts at EL2.
        let log = vm.exec("dmesg")?;
        assert!(log.contains("started at EL1"));
        assert!(!vm.list("/dev")?.contains(&"kvm".to_owned()));
    }
    vm.power_off()
}

/// The guest's guests check a disk behind an IOMMU, as `disk` does: one of
/// their omega-vmm's, then the guest's own, passed through.
#[test]
#[ignore = "needs a host that allows nesting: cargo xtask e2e nested"]
fn a_guest_has_guests_with_disks() -> Result<()> {
    let image = TempFile::new(b"", SECTORS << 9)?;
    let vm = Vm::boot(&format!(
        "{} --cpus 2 --memory 2G --root-port id=rp0,iommu=on \
         --disk path={image},serial=vmm0,bus=rp0",
        nesting()
    ))?;
    vm.sh(&format!("truncate -s {} /tmp/disk.img", SECTORS << 9))?;
    boot_nested(&vm, "--disk=path=/tmp/disk.img,serial=vmm0")?;

    // The virtio-iommu does not remap interrupts.
    vm.write(
        "/sys/module/iommufd/parameters/allow_unsafe_interrupts",
        "1",
    )?;
    let disk = vm.disk("vmm0")?;
    // The PCI function whose virtio device the disk is.
    let function = vm.resolve(&format!("/sys/block/{disk}/device/.."))?;
    let (_, address) = function.rsplit_once('/').context("a PCI function")?;
    vm.write(&format!("{function}/driver_override"), "vfio-pci")?;
    vm.write(&format!("{function}/driver/unbind"), address)?;
    vm.write("/sys/bus/pci/drivers_probe", address)?;
    boot_nested(&vm, &format!("--vfio=device={address}"))?;

    // Only the KVM of x86-64 counts how often a guest ran its own.
    if cfg!(target_arch = "x86_64") {
        crate::metrics::assert_counted(&vm, &["kvm_vcpu_nested_run_total{"])?;
    }
    vm.power_off()
}

/// How a Mac tests what is for arm64 Linux: all the workspace's tests, and
/// these, on the omega-vmm and the KVM of a guest.
#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "needs a host that allows nesting: cargo xtask e2e nested"]
fn all_tests_pass_in_a_guest() -> Result<()> {
    let mut vm = Vm::boot(&format!("{} --cpus 4 --memory 6G", nesting()))?;
    vm.set_patience(std::time::Duration::from_mins(10));
    vm.sh("nested-suite >/dev/console 2>&1")?;
    vm.power_off()
}

const SECTORS: u64 = 4096;

fn nesting() -> String {
    let image = build().join("nested.cpio");
    format!("--nested on --initramfs {}", image.display())
}

/// Boots a guest of `vm`'s guest with `device`, to check it as a disk.
fn boot_nested(vm: &Vm, device: &str) -> Result<()> {
    let console = vm.sh(&format!(
        "set -o pipefail; omega-vmm --nested off --no-reboot --cpus 2 \
         --kernel /nested/vmlinuz --initramfs /nested/guest.cpio \
         --root-port id=rp0,iommu=on {device},bus=rp0 \
         --cmdline 'console=ttyS0 panic=-1 iommu.strict=1 \
         run=\"e2e-guest virtio-blk --serial vmm0 --sectors {SECTORS}\"' \
         | tee /dev/console"
    ))?;
    let passed = console.lines().any(|line| line.trim_end() == "e2e: exit 0");
    assert!(passed, "the guest's guest failed with {device}");
    Ok(())
}
