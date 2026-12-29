//! KVM's part for arm64: the `GICv3`, with the `GICv2m` frame that turns
//! devices' messages into its SPIs, and CPUs that PSCI starts and stops.

use super::{Handled, Ran};
use crate::devices::mmio;
use anyhow::{Context, Result, anyhow, bail, ensure};
use kvm_bindings::{
    KVM_ARM_IRQ_TYPE_SHIFT, KVM_ARM_IRQ_TYPE_SPI, KVM_ARM_VCPU_HAS_EL2, KVM_ARM_VCPU_POWER_OFF,
    KVM_ARM_VCPU_PSCI_0_2, KVM_ARM_VCPU_PTRAUTH_ADDRESS, KVM_ARM_VCPU_PTRAUTH_GENERIC,
    KVM_ARM_VCPU_SVE, KVM_CAP_ARM_NISV_TO_USER, KVM_DEV_ARM_VGIC_CTRL_INIT,
    KVM_DEV_ARM_VGIC_GRP_ADDR, KVM_DEV_ARM_VGIC_GRP_CTRL, KVM_DEV_ARM_VGIC_GRP_NR_IRQS,
    KVM_EXIT_ARM_NISV, KVM_REG_ARM_CORE, KVM_REG_ARM64, KVM_REG_ARM64_SYSREG, KVM_REG_SIZE_U64,
    KVM_SYSTEM_EVENT_RESET, KVM_SYSTEM_EVENT_SHUTDOWN, KVM_VGIC_V3_ADDR_TYPE_DIST,
    KVM_VGIC_V3_ADDR_TYPE_REDIST, kvm_create_device, kvm_device_attr,
    kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3, kvm_enable_cap, kvm_vcpu_events, kvm_vcpu_init,
};
use kvm_ioctls::{Cap, DeviceFd, Kvm, VcpuExit, VcpuFd, VmFd};
use log::warn;
use std::mem;
use vm_device::DeviceMmio;
use vm_device::bus::{MmioAddress, MmioAddressOffset};
use vm_device::device_manager::IoManager;
pub(super) use vmm_machine::aarch64::Aarch64 as Arch;
use vmm_machine::aarch64::layout::{FDT, GICD, GICR, IRQS, MSI_FRAME, MSI_IRQS};
use vmm_machine::aarch64::{Conduit, Firmware, Topology};
use vmm_machine::{Exit, Topology as _};
use vmm_pci::Irq;

/// Linux 6.16's `KVM_CAP_ARM_EL2`, which `kvm_bindings` has not.
const KVM_CAP_ARM_EL2: libc::c_ulong = 240;
const FIRST_SPI: u32 = 32;

/// `KVM_SET_ONE_REG`'s X0 and PC, by their places in `struct kvm_regs`.
const X0: u64 = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE as u64;
const PC: u64 = X0 + 256 / 4;

/// Its `CLIDR_EL1`, which is op0 to op2 of 3, 1, 0, 0 and 1.
const CLIDR: u64 =
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM64_SYSREG as u64 | 3 << 14 | 1 << 11 | 1;

/// The `GICv2m` frame's registers.
const MSI_TYPER: u64 = 0x008;
const MSI_SETSPI_NS: u64 = 0x040;

/// What vCPUs have.
#[derive(Debug)]
pub(super) struct Cpu {
    /// Of `kvm_vcpu_init`, which the host's CPU and KVM allow.
    features: u32,
    ipa_bits: u32,
}

impl Cpu {
    /// With EL2 if `nested`. Without a say there is none: it costs a guest
    /// that has no use for it, and few hosts can give it.
    pub(super) fn new(kvm: &Kvm, nested: Option<bool>) -> Result<Self> {
        let mut features = 1 << KVM_ARM_VCPU_PSCI_0_2;
        if kvm.check_extension(Cap::ArmPtrAuthAddress)
            && kvm.check_extension(Cap::ArmPtrAuthGeneric)
        {
            features |= 1 << KVM_ARM_VCPU_PTRAUTH_ADDRESS | 1 << KVM_ARM_VCPU_PTRAUTH_GENERIC;
        }
        if kvm.check_extension(Cap::ArmSve) {
            features |= 1 << KVM_ARM_VCPU_SVE;
        }
        if nested == Some(true) {
            ensure!(
                kvm.check_extension_raw(KVM_CAP_ARM_EL2) > 0,
                "--nested on: the host's KVM or CPU has no nested virtualization, which \
                 takes Linux 6.16, kvm-arm.mode=nested and FEAT_NV2"
            );
            features |= 1 << KVM_ARM_VCPU_HAS_EL2;
        }
        // 40 where KVM cannot say.
        let ipa_bits = match kvm.get_host_ipa_limit() {
            0 => 40,
            bits => u32::try_from(bits)?,
        };
        Ok(Self { features, ipa_bits })
    }

