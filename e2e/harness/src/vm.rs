//! A guest, and the omega-vmm that runs it.

use crate::timeline::{Source, Timeline};
use anyhow::{Context, Result, anyhow, bail, ensure};
use e2e_agent::{PORT, Reply, Request};
use std::cell::{Cell, RefCell};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// For the guest to boot, to answer, or to power off: far more than it
/// takes, for machines that are busy.
const PATIENCE: Duration = Duration::from_mins(1);
/// For what the guest does by itself, such as hot-plug, which takes 5 s.
const EVENTUALLY: Duration = Duration::from_secs(20);
/// Between looks at what cannot be waited for.
const TICK: Duration = Duration::from_millis(20);

/// `iommu.strict=1` flushes an IOMMU's TLB as it unmaps: Linux 6.8 otherwise
/// flushes from a timer, which may fire after power-off has reset the
/// virtio-iommu, and then waits forever for its answer.
const CMDLINE: &str = "console=ttyS0 panic=-1 iommu.strict=1 run=e2e-agent";

/// A guest that is up. Dropped, it is killed, and its timeline printed.
#[derive(Debug)]
pub struct Vm {
    vmm: RefCell<Child>,
    agent: RefCell<BufReader<UnixStream>>,
    /// Whether the guest failed to answer, which it then never will.
    lost: Cell<bool>,
    timeline: Timeline,
    /// They add to `timeline` what omega-vmm writes.
    readers: Vec<JoinHandle<()>>,
    dir: TempDir,
}

impl Vm {
    /// Boots the guest image with omega-vmm's `args`, separated by spaces,
    /// besides a vsock and the API, which every VM has.
    pub fn boot(args: &str) -> Result<Self> {
        let dir = TempDir::new()?;
        let timeline = Timeline::new(&top().join("build/e2e"))?;
        let vsock = dir.0.join("vsock");
        let listener = UnixListener::bind(dir.0.join(format!("vsock_{PORT}")))?;
        listener.set_nonblocking(true)?;

        let build = top().join("build");
        let mut command = Command::new(program("omega-vmm"));
        (command.arg("--kernel").arg(build.join("vmlinuz")))
            .arg("--initramfs")
            .arg(build.join("guest.cpio"))
            .args(["--cmdline", CMDLINE, "--no-reboot"])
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

        let agent = accept(&listener, &mut vmm);
        let agent = agent.and_then(|agent| {
            // The end of a blocking read can be missed on macOS.
            agent.set_read_timeout(Some(TICK))?;
            Ok(BufReader::new(agent))
        });
        match agent {
            Ok(agent) => {
                timeline.add(Source::Host, "the guest is up".to_owned());
                Ok(Self {
                    vmm: vmm.into(),
                    agent: agent.into(),
                    lost: Cell::new(false),
                    timeline,
                    readers,
                    dir,
                })
            }
            Err(e) => {
                finish(&mut vmm, readers, &timeline);
                Err(e)
            }
        }
    }

    /// Runs `omega-remote` with `args`, separated by spaces, on this VM.
    pub fn remote(&self, args: &str) -> Result<String> {
        self.timeline
            .add(Source::Host, format!("omega-remote {args}"));
        let out = Command::new(program("omega-remote"))
            .arg("--api-socket")
            .arg(self.dir.0.join("api"))
            .args(args.split_whitespace())
            .output()
            .context("omega-remote")?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(out.status.success(), "omega-remote {args}: {stderr}");
        Ok(String::from_utf8(out.stdout)?)
    }

    /// Makes a file of `data` on the host, thrown away with the VM; its path.
    pub fn file(&self, name: &str, data: &[u8]) -> Result<String> {
        let path = self.dir.0.join(name);
        fs::write(&path, data)?;
        Ok(path.to_str().context("a UTF-8 path")?.to_owned())
    }

    /// The text of the guest's file `path`, without surrounding blanks.
    pub fn read(&self, path: &str) -> Result<String> {
        let text = self.ask(&Request::Read(path.into()))?;
        Ok(text.trim().to_owned())
    }

    pub fn write(&self, path: &str, text: &str) -> Result<()> {
        let request = Request::Write(path.into(), text.to_owned());
        self.ask(&request).map(drop)
    }

    /// The names in the guest's directory `path`, sorted.
    pub fn list(&self, path: &str) -> Result<Vec<String>> {
        let names = self.ask(&Request::List(path.into()))?;
        Ok(names.lines().map(str::to_owned).collect())
    }

    /// The guest's `path` without symbolic links: of a device in sysfs, where
    /// it is in the hierarchy.
    pub fn resolve(&self, path: &str) -> Result<String> {
        self.ask(&Request::Resolve(path.into()))
    }

    /// Runs `command`, its words separated by spaces, in the guest, where it
    /// must succeed; what it wrote to standard output.
    pub fn exec(&self, command: &str) -> Result<String> {
        let words = command.split_whitespace().map(str::to_owned);
        self.ask(&Request::Exec(words.collect()))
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

    /// Has the guest power off, and omega-vmm exit as it then should.
    pub fn power_off(self) -> Result<()> {
        self.timeline.add(Source::Host, "power off".to_owned());
        // init powers off once the agent exits.
        self.agent.borrow().get_ref().shutdown(Shutdown::Both)?;
        let status = self.exited(PATIENCE)?.context("the guest is still on")?;
        ensure!(status.success(), "omega-vmm: {status}");
        Ok(())
    }

    fn ask(&self, request: &Request) -> Result<String> {
        let reply = self.answer(request).map_err(|e| {
            self.lost.set(true);
            e.context(format!("{request:?}"))
        })?;
        let shown = match &reply {
            Ok(text) => format!("{text:?}"),
            Err(why) => why.clone(),
        };
        self.timeline
            .add(Source::Guest, format!("{request:?}: {shown}"));
        reply.map_err(|why| anyhow!(why))
    }

    /// The guest's answer to `request`; an error if there is none.
    fn answer(&self, request: &Request) -> Result<Reply> {
        let mut agent = self.agent.borrow_mut();
        let sent = writeln!(agent.get_mut(), "{}", serde_json::to_string(request)?);
        let deadline = Instant::now() + PATIENCE;
        let mut line = Vec::new();
        while sent.is_ok() && !line.ends_with(b"\n") {
            match agent.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if Instant::now() > deadline || self.vmm.borrow_mut().try_wait()?.is_some() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        if line.ends_with(b"\n") {
            Ok(serde_json::from_slice(&line)?)
        } else {
            Err(self.fate()?)
        }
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
        finish(self.vmm.get_mut(), readers, &self.timeline);
    }
}

/// Stops `vmm`, if it runs, and prints all it came to.
fn finish(vmm: &mut Child, readers: Vec<JoinHandle<()>>, timeline: &Timeline) {
    drop(vmm.kill());
    drop(vmm.wait());
    for reader in readers {
        drop(reader.join());
    }
    println!("{timeline}");
}

/// The connection of the guest that `vmm` boots.
fn accept(listener: &UnixListener, vmm: &mut Child) -> Result<UnixStream> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        match listener.accept() {
            Ok((agent, _)) => {
                // On macOS it is as the listener is.
                agent.set_nonblocking(false)?;
                return Ok(agent);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into()),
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
    harness.ancestors().nth(2).expect("e2e/harness is in it")
}

/// A program `cargo xtask vmm` builds.
fn program(name: &str) -> PathBuf {
    top().join("target/release").join(name)
}

/// A directory thrown away after, its path short enough for sockets.
#[derive(Debug)]
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("omega-e2e.{}.{n}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}
