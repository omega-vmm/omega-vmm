//! What the CPUs of a VM offer its guest: all that KVM does, but that
//! nested virtualization is the VM's to choose.

use anyhow::{Context, Result, ensure};
use kvm_bindings::{CpuId, KVM_MAX_CPUID_ENTRIES};
use kvm_ioctls::Kvm;

/// Leaf 1's ECX.
const VMX: u32 = 1 << 5;
const HYPERVISOR: u32 = 1 << 31;
/// Leaf 0x80000001's ECX.
const SVM: u32 = 1 << 2;
/// The leaf of SVM's own features.
const SVM_FEATURES: u32 = 0x8000_000a;

/// CPUID for every vCPU, before its topology. With `nested` the guest can
/// run KVM guests, which it otherwise can where the host allows it.
pub(crate) fn supported(kvm: &Kvm, nested: Option<bool>) -> Result<CpuId> {
    let mut cpuid = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)?;
    for e in cpuid.as_mut_slice() {
        if e.function == 1 {
            e.ecx |= HYPERVISOR;
        }
    }
    match nested {
        Some(true) => ensure!(
            has_virtualization(&cpuid),
            "the host's KVM allows no nested virtualization: load kvm_intel or kvm_amd with nested=1"
        ),
        Some(false) => hide_virtualization(&mut cpuid),
        None => {}
    }
    Ok(cpuid)
}

/// How many bits wide physical addresses are.
pub(crate) fn physical_address_bits(cpuid: &CpuId) -> Result<u32> {
    let sizes = (cpuid.as_slice().iter())
        .find(|e| e.function == 0x8000_0008)
        .context("KVM does not say how wide physical addresses are")?;
    Ok(sizes.eax & 0xff)
}

fn has_virtualization(cpuid: &CpuId) -> bool {
    (cpuid.as_slice().iter()).any(|e| match e.function {
        1 => e.ecx & VMX != 0,
        0x8000_0001 => e.ecx & SVM != 0,
        _ => false,
    })
}

/// KVM then refuses the guest VMX and SVM, not only hides them.
fn hide_virtualization(cpuid: &mut CpuId) {
    cpuid.retain(|e| e.function != SVM_FEATURES);
    for e in cpuid.as_mut_slice() {
        match e.function {
            1 => e.ecx &= !VMX,
            0x8000_0001 => e.ecx &= !SVM,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_bindings::kvm_cpuid_entry2;

    #[test]
    fn hides_vmx_and_svm_alone() {
        let entry = |function, ecx| kvm_cpuid_entry2 {
            function,
            ecx,
            ..Default::default()
        };
        for (function, bit) in [(1, VMX), (0x8000_0001, SVM)] {
            let entries = [entry(function, !0), entry(SVM_FEATURES, 0)];
            let mut cpuid = CpuId::from_entries(&entries).unwrap();
            assert!(has_virtualization(&cpuid));
            hide_virtualization(&mut cpuid);
            assert!(!has_virtualization(&cpuid));
            assert_eq!(cpuid.as_slice(), [entry(function, !bit)]);
        }
    }
}
