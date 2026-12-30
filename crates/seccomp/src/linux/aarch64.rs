use super::Rule::{self, Any, Arg};
use super::{READ, WRITE, ioctl, kvm};
use kvm_bindings::{
    kvm_create_device, kvm_device_attr, kvm_enable_cap, kvm_irq_level, kvm_one_reg,
    kvm_vcpu_events, kvm_vcpu_init,
};
use libc::{SYS_ppoll, SYS_readlinkat, SYS_unlinkat, c_int};
use seccompiler::TargetArch;

const KVM_IRQ_LINE: u32 = kvm::<kvm_irq_level>(WRITE, 0x61);
const KVM_SET_VCPU_EVENTS: u32 = kvm::<kvm_vcpu_events>(WRITE, 0xa0);
const KVM_ENABLE_CAP: u32 = kvm::<kvm_enable_cap>(WRITE, 0xa3);
const KVM_GET_ONE_REG: u32 = kvm::<kvm_one_reg>(WRITE, 0xab);
const KVM_SET_ONE_REG: u32 = kvm::<kvm_one_reg>(WRITE, 0xac);
const KVM_ARM_VCPU_INIT: u32 = kvm::<kvm_vcpu_init>(WRITE, 0xae);
const KVM_ARM_PREFERRED_TARGET: u32 = kvm::<kvm_vcpu_init>(READ, 0xaf);
const KVM_ARM_VCPU_FINALIZE: u32 = kvm::<c_int>(WRITE, 0xc2);
const KVM_CREATE_DEVICE: u32 = kvm::<kvm_create_device>(READ | WRITE, 0xe0);
const KVM_SET_DEVICE_ATTR: u32 = kvm::<kvm_device_attr>(WRITE, 0xe1);
const KVM_GET_DEVICE_ATTR: u32 = kvm::<kvm_device_attr>(WRITE, 0xe2);
const KVM_HAS_DEVICE_ATTR: u32 = kvm::<kvm_device_attr>(WRITE, 0xe3);

pub(super) const TARGET: TargetArch = TargetArch::aarch64;

/// Messages are the VMM's to deliver, as SPIs.
pub(super) const WORKER: &[Rule] = &[ioctl(KVM_IRQ_LINE), Any(SYS_ppoll)];

/// `unlinkat` is `unlink`, which removes no directory: it has no flags.
pub(super) const VCPU: &[Rule] = &[ioctl(KVM_SET_VCPU_EVENTS), Arg(SYS_unlinkat, 2, 0)];

pub(super) const VMM: &[Rule] = &[
    ioctl(KVM_ENABLE_CAP),
    ioctl(KVM_GET_ONE_REG),
    ioctl(KVM_SET_ONE_REG),
    ioctl(KVM_ARM_VCPU_INIT),
    ioctl(KVM_ARM_PREFERRED_TARGET),
    ioctl(KVM_ARM_VCPU_FINALIZE),
    ioctl(KVM_CREATE_DEVICE),
    ioctl(KVM_SET_DEVICE_ATTR),
    ioctl(KVM_GET_DEVICE_ATTR),
    ioctl(KVM_HAS_DEVICE_ATTR),
    Any(SYS_readlinkat),
];

/// Only `openat` opens files.
pub(super) const OPEN: &[Rule] = &[];
