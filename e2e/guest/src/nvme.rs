//! A controller with one namespace, as the kernel's nvme driver presents
//! it; and with `vfs`, its secondary controllers, one per VF, each with a
//! private namespace of its own.

use crate::check::{expect, ok, until};
use crate::disk::{self, Disk};
use crate::pci;
use crate::sys::{attr, link, names, set_attr};
use anyhow::{Context, Result, bail, ensure};
use nvme_spec::{admin, cns, virt};
use pci_host::pattern;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use vmm_sys_util::ioctl::ioctl_with_mut_ref;
use vmm_sys_util::ioctl_iowr_nr;

const SECTOR: usize = 512;

/// The kernel's `struct nvme_passthru_cmd`.
#[repr(C)]
#[derive(Default)]
struct Passthru {
    opcode: u8,
    flags: u8,
    rsvd1: u16,
    nsid: u32,
    cdw2: u32,
    cdw3: u32,
    metadata: u64,
    addr: u64,
    metadata_len: u32,
    data_len: u32,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cdw13: u32,
    cdw14: u32,
    cdw15: u32,
    timeout_ms: u32,
    result: u32,
}

ioctl_iowr_nr!(NVME_IOCTL_ADMIN_CMD, u32::from(b'N'), 0x41, Passthru);

pub(crate) fn run(model: &str, want: &Disk, vfs: u16) -> Result<()> {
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
    disk::roundtrip(disk, 1)?;
    if vfs > 0 {
        secondaries(&dev, vfs, want)?;
    }
    Ok(())
}

/// Brings secondary n online with n + 1 queue pairs and n vectors, enables
/// the VFs, and writes each namespace: namespace n + 1 is secondary n's.
fn secondaries(pf: &Path, vfs: u16, want: &Disk) -> Result<()> {
    let ctrl = File::open("/dev/nvme0").context("/dev/nvme0")?;
    for n in 1..=u32::from(vfs) {
        let at = n << 16;
        admin(
            &ctrl,
            admin::VIRT_MGMT,
            at | virt::VQ << 8 | virt::ASSIGN,
            n + 1,
            &mut [],
        )?;
        admin(
            &ctrl,
            admin::VIRT_MGMT,
            at | virt::VI << 8 | virt::ASSIGN,
            n,
            &mut [],
        )?;
        admin(&ctrl, admin::VIRT_MGMT, at | virt::ONLINE, 0, &mut [])?;
    }
    let mut list = vec![0; 4096];
    admin(&ctrl, admin::IDENTIFY, cns::SECONDARY_LIST, 0, &mut list)?;
    let online = (1..=usize::from(vfs)).filter(|&i| list[32 * i + 4] & 1 != 0);
    expect("secondaries online", &online.count(), &usize::from(vfs))?;

    set_attr(pf, "sriov_numvfs", &vfs.to_string()).context("enabling VFs")?;
    let controllers = usize::from(vfs) + 1;
    until(&format!("{controllers} nvme controllers"), || {
        pci::bound("nvme").len() == controllers
    })?;
    let group = |dev: &Path| link(dev, "iommu_group").unwrap_or_default();
    for n in 1..=vfs {
        let vf = pci::at(&link(pf, &format!("virtfn{}", n - 1)).context("no VF")?);
        ensure!(
            group(&vf) != group(pf),
            "VF {n} shares the PF's IOMMU group"
        );
    }
    ok("each VF in an IOMMU group of its own");
    for dev in pci::bound("nvme") {
        let bdf = pci::bdf(&dev);
        ensure!(pci::ats(&dev)? == Some(true), "ATS is off in {bdf}");
    }
    ok("ATS on in each controller");

    let nsids = 1..=u64::from(vfs) + 1;
    for nsid in nsids.clone().skip(1) {
        until(&format!("namespace {nsid}"), || namespace(nsid).is_some())?;
        let disk = namespace(nsid).unwrap();
        let block = Path::new("/sys/block").join(disk.file_name().unwrap());
        let sectors = attr(&block, "size")?;
        expect(
            &format!("sectors of namespace {nsid}"),
            &sectors,
            &want.sectors.to_string(),
        )?;
        disk::roundtrip(&disk, nsid)?;
    }
    // Each namespace still has the first sectors its round trip wrote.
    for nsid in nsids {
        let Some(disk) = namespace(nsid) else {
            bail!("namespace {nsid} is gone");
        };
        let file = File::open(&disk).with_context(|| disk.display().to_string())?;
        let mut head = vec![0; 7 * SECTOR];
        file.read_exact_at(&mut head, 0)?;
        ensure!(
            head == pattern(nsid, head.len()),
            "namespace {nsid} has another's data"
        );
    }
    ok("each namespace kept its own data");
    Ok(())
}

/// The block device of namespace `nsid`.
fn namespace(nsid: u64) -> Option<PathBuf> {
    let blocks = Path::new("/sys/block");
    names(blocks).into_iter().find_map(|name| {
        let dev = Path::new("/dev").join(&name);
        let ours = name.starts_with("nvme")
            && dev.exists()
            && attr(&blocks.join(&name), "nsid").is_ok_and(|n| n == nsid.to_string());
        ours.then_some(dev)
    })
}

/// Admin command `opcode` to controller `ctrl`, reading into `data`; its
/// result.
fn admin(ctrl: &File, opcode: u8, cdw10: u32, cdw11: u32, data: &mut [u8]) -> Result<u32> {
    let mut cmd = Passthru {
        opcode,
        addr: data.as_mut_ptr() as u64,
        data_len: data.len().try_into()?,
        cdw10,
        cdw11,
        ..Passthru::default()
    };
    // SAFETY: `cmd` is the struct the ioctl takes, and `addr` points to
    // `data_len` bytes that outlive it.
    let status = unsafe { ioctl_with_mut_ref(ctrl, NVME_IOCTL_ADMIN_CMD(), &mut cmd) };
    match status {
        0 => Ok(cmd.result),
        s if s < 0 => Err(std::io::Error::last_os_error())
            .with_context(|| format!("admin command {opcode:#x}")),
        s => bail!("admin command {opcode:#x}, cdw10 {cdw10:#x}: status {s:#x}"),
    }
}
