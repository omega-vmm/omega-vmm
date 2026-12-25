//! Guests of this guest: omega-vmm here boots the guest image, which checks
//! its virtio-blk behind an IOMMU, first one of the omega-vmm here, then
//! this guest's own, passed through.

use crate::check::{ok, step};
use crate::disk::Disk;
use crate::pci;
use crate::sys::set_attr;
use anyhow::{Context, Result, ensure};
use e2e_protocol::{Line, step};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use virtio_bindings::virtio_ids::VIRTIO_ID_BLOCK;

const IMAGE: &str = "/nested/disk.img";

pub fn run(disk: &Disk) -> Result<()> {
    ensure!(Path::new("/dev/kvm").exists(), "no /dev/kvm");
    File::create(IMAGE)?.set_len(disk.sectors << 9)?;
    boot(disk, &format!("--disk=path={IMAGE},serial={}", disk.serial))?;
    ok("a nested guest, on a disk of its VMM's");

    // The virtio-iommu does not remap interrupts.
    let iommufd_params = Path::new("/sys/module/iommufd/parameters");
    set_attr(iommufd_params, "allow_unsafe_interrupts", "1")?;
    let dev = pci::virtio(VIRTIO_ID_BLOCK)?;
    pci::rebind(&dev, Some("vfio-pci"))?;
    boot(disk, &format!("--vfio=device={}", pci::bdf(&dev)))?;
    ok("a nested guest, on this guest's disk");
    step(step::NESTED);
    Ok(())
}

/// Boots a guest with `device`, which is to be `disk`.
fn boot(disk: &Disk, device: &str) -> Result<()> {
    let Disk { serial, sectors } = disk;
    let mut vmm = Command::new("omega-vmm")
        .args(["--nested", "off", "--no-reboot", "--cpus", "2"])
        .args(["--kernel", "/nested/vmlinuz"])
        .args(["--initramfs", "/nested/guest.cpio"])
        .args(["--root-port", "id=rp0,iommu=on"])
        .arg(format!("{device},bus=rp0"))
        .arg(format!(
            "--cmdline=console=ttyS0 panic=-1 iommu.strict=1 \
             run=\"e2e-guest virtio-blk --serial {serial} --sectors {sectors}\""
        ))
        .stdout(Stdio::piped())
        .spawn()
        .context("omega-vmm")?;
    let console = vmm.stdout.take().context("omega-vmm's output")?;
    let mut passed = false;
    for line in BufReader::new(console).split(b'\n') {
        let line = line?;
        let line = String::from_utf8_lossy(&line);
        println!("nested: {line}");
        passed |= Line::parse(&line) == Some(Line::Exit("0"));
    }
    let status = vmm.wait()?;
    ensure!(status.success(), "omega-vmm: {status}");
    ensure!(passed, "the nested guest failed");
    Ok(())
}
