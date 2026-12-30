//! KVM's part for x86-64: a PC's interrupt controllers and timers, CPUID,
//! and I/O ports.

mod boot;
mod cpuid;

use super::{Exit, Handled};
use crate::exit_durations::Access;
use anyhow::{Result, bail, ensure};
use kvm_bindings::{
    CpuId, KVM_CAP_X86_NOTIFY_VMEXIT, KVM_EXIT_NOTIFY, KVM_PIT_SPEAKER_DUMMY,
    KVM_X86_NOTIFY_VMEXIT_ENABLED, KVMIO, Msrs, kvm_enable_cap, kvm_msi, kvm_msr_entry,
    kvm_pit_config, kvm_reinject_control,
};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
pub(super) use machine::x86_64::X86_64 as Arch;
use machine::x86_64::boot::registers;
use machine::x86_64::{Firmware, Topology};
use machine::{Bus, PlatformDevice, StopReason, Topology as _};
use pci::MsiSender;
use std::io;
use vmm_sys_util::ioctl::ioctl_with_ref;
use vmm_sys_util::ioctl_io_nr;

ioctl_io_nr!(KVM_REINJECT_CONTROL, KVMIO, 0x71);

const TSS_ADDRESS: usize = 0xfffb_d000;
const IA32_MISC_ENABLE: u32 = 0x1a0;
const FAST_STRINGS: u64 = 1 << 0;
const IA32_MTRR_DEF_TYPE: u32 = 0x2ff;
const MTRR_ENABLE: u64 = 1 << 11;
const WRITE_BACK: u64 = 6;

/// A vCPU's features, but for its topology.
#[derive(Debug)]
pub(super) struct Cpu {
    cpuid: CpuId,
}

impl Cpu {
    /// `nested` as in `cpuid::supported`.
    pub(super) fn new(kvm: &Kvm, nested: Option<bool>) -> Result<Self> {
        let cpuid = cpuid::supported(kvm, nested)?;
        Ok(Self { cpuid })
    }

    pub(super) fn physical_address_bits(&self) -> Result<u32> {
        cpuid::physical_address_bits(&self.cpuid)
    }
}

pub(super) const fn firmware(_: &Cpu, _: &Vcpus) -> Firmware {
    Firmware
}

/// The vCPUs of a VM, which are created as it starts.
#[derive(Debug)]
pub(super) struct Vcpus;

/// A VM without memory.
pub(super) fn create(kvm: &Kvm, _: &Cpu, _: Topology) -> Result<(VmFd, Vcpus)> {
    let vm = kvm.create_vm()?;
    vm.set_tss_address(TSS_ADDRESS)?;
    vm.create_irq_chip()?;
    vm.create_pit2(kvm_pit_config {
        flags: KVM_PIT_SPEAKER_DUMMY,
        ..Default::default()
    })?;
    drop_missed_ticks(&vm)?;
    exit_without_event_windows(kvm, &vm)?;
    Ok((vm, Vcpus))
}

/// Has a vCPU exit, on a CPU that can, that for long lets no interrupt in: a
/// guest could else keep the host off a CPU, as by an exception that never
/// ends. KVM then goes on with it.
fn exit_without_event_windows(kvm: &Kvm, vm: &VmFd) -> Result<()> {
    if kvm.check_extension_raw(KVM_CAP_X86_NOTIFY_VMEXIT.into()) <= 0 {
        return Ok(());
    }
    // How long is in the upper half: the least, to which the CPU adds what
    // makes it safe.
    let mut cap = kvm_enable_cap {
        cap: KVM_CAP_X86_NOTIFY_VMEXIT,
        ..Default::default()
    };
    cap.args[0] = KVM_X86_NOTIFY_VMEXIT_ENABLED.into();
    vm.enable_cap(&cap)?;
    Ok(())
}