    #[expect(clippy::unnecessary_wraps, reason = "other architectures can fail")]
    pub(super) const fn physical_address_bits(&self) -> Result<u32> {
        Ok(self.ipa_bits)
    }
}

pub(super) fn firmware(cpu: &Cpu, vcpus: &Vcpus) -> Firmware {
    let mut clidr = [0; 8];
    if let Some(Err(e)) = (vcpus.0.first()).map(|vcpu| vcpu.get_one_reg(CLIDR, &mut clidr)) {
        // It costs the guest its view of the caches, no more.
        warn!("CLIDR_EL1: {e}");
    }
    Firmware {
        conduit: if cpu.features & 1 << KVM_ARM_VCPU_HAS_EL2 == 0 {
            Conduit::Hvc
        } else {
            Conduit::Smc
        },
        unified_l1: unified_l1(u64::from_le_bytes(clidr)),
    }
}

/// Whether the first type of cache in `CLIDR_EL1` is 4, unified.
const fn unified_l1(clidr: u64) -> bool {
    clidr & 0b111 == 0b100
}

/// The vCPUs of a VM until it starts: its GIC is made for them, and takes
/// irqfds only then.
#[derive(Debug)]
pub(super) struct Vcpus(Vec<VcpuFd>);

/// A VM without memory.
pub(super) fn create(kvm: &Kvm, cpu: &Cpu, topology: Topology) -> Result<(VmFd, Vcpus)> {
    let vm = kvm.create_vm_with_ipa_size(cpu.ipa_bits)?;
    // An access KVM cannot decode is then the guest's error, not ours.
    vm.enable_cap(&kvm_enable_cap {
        cap: KVM_CAP_ARM_NISV_TO_USER,
        ..Default::default()
    })
    .context("KVM_CAP_ARM_NISV_TO_USER, which takes Linux 5.5")?;
    let mut init = kvm_vcpu_init::default();
    vm.get_preferred_target(&mut init)?;
    let vcpus = (0..topology.count())
        .map(|n| {
            // KVM makes its MPIDR of its ID, as `topology::mpidr` does.
            let vcpu = vm.create_vcpu(n.into())?;
            init.features[0] = cpu.features;
            if n != 0 {
                init.features[0] |= 1 << KVM_ARM_VCPU_POWER_OFF;
            }
            vcpu.vcpu_init(&init).context("KVM_ARM_VCPU_INIT")?;
            if cpu.features & 1 << KVM_ARM_VCPU_SVE != 0 {
                vcpu.vcpu_finalize(&KVM_ARM_VCPU_SVE.cast_signed())?;
            }
            Ok(vcpu)
        })
        .collect::<Result<_>>()?;
    create_gic(&vm)?;
    Ok((vm, Vcpus(vcpus)))
}

fn create_gic(vm: &VmFd) -> Result<()> {
    let mut device = kvm_create_device {
        type_: kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3,
        ..Default::default()
    };
    // KVM keeps it, its descriptor closed, for as long as the VM.
    let gic = vm.create_device(&mut device).map_err(|e| match e.errno() {
        libc::ENODEV => anyhow!("the host's interrupt controller is no GICv3, nor emulates one"),
        _ => anyhow!("creating the GIC: {e}"),
    })?;
    let set = |group, attr: u32, value: &u64| set_attr(&gic, group, attr, value);
    set(KVM_DEV_ARM_VGIC_GRP_NR_IRQS, 0, &u64::from(IRQS))?;
    let addresses = [
        (KVM_VGIC_V3_ADDR_TYPE_DIST, GICD.start),
        (KVM_VGIC_V3_ADDR_TYPE_REDIST, GICR.start),
    ];
    for (which, at) in addresses {
        set(KVM_DEV_ARM_VGIC_GRP_ADDR, which, &at)?;
    }
    set(KVM_DEV_ARM_VGIC_GRP_CTRL, KVM_DEV_ARM_VGIC_CTRL_INIT, &0)
}

/// Sets an attribute of a `value` of up to 64 bits, little-endian.
fn set_attr(device: &DeviceFd, group: u32, attr: u32, value: &u64) -> Result<()> {
    let attr = kvm_device_attr {
        flags: 0,
        group,
        attr: attr.into(),
        addr: std::ptr::from_ref(value) as u64,
    };
    device
        .set_device_attr(&attr)
        .with_context(|| format!("the GIC's attribute {group}.{}", attr.attr))
}

/// The boot CPU, vCPU 0, starts at `entry`, the rest when it has PSCI start
/// them.
pub(super) fn start(
    _: &VmFd,
    vcpus: &mut Vcpus,
    _: &Cpu,
    _: Topology,
    entry: u64,
) -> Result<Vec<VcpuFd>> {
    let vcpus = mem::take(&mut vcpus.0);
    let boot = vcpus.first().context("a VM starts once")?;
    boot.set_one_reg(X0, &FDT.start.to_le_bytes())?;
    boot.set_one_reg(PC, &entry.to_le_bytes())?;
    Ok(vcpus)
}

