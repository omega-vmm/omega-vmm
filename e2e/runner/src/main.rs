//! `e2e TEST`: boots a guest for an end-to-end test of the VMM, runs
//! `e2e-guest` there, or cloud-init's checks in Ubuntu's cloud image, and
//! exits with its status. Logs go to build/TEST/.

mod bench;
mod peer;
mod polled;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use e2e_protocol::Line;
use e2e_protocol::step::{NESTED, PAIRS, POWER, STOP, VSOCK};
use e2e_protocol::vsock::{CID, ECHO, LEN, LISTEN};
use e2e_runner::{IOMMUS, Image, Run, run_ok};
use pci_host::pattern;
use polled::Polled;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The multi-queue tap of tools/tap-pair.sh.
const TAP: &str = "omega-mq0";
/// Taps, /proc and seccomp are Linux's.
const LINUX: bool = cfg!(target_os = "linux");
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
    /// The host's GPU at DEVICE, bound to vfio-pci, through NVIDIA's driver
    /// and build/nvidia.cpio, behind each IOMMU.
    Vfio { device: String },
    /// 2 sockets of 2 dies of 2 cores of 2 threads, on arm64 without the
    /// dies; a NUMA node per socket; and the VMM's virtio-blk on node 1's
    /// host bridge, behind an IOMMU.
    Topology,
    /// The VMM's own virtio-blk, behind an IOMMU; virtio-net on the
    /// multi-queue tap omega-mq0, where with 4 queue pairs and 2 vCPUs the
    /// guest uses 2, and only their tap queues may be attached; virtio-net
    /// on a socket, the one there is without taps, on macOS; and
    /// virtio-vsock, each side echoing what the other sends.
    Virtio,
    /// The metrics of a guest of 2 vCPUs, then `omega-remote shutdown`, which
    /// presses the power button.
    Power,
    /// The guest's date as it boots, which must be the host's.
    Clock,
    /// 4 vCPUs whose guest reboots, having marked its disk, which it finds
    /// marked: behind each IOMMU.
    Reboot,
    /// What this host lacks, asked for: omega-vmm must say so, and exit.
    /// Nothing on x86-64 Linux.
    Refuse,
    /// SIGTERM to a running VMM, which must exit and leave no socket behind.
    Stop,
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
        Test::Vfio { device } => vfio(&device),
        Test::Topology => topology(),
        Test::Virtio => virtio(),
        Test::Power => power(),
        Test::Clock => clock(),
        Test::Reboot => reboot(),
        Test::Refuse => refuse(),
        Test::Stop => stop(),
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

fn vfio(device: &str) -> Result<u8> {
    let sysfs = Path::new("/sys/bus/pci/devices").join(device);
    let id = |name| -> Result<String> {
        let path = sysfs.join(name);
        let id = fs::read_to_string(&path).with_context(|| path.display().to_string())?;
        Ok(id.trim().to_owned())
    };
    let test = format!(
        "e2e-guest nvidia --vendor {} --device {}",
        id("vendor")?,
        id("device")?
    );
    let mut image = image()?;
    image.initramfs.push(build().join("nvidia.cpio"));
    let run = Run::new(image, &build().join("vfio"))?;
    for &iommu in IOMMUS {
        let mut vmm = run.vmm(&test);
        vmm.args(["--memory", "4G", "--iommu", iommu])
            .args(["--root-port", "id=rp0,iommu=on"])
            .arg(format!("--vfio=device={device},bus=rp0"));
        let status = run.start_as(Some(iommu), vmm)?.wait()?;
        if status != 0 {
            return Ok(status);
        }
    }
    Ok(0)
}

