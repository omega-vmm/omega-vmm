//! ACPI's part for x86-64: the local APICs and IO-APIC, and the sleep and
//! reset registers at I/O ports.

use super::layout::{ACPI_SHUTDOWN, COM1, IOAPIC, LAPIC};
use super::power::{RESET_VALUE, S5};
use super::topology::Topology;
use crate::Topology as _;
use crate::acpi::{OEM, TABLE, bytes};
use acpi_tables::aml;
use acpi_tables::fadt::{FADTBuilder, Flags};
use acpi_tables::gas::{AccessSize, AddressSpace as Space, GAS};
use acpi_tables::madt::{
    EnabledStatus, IoApic, LocalInterruptController, MADT, ProcessorLocalApic,
};

const NO_VGA: u16 = 1 << 2;
const NO_CMOS_RTC: u16 = 1 << 5;

pub(super) fn fadt(fadt: &mut FADTBuilder) {
    *fadt = fadt.flag(Flags::ResetRegSup);
    fadt.iapc_boot_arch = (NO_VGA | NO_CMOS_RTC).into();
    let [sleep_control, sleep_status, reset] = [0, 1, 2].map(|n| ACPI_SHUTDOWN.start + n);
    fadt.sleep_control_reg = io_register(sleep_control);
    fadt.sleep_status_reg = io_register(sleep_status);
    fadt.reset_reg = io_register(reset);
    fadt.reset_value = RESET_VALUE;
}

fn io_register(port: u16) -> GAS {
    GAS::new(Space::SystemIo, 8, 0, AccessSize::ByteAccess, port.into())
}

/// The interrupt controllers.
pub(super) fn madt(topology: Topology) -> Vec<u8> {
    let mut madt = MADT::new(
        OEM,
        TABLE,
        1,
        LocalInterruptController::Address(LAPIC as u32),
    );
    for n in 0..topology.count() {
        let apic = topology.apic_id(n);
        madt.add_structure(ProcessorLocalApic::new(n, apic, EnabledStatus::Enabled));
    }
    madt.add_structure(IoApic::new(0, IOAPIC as u32, 0));
    bytes(&madt)
}

/// The SRAT's Processor Local APIC Affinity for vCPU `cpu`.
pub(super) fn cpu_affinity(topology: Topology, cpu: u8, domain: u32) -> Vec<u8> {
    const ENABLED: u32 = 1;
    let [d0, d1, d2, d3] = domain.to_le_bytes();
    let mut apic = vec![0, 16, d0, topology.apic_id(cpu)];
    apic.extend(ENABLED.to_le_bytes());
    apic.extend([0, d1, d2, d3]);
    apic.extend(0_u32.to_le_bytes());
    apic
}

/// The first host bridge's, for PCI configuration.
pub(super) fn host_bridge_ports() -> aml::IO {
    aml::IO::new(0xcf8, 0xcf8, 1, 8)
}

pub(super) fn serial_registers() -> aml::IO {
    aml::IO::new(COM1.start, COM1.start, 1, (COM1.end - COM1.start) as u8)
}

/// The soft-off state.
pub(super) fn soft_off() -> Vec<u8> {
    let s5 = S5;
    bytes(&aml::Name::new(
        "_S5_".into(),
        &aml::Package::new(vec![&s5, &s5]),
    ))
}
