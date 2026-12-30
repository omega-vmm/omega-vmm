//! Each list below is what its thread needs beyond those it includes, and
//! `arch` has what only that architecture has of it.

#[cfg_attr(target_arch = "x86_64", path = "linux/x86_64.rs")]
#[cfg_attr(target_arch = "aarch64", path = "linux/aarch64.rs")]
mod arch;

use crate::{Seccomp, Thread};
use kvm_bindings::{KVMIO, kvm_ioeventfd, kvm_irqfd, kvm_userspace_memory_region};
use libc::{
    AF_UNIX, F_DUPFD_CLOEXEC, F_GETFD, F_SETFD, FIONBIO, FIONREAD, PR_SET_NAME,
    PR_SET_NO_NEW_PRIVS, SO_ERROR, SYS_accept4, SYS_bind, SYS_brk, SYS_clock_gettime,
    SYS_clock_nanosleep, SYS_clone, SYS_clone3, SYS_close, SYS_connect, SYS_epoll_create1,
    SYS_epoll_ctl, SYS_epoll_pwait, SYS_eventfd2, SYS_exit, SYS_exit_group, SYS_fcntl, SYS_fstat,
    SYS_futex, SYS_getcwd, SYS_getdents64, SYS_getpeername, SYS_getpid, SYS_getrandom,
    SYS_getsockname, SYS_getsockopt, SYS_gettid, SYS_gettimeofday, SYS_io_uring_enter,
    SYS_io_uring_register, SYS_io_uring_setup, SYS_ioctl, SYS_listen, SYS_lseek, SYS_madvise,
    SYS_mmap, SYS_mprotect, SYS_mremap, SYS_munmap, SYS_newfstatat, SYS_openat, SYS_prctl,
    SYS_pread64, SYS_pwrite64, SYS_read, SYS_readv, SYS_recvfrom, SYS_recvmsg, SYS_restart_syscall,
    SYS_rseq, SYS_rt_sigaction, SYS_rt_sigprocmask, SYS_rt_sigreturn, SYS_rt_sigtimedwait,
    SYS_sched_getaffinity, SYS_sched_yield, SYS_seccomp, SYS_sendmmsg, SYS_sendmsg, SYS_sendto,
    SYS_set_robust_list, SYS_setsockopt, SYS_shutdown, SYS_sigaltstack, SYS_socket, SYS_statx,
    SYS_tgkill, SYS_tkill, SYS_uname, SYS_write, SYS_writev, TCGETS, TCSETS, TIOCGWINSZ, c_long,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, apply_filter, apply_filter_all_threads,
};
use std::collections::BTreeMap;
use std::io;

/// The directions of an ioctl's argument.
const NONE: u32 = 0;
const WRITE: u32 = 1;
const READ: u32 = 2;

/// `_IOC` of KVM's request `nr`, whose argument is a `T`.
const fn kvm<T>(direction: u32, nr: u32) -> u32 {
    direction << 30 | (size_of::<T>() as u32) << 16 | KVMIO << 8 | nr
}

