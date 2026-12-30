//! A guest under test, and the omega-vmm that runs it.

use guest_client::{Client, Start, Status};
use std::env;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use vmm_sys_util::tempdir::TempDir;

/// For the guest to boot, answer or power off: far more than it takes, for
/// machines that are busy, or guests themselves.
const TIMEOUT: Duration = Duration::from_mins(2);
/// For what the guest does by itself, such as hot-plug, which takes 5 s.
const SOON: Duration = Duration::from_secs(20);

/// `iommu.strict=1` flushes an IOMMU's TLB as it unmaps: Linux 6.8 otherwise
/// flushes from a timer, which may fire after power-off has reset the
/// virtio-iommu, and then waits forever for its answer.
pub(crate) const CMDLINE: &str = "console=ttyS0 panic=-1 iommu.strict=1 run=guest-agent";

/// A guest that is up, whose `guest-agent` runs commands over vsock.
///
/// Its console and omega-vmm's log are in build/e2e/, in a file named for
/// the test, which a test that fails prints. Dropped, it is killed.
pub(crate) struct Vm {
    pub agent: Client,
    vmm: Child,
    log: PathBuf,
    dir: TempDir,
}

impl Vm {
    /// Boots the guest image with omega-vmm's `args`, separated by spaces,
    /// besides a vsock and the API. A guest that resets ends omega-vmm.
    pub(crate) fn boot(args: &str) -> Self {
        Self::boot_to_reboot(&format!("--no-reboot {args}"))
    }

    /// `boot`, of a guest that may reset.
    pub(crate) fn boot_to_reboot(args: &str) -> Self {
        let (kernel, initramfs) = (build().join("vmlinuz"), build().join("guest.cpio"));
        Self::start(&kernel, &initramfs, CMDLINE, args)
    }

