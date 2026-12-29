//! The MSI-X capability's state: its table and Pending Bit Array, and the
//! messages it sends.

use crate::{Access, MsiSender};
use pci_spec::msix::{ENABLE, ENTRY, ENTRY_CONTROL, ENTRY_MASKED, FUNCTION_MASK};
use std::ops::Range;

/// Where a structure lives: an offset into a BAR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    /// The BAR, by its index.
    pub bar: usize,
    /// The offset into it.
    pub offset: u64,
}

impl Location {
    /// From an MSI-X Table or PBA Offset/BIR register.
    pub fn from_register(r: u32) -> Self {
        Self {
            bar: (r & 7) as usize,
            offset: u64::from(r & !7),
        }
    }

    fn within(self, bar: usize, off: u64, len: usize) -> Option<u64> {
        let at = off.checked_sub(self.offset)?;
        (bar == self.bar && at < len as u64).then_some(at)
    }
}

/// An MSI-X table and Pending Bit Array, kept by whoever sends the
/// function's messages.
#[derive(Debug)]
pub struct Msix {
    table: Vec<u8>,
    pending: Vec<bool>,
    at: (Location, Location),
    enabled: bool,
    masked: bool,
    sender: MsiSender,
}

impl Msix {
    /// `vectors` entries, the table and PBA where the capability puts
    /// them, sending messages to `sender`.
    pub fn new(vectors: u16, table: Location, pba: Location, sender: MsiSender) -> Self {
        let n = usize::from(vectors);
        let mut m = Self {
            table: vec![0; n * ENTRY],
            pending: vec![false; n],
            at: (table, pba),
            enabled: false,
            masked: false,
            sender,
        };
        m.reset();
        m
    }

    /// As a reset of the function leaves it: each entry masked, nothing
    /// pending, disabled.
    pub fn reset(&mut self) {
        self.table.fill(0);
        for entry in self.table.chunks_mut(ENTRY) {
            entry[ENTRY_CONTROL] = ENTRY_MASKED as u8;
        }
        self.pending.fill(false);
        self.enabled = false;
        self.masked = false;
    }

    /// The table's entries.
    pub const fn vectors(&self) -> usize {
        self.pending.len()
    }

    /// Takes an access at `off` in BAR `bar` if it is to the table or PBA.
    pub fn bar_access(&mut self, bar: usize, off: u64, access: Access<'_>) -> bool {
        let (table, pba) = self.at;
        if let Some(at) = table.within(bar, off, self.table.len()) {
            match access {
                Access::Read(data) => copy_out(&self.table, at, data),
                Access::Write(data) => self.table_write(at, data),
            }
            true
        } else if let Some(at) = pba.within(bar, off, self.pba().len()) {
            if let Access::Read(data) = access {
                copy_out(&self.pba(), at, data);
            }
            true
        } else {
            false
        }
    }

    fn table_write(&mut self, off: u64, data: &[u8]) {
        let Some(dst) = range(self.table.len(), off, data.len()) else {
            return;
        };
        let vectors = dst.start / ENTRY..dst.end.div_ceil(ENTRY);
        self.table[dst].copy_from_slice(data);
        vectors.for_each(|v| self.flush(v));
    }

    fn pba(&self) -> Vec<u8> {
        let mut pba = vec![0_u8; self.pending.len().div_ceil(64) * 8];
        for (v, _) in self.pending.iter().enumerate().filter(|(_, p)| **p) {
            pba[v / 8] |= 1 << (v % 8);
        }
        pba
    }

    /// The first DW of the MSI-X Capability, `dw` as the function has it,
    /// with Enable and Function Mask as `set_control` last set them.
    pub const fn control(&self, dw: u32) -> u32 {
        let enabled = if self.enabled { ENABLE } else { 0 };
        let masked = if self.masked { FUNCTION_MASK } else { 0 };
        dw & !(ENABLE | FUNCTION_MASK) | enabled | masked
    }

    /// From the first DW of the MSI-X Capability.
    pub fn set_control(&mut self, ctl: u32) {
        self.enabled = ctl & ENABLE != 0;
        self.masked = ctl & FUNCTION_MASK != 0;
        (0..self.vectors()).for_each(|v| self.flush(v));
    }

    /// Sends `vector`'s message, or holds it pending while masked.
    pub fn trigger(&mut self, vector: usize) {
        if vector < self.pending.len() {
            self.pending[vector] = true;
            self.flush(vector);
        }
    }

    fn flush(&mut self, v: usize) {
        if !self.pending[v] || !self.enabled || self.masked {
            return;
        }
        let e = &self.table[v * ENTRY..(v + 1) * ENTRY];
        if e[ENTRY_CONTROL] & ENTRY_MASKED as u8 != 0 {
            return;
        }
        let word = |i: usize| u32::from_le_bytes(e[i..i + 4].try_into().unwrap());
        let addr = u64::from(word(4)) << 32 | u64::from(word(0));
        self.pending[v] = false;
        self.sender.send(addr, word(8));
    }
}

fn range(len: usize, off: u64, n: usize) -> Option<Range<usize>> {
    let start = usize::try_from(off).ok()?;
    let end = start.checked_add(n)?;
    (end <= len).then_some(start..end)
}

fn copy_out(src: &[u8], off: u64, data: &mut [u8]) {
    match range(src.len(), off, data.len()) {
        Some(r) => data.copy_from_slice(&src[r]),
        None => data.fill(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Msis, recording_msi_sender};

    const TABLE: Location = Location {
        bar: 2,
        offset: 0x800,
    };
    const PBA: Location = Location {
        bar: 2,
        offset: 0xc00,
    };

    fn msix() -> (Msix, Msis) {
        let (sender, msis) = recording_msi_sender();
        (Msix::new(4, TABLE, PBA, sender), msis)
    }

    fn write(m: &mut Msix, off: u64, data: &[u8]) {
        assert!(m.bar_access(2, off, Access::Write(data)));
    }

    fn pba(m: &mut Msix) -> u8 {
        let mut b = [0_u8; 8];
        assert!(m.bar_access(2, 0xc00, Access::Read(&mut b)));
        b[0]
    }

    #[test]
    fn masked_vectors_pend_until_unmasked() {
        let (mut m, sent) = msix();
        m.set_control(ENABLE);
        write(&mut m, 0x810, &0xfee0_0000_u64.to_le_bytes());
        write(&mut m, 0x818, &0x41_u32.to_le_bytes());
        m.trigger(1);
        assert!(sent.lock().unwrap().is_empty());
        assert_eq!(pba(&mut m), 0b10);
        write(&mut m, 0x81c, &0_u32.to_le_bytes());
        assert_eq!(*sent.lock().unwrap(), [(0xfee0_0000, 0x41)]);
        assert_eq!(pba(&mut m), 0);
    }

    #[test]
    fn function_mask_holds_messages() {
        let (mut m, sent) = msix();
        write(&mut m, 0x80c, &0_u32.to_le_bytes());
        m.set_control(ENABLE | FUNCTION_MASK);
        assert_eq!(m.control(0x0003_0011), ENABLE | FUNCTION_MASK | 0x0003_0011);
        m.trigger(0);
        m.trigger(0);
        assert!(sent.lock().unwrap().is_empty());
        m.set_control(ENABLE);
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn other_bars_and_offsets_pass_through() {
        let (mut m, _) = msix();
        let mut b = [0; 4];
        assert!(!m.bar_access(0, 0x800, Access::Read(&mut b)));
        assert!(!m.bar_access(2, 0x7fc, Access::Read(&mut b)));
        assert!(!m.bar_access(2, 0xc08, Access::Read(&mut b)));
    }
}
