//! `e2e TEST`: boots a guest for an end-to-end test of the VMM, runs
//! `e2e-guest` there, or cloud-init's checks in Ubuntu's cloud image, and
//! exits with its status. Logs go to build/TEST/.

mod bench;

use anyhow::Result;
use clap::{Parser, Subcommand};
use e2e_runner::{Image, Run};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The multi-queue tap of tools/tap-pair.sh.
const TAP: &str = "omega-mq0";
const TOP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

#[derive(Parser, Debug)]
struct Args {
    #[command(subcommand)]
    test: Test,
}

#[derive(Subcommand, Debug)]
enum Test {
    /// Ubuntu's cloud image, as `tools/fetch.sh ubuntu` gives it: its own
    /// kernel and initrd, its root file system on virtio-blk, and
    /// cloud-init, from a seed disk, checking what it booted from.
    Ubuntu,
    /// Not a test: how fast virtio-blk, virtio-net and virtio-vsock are,
    /// the disk also behind each IOMMU, on the tap omega-mq0. The disk is
    /// a file in TMPDIR, to be in memory.
    Bench {
        #[arg(long, default_value_t = 3)]
        runs: usize,
        /// Another omega-vmm to compare with.
        #[arg(long, value_name = "PROGRAM")]
        base: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    let args = Args::parse();
    let status = match args.test {
        Test::Ubuntu => ubuntu(),
        Test::Bench { runs, base } => bench::run(runs, base),
    };
    match status {
        Ok(status) => ExitCode::from(status),
        Err(e) => {
            eprintln!("e2e: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn build() -> PathBuf {
    Path::new(TOP).join("build")
}

/// This checkout's VMM, beside this program, and its guest image.
fn image() -> Result<Image> {
    let exe = std::env::current_exe()?;
    Ok(Image {
        vmm: exe.with_file_name("omega-vmm"),
        kernel: build().join("vmlinuz"),
        initramfs: vec![build().join("guest.cpio")],
        cloudimg: build().join("cloudimg"),
    })
}

fn run(name: &str) -> Result<Run> {
    Run::new(image()?, &build().join(name))
}

/// The cloud-init configuration of `ubuntu`: checks in the e2e protocol on
/// the console, then a power-off that stops no service, as the disk is
/// thrown away.
const UBUNTU_USER_DATA: &str = r#"#cloud-config
runcmd:
  - |
    exec > /dev/ttyS0 2>&1
    status=0
    check() {
        if sh -c "$2"; then echo "e2e: ok   $1"; else echo "e2e: FAIL: $1"; status=1; fi
    }
    check "root file system on virtio-blk" \
        'disk=$(lsblk -no PKNAME "$(findmnt -no SOURCE /)") &&
         [ "$(basename "$(readlink "/sys/block/$disk/device/driver")")" = virtio_blk ]'
    check "modules of kernel $(uname -r)" '[ -d "/lib/modules/$(uname -r)/kernel" ]'
    echo "e2e: exit $status"
  - systemctl poweroff --force
"#;

fn ubuntu() -> Result<u8> {
    let run = run("ubuntu")?;
    let vmm = run.ubuntu("ubuntu", UBUNTU_USER_DATA, &[])?;
    run.start(vmm)?.wait()
}
