//! The serial port, ACPI's registers and PCI configuration are at I/O ports,
//! the rest is reached by MMIO.

use crate::device_manager::DeviceManager;
use crate::devices::mmio;
use crate::devices::serial::SerialDevice;
use crate::vcpu_exits::Device;
use anyhow::Result;
use std::ops::Range;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use vm_device::bus::{PioAddress, PioAddressOffset};
use vm_device::device_manager::IoManager;
use vm_device::resources::Resource;
use vm_device::{DeviceMmio, DevicePio, MutDevicePio};
use vmm_api::config::Vm;
use vmm_machine::x86_64::AcpiShutdownDevice;
use vmm_machine::x86_64::layout::{ACPI_SHUTDOWN, COM1, ECAM, MMIO32, PCI_CONFIG_IO, VTD};
use vmm_machine::{Exit, Vtd};
use vmm_pci::Access;

/// The exit's reason, in metrics, when a vCPU accesses the serial port.
pub(crate) const SERIAL_EXIT: &str = "io";

/// Whether an x86-64 guest can be as `vm` describes it.
#[expect(clippy::unnecessary_wraps, reason = "other architectures refuse some")]
pub(crate) const fn check(_vm: &Vm) -> Result<()> {
    Ok(())
}

pub(crate) fn register_serial(io: &mut IoManager, serial: Arc<Mutex<SerialDevice>>) -> Result<()> {
    Ok(io.register_pio_resources(serial, &[pio(&COM1)])?)
}

/// The registers by which the guest powers off, and resets.
pub(crate) fn register(io: &mut IoManager, exit: Sender<Result<Exit>>) -> Result<()> {
    let shutdown = Arc::new(Mutex::new(AcpiShutdownDevice::new(exit)));
    Ok(io.register_pio_resources(shutdown, &[pio(&ACPI_SHUTDOWN)])?)
}

/// Has `io` reach the PCI Express hierarchy and its VT-d remapping unit.
pub(crate) fn register_pci(
    io: &mut IoManager,
    device_manager: &Arc<DeviceManager>,
    mmio64: &Range<u64>,
) -> Result<()> {
    let pio_device: Arc<dyn DevicePio + Send + Sync> = Arc::<DeviceManager>::clone(device_manager);
    io.register_pio_resources(pio_device, &[pio(&PCI_CONFIG_IO)])?;
    let mmio_device: Arc<dyn DeviceMmio + Send + Sync> =
        Arc::<DeviceManager>::clone(device_manager);
    io.register_mmio_resources(mmio_device, &[mmio(&ECAM), mmio(&MMIO32), mmio(mmio64)])?;
    if let Some(unit) = device_manager.remapping_unit() {
        io.register_mmio_resources(Arc::new(Vtd(unit)), &[mmio(&VTD)])?;
    }
    Ok(())
}

/// What a device took an access to port `port` as.
pub(crate) fn device_at_port(port: u16) -> Device {
    match port {
        p if COM1.contains(&p) => Device::Serial,
        p if PCI_CONFIG_IO.contains(&p) => Device::ConfigIo,
        p if ACPI_SHUTDOWN.contains(&p) => Device::AcpiShutdown,
        _ => Device::NoIo,
    }
}

/// What a device took an access to `addr` as.
pub(crate) fn device_at_address(addr: u64) -> Device {
    match addr {
        a if ECAM.contains(&a) => Device::Ecam,
        a if VTD.contains(&a) => Device::Vtd,
        _ => Device::PciMemory,
    }
}

impl DevicePio for DeviceManager {
    fn pio_read(&self, base: PioAddress, offset: PioAddressOffset, data: &mut [u8]) {
        let port = base.0 + offset;
        self.access(false, |root| root.pio(port, Access::Read(data)));
    }

    fn pio_write(&self, base: PioAddress, offset: PioAddressOffset, data: &[u8]) {
        let port = base.0 + offset;
        let config_write = port >= PCI_CONFIG_IO.start + 4;
        self.access(config_write, |root| root.pio(port, Access::Write(data)));
    }
}

impl MutDevicePio for SerialDevice {
    fn pio_read(&mut self, _base: PioAddress, offset: PioAddressOffset, data: &mut [u8]) {
        self.read(offset as u8, data);
    }

    fn pio_write(&mut self, _base: PioAddress, offset: PioAddressOffset, data: &[u8]) {
        self.write(offset as u8, data);
    }
}

const fn pio(ports: &Range<u16>) -> Resource {
    Resource::PioAddressRange {
        base: ports.start,
        size: ports.end - ports.start,
    }
}
