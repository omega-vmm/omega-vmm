//! arm64: a server as Arm's Base Boot Requirements have it, described by
//! ACPI, but that Linux starts as if its EFI stub had run already.

mod acpi;
mod boot;
mod clock;
mod efi;
mod image;
pub mod layout;
mod topology;

pub use acpi::{Conduit, Firmware};
pub use clock::Clock;
pub use topology::{Topology, mpidr};

use crate::acpi::Platform;
use crate::{Arch, Map};
use acpi_tables::Aml;
use acpi_tables::fadt::FADTBuilder;
use anyhow::Result;
use std::ops::Range;
use vm_memory::GuestMemoryMmap;
use vmm_api::config::Vm;

#[derive(Clone, Copy, Debug)]
pub struct Aarch64;

impl Arch for Aarch64 {
    const MAP: Map = Map {
        acpi: layout::ACPI,
        mmio32: layout::MMIO32,
        ecam: layout::ECAM,
        msi: layout::MSI,
        vtd: None,
        com1_irq: layout::COM1_IRQ,
        power_button_irq: layout::POWER_BUTTON_IRQ,
    };

    type Topology = Topology;
    type Firmware = Firmware;

    fn ram(size: u64) -> Vec<Range<u64>> {
        layout::ram(size)
    }

    /// The boot CPU enters it with `layout::FDT.start` in X0.
    fn load(mem: &GuestMemoryMmap, vm: &Vm, rsdp: u64) -> Result<u64> {
        boot::load(mem, vm, rsdp)
    }

    const SAY_COHERENT: bool = true;

    fn fadt(fadt: &mut FADTBuilder, p: &Platform<'_, Self>) {
        acpi::fadt(fadt, p.firmware);
    }

    fn tables(p: &Platform<'_, Self>) -> Vec<Vec<u8>> {
        acpi::tables(p.topology, p.firmware)
    }

    fn cpu_affinity(_: Topology, cpu: u8, domain: u32) -> Vec<u8> {
        acpi::cpu_affinity(cpu, domain)
    }

    /// PCI configuration is by ECAM alone.
    fn host_bridge_ports() -> Option<Box<dyn Aml>> {
        None
    }

    fn serial_registers() -> Box<dyn Aml> {
        Box::new(acpi::serial_registers())
    }

    fn devices(topology: Topology) -> Vec<u8> {
        acpi::sockets(topology)
    }
}
