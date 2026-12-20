//! Boots a guest for an end-to-end test, runs `e2e-guest` there, or
//! cloud-init's checks in Ubuntu's cloud image, and exits with its status.
//! Logs go to build/TEST/.

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use e2e_protocol::Line;
use e2e_protocol::echo;
use e2e_protocol::step::{
    DONE, INJECT_ERRORS, KILL_SW1_1, PAIRS, PLUG_RP1, PLUG_SW0_1, PLUG_SW1_1, READY, UNPLUG_RP1,
    UNPLUG_SW0_1, VSOCK,
};
use e2e_protocol::vsock::{CID, ECHO, LEN, LISTEN};
use pci_host::pattern;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, UdpSocket};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const TOP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../..");
const TIMEOUT: Duration = Duration::from_mins(2);

#[derive(Parser, Debug)]
struct Args {
    #[command(subcommand)]
    test: Test,
}

#[derive(Subcommand, Debug)]
enum Test {
    /// A chip on a PCI Express link from root port rp0, behind an IOMMU:
    /// SERVER, its program and arguments, which listens where each
    /// `--pcie-link` says, and CHECK, the `e2e-guest` command that checks
    /// it. `cargo chip e2e` runs this.
    ///
    /// A chip of more links has a guest on each, which boots first and asks
    /// for step `ready` before link 0's boots; once link 0's is done, each
    /// is told `done` on its console, finishes its checks and exits.
    Chip {
        /// intel for a chip with Address Translation Services, which
        /// virtio-iommu lacks.
        #[arg(long, value_parser = ["intel", "virtio"], default_value = "virtio")]
        iommu: String,
        #[arg(long)]
        check: String,
        /// The name and check of each link but link 0, in order.
        #[arg(long = "link", value_name = "NAME=CHECK", value_parser = link)]
        links: Vec<(String, String)>,
        /// A link whose guest is Ubuntu's cloud image, as `ubuntu`'s, with
        /// the out-of-tree drivers and `e2e-guest` on its seed disk.
        #[arg(long, value_name = "NAME")]
        ubuntu: Vec<String>,
        /// Echo what comes to the machine's bridge of taps, for a chip with
        /// an Ethernet port.
        #[arg(long)]
        echo: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        server: Vec<String>,
    },
    /// SR-IOV and hot-plug on accel0 chips behind switches, over vfio-user
    /// and PCI Express links on Unix sockets and TCP, behind VT-d.
    Fabric,
    /// Two nvme0 chips under a switch, each moving data between its
    /// namespace and the other's Controller Memory Buffer: peer to peer
    /// through the switch; then behind VT-d, with ATS, where ACS redirects
    /// them through the Root Complex.
    P2p,
    /// The host's GPU at DEVICE, bound to vfio-pci, through NVIDIA's driver
    /// and build/nvidia.cpio, behind an IOMMU.
    Vfio { device: String },
    /// 2 sockets of 2 dies of 2 cores of 2 threads, a NUMA node per
    /// socket, and the VMM's virtio-blk on node 1's host bridge, behind an
    /// IOMMU.
    Topology,
    /// The VMM's own virtio-blk, behind an IOMMU; virtio-net on the
    /// multi-queue tap omega-mq0, where with 4 queue pairs and 2 vCPUs the
    /// guest uses 2, and only their tap queues may be attached; and
    /// virtio-vsock, each side echoing what the other sends.
    Virtio,
    /// Ubuntu's cloud image, as `tools/fetch.sh ubuntu` gives it: its own
    /// kernel and initrd, its root file system on virtio-blk, and
    /// cloud-init, from a seed disk, checking what it booted from.
    Ubuntu,
}

