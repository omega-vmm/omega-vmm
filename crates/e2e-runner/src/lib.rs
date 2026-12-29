//! What an end-to-end test runs on the host: device servers, and guests
//! that boot the guest image and run a check, or Ubuntu's cloud image and
//! cloud-init. A check speaks `e2e_protocol` on the guest's console: a test
//! waits for each step it asks for, and its exit status.

use anyhow::{Context, Result, bail, ensure};
use e2e_protocol::Line;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_mins(2);

/// What `--iommu` takes on this machine: VT-d is of x86-64 alone.
pub const IOMMUS: &[&str] = if cfg!(target_arch = "x86_64") {
    &["virtio", "intel"]
} else {
    &["virtio"]
};

/// What a guest boots: omega-vmm, Linux, the images of the guest's root
/// file system, and Ubuntu's cloud image.
#[derive(Clone, Debug)]
pub struct Image {
    /// The `omega-vmm` program.
    pub vmm: PathBuf,
    pub kernel: PathBuf,
    /// Loaded in order, each over the last: the guest image, then any that
    /// add to it.
    pub initramfs: Vec<PathBuf>,
    /// `tools/fetch.sh ubuntu`'s: `disk.raw`, `vmlinuz` and `initrd`.
    pub cloudimg: PathBuf,
}

/// Without a NIC, nothing waits for the network; and no getty takes the
/// console's input from a check. `iommu.strict=1` as in [`CMDLINE`].
const UBUNTU_CMDLINE: &str = "console=ttyS0 root=LABEL=cloudimg-rootfs ro panic=-1 iommu.strict=1 \
    systemd.mask=systemd-networkd-wait-online.service systemd.mask=serial-getty@ttyS0.service";

/// The guest image's, but for the command it runs. `iommu.strict=1` flushes
/// an IOMMU's TLB as it unmaps: Linux 6.8 otherwise flushes from a timer,
/// which may fire after power-off has reset the virtio-iommu, and then waits
/// forever for its answer, so the guest never powers off.
const CMDLINE: &str = "console=ttyS0 panic=-1 iommu.strict=1";

/// A TCP port on the loopback interface that nothing listens on.
pub fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// Runs `command`, which must succeed.
pub fn run_ok(command: &mut Command) -> Result<()> {
    let status = command.status().with_context(|| format!("{command:?}"))?;
    ensure!(status.success(), "{command:?}: {status}");
    Ok(())
}

/// A test's guests, servers and files: logs in a directory of its own,
/// sockets in a temporary one.
#[derive(Debug)]
pub struct Run {
    image: Image,
    /// Where the logs go.
    pub out: PathBuf,
    /// Thrown away with the run.
    pub tmp: PathBuf,
    /// By name.
    servers: Vec<(String, Child)>,
}

impl Run {
    /// A run of guests of `image`, logging to `out`.
    pub fn new(image: Image, out: &Path) -> Result<Self> {
        fs::create_dir_all(out)?;
        let out = out.canonicalize()?;
        let name = out
            .file_name()
            .context("a log directory")?
            .to_string_lossy();
        let tmp = std::env::temp_dir().join(format!("omega-{name}.{}", std::process::id()));
        fs::create_dir_all(&tmp)?;
        let servers = Vec::new();
        Ok(Self {
            image,
            out,
            tmp,
            servers,
        })
    }

    /// The path of a Unix socket `name`.
    pub fn socket(&self, name: &str) -> Result<String> {
        let sock = self.tmp.join(format!("{name}.sock"));
        Ok(sock.to_str().context("a UTF-8 path")?.to_owned())
    }

