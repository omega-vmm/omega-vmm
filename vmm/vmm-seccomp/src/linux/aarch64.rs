use super::Rule::{self, Any, Arg};
use super::ioctl;
use libc::{SYS_ppoll, SYS_readlinkat, SYS_unlinkat};
use seccompiler::TargetArch;

const KVM_IRQ_LINE: u32 = 0x4008_ae61;
const KVM_SET_VCPU_EVENTS: u32 = 0x4040_aea0;
const KVM_ENABLE_CAP: u32 = 0x4068_aea3;
const KVM_GET_ONE_REG: u32 = 0x4010_aeab;
const KVM_SET_ONE_REG: u32 = 0x4010_aeac;
const KVM_ARM_VCPU_INIT: u32 = 0x4020_aeae;
const KVM_ARM_PREFERRED_TARGET: u32 = 0x8020_aeaf;
const KVM_ARM_VCPU_FINALIZE: u32 = 0x4004_aec2;
const KVM_CREATE_DEVICE: u32 = 0xc00c_aee0;
const KVM_SET_DEVICE_ATTR: u32 = 0x4018_aee1;
const KVM_GET_DEVICE_ATTR: u32 = 0x4018_aee2;
const KVM_HAS_DEVICE_ATTR: u32 = 0x4018_aee3;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::{
        KVM_CREATE_VCPU, KVM_CREATE_VM, KVM_IOEVENTFD, KVM_IRQFD, KVM_SET_USER_MEMORY_REGION,
    };
    use kvm_bindings::{
        KVMIO, kvm_create_device, kvm_device_attr, kvm_enable_cap, kvm_ioeventfd, kvm_irq_level,
        kvm_irqfd, kvm_one_reg, kvm_userspace_memory_region, kvm_vcpu_events, kvm_vcpu_init,
    };

    const NONE: u32 = 0;
    const WRITE: u32 = 1;
    const READ: u32 = 2;

    /// `_IOC` of KVM's request `nr`, whose argument is a `T`.
    const fn kvm<T>(direction: u32, nr: u32) -> u32 {
        direction << 30 | (size_of::<T>() as u32) << 16 | KVMIO << 8 | nr
    }

    /// Each request has the size of its argument, as on this architecture.
    const REQUESTS: [(u32, u32); 17] = [
        (KVM_CREATE_VM, kvm::<()>(NONE, 0x01)),
        (KVM_CREATE_VCPU, kvm::<()>(NONE, 0x41)),
        (
            KVM_SET_USER_MEMORY_REGION,
            kvm::<kvm_userspace_memory_region>(WRITE, 0x46),
        ),
        (KVM_IRQ_LINE, kvm::<kvm_irq_level>(WRITE, 0x61)),
        (KVM_IRQFD, kvm::<kvm_irqfd>(WRITE, 0x76)),
        (KVM_IOEVENTFD, kvm::<kvm_ioeventfd>(WRITE, 0x79)),
        (KVM_SET_VCPU_EVENTS, kvm::<kvm_vcpu_events>(WRITE, 0xa0)),
        (KVM_ENABLE_CAP, kvm::<kvm_enable_cap>(WRITE, 0xa3)),
        (KVM_GET_ONE_REG, kvm::<kvm_one_reg>(WRITE, 0xab)),
        (KVM_SET_ONE_REG, kvm::<kvm_one_reg>(WRITE, 0xac)),
        (KVM_ARM_VCPU_INIT, kvm::<kvm_vcpu_init>(WRITE, 0xae)),
        (KVM_ARM_PREFERRED_TARGET, kvm::<kvm_vcpu_init>(READ, 0xaf)),
        (KVM_ARM_VCPU_FINALIZE, kvm::<libc::c_int>(WRITE, 0xc2)),
        (
            KVM_CREATE_DEVICE,
            kvm::<kvm_create_device>(READ | WRITE, 0xe0),
        ),
        (KVM_SET_DEVICE_ATTR, kvm::<kvm_device_attr>(WRITE, 0xe1)),
        (KVM_GET_DEVICE_ATTR, kvm::<kvm_device_attr>(WRITE, 0xe2)),
        (KVM_HAS_DEVICE_ATTR, kvm::<kvm_device_attr>(WRITE, 0xe3)),
    ];

    /// Checked as the tests compile, so where they cannot run too.
    const _: () = {
        let mut i = 0;
        while i < REQUESTS.len() {
            assert!(REQUESTS[i].0 == REQUESTS[i].1);
            i += 1;
        }
    };
}