fn topology() -> Result<u8> {
    let run = run("topology")?;
    let disk = run.tmp.join("disk.img");
    File::create(&disk)?.set_len(1 << 20)?;
    // arm64 has no dies, as `refuse` checks.
    let (dies, nodes) = if cfg!(target_arch = "x86_64") {
        (2, ["0-7", "8-15"])
    } else {
        (1, ["0-3", "4-7"])
    };
    let mut vm = run.boot(
        &format!(
            "e2e-guest topology --sockets 2 --dies {dies} --cores 2 --threads 2 --distance 31"
        ),
        &[
            "--cpus",
            &format!("sockets=2,dies={dies},cores=2,threads=2"),
            "--numa",
            &format!("cpus={},memory=512M,distances=10:31", nodes[0]),
            "--numa",
            &format!("cpus={},memory=512M,distances=31:10", nodes[1]),
            "--root-port",
            "id=rp0",
            "--root-port",
            "id=rp1,numa=1,iommu=on",
            "--disk",
            &format!("path={},bus=rp1", disk.display()),
        ],
    )?;
    vm.wait()
}

/// What this host or its guests lack, by the arguments that ask for it and
/// what omega-vmm says.
fn lacking() -> Vec<(&'static [&'static str], &'static str)> {
    let mut lacking: Vec<(&[&str], &str)> = Vec::new();
    if cfg!(target_arch = "aarch64") {
        // Linux 6.8 takes no die from the PPTT, which tells it the topology.
        lacking.push((&["--cpus", "dies=2"], "use sockets=N"));
        lacking.push((&["--iommu", "intel"], "is for x86-64 guests"));
    }
    if !LINUX {
        lacking.extend([
            (&["--shared-memory"][..], "need Linux"),
            (&["--vfio", "device=0000:01:00.0"], "need Linux"),
            (&["--vfio-user", "socket=/nonexistent"], "need Linux"),
            (&["--net", "tap=tap0"], "has no taps"),
            (&["--seccomp", "on"], "no system call filters"),
            (&["--seccomp", "log"], "no system call filters"),
        ]);
    }
    lacking
}

fn refuse() -> Result<u8> {
    let run = run("refuse")?;
    let mut status = 0;
    for (args, why) in lacking() {
        // Accepted, it would boot, and exit 0.
        let out = run.vmm("true").arg("--no-reboot").args(args).output()?;
        let said = String::from_utf8_lossy(&out.stderr);
        let args = args.join(" ");
        if !out.status.success() && said.contains(why) {
            println!("{}", Line::Ok(format!("{args} is refused")));
        } else {
            let why = format!("{args}: {}, and no {why:?} in {said:?}", out.status);
            println!("{}", Line::Fail(why));
            status = 1;
        }
    }
    Ok(status)
}