/// A write to the `GICv2m` frame, as the GIC's own would have it: an edge of
/// the SPI in `data`.
pub(super) fn signal_msi(vm: &VmFd, addr: u64, data: u32) -> Result<()> {
    ensure!(
        addr == MSI_FRAME.start + MSI_SETSPI_NS && MSI_IRQS.contains(&data),
        "not of the GIC's MSI frame"
    );
    // The guest has the SPI edge triggered: no need to lower it.
    vm.set_irq_line(KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT | data, true)?;
    Ok(())
}

/// The GSI of interrupt `irq`: KVM routes GSI n to SPI n.
pub(super) const fn gsi(irq: u32) -> u32 {
    irq - FIRST_SPI
}

/// Has `io` reach what KVM leaves of the interrupt controller to the VMM.
pub(super) fn register(io: &mut IoManager, irq: Irq) -> Result<()> {
    Ok(io.register_mmio_resources(std::sync::Arc::new(MsiFrame(irq)), &[mmio(&MSI_FRAME)])?)
}

/// The `GICv2m` frame, for the guest's driver: devices' writes come as
/// messages.
struct MsiFrame(Irq);

impl DeviceMmio for MsiFrame {
    fn mmio_read(&self, _: MmioAddress, offset: MmioAddressOffset, data: &mut [u8]) {
        let value = match offset {
            MSI_TYPER => MSI_IRQS.start << 16 | (MSI_IRQS.end - MSI_IRQS.start),
            _ => 0,
        };
        data.fill(0);
        for (to, from) in data.iter_mut().zip(value.to_le_bytes()) {
            *to = from;
        }
    }

    fn mmio_write(&self, base: MmioAddress, offset: MmioAddressOffset, data: &[u8]) {
        if let (MSI_SETSPI_NS, Ok(data)) = (offset, data.try_into()) {
            self.0.msi(base.0 + offset, u32::from_le_bytes(data));
        }
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "KVM has exits of every architecture"
)]
pub(super) fn handle(exit: VcpuExit<'_>, _: &IoManager) -> Result<Handled> {
    Ok(match exit {
        VcpuExit::SystemEvent(KVM_SYSTEM_EVENT_SHUTDOWN, _) => {
            Handled::Ran(Ran::Stop(Exit::Shutdown))
        }
        VcpuExit::SystemEvent(KVM_SYSTEM_EVENT_RESET, _) => Handled::Ran(Ran::Stop(Exit::Reset)),
        VcpuExit::Unsupported(KVM_EXIT_ARM_NISV) => Handled::Inject(abort),
        exit => bail!("unhandled vCPU exit {exit:?}"),
    })
}

/// Has the instruction that exited take a synchronous external abort, as one
/// does that a device cannot answer.
fn abort(vcpu: &VcpuFd) -> Result<()> {
    let mut events = kvm_vcpu_events::default();
    events.exception.ext_dabt_pending = 1;
    vcpu.set_vcpu_events(&events).context("KVM_SET_VCPU_EVENTS")
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmm_machine::aarch64::layout::{COM1_IRQ, POWER_BUTTON_IRQ};
    use vmm_pci::recording_irq;

    // KVM takes this many interrupts, as vgic_set_common_attr has it with
    // VGIC_MAX_RESERVED, and ours are among them.
    const _: () = assert!(IRQS >= 64 && IRQS <= 1023 && IRQS.is_multiple_of(32));
    const _: () = assert!(FIRST_SPI <= COM1_IRQ && COM1_IRQ < POWER_BUTTON_IRQ);
    const _: () = assert!(POWER_BUTTON_IRQ < MSI_IRQS.start && MSI_IRQS.end <= IRQS);

    #[test]
    fn the_l1_kvm_makes_up() {
        assert_eq!(CLIDR, 0x6030_0000_0013_c801);
        assert!(unified_l1(0x0100_0004));
        // Of instructions alone, above a unified L2; and one of each.
        assert!(!unified_l1(0x0200_0021));
        assert!(!unified_l1(0x0920_0003));
    }

    #[test]
    fn the_msi_frame_says_which_are_msis() {
        let (irq, sent) = recording_irq();
        let frame = MsiFrame(irq);
        let base = MmioAddress(MSI_FRAME.start);
        let mut typer = [0; 4];
        frame.mmio_read(base, MSI_TYPER, &mut typer);
        assert_eq!(u32::from_le_bytes(typer), 0x40_03a0);
        frame.mmio_write(base, MSI_SETSPI_NS, &70_u32.to_le_bytes());
        frame.mmio_write(base, MSI_SETSPI_NS, &[70]);
        frame.mmio_write(base, MSI_TYPER, &70_u32.to_le_bytes());
        assert_eq!(*sent.lock().unwrap(), [(MSI_FRAME.start + 0x40, 70)]);
    }
}
