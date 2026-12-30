//! What the CPUs of a VM offer its guest: all that KVM does, but that
//! nested virtualization is the VM's to choose.

use anyhow::{Context, Result, ensure};
use kvm_bindings::{
    CpuId, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, KVM_MAX_CPUID_ENTRIES, kvm_cpuid_entry2,
};
use kvm_ioctls::{Cap, Kvm};
use machine::x86_64::{Leaf, Topology};
use std::arch::x86_64::{__cpuid, CpuidResult};
use std::ops::RangeInclusive;

/// Leaf 1's ECX.
const VMX: u32 = 1 << 5;
const TSC_DEADLINE: u32 = 1 << 24;
const HYPERVISOR: u32 = 1 << 31;
/// Leaf 0x80000001's ECX.
const SVM: u32 = 1 << 2;
/// The leaf of SVM's own features.
const SVM_FEATURES: u32 = 0x8000_000a;

/// AMX in leaf 7: `AMX_BF16`, `AMX_TILE` and `AMX_INT8` in subleaf 0's EDX,
/// `AMX_FP16` in subleaf 1's EAX, and `AMX_COMPLEX` in its EDX.
const AMX: u32 = 1 << 22 | 1 << 24 | 1 << 25;
const AMX_FP16: u32 = 1 << 21;
const AMX_COMPLEX: u32 = 1 << 8;
/// The leaves of AMX's tiles and of its multiplier.
const AMX_LEAVES: [u32; 2] = [0x1d, 0x1e];

/// The leaves of the processor's name, such as "Intel(R) Xeon(R) ...".
const NAME: RangeInclusive<u32> = 0x8000_0002..=0x8000_0004;

/// CPUID for every vCPU, before its topology. With `nested` the guest can
/// run KVM guests, which it otherwise can where the host allows it.
pub(super) fn supported(kvm: &Kvm, nested: Option<bool>) -> Result<CpuId> {
    let mut cpuid = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)?;
    // KVM may have the timer and leave it out of its CPUID. A guest without
    // it waits to measure how fast the local APIC's own timer is.
    let deadline = if kvm.check_extension(Cap::TscDeadlineTimer) {
        TSC_DEADLINE
    } else {
        0
    };
    for e in cpuid.as_mut_slice() {
        if e.function == 1 {
            e.ecx |= HYPERVISOR | deadline;
        }
    }
    hide_amx(&mut cpuid);
    set_name(&mut cpuid, __cpuid);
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

/// Gives the processor the name it has on `host`, which KVM leaves blank.
fn set_name(cpuid: &mut CpuId, host: impl Fn(u32) -> CpuidResult) {
    for e in cpuid.as_mut_slice() {
        if NAME.contains(&e.function) {
            let CpuidResult { eax, ebx, ecx, edx } = host(e.function);
            (e.eax, e.ebx, e.ecx, e.edx) = (eax, ebx, ecx, edx);
        }
    }
}

/// How many bits wide physical addresses are.
pub(super) fn physical_address_bits(cpuid: &CpuId) -> Result<u32> {
    let sizes = (cpuid.as_slice().iter())
        .find(|e| e.function == 0x8000_0008)
        .context("KVM does not say how wide physical addresses are")?;
    Ok(sizes.eax & 0xff)
}

/// Makes `cpuid` that of vCPU `n`.
pub(super) fn set_topology(cpuid: &mut CpuId, topology: Topology, n: u8) -> Result<()> {
    let levels = topology.levels(n);
    cpuid.retain(|e| levels.iter().all(|l| l.function != e.function));
    for e in cpuid.as_mut_slice() {
        let mut leaf = Leaf {
            function: e.function,
            index: e.index,
            eax: e.eax,
            ebx: e.ebx,
            ecx: e.ecx,
            edx: e.edx,
        };
        topology.describe(&mut leaf, n);
        (e.eax, e.ebx, e.ecx, e.edx) = (leaf.eax, leaf.ebx, leaf.ecx, leaf.edx);
    }
    for l in levels {
        cpuid.push(kvm_cpuid_entry2 {
            function: l.function,
            index: l.index,
            flags: KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
            eax: l.eax,
            ebx: l.ebx,
            ecx: l.ecx,
            edx: l.edx,
            ..Default::default()
        })?;
    }
    Ok(())
}

fn has_virtualization(cpuid: &CpuId) -> bool {
    (cpuid.as_slice().iter()).any(|e| match e.function {
        1 => e.ecx & VMX != 0,
        0x8000_0001 => e.ecx & SVM != 0,
        _ => false,
    })
}

