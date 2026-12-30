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
        .env("RUST_BACKTRACE", "1")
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

/// As when a device that has a socket goes.
#[test]
fn a_vcpu_removes_a_file() {
    let call = || drop(std::fs::remove_file("/nonexistent/socket"));
    assert!(!killed("a_vcpu_removes_a_file", Thread::Vcpu, call));
}

#[test]
fn a_vcpu_removes_no_directory() {
    let call = || drop(std::fs::remove_dir("/nonexistent/directory"));
    assert!(killed("a_vcpu_removes_no_directory", Thread::Vcpu, call));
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

/// As when it stops, whichever C library it has.
#[test]
fn the_vmm_restores_the_terminal() {
    let call = || {
        for request in [TCGETS as u32, TCGETS2, TCSETS as u32, TCSETS2] {
            // SAFETY: an ioctl on a descriptor that is not open fails.
            unsafe { libc::syscall(SYS_ioctl, -1, request, 0) };
        }
    };
    let name = "the_vmm_restores_the_terminal";
    assert!(!killed(name, Thread::Vmm, call));
}

/// A panic is told in full before it ends the VMM.
#[test]
fn a_vcpu_prints_a_backtrace() {
    let call = || drop(std::panic::catch_unwind(|| panic!("as it should")));
    assert!(!killed("a_vcpu_prints_a_backtrace", Thread::Vcpu, call));
}

#[test]
fn a_worker_prints_a_backtrace() {
    let call = || drop(std::panic::catch_unwind(|| panic!("as it should")));
    assert!(!killed("a_worker_prints_a_backtrace", Thread::Rng, call));
}

#[test]
fn the_vmm_sets_up_devices() {
    let call = || {
        File::open("/proc/self/status").unwrap();
        TcpListener::bind("127.0.0.1:0").unwrap();
    };
    assert!(!killed("the_vmm_sets_up_devices", Thread::Vmm, call));
}

/// As when the guest places a BAR of one of the host's devices, which the
/// DMA of another then reaches.
#[test]
fn a_vcpu_maps_a_dma_buf() {
    // SAFETY: an ioctl on a descriptor that is not open fails.
    let call = || _ = unsafe { libc::syscall(SYS_ioctl, -1, IOMMU_IOAS_MAP_FILE, 0) };
    assert!(!killed("a_vcpu_maps_a_dma_buf", Thread::Vcpu, call));
}

#[test]
fn virtio_mem_lets_go_of_a_removed_device() {
    // SAFETY: as above.
    let call = || _ = unsafe { libc::syscall(SYS_ioctl, -1, IOMMU_DESTROY, 0) };
    let name = "virtio_mem_lets_go_of_a_removed_device";
    assert!(!killed(name, Thread::Mem, call));
}

/// The VMM did, when it opened the device.
#[test]
fn a_vcpu_makes_no_dma_buf() {
    // SAFETY: as above.
    let call = || _ = unsafe { libc::syscall(SYS_ioctl, -1, VFIO_DEVICE_FEATURE, 0) };
    assert!(killed("a_vcpu_makes_no_dma_buf", Thread::Vcpu, call));
}

/// The thread that waits for SIGTERM may yet have to when the filter comes.
#[test]
fn the_vmm_waits_for_a_signal() {
    let call = || {
        let mut set = std::mem::MaybeUninit::uninit();
        // SAFETY: sigemptyset initializes the set.
        unsafe { libc::sigemptyset(set.as_mut_ptr()) };
        // SAFETY: the set is initialized, here and below.
        unsafe { libc::sigaddset(set.as_mut_ptr(), libc::SIGTERM) };
        // SAFETY: as above; no old set is asked for.
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, set.as_ptr(), std::ptr::null_mut()) };
        // SAFETY: raise takes no pointers.
        unsafe { libc::raise(libc::SIGTERM) };
        let mut signal = 0;
        // SAFETY: as above, and sigwait writes the signal's number.
        unsafe { libc::sigwait(set.as_ptr(), &raw mut signal) };
        assert_eq!(signal, libc::SIGTERM);
    };
    assert!(!killed("the_vmm_waits_for_a_signal", Thread::Vmm, call));
}

