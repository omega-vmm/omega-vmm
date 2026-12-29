use std::sync::Arc;
use vm_device::DeviceMmio;
use vm_device::bus::{MmioAddress, MmioAddressOffset};
use vmm_vtd::RemappingUnit;

/// The registers of a VT-d remapping unit.
#[derive(Debug)]
pub(crate) struct Vtd(pub Arc<RemappingUnit>);

impl DeviceMmio for Vtd {
    fn mmio_read(&self, _: MmioAddress, offset: MmioAddressOffset, data: &mut [u8]) {
        self.0.read(offset, data);
    }

    fn mmio_write(&self, _: MmioAddress, offset: MmioAddressOffset, data: &[u8]) {
        self.0.write(offset, data);
    }
}