/// KVM offers AMX's instructions whether or not the guest can have their
/// state, which leaf 0xd leaves out: a process has to ask Linux for that,
/// and the VMM does not.
fn hide_amx(cpuid: &mut CpuId) {
    cpuid.retain(|e| !AMX_LEAVES.contains(&e.function));
    for e in cpuid.as_mut_slice() {
        match (e.function, e.index) {
            (7, 0) => e.edx &= !AMX,
            (7, 1) => {
                e.eax &= !AMX_FP16;
                e.edx &= !AMX_COMPLEX;
            }
            _ => {}
        }
    }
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
    use machine::Topology as _;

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

    #[test]
    fn hides_amx_alone() {
        let entry = |function, index, eax, edx| kvm_cpuid_entry2 {
            function,
            index,
            eax,
            edx,
            ..Default::default()
        };
        let all = [
            (7, 0),
            (7, 1),
            (7, 2),
            (0x1c, 0),
            (0x1d, 0),
            (0x1d, 1),
            (0x1e, 0),
        ];
        let all = all.map(|(function, index)| entry(function, index, !0, !0));
        let mut cpuid = CpuId::from_entries(&all).unwrap();
        hide_amx(&mut cpuid);
        let expected = [
            entry(7, 0, !0, 0xfcbf_ffff),
            entry(7, 1, 0xffdf_ffff, 0xffff_feff),
            entry(7, 2, !0, !0),
            entry(0x1c, 0, !0, !0),
        ];
        assert_eq!(cpuid.as_slice(), expected);
    }

    #[test]
    fn the_processor_has_its_name_on_the_host() {
        let functions = [
            0x8000_0001,
            0x8000_0002,
            0x8000_0003,
            0x8000_0004,
            0x8000_0005,
        ];
        let blank = functions.map(|function| kvm_cpuid_entry2 {
            function,
            ..Default::default()
        });
        let mut cpuid = CpuId::from_entries(&blank).unwrap();
        set_name(&mut cpuid, |n| CpuidResult {
            eax: n,
            ebx: 1,
            ecx: 2,
            edx: 3,
        });
        let entries = cpuid.as_slice();
        let named = entries.iter().map(|e| (e.eax, e.ebx, e.ecx, e.edx));
        let expected = functions.map(|n| match n {
            0x8000_0002..=0x8000_0004 => (n, 1, 2, 3),
            _ => (0, 0, 0, 0),
        });
        assert!(named.eq(expected));
    }

    /// Every field, as Linux makes do with a wrong one.
    #[test]
    fn the_topology_goes_over_the_hosts_leaves() {
        const INDEXED: u32 = 1;
        let entry = |function, index, flags, [eax, ebx, ecx, edx]: [u32; 4]| kvm_cpuid_entry2 {
            function,
            index,
            flags,
            eax,
            ebx,
            ecx,
            edx,
            ..Default::default()
        };
        let host = [
            entry(0xb, 0, INDEXED, [7; 4]),
            entry(0, 0, 0, [0x10, 1, 2, 3]),
            entry(1, 0, 0, [4, 0xffff_ffff, 6, 7]),
            entry(2, 0, 6, [1, 2, 3, 4]),
            entry(4, 1, INDEXED, [3 << 5 | 3, 5, 6, 7]),
            entry(0x1f, 0, INDEXED, [7; 4]),
            entry(0xb, 1, INDEXED, [7; 4]),
            entry(0x8000_001e, 0, 0, [!0; 4]),
        ];
        let mut cpuid = CpuId::from_entries(&host).unwrap();
        let topology = "sockets=2,dies=2,cores=3,threads=2".parse().unwrap();
        // vCPU 23: APIC ID 29.
        set_topology(&mut cpuid, Topology::new(topology).unwrap(), 23).unwrap();
        let expected = [
            entry(0, 0, 0, [0x1f, 1, 2, 3]),
            entry(1, 0, 0, [4, 0x1d10_ffff, 6, 1 << 28 | 7]),
            entry(2, 0, 6, [1, 2, 3, 4]),
            entry(4, 1, INDEXED, [0x1c01_c063, 5, 6, 7]),
            entry(0x8000_001e, 0, 0, [29, 0xffff_010e, 0xffff_f903, !0]),
            entry(0x1f, 0, INDEXED, [1, 2, 0x100, 29]),
            entry(0x1f, 1, INDEXED, [3, 6, 0x201, 29]),
            entry(0x1f, 2, INDEXED, [4, 12, 0x502, 29]),
            entry(0x1f, 3, INDEXED, [0, 0, 3, 29]),
            entry(0xb, 0, INDEXED, [1, 2, 0x100, 29]),
            entry(0xb, 1, INDEXED, [4, 12, 0x201, 29]),
            entry(0xb, 2, INDEXED, [0, 0, 2, 29]),
        ];
        assert_eq!(cpuid.as_slice(), expected);
    }
}