fn virtio() -> Result<u8> {
    const SERIAL: &str = "vmm0";
    const SECTORS: u64 = 4096;
    let run = run("virtio")?;
    let disk = run.tmp.join("disk.img");
    File::create(&disk)?.set_len(SECTORS << 9)?;
    let (api, vsock) = (run.socket("api")?, run.socket("vsock")?);
    let echo = UnixListener::bind(format!("{vsock}_{ECHO}"))?;
    thread::spawn(move || -> io::Result<()> {
        let (stream, _) = echo.accept()?;
        io::copy(&mut Polled(&stream), &mut &stream)?;
        stream.shutdown(Shutdown::Write)
    });
    let net = if LINUX {
        format!("tap={TAP},queues=4,bus=rp1")
    } else {
        on_socket(&run)?
    };
    let mut vm = run.boot(
        &format!("e2e-guest virtio --serial {SERIAL} --sectors {SECTORS}"),
        &[
            "--cpus",
            "2",
            "--root-port",
            "id=rp0,iommu=on",
            "--root-port",
            "id=rp1",
            "--disk",
            &format!("path={},serial={SERIAL},bus=rp0", disk.display()),
            "--net",
            &net,
            "--vsock",
            &format!("cid={CID},socket={vsock}"),
            "--api-socket",
            &api,
        ],
    )?;
    let echoed = vm.step(Some(VSOCK)) && {
        let result = echo_from_guest(&vsock);
        match &result {
            Ok(()) => println!(
                "{}",
                Line::Ok(format_args!("{LEN} bytes echoed by the guest"))
            ),
            Err(e) => println!("{}", Line::Fail(format_args!("{e:#}"))),
        }
        result.is_ok()
    };
    let mut missing = Vec::new();
    let attached = if vm.step(Some(PAIRS)) {
        missing = missing_metrics(
            &api,
            &[
                "virtio_net_receive_packets_total{",
                "virtio_net_receive_bytes_total{",
                "virtio_net_transmit_packets_total{",
                "virtio_net_transmit_bytes_total{",
                r#"op="read"} "#,
                r#"op="write"} "#,
                "virtio_blk_request_duration_seconds_count{",
                r#"virtio_queue_notifications_total{device="disk "#,
                r#"virtio_queue_used_total{device="disk "#,
                r#"virtio_queue_interrupts_total{device="disk "#,
            ],
        )?;
        if LINUX { tap_queues()? } else { 0 }
    } else {
        0
    };
    let confined = LINUX && confined(vm.child.id())?;
    let status = vm.wait()?;
    let counted = check_metrics(&missing);
    let passed = if echoed && counted { status } else { 1 };
    if !LINUX {
        // macOS has neither seccomp nor taps, and a socket is one queue.
        return Ok(passed);
    }
    if !confined {
        println!(
            "{}",
            Line::Fail("a thread of omega-vmm has no seccomp filter")
        );
        return Ok(1);
    }
    println!(
        "{}",
        Line::Ok("every thread of omega-vmm has a seccomp filter")
    );
    if attached != 2 {
        let why = format!("tap queues attached: got {attached}, want 2");
        println!("{}", Line::Fail(why));
        return Ok(1);
    }
    println!("{}", Line::Ok("tap queues attached = 2"));
    if passed != 0 {
        return Ok(passed);
    }
    let net = on_socket(&run)?;
    let args = ["--root-port", "id=rp1", "--net", &net];
    (run.boot_as(Some("socket"), "e2e-guest virtio-net", &args)?).wait()
}

/// `--net` on a socket whose other end answers pings, below rp1.
fn on_socket(run: &Run) -> Result<String> {
    let socket = run.socket("net")?;
    peer::serve(&socket)?;
    Ok(format!("socket={socket},bus=rp1"))
}

/// How many queues of `TAP` are attached.
fn tap_queues() -> Result<usize> {
    let queues = fs::read_dir(Path::new("/sys/class/net").join(TAP).join("queues"))?;
    let names = queues.filter_map(|q| q.ok()?.file_name().into_string().ok());
    Ok(names.filter(|n| n.starts_with("rx-")).count())
}

