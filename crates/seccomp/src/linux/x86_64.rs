use super::Rule::{self, Any};
use super::ioctl;
use libc::{SYS_epoll_wait, SYS_lstat, SYS_open, SYS_poll, SYS_readlink, SYS_stat, SYS_unlink};
use seccompiler::TargetArch;

const KVM_SET_TSS_ADDR: u32 = 0xae47;
const KVM_CREATE_IRQCHIP: u32 = 0xae60;
const KVM_CREATE_PIT2: u32 = 0x4040_ae77;
const KVM_SET_REGS: u32 = 0x4090_ae82;
const KVM_GET_SREGS: u32 = 0x8138_ae83;
const KVM_SET_SREGS: u32 = 0x4138_ae84;
const KVM_GET_MSRS: u32 = 0xc008_ae88;
const KVM_SET_MSRS: u32 = 0x4008_ae89;
const KVM_SET_FPU: u32 = 0x41a0_ae8d;
const KVM_SET_CPUID2: u32 = 0x4008_ae90;
const KVM_SIGNAL_MSI: u32 = 0x4020_aea5;

pub(super) const TARGET: TargetArch = TargetArch::x86_64;

pub(super) const WORKER: &[Rule] = &[ioctl(KVM_SIGNAL_MSI), Any(SYS_epoll_wait), Any(SYS_poll)];

pub(super) const VCPU: &[Rule] = &[Any(SYS_unlink)];

pub(super) const VMM: &[Rule] = &[
    ioctl(KVM_SET_TSS_ADDR),
    ioctl(KVM_CREATE_IRQCHIP),
    ioctl(KVM_CREATE_PIT2),
    ioctl(KVM_SET_REGS),
    ioctl(KVM_GET_SREGS),
    ioctl(KVM_SET_SREGS),
    ioctl(KVM_GET_MSRS),
    ioctl(KVM_SET_MSRS),
    ioctl(KVM_SET_FPU),
    ioctl(KVM_SET_CPUID2),
    Any(SYS_lstat),
    Any(SYS_readlink),
    Any(SYS_stat),
];

pub(super) const OPEN: &[Rule] = &[Any(SYS_open)];
