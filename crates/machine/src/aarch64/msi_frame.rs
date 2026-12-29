//! The GIC's `GICv2m` frame, which turns devices' messages into its SPIs,
//! for a hypervisor whose GIC has none.

use super::layout::{MSI_FRAME, MSI_IRQS};
use crate::device::{Device, Region};
use pci_fabric::Irq;
use std::sync::Arc;
use vm_device::DeviceMmio;
use vm_device::bus::{MmioAddress, MmioAddressOffset};

/// Its registers.
const MSI_TYPER: u64 = 0x008;
const MSI_SETSPI_NS: u64 = 0x040;

/// Where a device writes its messages, each the number of an SPI.
pub const MSI_DOORBELL: u64 = MSI_FRAME.start + MSI_SETSPI_NS;

/// The frame, whose messages `irq` delivers.
pub fn msi_frame(irq: Irq) -> Device {
    Device {
        name: "msi_frame",
        at: Some(Region::Mmio(MSI_FRAME, Some(Arc::new(MsiFrame(irq))))),
        // The MADT tells of it.
        irq: None,
        aml: None,
    }
}

/// The frame for the guest's driver: devices' writes come as messages.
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

#[cfg(test)]
mod tests {
    use super::*;
    use pci_fabric::recording_irq;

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