const KVM_CREATE_VM: u32 = kvm::<()>(NONE, 0x01);
const KVM_CHECK_EXTENSION: u32 = kvm::<()>(NONE, 0x03);
const KVM_GET_VCPU_MMAP_SIZE: u32 = kvm::<()>(NONE, 0x04);
const KVM_CREATE_VCPU: u32 = kvm::<()>(NONE, 0x41);
const KVM_SET_USER_MEMORY_REGION: u32 = kvm::<kvm_userspace_memory_region>(WRITE, 0x46);
const KVM_IRQFD: u32 = kvm::<kvm_irqfd>(WRITE, 0x76);
const KVM_RUN: u32 = kvm::<()>(NONE, 0x80);
const KVM_IOEVENTFD: u32 = kvm::<kvm_ioeventfd>(WRITE, 0x79);
const VFIO_DEVICE_GET_INFO: u32 = 0x3b6b;
const VFIO_DEVICE_GET_REGION_INFO: u32 = 0x3b6c;
const VFIO_DEVICE_GET_IRQ_INFO: u32 = 0x3b6d;
const VFIO_DEVICE_SET_IRQS: u32 = 0x3b6e;
const VFIO_DEVICE_RESET: u32 = 0x3b6f;
const VFIO_DEVICE_FEATURE: u32 = 0x3b75;
const VFIO_DEVICE_BIND_IOMMUFD: u32 = 0x3b76;
const VFIO_DEVICE_ATTACH_IOMMUFD_PT: u32 = 0x3b77;
const VFIO_DEVICE_DETACH_IOMMUFD_PT: u32 = 0x3b78;
const IOMMU_DESTROY: u32 = 0x3b80;
const IOMMU_IOAS_ALLOC: u32 = 0x3b81;
const IOMMU_IOAS_MAP: u32 = 0x3b85;
const IOMMU_IOAS_UNMAP: u32 = 0x3b86;
const IOMMU_IOAS_MAP_FILE: u32 = 0x3b8f;
const TUNSETIFF: u32 = 0x4004_54ca;
const TUNSETOFFLOAD: u32 = 0x4004_54d0;
const TUNSETVNETHDRSZ: u32 = 0x4004_54d8;
const TUNSETQUEUE: u32 = 0x4004_54d9;

/// What glibc makes of `tcgetattr`, `isatty` and `tcsetattr` from 2.42 on.
const TCGETS2: u32 = 0x802c_542a;
const TCSETS2: u32 = 0x402c_542b;

/// A system call allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    Any(c_long),
    /// Only if the low 32 bits of argument `.1` are `.2`.
    Arg(c_long, u8, u32),
}

use Rule::{Any, Arg};

const fn ioctl(request: u32) -> Rule {
    Arg(SYS_ioctl, 1, request)
}

/// What Rust and the C library, glibc or musl, need to run, log and abort.
const RUNTIME: &[Rule] = &[
    Any(SYS_brk),
    Any(SYS_clock_gettime),
    Any(SYS_clock_nanosleep),
    Any(SYS_close),
    Any(SYS_exit),
    Any(SYS_exit_group),
    Arg(SYS_fcntl, 1, F_GETFD as u32),
    Arg(SYS_fcntl, 1, F_SETFD as u32),
    Any(SYS_futex),
    Any(SYS_getpid),
    Any(SYS_getrandom),
    Any(SYS_gettid),
    Any(SYS_gettimeofday),
    Any(SYS_madvise),
    Any(SYS_mmap),
    Any(SYS_mprotect),
    Any(SYS_mremap),
    Any(SYS_munmap),
    Any(SYS_read),
    Any(SYS_restart_syscall),
    Any(SYS_rt_sigaction),
    Any(SYS_rt_sigprocmask),
    Any(SYS_rt_sigreturn),
    Any(SYS_sched_getaffinity),
    Any(SYS_sched_yield),
    Any(SYS_sigaltstack),
    Any(SYS_tgkill),
    Any(SYS_tkill),
    Any(SYS_write),
    Any(SYS_writev),
];

/// A worker's event loop, and its interrupts.
const WORKER: &[Rule] = &[Any(SYS_epoll_ctl), Any(SYS_epoll_pwait)];

const BLK: &[Rule] = &[Any(SYS_io_uring_enter)];

const IOMMU: &[Rule] = &[
    ioctl(IOMMU_IOAS_MAP),
    ioctl(IOMMU_IOAS_MAP_FILE),
    ioctl(IOMMU_IOAS_UNMAP),
    Any(SYS_recvmsg),
    Any(SYS_sendmsg),
];

/// It may be the last to let go of a device that is removed meanwhile.
const MEM: &[Rule] = &[
    ioctl(KVM_SET_USER_MEMORY_REGION),
    ioctl(IOMMU_IOAS_MAP),
    ioctl(IOMMU_IOAS_UNMAP),
    ioctl(IOMMU_DESTROY),
    Any(SYS_recvmsg),
    Any(SYS_sendmsg),
];

const NET: &[Rule] = &[Any(SYS_readv)];