    /// Boots a system that runs `guest-agent`.
    pub(crate) fn start(kernel: &Path, initramfs: &Path, cmdline: &str, args: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let logs = build().join("e2e");
        fs::create_dir_all(&logs).unwrap();
        // Rust names a test's thread for it.
        let name = thread::current().name().unwrap_or("vm").to_owned();
        let log = logs.join(format!("{name}.log"));
        let output = File::create(&log).unwrap();
        let mut command = Command::new(program("omega-vmm"));
        (command.arg("--kernel").arg(kernel))
            .arg("--initramfs")
            .arg(initramfs)
            .args(["--cmdline", cmdline])
            .arg("--vsock")
            .arg(format!("cid=3,socket={}/vsock", dir.as_path().display()))
            .arg("--api-socket")
            .arg(dir.as_path().join("api"))
            .args(args.split_whitespace())
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output);
        println!("{command:?}");
        let vmm = command.spawn().expect("omega-vmm, of `cargo xtask vmm`");
        let agent = Client::new(&dir.as_path().join("vsock"));
        let mut vm = Self {
            agent,
            vmm,
            log,
            dir,
        };
        vm.wait_boot("");
        vm.agent.set_timeout(Some(TIMEOUT));
        vm
    }

    /// Waits until the guest is up; the ID of its boot, not `before`.
    pub(crate) fn wait_boot(&mut self, before: &str) -> String {
        // Until the guest has a driver for its vsock, nothing answers.
        let mut agent = self.agent.clone();
        agent.set_timeout(Some(Duration::from_secs(1)));
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match agent.boot_id() {
                Ok(id) if id != before => return id,
                Ok(_) | Err(_) => {}
            }
            let exited = self.vmm.try_wait().unwrap();
            assert_eq!(exited, None, "omega-vmm exited as the guest booted");
            assert!(Instant::now() < deadline, "the guest is not up");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Runs `script` in the guest's shell; what it wrote, or why it failed.
    pub(crate) fn try_sh(&self, script: &str) -> Result<String, String> {
        let start = Start {
            command: ["sh", "-c", script].map(str::to_owned).into(),
            ..Start::default()
        };
        let out = self.agent.run(start).map_err(|e| e.to_string())?;
        let [stdout, stderr] = [out.stdout, out.stderr].map(|s| String::from_utf8(s).unwrap());
        if out.status == Status::Exited(0) {
            Ok(stdout.trim_end().to_owned())
        } else {
            Err(format!("{:?}: {stdout}{stderr}", out.status))
        }
    }

    /// Runs `script` in the guest's shell, which must succeed.
    #[track_caller]
    pub(crate) fn sh(&self, script: &str) -> String {
        println!("guest: {script}");
        match self.try_sh(script) {
            Ok(out) => out,
            Err(e) => panic!("{script}: {e}"),
        }
    }

    /// `sh`, again and again until it succeeds, for what the guest does in
    /// its own time.
    #[track_caller]
    pub(crate) fn wait(&self, script: &str) -> String {
        println!("guest, in time: {script}");
        let deadline = Instant::now() + SOON;
        loop {
            match self.try_sh(script) {
                Ok(out) => return out,
                Err(e) if Instant::now() > deadline => panic!("still: {script}: {e}"),
                Err(_) => thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    /// Runs `omega-remote` with `args`, separated by spaces; what it said if
    /// it failed.
    pub(crate) fn remote(&self, args: &str) -> Result<(), String> {
        println!("omega-remote {args}");
        let out = Command::new(program("omega-remote"))
            .arg("--api-socket")
            .arg(self.path("api"))
            .args(args.split_whitespace())
            .output()
            .unwrap();
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8(out.stderr).unwrap())
        }
    }

    /// Fails unless each of `samples` is in the line of a metric that is not
    /// 0.
    #[track_caller]
    pub(crate) fn assert_counted(&self, samples: &[&str]) {
        let metrics = self.metrics();
        for sample in samples {
            let mut lines = metrics.lines().filter(|line| line.contains(sample));
            assert!(
                lines.any(|line| !line.ends_with(" 0")),
                "no {sample} in {metrics}"
            );
        }
    }

    /// What omega-vmm counts, in Prometheus's format.
    #[track_caller]
    pub(crate) fn metrics(&self) -> String {
        let mut api = UnixStream::connect(self.path("api")).unwrap();
        api.write_all(b"GET /v1/metrics HTTP/1.1\r\nHost: vmm\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut metrics = String::new();
        api.read_to_string(&mut metrics).unwrap();
        metrics
    }

    /// omega-vmm's `api` or `vsock` socket.
    pub(crate) fn path(&self, socket: &str) -> PathBuf {
        self.dir.as_path().join(socket)
    }

    /// omega-vmm's process ID.
    pub(crate) fn pid(&self) -> u32 {
        self.vmm.id()
    }

    /// The guest's console, with omega-vmm's log.
    #[cfg(any(target_os = "linux", target_arch = "aarch64"))]
    pub(crate) fn log(&self) -> String {
        String::from_utf8_lossy(&fs::read(&self.log).unwrap()).into_owned()
    }

    /// Runs `program`, `reboot` or `poweroff`, which may stop the guest before
    /// it can answer.
    pub(crate) fn stop(&self, program: &str) {
        println!("guest: {program}");
        drop(self.try_sh(&format!("{program} -f")));
    }

    /// Has the guest power off, and omega-vmm exit as it then should.
    #[track_caller]
    pub(crate) fn power_off(mut self) {
        self.stop("poweroff");
        assert!(self.exited().success());
    }

    /// How omega-vmm exited, which it is about to.
    #[track_caller]
    pub(crate) fn exited(&mut self) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if let Some(status) = self.vmm.try_wait().unwrap() {
                return status;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("omega-vmm still runs");
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        drop(self.vmm.kill());
        drop(self.vmm.wait());
        if thread::panicking() {
            let log = fs::read(&self.log).unwrap_or_default();
            println!("{}", String::from_utf8_lossy(&log));
        }
    }
}

/// Where the kernel and the guest image are, and the logs go: `E2E_BUILD`,
/// or this checkout's build/.
pub(crate) fn build() -> PathBuf {
    env::var_os("E2E_BUILD").map_or_else(|| top().join("build"), PathBuf::from)
}

/// A program `cargo xtask vmm` builds, in `E2E_BIN`, or where cargo leaves it.
pub(crate) fn program(name: &str) -> PathBuf {
    env::var_os("E2E_BIN")
        .map_or_else(|| top().join("target/release"), PathBuf::from)
        .join(name)
}

fn top() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}
