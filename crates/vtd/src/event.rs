use crate::registers::{IM, IP};
use pci::MsiSender;

/// An event interrupt, masked from reset.
#[derive(Debug, Default)]
pub(crate) struct Event {
    pub(crate) unmasked: bool,
    pub(crate) pending: bool,
    pub(crate) data: u32,
    pub(crate) addr: u64,
}

impl Event {
    pub(crate) const fn control(&self) -> u32 {
        let masked = if self.unmasked { 0 } else { IM };
        let pending = if self.pending { IP } else { 0 };
        masked | pending
    }

    pub(crate) fn set_control(&mut self, value: u32, msi_sender: &MsiSender) {
        self.unmasked = value & IM == 0;
        if self.unmasked && self.pending {
            self.pending = false;
            msi_sender.send(self.addr, self.data);
        }
    }

    pub(crate) fn raise(&mut self, msi_sender: &MsiSender) {
        if self.unmasked {
            msi_sender.send(self.addr, self.data);
        } else {
            self.pending = true;
        }
    }
}
