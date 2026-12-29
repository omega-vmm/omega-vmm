//! A guest, and the omega-vmm that runs it.

use crate::temp::TempDir;
use crate::timeline::{Source, Timeline};
use crate::ubuntu;
use anyhow::{Context, Result, anyhow, bail, ensure};
use guest_client::{Client, ClientError, Start, Status};
use std::cell::{Cell, RefCell};
use std::env;
use std::fmt::Debug;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// For the guest to boot, to answer, or to power off: far more than it
/// takes, for machines that are busy, or guests themselves.
const PATIENCE: Duration = Duration::from_mins(2);
/// For what the guest does by itself, such as hot-plug, which takes 5 s.
const EVENTUALLY: Duration = Duration::from_secs(20);
/// For an agent to answer that may not be up.
const HELLO: Duration = Duration::from_secs(1);
/// Between looks at what cannot be waited for.
const TICK: Duration = Duration::from_millis(20);

/// `iommu.strict=1` flushes an IOMMU's TLB as it unmaps: Linux 6.8 otherwise
/// flushes from a timer, which may fire after power-off has reset the
/// virtio-iommu, and then waits forever for its answer.
const CMDLINE: &str = "console=ttyS0 panic=-1 iommu.strict=1 run=guest-agent";

/// What a guest boots. It is to run `guest-agent`.
struct System {
    vmm: PathBuf,
    kernel: PathBuf,
    initramfs: PathBuf,
    cmdline: &'static str,
}

impl System {
    /// The guest image.
    fn image() -> Self {
        Self {
            vmm: vmm(),
            kernel: build().join("vmlinuz"),
            initramfs: build().join("guest.cpio"),
            cmdline: CMDLINE,
        }
    }
}

/// A guest that is up. Dropped before it is powered off, it is killed, and
/// its timeline printed.
#[derive(Debug)]
pub struct Vm {
    vmm: RefCell<Child>,
    agent: Client,
    /// The ID of the guest's boot.
    boot: RefCell<String>,
    /// Whether the guest failed to answer, which it then never will.
    lost: Cell<bool>,
    /// Whether it powered off as it should.
    done: Cell<bool>,
    timeline: Timeline,
    /// They add to `timeline` what omega-vmm writes.
    readers: Vec<JoinHandle<()>>,
    dir: TempDir,
}

impl Vm {
    /// Boots the guest image with omega-vmm's `args`, separated by spaces,
    /// besides a vsock and the API, which every VM has. A guest that resets
    /// is lost.
    pub fn boot(args: &str) -> Result<Self> {
        let args = format!("--no-reboot {args}");
        Self::start(TempDir::new()?, &System::image(), &args)
    }

    /// `boot`, with another omega-vmm than this checkout's `vmm`.
    pub fn boot_on(vmm: &Path, args: &str) -> Result<Self> {
        let system = System {
            vmm: vmm.to_owned(),
            ..System::image()
        };
        Self::start(TempDir::new()?, &system, &format!("--no-reboot {args}"))
    }

    /// `boot`, of a guest that may `reboot`.
    pub fn boot_to_reboot(args: &str) -> Result<Self> {
        Self::start(TempDir::new()?, &System::image(), args)
    }

    /// Boots a copy of Ubuntu's cloud image, thrown away with the VM.
    pub fn boot_ubuntu() -> Result<Self> {
        let dir = TempDir::new()?;
        let image = build().join("cloudimg");
        let disks = ubuntu::disks(&image, &build(), &dir.0)?;
        let system = System {
            vmm: vmm(),
            kernel: image.join("vmlinuz"),
            initramfs: image.join("initrd"),
            cmdline: ubuntu::CMDLINE,
        };
        Self::start(dir, &system, &format!("--no-reboot {disks}"))
    }

