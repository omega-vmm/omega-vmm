//! x86-64: a PC without a BIOS.

mod acpi;
pub mod boot;
mod bzimage;
pub mod layout;
mod power;
mod topology;

pub use power::AcpiShutdownDevice;
pub use topology::{Leaf, Topology};

use crate::acpi::Platform;
use crate::{Arch, Map};
use acpi_tables::Aml;
use acpi_tables::fadt::FADTBuilder;
use anyhow::Result;
use std::ops::Range;
use vm_memory::GuestMemoryMmap;
use vmm_api::config::Vm;

#[derive(Clone, Copy, Debug)]
pub struct X86_64;

/// The hypervisor has nothing of its own for ACPI to say.
#[derive(Clone, Copy, Debug)]
pub struct Firmware;

impl Arch for X86_64 {
    const MAP: Map = Map {
        acpi: layout::ACPI,
        mmio32: layout::MMIO32,
        ecam: layout::ECAM,
        msi: layout::MSI,
        vtd: Some(layout::VTD),
        com1_irq: layout::COM1_IRQ,
        power_button_irq: layout::POWER_BUTTON_IRQ,
    };

    type Topology = Topology;
    type Firmware = Firmware;

    fn ram(size: u64) -> Vec<Range<u64>> {
        layout::ram(size)
    }

    fn load(mem: &GuestMemoryMmap, vm: &Vm, rsdp: u64) -> Result<u64> {
        boot::load(mem, vm, rsdp)
    }

    const SAY_COHERENT: bool = false;

    fn fadt(fadt: &mut FADTBuilder, _: &Platform<'_, Self>) {
        acpi::fadt(fadt);
    }

    fn tables(p: &Platform<'_, Self>) -> Vec<Vec<u8>> {
        vec![acpi::madt(p.topology)]
    }

    fn cpu_affinity(topology: Topology, cpu: u8, domain: u32) -> Vec<u8> {
        acpi::cpu_affinity(topology, cpu, domain)
    }

    fn host_bridge_ports() -> Option<Box<dyn Aml>> {
        Some(Box::new(acpi::host_bridge_ports()))
    }

    fn serial_registers() -> Box<dyn Aml> {
        Box::new(acpi::serial_registers())
    }

    fn devices(_: Topology) -> Vec<u8> {
        acpi::soft_off()
    }
}
