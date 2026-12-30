use super::Rule::{self, Any};
use super::{NONE, READ, WRITE, ioctl, kvm};
use kvm_bindings::{
    kvm_cpuid2, kvm_enable_cap, kvm_fpu, kvm_msi, kvm_msrs, kvm_pit_config, kvm_regs, kvm_sregs,
};
use libc::{SYS_epoll_wait, SYS_lstat, SYS_open, SYS_poll, SYS_readlink, SYS_stat, SYS_unlink};
use seccompiler::TargetArch;

const KVM_SET_TSS_ADDR: u32 = kvm::<()>(NONE, 0x47);
const KVM_CREATE_IRQCHIP: u32 = kvm::<()>(NONE, 0x60);
const KVM_REINJECT_CONTROL: u32 = kvm::<()>(NONE, 0x71);
const KVM_CREATE_PIT2: u32 = kvm::<kvm_pit_config>(WRITE, 0x77);
const KVM_SET_REGS: u32 = kvm::<kvm_regs>(WRITE, 0x82);
const KVM_GET_SREGS: u32 = kvm::<kvm_sregs>(READ, 0x83);
const KVM_SET_SREGS: u32 = kvm::<kvm_sregs>(WRITE, 0x84);
const KVM_GET_MSRS: u32 = kvm::<kvm_msrs>(READ | WRITE, 0x88);
const KVM_SET_MSRS: u32 = kvm::<kvm_msrs>(WRITE, 0x89);
const KVM_SET_FPU: u32 = kvm::<kvm_fpu>(WRITE, 0x8d);
const KVM_SET_CPUID2: u32 = kvm::<kvm_cpuid2>(WRITE, 0x90);
const KVM_ENABLE_CAP: u32 = kvm::<kvm_enable_cap>(WRITE, 0xa3);
const KVM_SIGNAL_MSI: u32 = kvm::<kvm_msi>(WRITE, 0xa5);

pub(super) const TARGET: TargetArch = TargetArch::x86_64;

pub(super) const WORKER: &[Rule] = &[ioctl(KVM_SIGNAL_MSI), Any(SYS_epoll_wait), Any(SYS_poll)];

pub(super) const VCPU: &[Rule] = &[Any(SYS_unlink)];

pub(super) const VMM: &[Rule] = &[
    ioctl(KVM_SET_TSS_ADDR),
    ioctl(KVM_CREATE_IRQCHIP),
    ioctl(KVM_CREATE_PIT2),
    ioctl(KVM_ENABLE_CAP),
    ioctl(KVM_REINJECT_CONTROL),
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
