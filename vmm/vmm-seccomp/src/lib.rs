//! The system calls each of the VMM's threads may make, as seccomp filters.
//!
//! A thread starts with the filters of the one that spawned it, and its own
//! only narrow them: [`Thread::Vmm`] allows what any thread needs, and
//! [`Thread::Vcpu`], whose writes to a device start its workers, what any
//! worker needs. Each list below is what its thread needs beyond those it
//! includes.
//!
//! `io_uring` operations pass no filter, so only [`Thread::Vmm`] may set up
//! a ring, and must restrict it to the operations its worker needs.

#![deny(missing_docs)]

use libc::{
    AF_UNIX, F_DUPFD_CLOEXEC, F_GETFD, F_SETFD, FIONBIO, FIONREAD, PR_SET_NAME,
    PR_SET_NO_NEW_PRIVS, SYS_accept4, SYS_bind, SYS_brk, SYS_clock_gettime, SYS_clock_nanosleep,
    SYS_clone, SYS_clone3, SYS_close, SYS_connect, SYS_epoll_create1, SYS_epoll_ctl,
    SYS_epoll_pwait, SYS_epoll_wait, SYS_eventfd2, SYS_exit, SYS_exit_group, SYS_fcntl, SYS_fstat,
    SYS_futex, SYS_getdents64, SYS_getpeername, SYS_getpid, SYS_getrandom, SYS_getsockname,
    SYS_getsockopt, SYS_gettid, SYS_gettimeofday, SYS_io_uring_enter, SYS_io_uring_register,
    SYS_io_uring_setup, SYS_ioctl, SYS_listen, SYS_lseek, SYS_lstat, SYS_madvise, SYS_mmap,
    SYS_mprotect, SYS_mremap, SYS_munmap, SYS_newfstatat, SYS_open, SYS_openat, SYS_poll,
    SYS_prctl, SYS_pread64, SYS_pwrite64, SYS_read, SYS_readlink, SYS_readv, SYS_recvfrom,
    SYS_recvmsg, SYS_restart_syscall, SYS_rseq, SYS_rt_sigaction, SYS_rt_sigprocmask,
    SYS_rt_sigreturn, SYS_sched_getaffinity, SYS_sched_yield, SYS_seccomp, SYS_sendmmsg,
    SYS_sendmsg, SYS_sendto, SYS_set_robust_list, SYS_setsockopt, SYS_shutdown, SYS_sigaltstack,
    SYS_socket, SYS_stat, SYS_statx, SYS_tgkill, SYS_tkill, SYS_uname, SYS_unlink, SYS_write,
    SYS_writev, TCGETS, TCSETS, TIOCGWINSZ, c_long,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch, apply_filter, apply_filter_all_threads,
};
use std::collections::BTreeMap;
use std::io;

const KVM_CREATE_VM: u32 = 0xae01;
const KVM_CHECK_EXTENSION: u32 = 0xae03;
const KVM_GET_VCPU_MMAP_SIZE: u32 = 0xae04;
const KVM_CREATE_VCPU: u32 = 0xae41;
const KVM_SET_USER_MEMORY_REGION: u32 = 0x4020_ae46;
const KVM_SET_TSS_ADDR: u32 = 0xae47;
const KVM_CREATE_IRQCHIP: u32 = 0xae60;
const KVM_IRQFD: u32 = 0x4020_ae76;
const KVM_CREATE_PIT2: u32 = 0x4040_ae77;
const KVM_RUN: u32 = 0xae80;
const KVM_SET_REGS: u32 = 0x4090_ae82;
const KVM_GET_SREGS: u32 = 0x8138_ae83;
const KVM_SET_SREGS: u32 = 0x4138_ae84;
const KVM_SET_FPU: u32 = 0x41a0_ae8d;
const KVM_SET_CPUID2: u32 = 0x4008_ae90;
const KVM_IOEVENTFD: u32 = 0x4040_ae79;
const KVM_SIGNAL_MSI: u32 = 0x4020_aea5;
const KVM_GET_STATS_FD: u32 = 0xaece;
const VFIO_DEVICE_GET_INFO: u32 = 0x3b6b;
const VFIO_DEVICE_GET_REGION_INFO: u32 = 0x3b6c;
const VFIO_DEVICE_GET_IRQ_INFO: u32 = 0x3b6d;
const VFIO_DEVICE_SET_IRQS: u32 = 0x3b6e;
const VFIO_DEVICE_RESET: u32 = 0x3b6f;
const VFIO_DEVICE_BIND_IOMMUFD: u32 = 0x3b76;
const VFIO_DEVICE_ATTACH_IOMMUFD_PT: u32 = 0x3b77;
const VFIO_DEVICE_DETACH_IOMMUFD_PT: u32 = 0x3b78;
const IOMMU_DESTROY: u32 = 0x3b80;
const IOMMU_IOAS_ALLOC: u32 = 0x3b81;
const IOMMU_IOAS_MAP: u32 = 0x3b85;
const IOMMU_IOAS_UNMAP: u32 = 0x3b86;
const TUNSETIFF: u32 = 0x4004_54ca;
const TUNSETOFFLOAD: u32 = 0x4004_54d0;
const TUNSETVNETHDRSZ: u32 = 0x4004_54d8;
const TUNSETQUEUE: u32 = 0x4004_54d9;

