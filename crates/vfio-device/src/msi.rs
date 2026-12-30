//! The MSI capability's state, and the messages it sends.

use pci::MsiSender;
use pci_spec::msi::{ADDR_64, ENABLE, MASKABLE, MME_SHIFT};

/// Message Control's Enable and Multiple Message Enable.
const SOFTWARE: u32 = ENABLE | 7 << MME_SHIFT;

/// MSI for a function whose interrupts arrive as vector numbers.
///
/// This end reads the capability and sends the messages. It keeps
/// software's Enable and Multiple Message Enable, which a function under
/// VFIO does not.
#[derive(Debug)]
pub(crate) struct Msi {
    cap: u16,
    /// The capability's first DW, its software-written bits as set.
    control: u32,
    addr: u64,
    data: u32,
    mask: u32,
    pending: u32,
    sender: MsiSender,
}

impl Msi {
    /// For the capability at `cap`.
    pub(crate) const fn new(cap: u16, sender: MsiSender) -> Self {
        Self {
            cap,
            control: 0,
            addr: 0,
            data: 0,
            mask: 0,
            pending: 0,
            sender,
        }
    }

    /// Whether a write to configuration space at `reg` is to the capability.
    pub(crate) const fn contains(&self, reg: u16) -> bool {
        reg >= self.cap && reg < self.cap + 24
    }

    /// The vectors software allocated, while enabled; otherwise 0.
    pub(crate) fn vectors(&self) -> u32 {
        if self.control & ENABLE == 0 {
            return 0;
        }
        1 << (self.control >> MME_SHIFT & 7).min(5)
    }

    /// The capability's first DW, `dw` as the function has it, with Enable
    /// and Multiple Message Enable as `set_control` last set them.
    pub(crate) const fn control(&self, dw: u32) -> u32 {
        dw & !SOFTWARE | self.control & SOFTWARE
    }

    /// Takes Enable and Multiple Message Enable from the capability's
    /// first DW, `dw`, as software wrote it.
    pub(crate) const fn set_control(&mut self, dw: u32) {
        self.control = self.control & !SOFTWARE | dw & SOFTWARE;
    }

    /// Reads the capability's other registers through `read` again.
    pub(crate) fn sync<F: FnMut(u16) -> u32>(&mut self, mut read: F) {
        self.control = self.control(read(self.cap));
        let lo = u64::from(read(self.cap + 4));
        let (addr, data, mask) = if self.control & ADDR_64 != 0 {
            (u64::from(read(self.cap + 8)) << 32 | lo, 12, 16)
        } else {
            (lo, 8, 12)
        };
        self.addr = addr;
        self.data = read(self.cap + data) & 0xffff;
        self.mask = if self.control & MASKABLE != 0 {
            read(self.cap + mask)
        } else {
            0
        };
        self.pending &= (1_u64 << self.vectors()).wrapping_sub(1) as u32;
        self.flush();
    }

    /// As a reset of the function leaves it: disabled, nothing masked or
    /// pending.
    pub(crate) const fn reset(&mut self) {
        self.control = 0;
        self.mask = 0;
        self.pending = 0;
    }

    /// Sends `vector`'s message, or holds it pending while masked.
    pub(crate) fn trigger(&mut self, vector: u32) {
        if vector < self.vectors() {
            self.pending |= 1 << vector;
            self.flush();
        }
    }

    fn flush(&mut self) {
        let ready = self.pending & !self.mask;
        for v in (0..self.vectors()).filter(|v| ready & 1 << v != 0) {
            self.pending &= !(1 << v);
            // Software leaves the low bits of the data for the vector number.
            self.sender.send(self.addr, self.data | v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pci::recording_msi_sender;

    const CAP: u16 = 0x48;

    /// A 64-bit maskable capability as VFIO has it, without Enable or
    /// Multiple Message Enable: Message Control, then each register.
    fn read(mask: u32) -> impl FnMut(u16) -> u32 {
        move |reg| match reg - CAP {
            0 => ADDR_64 | MASKABLE,
            4 => 0xfee0_0000,
            12 => 0x40,
            16 => mask,
            _ => 0,
        }
    }

    #[test]
    fn sends_each_allocated_vector() {
        let (sender, sent) = recording_msi_sender();
        let mut msi = Msi::new(CAP, sender);
        msi.trigger(0);
        msi.set_control(ENABLE | 2 << MME_SHIFT);
        msi.sync(read(0));
        assert_eq!(msi.vectors(), 4);
        assert_eq!(msi.control(ADDR_64), ADDR_64 | ENABLE | 2 << MME_SHIFT);
        msi.trigger(3);
        msi.trigger(4);
        assert_eq!(*sent.lock().unwrap(), [(0xfee0_0000, 0x43)]);
    }

    #[test]
    fn masked_vectors_pend_until_unmasked() {
        let (sender, sent) = recording_msi_sender();
        let mut msi = Msi::new(CAP, sender);
        msi.set_control(ENABLE | 1 << MME_SHIFT);
        msi.sync(read(0b10));
        msi.trigger(1);
        assert!(sent.lock().unwrap().is_empty());
        msi.sync(read(0));
        assert_eq!(*sent.lock().unwrap(), [(0xfee0_0000, 0x41)]);
    }

    #[test]
    fn disabled_sends_nothing() {
        let (sender, sent) = recording_msi_sender();
        let mut msi = Msi::new(CAP, sender);
        msi.sync(read(0));
        msi.trigger(0);
        assert_eq!(msi.vectors(), 0);
        assert!(sent.lock().unwrap().is_empty());
        assert!(msi.contains(CAP + 20) && !msi.contains(CAP + 24));
    }
}