/// A tap's worker has nothing of a socket's, nor the other way around.
#[test]
fn a_tap_and_a_socket_differ_in_their_calls_alone() {
    let without = |a: Thread, b: Thread| {
        let b = b.rules();
        let mut only = a.rules();
        only.retain(|r| !b.contains(r));
        only
    };
    assert_eq!(without(Thread::Net, Thread::NetSocket), [Any(SYS_readv)]);
    assert_eq!(
        without(Thread::NetSocket, Thread::Net),
        [
            Any(SYS_connect),
            Arg(SYS_getsockopt, 2, SO_ERROR as u32),
            Any(SYS_recvmsg),
            Arg(SYS_sendto, 5, 0),
        ]
    );
    for thread in [Thread::Net, Thread::NetSocket, Thread::Vcpu] {
        assert_eq!(without(thread, Thread::Vmm), []);
    }
    for worker in [Thread::Net, Thread::NetSocket] {
        assert_eq!(without(worker, Thread::Vcpu), []);
    }
}

#[test]
fn a_tap_worker_connects_nothing() {
    // SAFETY: a null address of no length is refused.
    let call = || _ = unsafe { libc::connect(-1, std::ptr::null(), 0) };
    assert!(killed("a_tap_worker_connects_nothing", Thread::Net, call));
}

#[test]
fn a_socket_worker_connects_again() {
    let call = || {
        let null = std::ptr::null_mut::<libc::c_void>();
        let mut len = 0;
        // SAFETY: a descriptor that is not open is refused, here and below.
        unsafe { libc::connect(-1, null.cast(), 0) };
        // SAFETY: as above.
        unsafe { libc::send(-1, null, 0, 0) };
        // SAFETY: as above.
        unsafe { libc::getsockopt(-1, libc::SOL_SOCKET, SO_ERROR, null, &raw mut len) };
        let mut msg = std::mem::MaybeUninit::<libc::msghdr>::zeroed();
        // SAFETY: as above, and the C library may write to `msg`.
        unsafe { libc::recvmsg(-1, msg.as_mut_ptr(), 0) };
    };
    let name = "a_socket_worker_connects_again";
    assert!(!killed(name, Thread::NetSocket, call));
}

#[test]
fn a_socket_worker_sends_to_no_address() {
    let call = || {
        let to = libc::sockaddr {
            sa_family: AF_UNIX as u16,
            sa_data: [0; 14],
        };
        let len = size_of_val(&to) as u32;
        // SAFETY: the address is as long as `len` says.
        unsafe { libc::sendto(-1, std::ptr::null(), 0, 0, &raw const to, len) };
    };
    let name = "a_socket_worker_sends_to_no_address";
    assert!(killed(name, Thread::NetSocket, call));
}

/// The eventfds go out with a message, but nothing connects again.
#[test]
fn a_vhost_user_worker_talks_to_its_backend_alone() {
    let call = || {
        let msg = std::mem::MaybeUninit::<libc::msghdr>::zeroed();
        // SAFETY: a descriptor that is not open is refused.
        unsafe { libc::sendmsg(-1, msg.as_ptr(), 0) };
        // SAFETY: as above.
        unsafe { libc::recv(-1, std::ptr::null_mut(), 0, 0) };
    };
    let name = "a_vhost_user_worker_talks_to_its_backend_alone";
    assert!(!killed(name, Thread::VhostUser, call));
    let rules = Thread::VhostUser.rules();
    for call in [SYS_connect, SYS_socket, SYS_recvmsg] {
        assert!(!rules.contains(&Any(call)), "{call}");
    }
}

/// As a guest starts a device: the vCPU spawns its worker.
#[test]
fn a_vcpu_spawns_every_worker() {
    let call = || {
        for worker in [
            Thread::Blk,
            Thread::Console,
            Thread::Iommu,
            Thread::Mem,
            Thread::Net,
            Thread::NetSocket,
            Thread::NetCtrl,
            Thread::Rng,
            Thread::VhostUser,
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