fn main() -> ExitCode {
    let status = match Args::parse().test {
        Test::Chip {
            iommu,
            check,
            links,
            ubuntu,
            echo,
            server,
        } => (if echo { serve_echo() } else { Ok(()) })
            .and_then(|()| chip(&iommu, &check, &links, &ubuntu, &server)),
        Test::Fabric => fabric(),
        Test::P2p => p2p(),
        Test::Vfio { device } => vfio(&device),
        Test::Topology => topology(),
        Test::Virtio => virtio(),
        Test::Ubuntu => ubuntu(),
    };
    match status {
        Ok(status) => ExitCode::from(status),
        Err(e) => {
            eprintln!("e2e: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn link(arg: &str) -> Result<(String, String), &'static str> {
    let (name, check) = arg.split_once('=').ok_or("NAME=CHECK")?;
    Ok((name.to_owned(), check.to_owned()))
}

/// Echoes what comes to `echo::ADDR`, from threads of its own.
fn serve_echo() -> Result<()> {
    let bound = || format!("{}, on the bridge of tools/tap-pair.sh", echo::ADDR);
    let socket = UdpSocket::bind(echo::ADDR).with_context(bound)?;
    let listener = TcpListener::bind(echo::ADDR).with_context(bound)?;
    thread::spawn(move || -> io::Result<()> {
        let mut buf = [0; 1500];
        loop {
            let (n, from) = socket.recv_from(&mut buf)?;
            socket.send_to(&buf[..n], from)?;
        }
    });
    thread::spawn(move || -> io::Result<()> {
        for stream in listener.incoming() {
            let stream = stream?;
            stream.set_nodelay(true)?;
            io::copy(&mut &stream, &mut &stream)?;
        }
        Ok(())
    });
    Ok(())
}

fn chip(
    iommu: &str,
    check: &str,
    links: &[(String, String)],
    ubuntu: &[String],
    server: &[String],
) -> Result<u8> {
    let program = Path::new(&server[0]);
    let name = program.file_name().context("a server program")?;
    let mut run = Run::new(&name.to_string_lossy())?;
    let names = std::iter::once("sim").chain(links.iter().map(|(n, _)| n.as_str()));
    let addrs =
        (names.map(|n| Ok(format!("unix:{}", run.socket(n)?)))).collect::<Result<Vec<_>>>()?;
    let mut args = Vec::new();
    for addr in &addrs {
        args.extend(["--pcie-link", addr]);
    }
    args.extend(server[1..].iter().map(String::as_str));
    run.server(program, "sim", &args)?;
    let boot = |run: &Run, console: Option<&str>, check: &str, addr: &str| {
        let link = format!("addr={addr},bus=rp0");
        let args = [
            "--iommu",
            iommu,
            "--root-port",
            "id=rp0,iommu=on",
            "--pcie-link",
            &link,
        ];
        match console {
            Some(name) if ubuntu.iter().any(|u| u == name) => {
                let mut vmm = run.ubuntu(name, &ubuntu_check(check), &guest_files()?)?;
                vmm.args(args);
                run.start_as(console, vmm)
            }
            _ => run.boot_as(console, &format!("e2e-guest {check}"), &args),
        }
    };
    let mut others = Vec::new();
    for ((name, check), addr) in links.iter().zip(&addrs[1..]) {
        let mut vm = boot(&run, Some(name), check, addr)?;
        if !vm.step(Some(READY)) {
            ensure!(vm.wait()? != 0, "{name}'s guest exited before step {READY}");
            return Ok(1);
        }
        others.push(vm);
    }
    let mut status = boot(&run, None, check, &addrs[0])?.wait()?;
    for ((name, _), vm) in links.iter().zip(&mut others) {
        if vm.child.try_wait()?.is_some() {
            println!(
                "{}",
                Line::Fail(format_args!("{name}'s guest stopped first"))
            );
            return Ok(1);
        }
        vm.tell(DONE)?;
        let other = vm.wait()?;
        if status == 0 {
            status = other;
        }
    }
    Ok(status)
}

/// cloud-init's configuration of a link's guest on Ubuntu: it installs the
/// packages on its seed disk and loads the drivers, once udev has settled
/// runs `e2e-guest CHECK` with the console for its input and output, and
/// powers off.
fn ubuntu_check(check: &str) -> String {
    format!(
        r#"#cloud-config
runcmd:
  - |
    exec > /dev/ttyS0 2>&1 < /dev/ttyS0
    mkdir -p /run/e2e
    mount -o ro /dev/disk/by-label/cidata /run/e2e
    dpkg --install /run/e2e/*.deb > /dev/null
    for ko in /run/e2e/*.ko; do insmod "$ko"; done
    udevadm settle
    /run/e2e/e2e-guest {check}
    echo "e2e: exit $?"
  - systemctl poweroff --force
"#
    )
}

/// `e2e-guest` and the out-of-tree drivers, as `make guest` builds them, and
/// the packages `tools/fetch.sh ubuntu` gives the cloud image.
fn guest_files() -> Result<Vec<PathBuf>> {
    let top = Path::new(TOP);
    let mut files = vec![top.join("target/x86_64-unknown-linux-musl/release/e2e-guest")];
    for deb in fs::read_dir(top.join("build/cloudimg/debs"))? {
        files.push(deb?.path());
    }
    for driver in fs::read_dir(top.join("drivers"))? {
        let driver = driver?.path();
        let name = driver.file_name().context("a driver")?.to_owned();
        files.push(driver.join(name).with_extension("ko"));
    }
    Ok(files)
}

/// The hierarchy `e2e-guest fabric` describes, hot-plugging at each step it
/// asks for.
fn fabric() -> Result<u8> {
    let mut run = Run::new("fabric")?;
    let accel0 = release("accel0");
    let mut vfio_user = |name| -> Result<String> {
        let sock = run.socket(name)?;
        run.server(&accel0, name, &["--vfio-user", &sock])?;
        Ok(sock)
    };
    let (pf, vf0, vf1) = (vfio_user("pf")?, vfio_user("vf0")?, vfio_user("vf1")?);
    let hot0 = vfio_user("hot0")?;
    let hot1 = format!("unix:{}", run.socket("hot1")?);
    run.server(&accel0, "hot1", &["--pcie-link", &hot1])?;
    let hot2 = format!("tcp:127.0.0.1:{}", free_port()?);
    run.server(&accel0, "hot2", &["--pcie-link", &hot2])?;
    let api = run.tmp.join("vmm.sock");
    let api = api.to_str().context("a UTF-8 path")?;
    let mut vm = run.boot(
        "e2e-guest fabric",
        &[
            "--api-socket",
            api,
            "--iommu",
            "intel",
            "--root-port",
            "id=rp0,iommu=on",
            "--switch",
            "id=sw0,bus=rp0,ports=2",
            "--vfio-user",
            &format!("socket={pf},bus=sw0.0,vfs={vf0}:{vf1}"),
            "--root-port",
            "id=rp1,iommu=on",
        ],
    )?;
    let steps = [
        (
            INJECT_ERRORS,
            vec![
                "inject-error rp0 receiver-error".to_owned(),
                "inject-error sw0.0 bad-tlp".to_owned(),
            ],
        ),
        (
            PLUG_SW0_1,
            vec![format!("plug sw0.1 --vfio-user socket={hot0}")],
        ),
        (UNPLUG_SW0_1, vec!["unplug sw0.1".to_owned()]),
        (
            PLUG_RP1,
            vec![format!(
                "plug rp1 --switch id=sw1,ports=2 --pcie-link addr={hot1},bus=sw1.0"
            )],
        ),
        (
            PLUG_SW1_1,
            vec![format!("plug sw1.1 --pcie-link addr={hot2}")],
        ),
        // The runner kills hot2's server.
        (KILL_SW1_1, Vec::new()),
        // The guest checks the unplug, then powers off.
        (
            UNPLUG_RP1,
            vec!["ports".to_owned(), "unplug --no-wait rp1".to_owned()],
        ),
    ];
    for (step, commands) in steps {
        if !vm.step(Some(step)) {
            break;
        }
        if step == KILL_SW1_1 {
            run.kill("hot2")?;
        }
        for command in commands {
            run_ok(
                Command::new(release("omega-remote"))
                    .args(["--api-socket", api])
                    .args(command.split(' ')),
            )?;
        }
    }
    vm.wait()
}

fn p2p() -> Result<u8> {
    let nvme0 = release("nvme0");
    for iommu in [None, Some("intel")] {
        let mut run = Run::new(if iommu.is_some() { "p2p-vt-d" } else { "p2p" })?;
        let root_port = if iommu.is_some() {
            "id=rp0,iommu=on"
        } else {
            "id=rp0"
        };
        let mut args = vec![
            "--root-port".to_owned(),
            root_port.to_owned(),
            "--switch".to_owned(),
            "id=sw0,bus=rp0,ports=2".to_owned(),
        ];
        for port in 0..2 {
            let name = format!("nvme{port}");
            let addr = format!("unix:{}", run.socket(&name)?);
            let serial = format!("+serial={:04}", port + 1);
            run.server(&nvme0, &name, &["--pcie-link", &addr, &serial])?;
            args.extend([
                "--pcie-link".to_owned(),
                format!("addr={addr},bus=sw0.{port}"),
            ]);
        }
        if let Some(iommu) = iommu {
            args.extend(["--iommu".to_owned(), iommu.to_owned()]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let test = if iommu.is_some() {
            "e2e-guest p2p --ats"
        } else {
            "e2e-guest p2p"
        };
        let status = run.boot(test, &args)?.wait()?;
        if status != 0 {
            return Ok(status);
        }
    }
    Ok(0)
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
    let nvidia = Path::new(TOP).join("build/nvidia.cpio");
    let nvidia = nvidia.to_str().context("a UTF-8 path")?;
    let run = Run::new("vfio")?;
    let mut vm = run.boot(
        &test,
        &[
            "--initramfs",
            nvidia,
            "--memory",
            "4G",
            "--root-port",
            "id=rp0,iommu=on",
            &format!("--vfio=device={device},bus=rp0"),
        ],
    )?;
    vm.wait()
}

fn topology() -> Result<u8> {
    let run = Run::new("topology")?;
    let disk = run.tmp.join("disk.img");
    File::create(&disk)?.set_len(1 << 20)?;
    let mut vm = run.boot(
        "e2e-guest topology --sockets 2 --dies 2 --cores 2 --threads 2 --distance 31",
        &[
            "--cpus",
            "sockets=2,dies=2,cores=2,threads=2",
            "--numa",
            "cpus=0-7,memory=512M,distances=10:31",
            "--numa",
            "cpus=8-15,memory=512M,distances=31:10",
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

fn virtio() -> Result<u8> {
    const TAP: &str = "omega-mq0";
    const SERIAL: &str = "vmm0";
    const SECTORS: u64 = 4096;
    let run = Run::new("virtio")?;
    let disk = run.tmp.join("disk.img");
    File::create(&disk)?.set_len(SECTORS << 9)?;
    let vsock = run.socket("vsock")?;
    let echo = UnixListener::bind(format!("{vsock}_{ECHO}"))?;
    thread::spawn(move || -> io::Result<()> {
        let (stream, _) = echo.accept()?;
        io::copy(&mut &stream, &mut &stream)?;
        stream.shutdown(Shutdown::Write)
    });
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
            &format!("tap={TAP},queues=4,bus=rp1"),
            "--vsock",
            &format!("cid={CID},socket={vsock}"),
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
    let attached = if vm.step(Some(PAIRS)) {
        let queues = fs::read_dir(Path::new("/sys/class/net").join(TAP).join("queues"))?;
        let names = queues.filter_map(|q| q.ok()?.file_name().into_string().ok());
        names.filter(|n| n.starts_with("rx-")).count()
    } else {
        0
    };
    let status = vm.wait()?;
    if attached != 2 {
        let why = format!("tap queues attached: got {attached}, want 2");
        println!("{}", Line::Fail(why));
        return Ok(1);
    }
    println!("{}", Line::Ok("tap queues attached = 2"));
    Ok(if echoed { status } else { 1 })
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
        (&stream).read_exact(&mut b).context("the device's reply")?;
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
    (&stream)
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

/// Without a NIC, nothing waits for the network; and no getty takes the
/// console's input from a check.
const UBUNTU_CMDLINE: &str = "console=ttyS0 root=LABEL=cloudimg-rootfs ro panic=-1 \
    systemd.mask=systemd-networkd-wait-online.service systemd.mask=serial-getty@ttyS0.service";

fn ubuntu() -> Result<u8> {
    let run = Run::new("ubuntu")?;
    let vmm = run.ubuntu("ubuntu", UBUNTU_USER_DATA, &[])?;
    run.start(vmm)?.wait()
}

/// A TCP port on the loopback interface that nothing listens on.
fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// Runs `command`, which must succeed.
fn run_ok(command: &mut Command) -> Result<()> {
    let status = command.status().with_context(|| format!("{command:?}"))?;
    ensure!(status.success(), "{command:?}: {status}");
    Ok(())
}

fn release(name: &str) -> PathBuf {
    Path::new(TOP).join("target/release").join(name)
}

/// A test's servers and files: logs in build/NAME, sockets in a temporary
/// directory.
struct Run {
    out: PathBuf,
    tmp: PathBuf,
    /// By name.
    servers: Vec<(String, Child)>,
}

impl Run {
    fn new(name: &str) -> Result<Self> {
        let out = Path::new(TOP).join("build").join(name);
        fs::create_dir_all(&out)?;
        let out = out.canonicalize()?;
        let tmp = std::env::temp_dir().join(format!("omega-{name}.{}", std::process::id()));
        fs::create_dir_all(&tmp)?;
        let servers = Vec::new();
        Ok(Self { out, tmp, servers })
    }

    fn socket(&self, name: &str) -> Result<String> {
        let sock = self.tmp.join(format!("{name}.sock"));
        Ok(sock.to_str().context("a UTF-8 path")?.to_owned())
    }

    /// Logs to NAME.log.
    fn server(&mut self, program: &Path, name: &str, args: &[&str]) -> Result<()> {
        let log = File::create(self.out.join(format!("{name}.log")))?;
        let child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(log)
            .spawn()
            .with_context(|| program.display().to_string())?;
        self.servers.push((name.to_owned(), child));
        Ok(())
    }

    fn kill(&mut self, name: &str) -> Result<()> {
        let (_, child) = (self.servers.iter_mut())
            .find(|(n, _)| n == name)
            .with_context(|| format!("no server {name}"))?;
        child.kill()?;
        child.wait()?;
        Ok(())
    }

    /// omega-vmm booting a copy of Ubuntu's cloud image, thrown away after,
    /// from its own kernel and initrd; its disk on root port rp1, and on
    /// rp2 a seed disk of cloud-init's `user_data` and `files`.
    fn ubuntu(&self, name: &str, user_data: &str, files: &[PathBuf]) -> Result<Command> {
        let image = Path::new(TOP).join("build/cloudimg");
        let disk = self.tmp.join(format!("{name}-disk.raw"));
        run_ok(
            Command::new("cp")
                .args(["--reflink=auto", "--sparse=always"])
                .arg(image.join("disk.raw"))
                .arg(&disk),
        )?;
        let dir = self.tmp.join(format!("{name}-seed"));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("user-data"), user_data)?;
        fs::write(dir.join("meta-data"), format!("instance-id: {name}\n"))?;
        for file in files {
            let to = dir.join(file.file_name().context("a file name")?);
            fs::copy(file, to).with_context(|| file.display().to_string())?;
        }
        let seed = self.tmp.join(format!("{name}-seed.iso"));
        run_ok(
            Command::new("genisoimage")
                .args(["-quiet", "-volid", "cidata", "-joliet", "-rock", "-output"])
                .arg(&seed)
                .arg(&dir),
        )?;
        let mut vmm = Command::new(release("omega-vmm"));
        vmm.arg("--kernel")
            .arg(image.join("vmlinuz"))
            .arg("--initramfs")
            .arg(image.join("initrd"))
            .args(["--cmdline", UBUNTU_CMDLINE, "--cpus", "2", "--memory", "2G"])
            .args(["--root-port", "id=rp1", "--root-port", "id=rp2"])
            .arg("--disk")
            .arg(format!("path={},bus=rp1", disk.display()))
            .arg("--disk")
            .arg(format!("path={},readonly=on,bus=rp2", seed.display()));
        Ok(vmm)
    }

    /// Boots the guest image, running `command`, with `args` for vmm.
    fn boot(&self, command: &str, args: &[&str]) -> Result<Vm> {
        self.boot_as(None, command, args)
    }

    /// `boot`, its console that of `start`.
    fn boot_as(&self, console: Option<&str>, command: &str, args: &[&str]) -> Result<Vm> {
        let build = Path::new(TOP).join("build");
        let mut vmm = Command::new(release("omega-vmm"));
        vmm.arg("--kernel")
            .arg(build.join("vmlinuz"))
            .arg("--initramfs")
            .arg(build.join("guest.cpio"))
            .arg("--cmdline")
            .arg(format!("console=ttyS0 panic=-1 run=\"{command}\""))
            .args(args);
        self.start_as(console, vmm)
    }

    /// Starts `vmm`, its console echoed and kept in console.log.
    fn start(&self, vmm: Command) -> Result<Vm> {
        self.start_as(None, vmm)
    }

    /// `start`; a console named NAME is kept in NAME-console.log, and echoed
    /// after `NAME: `.
    fn start_as(&self, console: Option<&str>, mut vmm: Command) -> Result<Vm> {
        let mut child = vmm
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("omega-vmm")?;
        let stdin = child.stdin.take().context("vmm's input")?;
        let stdout = child.stdout.take().context("vmm's output")?;
        let (log, prefix) = console.map_or_else(
            || ("console.log".to_owned(), String::new()),
            |name| (format!("{name}-console.log"), format!("{name}: ")),
        );
        let mut console = File::create(self.out.join(log))?;
        let (lines, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                let mut stdout = io::stdout().lock();
                let echoed =
                    (stdout.write_all(prefix.as_bytes())).and_then(|()| stdout.write_all(&line));
                drop(stdout);
                if echoed.and_then(|()| console.write_all(&line)).is_err() {
                    break;
                }
                // Nobody listens once the steps are done.
                drop(lines.send(String::from_utf8_lossy(&line).into_owned()));
                line.clear();
            }
        });
        let deadline = Instant::now() + TIMEOUT;
        Ok(Vm {
            child,
            stdin,
            lines: rx,
            deadline,
            status: None,
        })
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        for (_, s) in &mut self.servers {
            drop(s.kill());
            drop(s.wait());
        }
        drop(fs::remove_dir_all(&self.tmp));
        eprintln!("logs: {}", self.out.display());
    }
}

struct Vm {
    child: Child,
    /// The guest's console input.
    stdin: ChildStdin,
    lines: Receiver<String>,
    deadline: Instant,
    /// The guest's exit status, once it gives it.
    status: Option<u8>,
}

impl Vm {
    /// Writes `line` on the guest's console.
    fn tell(&mut self, line: &str) -> Result<()> {
        writeln!(self.stdin, "{line}")?;
        Ok(())
    }

    /// Reads the console until the guest asks for step `name`, or, for
    /// none, until it gives its exit status; false if it stopped first.
    fn step(&mut self, name: Option<&str>) -> bool {
        while let Some(left) = self.deadline.checked_duration_since(Instant::now()) {
            let Ok(line) = self.lines.recv_timeout(left) else {
                return false;
            };
            match Line::parse(&line) {
                Some(Line::Step(s)) if Some(s) == name => return true,
                Some(Line::Exit(status)) => {
                    self.status = status.parse().ok();
                    return false;
                }
                Some(Line::Ok(_) | Line::Fail(_) | Line::Step(_)) | None => {}
            }
        }
        false
    }

    /// The guest's exit status, once the VMM has exited.
    fn wait(&mut self) -> Result<u8> {
        if self.status.is_none() {
            self.step(None);
        }
        while Instant::now() < self.deadline {
            if let Some(vmm) = self.child.try_wait()? {
                ensure!(vmm.success(), "omega-vmm: {vmm}");
                return self.status.context("the guest gave no exit status");
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("timed out")
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}
