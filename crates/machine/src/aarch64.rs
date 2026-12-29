//! arm64: a server as Arm's Base Boot Requirements have it, described by
//! ACPI, but that Linux starts as if its EFI stub had run already.

mod acpi;
mod boot;
mod clock;
mod efi;
mod image;
pub mod layout;
mod msi_frame;
mod topology;

pub use acpi::{Conduit, Firmware};
pub use msi_frame::{MSI_DOORBELL, msi_frame};
pub use topology::{Topology, mpidr};

use crate::{Arch, Linux, Map, OnMmio, PlatformDevice, Region, SerialDevice, StopReason};
use acpi_tables::fadt::FADTBuilder;
use anyhow::Result;
use clock::Clock;
use std::ops::Range;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use vm_memory::GuestMemoryMmap;

/// The arm64 architecture.
#[derive(Clone, Copy, Debug)]
pub struct Aarch64;

impl Arch for Aarch64 {
    const MAP: Map = Map {
        acpi: layout::ACPI,
        mmio32: layout::MMIO32,
        ecam: layout::ECAM,
        msi: layout::MSI,
        vtd: None,
        pci_config_io: None,
        serial_irq: layout::COM1_IRQ,
        power_button_irq: layout::POWER_BUTTON_IRQ,
    };

    type Topology = Topology;
    type Firmware = Firmware;

    fn ram(size: u64) -> Vec<Range<u64>> {
        layout::ram(size)
    }

    /// The boot CPU enters it with `layout::FDT.start` in X0.
    fn load(mem: &GuestMemoryMmap, linux: Linux<'_>, rsdp: u64) -> Result<u64> {
        boot::load(mem, linux, rsdp)
    }

    const SAY_COHERENT: bool = true;

    fn fadt(fadt: &mut FADTBuilder, firmware: Firmware) {
        acpi::fadt(fadt, firmware);
    }

    fn tables(topology: Topology, firmware: Firmware) -> Vec<Vec<u8>> {
        acpi::tables(topology, firmware)
    }

    fn cpu_affinity(_: Topology, cpu: u8, domain: u32) -> Vec<u8> {
        acpi::cpu_affinity(cpu, domain)
    }

    fn cpus(topology: Topology) -> Vec<u8> {
        acpi::sockets(topology)
    }

    fn serial(serial: Option<Arc<Mutex<SerialDevice>>>) -> Region {
        Region::Mmio(layout::SERIAL, serial.map(|s| -> OnMmio { s }))
    }

    /// The guest powers off and resets by PSCI, which the hypervisor handles.
    fn devices(_: Sender<Result<StopReason>>) -> Vec<PlatformDevice> {
        vec![PlatformDevice {
            name: "clock",
            at: Some(Region::Mmio(layout::CLOCK, Some(Arc::new(Clock)))),
            // EFI's memory map has it.
            irq: None,
            aml: None,
        }]
    }
}