/// `connect` is to the other end again, once it is back. The address is in
/// memory, which a filter does not see, but with no `socket` it is only for
/// sockets the VMM has open. `sendto` is `send`, with no address.
const NET_SOCKET: &[Rule] = &[
    Any(SYS_connect),
    Arg(SYS_getsockopt, 2, SO_ERROR as u32),
    Any(SYS_recvmsg),
    Arg(SYS_sendto, 5, 0),
];

const NET_CTRL: &[Rule] = &[ioctl(TUNSETQUEUE)];

const VHOST_USER: &[Rule] = &[Any(SYS_recvfrom), Any(SYS_sendmsg)];

const VSOCK: &[Rule] = &[
    ioctl(FIONBIO as u32),
    Any(SYS_accept4),
    Any(SYS_connect),
    Arg(SYS_fcntl, 1, F_DUPFD_CLOEXEC as u32),
    Any(SYS_readv),
    Any(SYS_recvfrom),
    Any(SYS_sendto),
    Any(SYS_shutdown),
    Arg(SYS_socket, 0, AF_UNIX as u32),
];

/// Accesses to devices, which start and stop their threads, and the removal
/// of a device whose slot the guest powers off.
const VCPU: &[Rule] = &[
    ioctl(KVM_RUN),
    ioctl(KVM_IOEVENTFD),
    ioctl(VFIO_DEVICE_SET_IRQS),
    ioctl(VFIO_DEVICE_RESET),
    ioctl(VFIO_DEVICE_DETACH_IOMMUFD_PT),
    ioctl(IOMMU_DESTROY),
    ioctl(TUNSETOFFLOAD),
    Any(SYS_clone),
    Any(SYS_clone3),
    Any(SYS_epoll_create1),
    Any(SYS_eventfd2),
    Arg(SYS_fcntl, 1, F_DUPFD_CLOEXEC as u32),
    Arg(SYS_prctl, 0, PR_SET_NAME as u32),
    Arg(SYS_prctl, 0, PR_SET_NO_NEW_PRIVS as u32),
    Any(SYS_pread64),
    Any(SYS_pwrite64),
    Any(SYS_rseq),
    Any(SYS_seccomp),
    Any(SYS_set_robust_list),
];

/// Hot-plug, the REST API and the terminal; the names of hosts that links
/// are to; the VM and vCPUs of each boot; and the wait for SIGTERM, whose
/// thread may not have got to it when the filter comes.
const VMM: &[Rule] = &[
    ioctl(KVM_CREATE_VM),
    ioctl(KVM_CHECK_EXTENSION),
    ioctl(KVM_GET_VCPU_MMAP_SIZE),
    ioctl(KVM_CREATE_VCPU),
    ioctl(KVM_IRQFD),
    ioctl(FIONREAD as u32),
    ioctl(TCGETS as u32),
    ioctl(TCGETS2),
    ioctl(TCSETS as u32),
    ioctl(TCSETS2),
    ioctl(TIOCGWINSZ as u32),
    ioctl(TUNSETIFF),
    ioctl(TUNSETVNETHDRSZ),
    ioctl(VFIO_DEVICE_GET_INFO),
    ioctl(VFIO_DEVICE_GET_REGION_INFO),
    ioctl(VFIO_DEVICE_GET_IRQ_INFO),
    ioctl(VFIO_DEVICE_FEATURE),
    ioctl(VFIO_DEVICE_BIND_IOMMUFD),
    ioctl(VFIO_DEVICE_ATTACH_IOMMUFD_PT),
    ioctl(IOMMU_IOAS_ALLOC),
    Any(SYS_bind),
    Any(SYS_fcntl),
    Any(SYS_fstat),
    Any(SYS_getdents64),
    Any(SYS_getpeername),
    Any(SYS_getsockname),
    Any(SYS_getsockopt),
    Any(SYS_io_uring_register),
    Any(SYS_io_uring_setup),
    Any(SYS_listen),
    Any(SYS_lseek),
    Any(SYS_newfstatat),
    Any(SYS_rt_sigtimedwait),
    Any(SYS_sendmmsg),
    Any(SYS_setsockopt),
    Any(SYS_socket),
    Any(SYS_statx),
    Any(SYS_uname),
];