/// Has the PIT not make up for ticks the guest was late to take, which only
/// an OS that keeps time by counting them needs: to know when one is taken,
/// KVM would do without AVIC, AMD's virtual interrupt controller.
fn drop_missed_ticks(vm: &VmFd) -> io::Result<()> {
    let control = kvm_reinject_control::default();
    // SAFETY: the ioctl only reads the `kvm_reinject_control` given.
    if unsafe { ioctl_with_ref(vm, KVM_REINJECT_CONTROL(), &control) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Each vCPU's KVM ID is its APIC ID; vCPU 0, the boot CPU, starts at
/// `entry`.
pub(super) fn start(
    vm: &VmFd,
    _: &mut Vcpus,
    cpu: &Cpu,
    topology: Topology,
    entry: u64,
) -> Result<Vec<VcpuFd>> {
    let mut vcpus = Vec::new();
    for n in 0..topology.count() {
        let vcpu = vm.create_vcpu(topology.apic_id(n).into())?;
        let mut cpuid = cpu.cpuid.clone();
        cpuid::set_topology(&mut cpuid, topology, n)?;
        vcpu.set_cpuid2(&cpuid)?;
        enable_fast_strings(&vcpu)?;
        cache_memory(&vcpu)?;
        if n == 0 {
            boot::set_registers(&vcpu, &registers(entry))?;
        }
        vcpus.push(vcpu);
    }
    Ok(vcpus)
}

/// As firmware does: KVM starts with them off, and Linux on an Intel CPU then
/// copies and clears memory without them.
fn enable_fast_strings(vcpu: &VcpuFd) -> Result<()> {
    let mut msrs = Msrs::from_entries(&[kvm_msr_entry {
        index: IA32_MISC_ENABLE,
        ..Default::default()
    }])?;
    ensure!(
        vcpu.get_msrs(&mut msrs)? == 1,
        "KVM has no IA32_MISC_ENABLE"
    );
    msrs.as_mut_slice()[0].data |= FAST_STRINGS;
    ensure!(vcpu.set_msrs(&msrs)? == 1, "KVM keeps IA32_MISC_ENABLE");
    Ok(())
}

/// Has all memory be write-back but where the guest's page tables say, as
/// they do for devices. Until firmware enables the MTRRs, all is uncached
/// (Intel SDM volume 3, 14.11.2.1), which Linux goes by, and KVM did before
/// 6.11 for a VM with a device whose DMA may be incoherent.
fn cache_memory(vcpu: &VcpuFd) -> Result<()> {
    let msrs = Msrs::from_entries(&[kvm_msr_entry {
        index: IA32_MTRR_DEF_TYPE,
        data: MTRR_ENABLE | WRITE_BACK,
        ..Default::default()
    }])?;
    ensure!(vcpu.set_msrs(&msrs)? == 1, "KVM keeps IA32_MTRR_DEF_TYPE");
    Ok(())
}

pub(super) fn signal_msi(vm: &VmFd, addr: u64, data: u32) -> Result<()> {
    vm.signal_msi(kvm_msi {
        address_lo: addr as u32,
        address_hi: (addr >> 32) as u32,
        data,
        ..Default::default()
    })?;
    Ok(())
}

/// The GSI of interrupt `irq`.
pub(super) const fn gsi(irq: u32) -> u32 {
    irq
}

/// None are left to the VMM.
pub(super) fn devices(_: MsiSender) -> Vec<PlatformDevice> {
    Vec::new()
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "KVM has exits of every architecture"
)]
pub(super) fn handle(exit: VcpuExit<'_>, bus: &Bus) -> Result<Handled> {
    Ok(Handled::Exit(match exit {
        VcpuExit::IoIn(port, data) => Exit::Access(bus.read_port(port, data), Access::Read),
        VcpuExit::IoOut(port, data) => Exit::Access(bus.write_port(port, data), Access::Write),
        VcpuExit::Shutdown => Exit::Stop(StopReason::Reset),
        VcpuExit::Unsupported(KVM_EXIT_NOTIFY) => {
            bail!("a vCPU let no interrupt in for too long, and its state is lost")
        }
        exit => bail!("unhandled vCPU exit {exit:?}"),
    }))
}
