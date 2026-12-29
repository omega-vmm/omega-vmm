//! x86-64: a PC without a BIOS.

mod acpi;
pub mod boot;
mod bzimage;
pub mod layout;
mod power;
mod topology;
mod vmlinux;

pub use topology::{Leaf, Topology};

use crate::{Arch, Linux, Map, OnPorts, PlatformDevice, Region, SerialDevice, StopReason};
use acpi_tables::fadt::FADTBuilder;
use anyhow::Result;
use power::AcpiShutdownDevice;
use std::ops::Range;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use vm_memory::GuestMemoryMmap;

/// The x86-64 architecture.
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
        pci_config_io: Some(layout::PCI_CONFIG_IO),
        serial_irq: layout::COM1_IRQ,
        power_button_irq: layout::POWER_BUTTON_IRQ,
    };

    type Topology = Topology;
    type Firmware = Firmware;

    fn ram(size: u64) -> Vec<Range<u64>> {
        layout::ram(size)
    }

    fn load(mem: &GuestMemoryMmap, linux: Linux<'_>, rsdp: u64) -> Result<u64> {
        boot::load(mem, linux, rsdp)
    }

    const SAY_COHERENT: bool = false;

    fn fadt(fadt: &mut FADTBuilder, Firmware: Firmware) {
        acpi::fadt(fadt);
    }

    fn tables(topology: Topology, _: Firmware) -> Vec<Vec<u8>> {
        vec![acpi::madt(topology)]
    }

    fn cpu_affinity(topology: Topology, cpu: u8, domain: u32) -> Vec<u8> {
        acpi::cpu_affinity(topology, cpu, domain)
    }

    /// The MADT has them.
    fn cpus(_: Topology) -> Vec<u8> {
        Vec::new()
    }

    fn serial(serial: Option<Arc<Mutex<SerialDevice>>>) -> Region {
        Region::Ports(layout::COM1, serial.map(|s| -> OnPorts { s }))
    }

    fn devices(exit: Sender<Result<StopReason>>) -> Vec<PlatformDevice> {
        let shutdown = Arc::new(Mutex::new(AcpiShutdownDevice::new(exit)));
        vec![PlatformDevice {
            name: "acpi_shutdown",
            at: Some(Region::Ports(layout::ACPI_SHUTDOWN, Some(shutdown))),
            irq: None,
            aml: Some(acpi::soft_off),
        }]
    }
}
