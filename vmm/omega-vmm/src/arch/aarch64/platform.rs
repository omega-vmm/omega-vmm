//! Where a vCPU reaches the platform's devices, all by MMIO.

use super::clock::Clock;
use super::layout::{CLOCK, ECAM, MMIO32, MSI_FRAME, SERIAL};
use crate::device_manager::DeviceManager;
use crate::devices::mmio;
use crate::devices::serial::SerialDevice;
use crate::hypervisor::Exit;
use crate::vcpu_exits::Device;
use anyhow::{Result, ensure};
use std::ops::Range;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use vm_device::bus::{MmioAddress, MmioAddressOffset};
use vm_device::device_manager::IoManager;
use vm_device::{DeviceMmio, MutDeviceMmio};
use vmm_api::config::{Iommu, Vm};

/// The exit's reason, in metrics, when a vCPU accesses the serial port.
pub(crate) const SERIAL_EXIT: &str = "mmio";

pub(super) const NO_VTD: &str = "--iommu intel is for x86-64 guests; use --iommu virtio";

/// Whether an arm64 guest can be as `vm` describes it.
pub(crate) fn check(vm: &Vm) -> Result<()> {
    ensure!(vm.iommu != Iommu::Intel, NO_VTD);
    Ok(())
}

pub(crate) fn register_serial(io: &mut IoManager, serial: Arc<Mutex<SerialDevice>>) -> Result<()> {
    Ok(io.register_mmio_resources(serial, &[mmio(&SERIAL)])?)
}

/// Has `io` reach the clock. The guest powers off and resets by PSCI, which
/// the hypervisor handles.
pub(crate) fn register(io: &mut IoManager, _: Sender<Result<Exit>>) -> Result<()> {
    Ok(io.register_mmio_resources(Arc::new(Clock), &[mmio(&CLOCK)])?)
}

/// Has `io` reach the PCI Express hierarchy.
pub(crate) fn register_pci(
    io: &mut IoManager,
    device_manager: &Arc<DeviceManager>,
    mmio64: &Range<u64>,
) -> Result<()> {
    let device: Arc<dyn DeviceMmio + Send + Sync> = Arc::<DeviceManager>::clone(device_manager);
    Ok(io.register_mmio_resources(device, &[mmio(&ECAM), mmio(&MMIO32), mmio(mmio64)])?)
}

/// What a device took an access to `addr` as.
pub(crate) fn device_at_address(addr: u64) -> Device {
    match addr {
        a if ECAM.contains(&a) => Device::Ecam,
        a if SERIAL.contains(&a) => Device::Serial,
        a if CLOCK.contains(&a) => Device::Clock,
        a if MSI_FRAME.contains(&a) => Device::MsiFrame,
        _ => Device::PciMemory,
    }
}

impl MutDeviceMmio for SerialDevice {
    fn mmio_read(&mut self, _: MmioAddress, offset: MmioAddressOffset, data: &mut [u8]) {
        self.read(offset as u8, data);
    }

    fn mmio_write(&mut self, _: MmioAddress, offset: MmioAddressOffset, data: &[u8]) {
        self.write(offset as u8, data);
    }
}
