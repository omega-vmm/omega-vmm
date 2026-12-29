//! KVM's part for x86-64: a PC's interrupt controllers and timers, CPUID,
//! and I/O ports.

#[path = "x86_64/boot.rs"]
mod boot;
#[path = "x86_64/cpuid.rs"]
mod cpuid;

use super::{Handled, Ran};
use crate::vcpu_exits::{Access, Device};
use anyhow::{Result, bail};
use kvm_bindings::{CpuId, KVM_PIT_SPEAKER_DUMMY, kvm_msi, kvm_pit_config};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use log::debug;
use vm_device::bus::PioAddress;
use vm_device::device_manager::{IoManager, PioManager};
pub(super) use vmm_machine::x86_64::X86_64 as Arch;
use vmm_machine::x86_64::boot::registers;
use vmm_machine::x86_64::{Firmware, Topology};
use vmm_machine::{Exit, Topology as _};
use vmm_pci::Irq;

const TSS_ADDRESS: usize = 0xfffb_d000;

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
    Ok((vm, Vcpus))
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
        if n == 0 {
            boot::set_registers(&vcpu, &registers(entry))?;
        }
        vcpus.push(vcpu);
    }
    Ok(vcpus)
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

/// All of its devices are KVM's own.
#[expect(clippy::unnecessary_wraps, reason = "other architectures can fail")]
pub(super) fn register(_: &mut IoManager, _: Irq) -> Result<()> {
    Ok(())
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "KVM has exits of every architecture"
)]
pub(super) fn handle(exit: VcpuExit<'_>, io: &IoManager) -> Result<Handled> {
    Ok(Handled::Ran(match exit {
        VcpuExit::IoIn(port, data) => {
            let claimed = io.pio_read(PioAddress(port), data).is_ok();
            if !claimed {
                data.fill(0xff);
            }
            Ran::Access(Device::at_port(port, claimed), Access::Read)
        }
        VcpuExit::IoOut(port, data) => {
            let claimed = io.pio_write(PioAddress(port), data).is_ok();
            if !claimed {
                debug!("unhandled out {port:#x} {data:x?}");
            }
            Ran::Access(Device::at_port(port, claimed), Access::Write)
        }
        VcpuExit::Shutdown => Ran::Stop(Exit::Reset),
        exit => bail!("unhandled vCPU exit {exit:?}"),
    }))
}