    /// Starts a device server, `name`, logging to NAME.log.
    pub fn server(&mut self, program: &Path, name: &str, args: &[&str]) -> Result<()> {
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

    /// Kills server `name`.
    pub fn kill(&mut self, name: &str) -> Result<()> {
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
    pub fn ubuntu(&self, name: &str, user_data: &str, files: &[PathBuf]) -> Result<Command> {
        let image = &self.image.cloudimg;
        let disk = self.tmp.join(format!("{name}-disk.raw"));
        let mut copy = Command::new("cp");
        if cfg!(target_os = "macos") {
            // A clone, which keeps the holes.
            copy.arg("-c");
        } else {
            copy.args(["--reflink=auto", "--sparse=always"]);
        }
        run_ok(copy.arg(image.join("disk.raw")).arg(&disk))?;
        let dir = self.tmp.join(format!("{name}-seed"));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("user-data"), user_data)?;
        fs::write(dir.join("meta-data"), format!("instance-id: {name}\n"))?;
        for file in files {
            let to = dir.join(file.file_name().context("a file name")?);
            fs::copy(file, to).with_context(|| file.display().to_string())?;
        }
        let seed = self.tmp.join(format!("{name}-seed.iso"));
        let mut iso;
        if cfg!(target_os = "macos") {
            // No Rock Ridge: the files lose their modes, but not their names.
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
        run_ok(iso.arg(&seed).arg(&dir))?;
        let mut vmm = Command::new(&self.image.vmm);
        vmm.arg("--kernel")
            .arg(image.join("vmlinuz"))
            .arg("--initramfs")
            .arg(image.join("initrd"))
            .args(["--cmdline", UBUNTU_CMDLINE, "--cpus", "2", "--memory", "2G"])
            .args([
                "--no-reboot",
                "--root-port",
                "id=rp1",
                "--root-port",
                "id=rp2",
            ])
            .arg("--disk")
            .arg(format!("path={},bus=rp1", disk.display()))
            .arg("--disk")
            .arg(format!("path={},readonly=on,bus=rp2", seed.display()));
        Ok(vmm)
    }

    /// Boots the guest image, running `command`, with `args` for vmm, which
    /// exits if the guest resets.
    pub fn boot(&self, command: &str, args: &[&str]) -> Result<Vm> {
        self.boot_as(None, command, args)
    }

    /// `boot`, its console that of `start`.
    pub fn boot_as(&self, console: Option<&str>, command: &str, args: &[&str]) -> Result<Vm> {
        let mut vmm = self.vmm(command);
        vmm.arg("--no-reboot").args(args);
        self.start_as(console, vmm)
    }

    /// omega-vmm booting the guest image, running `command` at each boot.
    pub fn vmm(&self, command: &str) -> Command {
        let mut vmm = Command::new(&self.image.vmm);
        vmm.arg("--kernel").arg(&self.image.kernel);
        for initramfs in &self.image.initramfs {
            vmm.arg("--initramfs").arg(initramfs);
        }
        vmm.arg("--cmdline")
            .arg(format!("{CMDLINE} run=\"{command}\""));
        vmm
    }

    /// Starts `vmm`, its console echoed and kept in console.log.
    pub fn start(&self, vmm: Command) -> Result<Vm> {
        self.start_as(None, vmm)
    }

    /// `start`; a console named NAME is kept in NAME-console.log, and echoed
    /// after `NAME: `.
    pub fn start_as(&self, console: Option<&str>, mut vmm: Command) -> Result<Vm> {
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

/// A guest, and the VMM that runs it.
#[derive(Debug)]
pub struct Vm {
    /// The VMM.
    pub child: Child,
    /// The guest's console input.
    stdin: ChildStdin,
    lines: Receiver<String>,
    deadline: Instant,
    /// The guest's exit status, once it gives it.
    status: Option<u8>,
}

impl Vm {
    /// Gives the guest until `timeout` from now, rather than 2 minutes from
    /// its start.
    pub fn allow(&mut self, timeout: Duration) {
        self.deadline = Instant::now() + timeout;
    }

    /// Writes `line` on the guest's console.
    pub fn tell(&mut self, line: &str) -> Result<()> {
        writeln!(self.stdin, "{line}")?;
        Ok(())
    }

    /// Reads the console until the guest asks for step `name`, or, for
    /// none, until it gives its exit status; false if it stopped first.
    pub fn step(&mut self, name: Option<&str>) -> bool {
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
    pub fn wait(&mut self) -> Result<u8> {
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