/// Whether a thread is held to its filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Seccomp {
    /// The kernel kills the VMM at a system call not allowed, and logs it.
    #[default]
    On,
    /// The kernel logs a system call not allowed.
    Log,
    /// No filters.
    Off,
}

/// A thread, by its work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thread {
    /// Any that sets up devices, or that has no filter of its own.
    Vmm,
    /// A vCPU.
    Vcpu,
    /// A virtio-blk queue.
    Blk,
    /// The virtio console.
    Console,
    /// The virtio-iommu, which maps DMA for devices bound to vfio-pci or
    /// over vfio-user.
    Iommu,
    /// A virtio-net queue pair.
    Net,
    /// The virtio-net control queue.
    NetCtrl,
    /// virtio-vsock.
    Vsock,
}

/// A system call allowed.
#[derive(Clone, Copy, Debug)]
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
const WORKER: &[Rule] = &[
    ioctl(KVM_SIGNAL_MSI),
    Any(SYS_epoll_ctl),
    Any(SYS_epoll_pwait),
    Any(SYS_epoll_wait),
    Any(SYS_poll),
];

const BLK: &[Rule] = &[Any(SYS_io_uring_enter)];

const IOMMU: &[Rule] = &[
    ioctl(IOMMU_IOAS_MAP),
    ioctl(IOMMU_IOAS_UNMAP),
    Any(SYS_recvmsg),
    Any(SYS_sendmsg),
];

const NET: &[Rule] = &[Any(SYS_readv)];

const NET_CTRL: &[Rule] = &[ioctl(TUNSETQUEUE)];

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
    Any(SYS_unlink),
];

/// Hot-plug, the REST API and the terminal; the names of hosts that links
/// are to; and the VM and vCPUs of each boot.
const VMM: &[Rule] = &[
    ioctl(KVM_CREATE_VM),
    ioctl(KVM_CHECK_EXTENSION),
    ioctl(KVM_GET_VCPU_MMAP_SIZE),
    ioctl(KVM_CREATE_VCPU),
    ioctl(KVM_SET_USER_MEMORY_REGION),
    ioctl(KVM_SET_TSS_ADDR),
    ioctl(KVM_CREATE_IRQCHIP),
    ioctl(KVM_IRQFD),
    ioctl(KVM_CREATE_PIT2),
    ioctl(KVM_SET_REGS),
    ioctl(KVM_GET_SREGS),
    ioctl(KVM_SET_SREGS),
    ioctl(KVM_SET_FPU),
    ioctl(KVM_SET_CPUID2),
    ioctl(KVM_GET_STATS_FD),
    ioctl(FIONREAD as u32),
    ioctl(TCGETS as u32),
    ioctl(TCSETS as u32),
    ioctl(TIOCGWINSZ as u32),
    ioctl(TUNSETIFF),
    ioctl(TUNSETVNETHDRSZ),
    ioctl(VFIO_DEVICE_GET_INFO),
    ioctl(VFIO_DEVICE_GET_REGION_INFO),
    ioctl(VFIO_DEVICE_GET_IRQ_INFO),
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
    Any(SYS_lstat),
    Any(SYS_newfstatat),
    Any(SYS_readlink),
    Any(SYS_sendmmsg),
    Any(SYS_setsockopt),
    Any(SYS_socket),
    Any(SYS_stat),
    Any(SYS_statx),
    Any(SYS_uname),
];

/// The C library's allocator reads the number of CPUs from sysfs, and does
/// without it if it may not: threads that open no files are refused rather
/// than killed.
const OPEN: &[Rule] = &[Any(SYS_open), Any(SYS_openat)];

const WORKERS: [&[Rule]; 6] = [WORKER, BLK, IOMMU, NET, NET_CTRL, VSOCK];

impl Thread {
    fn rules(self) -> Vec<Rule> {
        let own: &[&[Rule]] = match self {
            Self::Vmm => &[&WORKERS.concat(), VCPU, VMM],
            Self::Vcpu => &[&WORKERS.concat(), VCPU],
            Self::Blk => &[WORKER, BLK],
            Self::Console => &[WORKER],
            Self::Iommu => &[WORKER, IOMMU],
            Self::Net => &[WORKER, NET],
            Self::NetCtrl => &[WORKER, NET_CTRL],
            Self::Vsock => &[WORKER, VSOCK],
        };
        [RUNTIME, OPEN, &own.concat()].concat()
    }
}

impl Seccomp {
    /// Holds the calling thread to the filter of `thread`, and the threads
    /// it then spawns.
    pub fn confine(self, thread: Thread) -> io::Result<()> {
        if let Some(mismatch) = self.mismatch() {
            if thread != Thread::Vmm {
                let refuse = SeccompAction::Errno(libc::EACCES as u32);
                let filter = compile(OPEN, SeccompAction::Allow, refuse)?;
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
    SeccompFilter::new(calls, mismatch, matched, TargetArch::x86_64)
        .and_then(BpfProgram::try_from)
        .map_err(io::Error::other)
}

#[cfg(test)]
mod tests;
