//! `e2e TEST`: boots a guest for an end-to-end test of the VMM, runs
//! `e2e-guest` there, or cloud-init's checks in Ubuntu's cloud image, and
//! exits with its status. Logs go to build/TEST/.

mod bench;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use e2e_protocol::Line;
use e2e_protocol::step::NESTED;
use e2e_runner::{Image, Run};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::Duration;

/// The multi-queue tap of tools/tap-pair.sh.
const TAP: &str = "omega-mq0";
const TOP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

#[derive(Parser, Debug)]
struct Args {
    /// Where the kernel and the images are, and the logs go; this
    /// checkout's build/, if not given.
    #[arg(long)]
    build: Option<PathBuf>,
    #[command(subcommand)]
    test: Test,
}

#[derive(Subcommand, Debug)]
enum Test {
    /// Guests of a guest, from build/nested.cpio, which check a virtio-blk of
    /// their VMM's, and then the guest's own, passed through, each behind an
    /// IOMMU; and `--nested off`. On arm64 the guest then runs the other
    /// tests with its own omega-vmm and KVM. The host must allow nesting.
    Nested,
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
    if let Some(build) = args.build {
        BUILD.set(build).expect("set once, here");
    }
    let status = match args.test {
        Test::Nested => nested(),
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

static BUILD: OnceLock<PathBuf> = OnceLock::new();

fn build() -> &'static Path {
    BUILD.get_or_init(|| Path::new(TOP).join("build"))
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

/// Which of `samples` the API at `socket` has no metric like, or only 0.
fn missing_metrics<'a>(socket: &str, samples: &[&'a str]) -> Result<Vec<&'a str>> {
    let mut stream = UnixStream::connect(socket).context(socket.to_owned())?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.write_all(b"GET /v1/metrics HTTP/1.1\r\nHost: vmm\r\nConnection: close\r\n\r\n")?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    ensure!(reply.starts_with("HTTP/1.1 200"), "metrics: {reply}");
    let counted = |sample: &str| {
        (reply.lines())
            .filter(|line| line.contains(sample))
            .any(|line| !line.ends_with(" 0"))
    };
    Ok((samples.iter().copied()).filter(|s| !counted(s)).collect())
}

/// Prints whether metrics are `missing`; true if none are.
fn check_metrics(missing: &[&str]) -> bool {
    if missing.is_empty() {
        println!("{}", Line::Ok("metrics"));
    } else {
        println!("{}", Line::Fail(format!("no metrics {missing:?}")));
    }
    missing.is_empty()
}

fn nested() -> Result<u8> {
    const SERIAL: &str = "vmm0";
    const SECTORS: u64 = 4096;
    let mut image = image()?;
    image.initramfs.push(build().join("nested.cpio"));
    let run = Run::new(image, &build().join("nested"))?;
    // An arm64 kernel has KVM built in, and /dev/kvm if it starts at EL2.
    let (what, hidden) = if cfg!(target_arch = "x86_64") {
        ("SVM and VMX", "! grep -qwE 'svm|vmx' /proc/cpuinfo")
    } else {
        ("EL2", "dmesg | grep 'started at EL1' && [ ! -e /dev/kvm ]")
    };
    let status = (run.boot_as(Some("off"), hidden, &["--nested", "off"])?).wait()?;
    if status != 0 {
        println!("{}", Line::Fail(format!("--nested off leaves {what}")));
        return Ok(status);
    }
    println!("{}", Line::Ok(format!("--nested off hides {what}")));

    let disk = run.tmp.join("disk.img");
    File::create(&disk)?.set_len(SECTORS << 9)?;
    let api = run.socket("api")?;
    let mut vm = run.boot(
        &format!("e2e-guest nested --serial {SERIAL} --sectors {SECTORS}"),
        &[
            "--nested",
            "on",
            "--cpus",
            "2",
            "--memory",
            "2G",
            "--root-port",
            "id=rp0,iommu=on",
            "--disk",
            &format!("path={},serial={SERIAL},bus=rp0", disk.display()),
            "--api-socket",
            &api,
        ],
    )?;
    // Only the KVM of x86-64 counts how often a guest ran its own.
    let counted = vm.step(Some(NESTED))
        && (cfg!(target_arch = "aarch64")
            || check_metrics(&missing_metrics(&api, &["kvm_vcpu_nested_run_total{"])?));
    let status = vm.wait()?;
    if !counted {
        return Ok(1);
    }
    if status != 0 || cfg!(target_arch = "x86_64") {
        return Ok(status);
    }

    let args = ["--nested", "on", "--cpus", "4", "--memory", "6G"];
    let mut vm = run.boot_as(Some("suite"), "nested-suite", &args)?;
    vm.allow(Duration::from_mins(10));
    vm.wait()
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
