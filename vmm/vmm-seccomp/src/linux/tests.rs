use super::*;
use std::fs::File;
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::thread;

const CASE: &str = "VMM_SECCOMP_TEST";

/// Whether `call`, on a thread confined as `as_thread`, has the kernel kill
/// the process: test `name` run again, alone in a process of its own.
#[expect(clippy::exit, reason = "the process is the test")]
fn killed(name: &str, as_thread: Thread, call: fn()) -> bool {
    if std::env::var_os(CASE).is_some() {
        Seccomp::On.confine(as_thread).unwrap();
        call();
        std::process::exit(0);
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("linux::tests::{name}"), "--nocapture"])
        .env(CASE, "")
        .status()
        .unwrap();
    assert!(status.success() || status.signal() == Some(libc::SIGSYS));
    !status.success()
}

#[test]
fn a_vcpu_runs_no_program() {
    let call = || drop(Command::new("/bin/true").status());
    assert!(killed("a_vcpu_runs_no_program", Thread::Vcpu, call));
}

#[test]
fn a_vcpu_sets_up_no_ring() {
    // SAFETY: the kernel refuses a null `struct io_uring_params`.
    let call = || _ = unsafe { libc::syscall(SYS_io_uring_setup, 1, 0) };
    assert!(killed("a_vcpu_sets_up_no_ring", Thread::Vcpu, call));
}

#[test]
fn vsock_makes_no_internet_socket() {
    let call = || drop(TcpListener::bind("127.0.0.1:0"));
    assert!(killed(
        "vsock_makes_no_internet_socket",
        Thread::Vsock,
        call
    ));
}

#[test]
fn an_ioctl_not_listed_kills() {
    // SAFETY: TCGETS on a descriptor that is not open fails.
    let call = || _ = unsafe { libc::ioctl(-1, TCGETS, 0) };
    assert!(killed("an_ioctl_not_listed_kills", Thread::Net, call));
}

#[test]
fn the_vmm_sets_up_devices() {
    let call = || {
        File::open("/proc/self/status").unwrap();
        TcpListener::bind("127.0.0.1:0").unwrap();
    };
    assert!(!killed("the_vmm_sets_up_devices", Thread::Vmm, call));
}

/// As a guest starts a device: the vCPU spawns its worker.
#[test]
fn a_vcpu_spawns_every_worker() {
    let call = || {
        for worker in [
            Thread::Blk,
            Thread::Console,
            Thread::Iommu,
            Thread::Net,
            Thread::NetCtrl,
            Thread::Vsock,
        ] {
            let work = move || Seccomp::On.confine(worker).unwrap();
            thread::Builder::new()
                .name("worker".into())
                .spawn(work)
                .unwrap()
                .join()
                .unwrap();
        }
    };
    assert!(!killed("a_vcpu_spawns_every_worker", Thread::Vcpu, call));
}

#[test]
fn opening_a_file_is_refused() {
    let call = || {
        let e = File::open("/proc/self/status").unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EACCES));
    };
    assert!(!killed("opening_a_file_is_refused", Thread::Vcpu, call));
}

#[test]
fn off_confines_nothing() {
    Seccomp::Off.confine(Thread::Net).unwrap();
    drop(UnixListener::bind("/nonexistent/socket"));
    File::open("/proc/self/status").unwrap();
}
