//! Ubuntu's cloud image, as `tools/fetch.sh ubuntu` gives it, with
//! cloud-init to start `e2e-agent`.

use anyhow::{Context, Result, ensure};
use std::fs;
use std::path::Path;
use std::process::Command;

/// Without a NIC, nothing waits for the network; and no getty takes the
/// console. `iommu.strict=1` is as for the guest image.
pub(crate) const CMDLINE: &str = "console=ttyS0 root=LABEL=cloudimg-rootfs ro panic=-1 \
    iommu.strict=1 systemd.mask=systemd-networkd-wait-online.service \
    systemd.mask=serial-getty@ttyS0.service";

/// Once the agent exits it powers off, as the guest image's init does, and
/// stops no service, for the disk is thrown away. A seed made on macOS
/// loses the agent's mode.
const USER_DATA: &str = "#cloud-config
runcmd:
  - mount -o ro LABEL=cidata /mnt
  - install -m 755 /mnt/e2e-agent /usr/local/bin/
  - e2e-agent
  - systemctl poweroff --force
";

/// Makes in `dir` a copy of the disk in `image`, and a seed disk for
/// cloud-init with the agent of `build`; omega-vmm's arguments for them.
pub(crate) fn disks(image: &Path, build: &Path, dir: &Path) -> Result<String> {
    let disk = dir.join("disk.raw");
    let mut copy = Command::new("cp");
    if cfg!(target_os = "macos") {
        // A clone, which keeps the holes.
        copy.arg("-c");
    } else {
        copy.args(["--reflink=auto", "--sparse=always"]);
    }
    run(copy.arg(image.join("disk.raw")).arg(&disk))?;

    let files = dir.join("seed");
    fs::create_dir_all(&files)?;
    fs::write(files.join("user-data"), USER_DATA)?;
    fs::write(files.join("meta-data"), "instance-id: e2e\n")?;
    fs::copy(build.join("e2e-agent"), files.join("e2e-agent"))
        .context("build/e2e-agent, which `cargo xtask guest` makes")?;
    let seed = dir.join("seed.iso");
    let mut iso;
    if cfg!(target_os = "macos") {
        iso = Command::new("hdiutil");
        iso.args(["makehybrid", "-quiet", "-iso", "-joliet"]).args([
            "-default-volume-name",
            "cidata",
            "-o",
        ]);
    } else {
        iso = Command::new("genisoimage");
        iso.args(["-quiet", "-volid", "cidata", "-joliet", "-rock", "-output"]);
    }
    run(iso.arg(&seed).arg(&files))?;
    Ok(format!(
        "--cpus 2 --memory 2G --root-port id=root --root-port id=seed \
         --disk path={},bus=root --disk path={},readonly=on,bus=seed",
        disk.display(),
        seed.display()
    ))
}

/// Runs `command`, which must succeed.
fn run(command: &mut Command) -> Result<()> {
    let out = command.output().with_context(|| format!("{command:?}"))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{command:?}: {stderr}");
    Ok(())
}
