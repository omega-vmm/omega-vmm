use crate::hypervisor::Exit;
use std::sync::mpsc::Sender;
use vm_device::MutDevicePio;
use vm_device::bus::{PioAddress, PioAddressOffset};

/// The `SLP_TYPx` of S5, soft off.
pub(crate) const S5: u8 = 5;
pub(crate) const RESET_VALUE: u8 = 1;
const SLP_EN: u8 = 1 << 5;
const SLEEP_CONTROL: PioAddressOffset = 0;
const RESET: PioAddressOffset = 2;

/// The sleep control, sleep status and reset registers of hardware-reduced
/// ACPI: entering S5 powers the VM off.
#[derive(Debug)]
pub(crate) struct AcpiShutdownDevice {
    exit: Sender<anyhow::Result<Exit>>,
}

impl AcpiShutdownDevice {
    pub(crate) const fn new(exit: Sender<anyhow::Result<Exit>>) -> Self {
        Self { exit }
    }
}

impl MutDevicePio for AcpiShutdownDevice {
    fn pio_read(&mut self, _base: PioAddress, _offset: PioAddressOffset, data: &mut [u8]) {
        data.fill(0);
    }

    fn pio_write(&mut self, _base: PioAddress, offset: PioAddressOffset, data: &[u8]) {
        let exit = match (offset, data) {
            (SLEEP_CONTROL, &[v]) if v & SLP_EN != 0 && v >> 2 & 7 == S5 => Exit::Shutdown,
            (RESET, &[RESET_VALUE]) => Exit::Reset,
            _ => return,
        };
        drop(self.exit.send(Ok(exit)));
    }
}