fn power() -> Result<u8> {
    let run = run("power")?;
    let api = run.socket("api")?;
    let args = ["--cpus", "2", "--root-port", "id=rp0", "--api-socket", &api];
    let mut vm = run.boot("e2e-guest power-button", &args)?;
    let mut missing = Vec::new();
    if vm.step(Some(POWER)) {
        let remote = std::env::current_exe()?.with_file_name("omega-remote");
        let remote = |args: &[&str]| {
            run_ok(
                Command::new(&remote)
                    .args(["--api-socket", &api])
                    .args(args),
            )
        };
        remote(&["inject-error", "rp0", "bad-tlp"])?;
        let mut samples = vec![
            r#"{reason="mmio",device="pci_config",access="read"}"#,
            r#"pcie_port_errors_total{port="rp0",error="bad-tlp"} 1"#,
            // arm64 has no I/O ports.
            if cfg!(target_arch = "x86_64") {
                r#"{reason="io",device="serial",access="write"}"#
            } else {
                r#"{reason="mmio",device="serial",access="write"}"#
            },
        ];
        if LINUX {
            samples.extend([
                r#"kvm_vcpu_exits_total{vcpu="0"}"#,
                r#"kvm_vcpu_exits_total{vcpu="1"}"#,
                r#"kvm_vcpu_halt_wait_seconds_count{vcpu="0"}"#,
            ]);
        }
        if LINUX {
            // What the KVM of each counts for itself.
            samples.push(if cfg!(target_arch = "x86_64") {
                "kvm_vm_pages_4k "
            } else {
                r#"kvm_vcpu_mmio_exit_user_total{vcpu="0"}"#
            });
        }
        missing = missing_metrics(&api, &samples)?;
        remote(&["shutdown"])?;
    }
    let status = vm.wait()?;
    Ok(if check_metrics(&missing) { status } else { 1 })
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

fn clock() -> Result<u8> {
    let run = run("clock")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let test = format!("e2e-guest clock --host {now}");
    run.boot(&test, &["--root-port", "id=rp0"])?.wait()
}

fn reboot() -> Result<u8> {
    let run = run("reboot")?;
    for &iommu in IOMMUS {
        let disk = run.tmp.join(format!("{iommu}.img"));
        File::create(&disk)?.set_len(1 << 20)?;
        let mut vmm = run.vmm("e2e-guest reboot");
        vmm.args([
            "--cpus",
            "4",
            "--iommu",
            iommu,
            "--root-port",
            "id=rp0,iommu=on",
            "--api-socket",
            &run.socket(iommu)?,
        ])
        .arg(format!("--disk=path={},bus=rp0", disk.display()));
        let status = run.start_as(Some(iommu), vmm)?.wait()?;
        if status != 0 {
            return Ok(status);
        }
    }
    Ok(0)
}

fn stop() -> Result<u8> {
    let run = run("stop")?;
    let (api, vsock) = (run.socket("api")?, run.socket("vsock")?);
    let mut vm = run.boot(
        &format!("echo {}; sleep 120", Line::Step(STOP)),
        &[
            "--api-socket",
            &api,
            "--vsock",
            &format!("cid={CID},socket={vsock}"),
        ],
    )?;
    ensure!(vm.step(Some(STOP)), "the guest did not boot");
    let kill = Command::new("kill")
        .arg(vm.child.id().to_string())
        .status()?;
    ensure!(kill.success(), "kill: {kill}");
    let status = vm.child.wait()?;
    ensure!(status.success(), "omega-vmm: {status}");
    for socket in [api, vsock] {
        ensure!(!Path::new(&socket).exists(), "{socket} is left");
    }
    println!(
        "{}",
        Line::Ok("SIGTERM stops the VM and removes its sockets")
    );
    Ok(0)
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

/// Whether a seccomp filter holds every thread of process `pid`.
fn confined(pid: u32) -> Result<bool> {
    for task in fs::read_dir(format!("/proc/{pid}/task"))? {
        let status = fs::read_to_string(task?.path().join("status"))?;
        if !status.lines().any(|l| l == "Seccomp:\t2") {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Connects to the guest's `LISTEN` through the vsock at `socket`, and
/// checks it echoes `LEN` bytes.
fn echo_from_guest(socket: &str) -> Result<()> {
    let stream = UnixStream::connect(socket).context(socket.to_owned())?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    writeln!(&stream, "CONNECT {LISTEN}")?;
    let mut reply = Vec::new();
    let mut b = [0];
    while b[0] != b'\n' {
        (Polled(&stream).read_exact(&mut b)).context("the device's reply")?;
        reply.push(b[0]);
    }
    let reply = String::from_utf8_lossy(&reply);
    ensure!(reply.starts_with("OK "), "the device replied {reply:?}");
    let data = pattern(11, LEN);
    let mut writer = stream.try_clone()?;
    let sent = data.clone();
    let sending = thread::spawn(move || -> io::Result<()> {
        writer.write_all(&sent)?;
        writer.shutdown(Shutdown::Write)
    });
    let mut back = Vec::new();
    Polled(&stream)
        .read_to_end(&mut back)
        .context("reading the echo")?;
    sending.join().expect("the writer")?;
    ensure!(
        back == data,
        "the guest echoed {} bytes, not the {LEN} sent",
        back.len()
    );
    Ok(())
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