/// The C library's allocator reads the number of CPUs from sysfs, and a
/// panic's backtrace the working directory and the program's symbols. Each
/// does without if it may not: threads that open no files are refused rather
/// than killed.
const OPEN: &[Rule] = &[Any(SYS_getcwd), Any(SYS_openat)];

const WORKERS: [&[Rule]; 10] = [
    WORKER,
    arch::WORKER,
    BLK,
    IOMMU,
    MEM,
    NET,
    NET_SOCKET,
    NET_CTRL,
    VHOST_USER,
    VSOCK,
];

impl Thread {
    fn rules(self) -> Vec<Rule> {
        let own: &[&[Rule]] = match self {
            Self::Vmm => &[&WORKERS.concat(), VCPU, arch::VCPU, VMM, arch::VMM],
            Self::Vcpu => &[&WORKERS.concat(), VCPU, arch::VCPU],
            Self::Blk => &[WORKER, arch::WORKER, BLK],
            Self::Console | Self::Rng => &[WORKER, arch::WORKER],
            Self::Iommu => &[WORKER, arch::WORKER, IOMMU],
            Self::Mem => &[WORKER, arch::WORKER, MEM],
            Self::Net => &[WORKER, arch::WORKER, NET],
            Self::NetSocket => &[WORKER, arch::WORKER, NET_SOCKET],
            Self::NetCtrl => &[WORKER, arch::WORKER, NET_CTRL],
            Self::VhostUser => &[WORKER, arch::WORKER, VHOST_USER],
            Self::Vsock => &[WORKER, arch::WORKER, VSOCK],
        };
        [RUNTIME, OPEN, arch::OPEN, &own.concat()].concat()
    }
}

impl Seccomp {
    /// Holds the calling thread to the filter of `thread`, and the threads
    /// it then spawns.
    pub fn confine(self, thread: Thread) -> io::Result<()> {
        if let Some(mismatch) = self.mismatch() {
            if thread != Thread::Vmm {
                let refuse = SeccompAction::Errno(libc::EACCES as u32);
                let filter = compile(&[OPEN, arch::OPEN].concat(), SeccompAction::Allow, refuse)?;
                apply_filter(&filter).map_err(io::Error::other)?;
            }
            let filter = compile(&thread.rules(), mismatch, SeccompAction::Allow)?;
            apply_filter(&filter).map_err(io::Error::other)?;
        }
        Ok(())
    }

    /// Holds every thread of the process to the filter of [`Thread::Vmm`].
    pub fn confine_process(self) -> io::Result<()> {
        if let Some(mismatch) = self.mismatch() {
            let filter = compile(&Thread::Vmm.rules(), mismatch, SeccompAction::Allow)?;
            apply_filter_all_threads(&filter).map_err(io::Error::other)?;
        }
        Ok(())
    }

    const fn mismatch(self) -> Option<SeccompAction> {
        match self {
            Self::On => Some(SeccompAction::KillProcess),
            Self::Log => Some(SeccompAction::Log),
            Self::Off => None,
        }
    }
}

fn compile(
    rules: &[Rule],
    mismatch: SeccompAction,
    matched: SeccompAction,
) -> io::Result<BpfProgram> {
    let any = |nr| rules.iter().any(|r| matches!(r, Any(n) if *n == nr));
    let mut calls: BTreeMap<c_long, Vec<SeccompRule>> = BTreeMap::new();
    for &rule in rules {
        match rule {
            Any(nr) => _ = calls.entry(nr).or_default(),
            Arg(nr, ..) if any(nr) => {}
            Arg(nr, arg, value) => {
                let is = SeccompCondition::new(
                    arg,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Eq,
                    value.into(),
                );
                let rule = is.and_then(|c| SeccompRule::new(vec![c]));
                (calls.entry(nr).or_default()).push(rule.map_err(io::Error::other)?);
            }
        }
    }
    SeccompFilter::new(calls, mismatch, matched, arch::TARGET)
        .and_then(BpfProgram::try_from)
        .map_err(io::Error::other)
}

#[cfg(test)]
mod tests;