    /// Starts omega-vmm, whose files are in `dir`.
    fn start(dir: TempDir, system: &System, args: &str) -> Result<Self> {
        let timeline = Timeline::new(&build().join("e2e"))?;
        let vsock = dir.0.join("vsock");

        let mut command = Command::new(&system.vmm);
        (command.arg("--kernel").arg(&system.kernel))
            .arg("--initramfs")
            .arg(&system.initramfs)
            .args(["--cmdline", system.cmdline])
            .arg(format!("--vsock=cid=3,socket={}", vsock.display()))
            .arg("--api-socket")
            .arg(dir.0.join("api"))
            .args(args.split_whitespace());
        timeline.add(Source::Host, format!("{command:?}"));
        let mut vmm = (command.stdin(Stdio::null()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("omega-vmm, which `cargo xtask vmm` builds")?;
        let mut readers = Vec::new();
        if let Some(stdout) = vmm.stdout.take() {
            readers.push(timeline.follow(Source::Console, stdout));
        }
        if let Some(stderr) = vmm.stderr.take() {
            readers.push(timeline.follow(Source::Vmm, stderr));
        }

        let mut agent = Client::new(&vsock);
        agent.set_patience(Some(PATIENCE));
        match booted(&agent, &mut vmm, "") {
            Ok(boot) => {
                timeline.add(Source::Host, "the guest is up".to_owned());
                Ok(Self {
                    vmm: vmm.into(),
                    agent,
                    boot: boot.into(),
                    lost: Cell::new(false),
                    done: Cell::new(false),
                    timeline,
                    readers,
                    dir,
                })
            }
            Err(e) => {
                finish(&mut vmm, readers);
                println!("{timeline}");
                Err(anyhow!("{e:#}\n{}", timeline.vmm_log()))
            }
        }
    }

    /// Runs `omega-remote` with `args`, separated by spaces, on this VM.
    pub fn remote(&self, args: &str) -> Result<String> {
        self.timeline
            .add(Source::Host, format!("omega-remote {args}"));
        let out = Command::new(program("omega-remote"))
            .arg("--api-socket")
            .arg(self.api())
            .args(args.split_whitespace())
            .output()
            .context("omega-remote")?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(out.status.success(), "omega-remote {args}: {stderr}");
        Ok(String::from_utf8(out.stdout)?)
    }

    /// What omega-vmm counts, in Prometheus's format.
    pub fn metrics(&self) -> Result<String> {
        let mut api = UnixStream::connect(self.api())?;
        api.set_read_timeout(Some(PATIENCE))?;
        api.write_all(b"GET /v1/metrics HTTP/1.1\r\nHost: vmm\r\nConnection: close\r\n\r\n")?;
        let mut reply = String::new();
        api.read_to_string(&mut reply)?;
        ensure!(reply.starts_with("HTTP/1.1 200"), "metrics: {reply}");
        Ok(reply)
    }

    /// The socket of omega-vmm's API.
    pub fn api(&self) -> PathBuf {
        self.dir.0.join("api")
    }

    /// The socket through which the host connects to the guest's vsock.
    pub fn vsock(&self) -> PathBuf {
        self.dir.0.join("vsock")
    }

    /// Gives the guest until `patience` to answer each request from now on,
    /// rather than 2 minutes.
    pub const fn set_patience(&mut self, patience: Duration) {
        self.agent.set_patience(Some(patience));
    }

    /// omega-vmm's process ID.
    pub fn pid(&self) -> u32 {
        self.vmm.borrow().id()
    }

    /// The text of the guest's file `path`, without surrounding blanks.
    pub fn read(&self, path: &str) -> Result<String> {
        let text = self.ask(&format!("read {path}"), |agent| {
            let text = agent.read(path.as_ref())?;
            Ok(String::from_utf8_lossy(&text).into_owned())
        })?;
        Ok(text.trim().to_owned())
    }

    pub fn write(&self, path: &str, text: &str) -> Result<()> {
        self.ask(&format!("write {text:?} to {path}"), |agent| {
            agent.write(path.as_ref(), None, text.as_bytes())
        })
    }

    /// The names in the guest's directory `path`, sorted.
    pub fn list(&self, path: &str) -> Result<Vec<String>> {
        self.ask(&format!("list {path}"), |agent| agent.list(path.as_ref()))
    }

    /// The guest's `path` without symbolic links: of a device in sysfs, where
    /// it is in the hierarchy.
    pub fn resolve(&self, path: &str) -> Result<String> {
        let path = self.ask(&format!("resolve {path}"), |agent| {
            agent.resolve(path.as_ref())
        })?;
        Ok(path.display().to_string())
    }

    /// Runs `command`, its words separated by spaces, in the guest, where it
    /// must succeed; what it wrote to standard output.
    pub fn exec(&self, command: &str) -> Result<String> {
        let words = command.split_whitespace().map(str::to_owned);
        self.run(words.collect())
    }

    /// Runs `script` in the guest's shell, as `exec` does a program.
    pub fn sh(&self, script: &str) -> Result<String> {
        self.run(["sh", "-c", script].map(str::to_owned).into())
    }

    fn run(&self, command: Vec<String>) -> Result<String> {
        let words = command.join(" ");
        let start = Start {
            command,
            ..Start::default()
        };
        let (status, stdout, stderr) = self.ask(&words, |agent| {
            let out = agent.run(start)?;
            let [stdout, stderr] =
                [out.stdout, out.stderr].map(|text| String::from_utf8_lossy(&text).into_owned());
            Ok((out.status, stdout, stderr))
        })?;
        ensure!(
            status == Status::Exited(0),
            "{words}: {status:?}\n{stdout}{stderr}"
        );
        Ok(stdout)
    }

    /// Asks the guest's agent for what the others here do not.
    pub const fn agent(&self) -> &Client {
        &self.agent
    }

    /// The name of the guest's block device with serial number `serial`.
    pub fn disk(&self, serial: &str) -> Result<String> {
        for disk in self.list("/sys/block")? {
            // Not every disk has one, and one may go away meanwhile.
            let of = self.read(&format!("/sys/block/{disk}/serial"));
            if of.is_ok_and(|of| of == serial) {
                return Ok(disk);
            }
        }
        bail!("no disk {serial}")
    }

    /// Tries `attempt` until it succeeds, as what the guest does by itself
    /// takes time. Panics with its last error after 20 s, or once the guest
    /// is lost.
    #[track_caller]
    pub fn eventually<T, F: Fn() -> Result<T>>(&self, attempt: F) -> T {
        let deadline = Instant::now() + EVENTUALLY;
        loop {
            let before = self.timeline.len();
            match attempt() {
                Ok(value) => return value,
                Err(e) if self.lost.get() => panic!("{e:#}"),
                Err(e) if Instant::now() > deadline => {
                    panic!("still, after {} s: {e:#}", EVENTUALLY.as_secs())
                }
                Err(_) => {}
            }
            self.timeline.forget_answers(before);
            thread::sleep(TICK);
        }
    }

    /// Has the guest reboot, at once, and waits until it is up again.
    pub fn reboot(&self) -> Result<()> {
        self.timeline.add(Source::Host, "reboot".to_owned());
        self.stop("reboot")?;
        let mut boot = self.boot.borrow_mut();
        *boot = booted(&self.agent, &mut self.vmm.borrow_mut(), &boot)?;
        self.timeline
            .add(Source::Host, "the guest is up again".to_owned());
        Ok(())
    }

    /// Sends omega-vmm SIGTERM; the status it exits with.
    pub fn terminate(&self) -> Result<ExitStatus> {
        self.timeline.add(Source::Host, "SIGTERM".to_owned());
        let pid = self.pid().to_string();
        let kill = Command::new("kill").arg(pid).status()?;
        ensure!(kill.success(), "kill: {kill}");
        self.exited(PATIENCE)?.context("omega-vmm still runs")
    }

    /// Has the guest power off, and omega-vmm exit as it then should.
    pub fn power_off(self) -> Result<()> {
        self.timeline.add(Source::Host, "power off".to_owned());
        self.stop("poweroff")?;
        let status = self.exited(PATIENCE)?.context("the guest is still on")?;
        ensure!(status.success(), "omega-vmm: {status}");
        self.done.set(true);
        Ok(())
    }

    /// Runs `program`, which stops the guest at once.
    fn stop(&self, program: &str) -> Result<()> {
        let start = Start {
            command: [program, "-f"].map(str::to_owned).into(),
            ..Start::default()
        };
        match self.agent.start(start) {
            // The guest may be gone before it could answer.
            Ok(_) | Err(ClientError::Lost(_)) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Does `ask`, which `what` says, of the guest.
    fn ask<T, F>(&self, what: &str, ask: F) -> Result<T>
    where
        T: Debug,
        F: FnOnce(&Client) -> Result<T, ClientError>,
    {
        let answer = ask(&self.agent);
        if let Err(ClientError::Lost(_)) = answer {
            self.lost.set(true);
            return Err(self.fate()?.context(what.to_owned()));
        }
        let shown = match &answer {
            Ok(answer) => format!("{answer:?}"),
            Err(why) => why.to_string(),
        };
        self.timeline.add(Source::Guest, format!("{what}: {shown}"));
        Ok(answer?)
    }

    /// What became of a guest that does not answer. Its connection may end
    /// before the console says why, and before omega-vmm exits.
    fn fate(&self) -> Result<anyhow::Error> {
        let status = self.exited(Duration::from_secs(2))?;
        Ok(match (self.timeline.console("Kernel panic"), status) {
            (Some(panic), _) => anyhow!("the guest panicked: {panic}"),
            (None, Some(status)) => anyhow!("omega-vmm exited: {status}"),
            (None, None) => anyhow!("the guest runs, but does not answer"),
        })
    }

    /// omega-vmm's status, if it exits within `patience`.
    fn exited(&self, patience: Duration) -> Result<Option<ExitStatus>> {
        let deadline = Instant::now() + patience;
        loop {
            let status = self.vmm.borrow_mut().try_wait()?;
            if status.is_some() || Instant::now() > deadline {
                return Ok(status);
            }
            thread::sleep(TICK);
        }
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        let readers = std::mem::take(&mut self.readers);
        finish(self.vmm.get_mut(), readers);
        if !self.done.get() {
            println!("{}", self.timeline);
        }
    }
}

/// Stops `vmm`, if it runs, and reads the last of what it wrote.
fn finish(vmm: &mut Child, readers: Vec<JoinHandle<()>>) {
    drop(vmm.kill());
    drop(vmm.wait());
    for reader in readers {
        drop(reader.join());
    }
}

/// Waits for the agent of the guest that `vmm` boots; the ID of its boot,
/// which is not the one `before`.
fn booted(agent: &Client, vmm: &mut Child, before: &str) -> Result<String> {
    let deadline = Instant::now() + PATIENCE;
    // Until the guest has a driver for its vsock, nothing answers at all.
    let mut hello = agent.clone();
    hello.set_patience(Some(HELLO));
    loop {
        match hello.boot_id() {
            Ok(boot) if boot != before => return Ok(boot),
            Err(e @ ClientError::Refused(_)) => return Err(e.into()),
            Ok(_) | Err(_) => {}
        }
        if let Some(status) = vmm.try_wait()? {
            bail!("omega-vmm exited before the guest was up: {status}");
        }
        ensure!(
            Instant::now() < deadline,
            "the guest is not up after {} s",
            PATIENCE.as_secs()
        );
        thread::sleep(TICK);
    }
}

/// The checkout this was built from.
fn top() -> &'static Path {
    let harness = Path::new(env!("CARGO_MANIFEST_DIR"));
    harness.ancestors().nth(2).expect("it is in crates/")
}

/// Where the kernel and the guest image are, and the logs go: `E2E_BUILD`,
/// or this checkout's build/.
pub fn build() -> PathBuf {
    env::var_os("E2E_BUILD").map_or_else(|| top().join("build"), PathBuf::from)
}

/// The omega-vmm of this checkout.
pub fn vmm() -> PathBuf {
    program("omega-vmm")
}

/// A program `cargo xtask vmm` builds, in `E2E_BIN`, or where cargo leaves it.
fn program(name: &str) -> PathBuf {
    let dir = env::var_os("E2E_BIN");
    dir.map_or_else(|| top().join("target/release"), PathBuf::from)
        .join(name)
}
