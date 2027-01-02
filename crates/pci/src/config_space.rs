//! Configuration space, and the capabilities in it.

use super::Access;
use pci_spec::{
    BAR_64, BRIDGE_CONTROL, BUS_NUMBERS, CAP_MSI, CAP_MSIX, CAP_PCIE, CAP_PTR, CLASS, CMD_MEM,
    COMMAND, EXT_CAPS, HEADER, ID, INTERRUPT, MEM_WINDOW, PREF_BASE_HI, PREF_LIMIT_HI, PREF_WINDOW,
    STATUS_CAP_LIST, SUBSYSTEM, msi, msix, pcie,
};
use std::fmt;

const DWS: usize = 1024;

const CMD_RW: u32 = 0x0546;

/// Device/Port Type in the PCI Express Capabilities Register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum PortType {
    /// An endpoint below a port.
    Endpoint = 0,
    /// A Root Port.
    RootPort = 4,
    /// A switch's Upstream Port.
    Upstream = 5,
    /// A switch's Downstream Port.
    Downstream = 6,
    /// An endpoint on a root bus.
    Integrated = 9,
}

/// What a function says it is.
#[derive(Clone, Copy, Debug)]
pub struct PciId {
    /// Vendor ID.
    pub vendor: u16,
    /// Device ID.
    pub device: u16,
    /// Class code: base class, subclass and programming interface.
    pub class: u32,
    /// Revision ID.
    pub revision: u8,
}

/// Configuration space as software sees it: each DW's value and its value
/// after reset, the bits software may write, and the bits it clears by
/// writing 1.
pub struct ConfigSpace {
    value: Box<[u32; DWS]>,
    reset: Box<[u32; DWS]>,
    rw: Box<[u32; DWS]>,
    w1c: Box<[u32; DWS]>,
    last_cap: Option<u16>,
    next_cap: u16,
    last_ext: Option<u16>,
    next_ext: u16,
}

impl fmt::Debug for ConfigSpace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ConfigSpace({:08x})", self.value[0])
    }
}

/// The DW holding `data` at byte offset `off`, as a value and a mask of
/// the bytes it covers.
pub fn lanes(off: u16, data: &[u8]) -> (u32, u32) {
    let at = usize::from(off & 3);
    let mut b = [0; 4];
    b[at..at + data.len()].copy_from_slice(data);
    let mask = ((1_u64 << (8 * data.len())) - 1) << (8 * at);
    (u32::from_le_bytes(b), mask as u32)
}

/// Bytes `off..off + data.len()` of the DW `value`.
pub fn copy_lanes(value: u32, off: u16, data: &mut [u8]) {
    let at = usize::from(off & 3);
    data.copy_from_slice(&value.to_le_bytes()[at..at + data.len()]);
}

impl ConfigSpace {
    fn new(id: PciId, header_type: u32) -> Self {
        let mut c = Self {
            value: Box::new([0; DWS]),
            reset: Box::new([0; DWS]),
            rw: Box::new([0; DWS]),
            w1c: Box::new([0; DWS]),
            last_cap: None,
            next_cap: 0x40,
            last_ext: None,
            next_ext: EXT_CAPS,
        };
        c.reg(ID, u32::from(id.device) << 16 | u32::from(id.vendor), 0);
        c.reg(COMMAND, 0, CMD_RW);
        c.reg(CLASS, id.class << 8 | u32::from(id.revision), 0);
        c.reg(HEADER, header_type << 16, 0xff);
        c
    }

    /// A type 0 header.
    pub fn endpoint(id: PciId, subsystem_vendor: u16, subsystem: u16) -> Self {
        let mut c = Self::new(id, 0);
        let subsystem = u32::from(subsystem) << 16 | u32::from(subsystem_vendor);
        c.reg(SUBSYSTEM, subsystem, 0);
        c.reg(INTERRUPT, 0, 0xff);
        c
    }

    /// A type 1 header.
    pub fn bridge(id: PciId) -> Self {
        let mut c = Self::new(id, 1);
        c.reg(BUS_NUMBERS, 0, 0x00ff_ffff);
        c.reg(MEM_WINDOW, 0, 0xfff0_fff0);
        c.reg(PREF_WINDOW, 0x0001_0001, 0xfff0_fff0);
        c.reg(PREF_BASE_HI, 0, !0);
        c.reg(PREF_LIMIT_HI, 0, !0);
        c.reg(BRIDGE_CONTROL, 0, 0x0fff_00ff);
        c
    }

    /// Sets a DW-aligned register's value after reset, and which bits
    /// software may write.
    pub fn reg(&mut self, off: u16, value: u32, rw: u32) {
        let dw = usize::from(off / 4);
        self.value[dw] = value;
        self.reset[dw] = value;
        self.rw[dw] = rw;
    }

    fn set_bits(&mut self, off: u16, bits: u32) {
        let dw = usize::from(off / 4);
        self.value[dw] |= bits;
        self.reset[dw] |= bits;
    }

    fn set_rw(&mut self, off: u16, rw: u32) {
        self.rw[usize::from(off / 4)] = rw;
    }

    /// Has writing a one to a bit of `mask` clear it.
    pub fn w1c(&mut self, off: u16, mask: u32) {
        self.w1c[usize::from(off / 4)] = mask;
    }

    /// Gives each register its value after reset.
    pub fn reset(&mut self) {
        *self.value = *self.reset;
    }

    /// Reads bytes within one DW.
    pub fn read(&self, off: u16, data: &mut [u8]) {
        copy_lanes(self.u32(off), off, data);
    }

    /// Writes bytes within one DW, as software may.
    pub fn write(&mut self, off: u16, data: &[u8]) {
        let dw = usize::from(off / 4);
        if dw >= DWS {
            return;
        }
        let (value, mask) = lanes(off, data);
        let rw = self.rw[dw] & mask;
        let clear = self.w1c[dw] & mask & value;
        self.value[dw] = (self.value[dw] & !rw | value & rw) & !clear;
    }

    /// Reads or writes bytes within one DW, as software may.
    pub fn access(&mut self, off: u16, access: Access<'_>) {
        match access {
            Access::Read(data) => self.read(off, data),
            Access::Write(data) => self.write(off, data),
        }
    }

    /// The DW at `off`, rounded down.
    pub fn u32(&self, off: u16) -> u32 {
        self.value.get(usize::from(off / 4)).copied().unwrap_or(0)
    }

    /// Sets the DW at `off`, whatever software may write of it.
    pub fn set_u32(&mut self, off: u16, value: u32) {
        self.value[usize::from(off / 4)] = value;
    }

    /// Sets the bits of `mask` if `on`, or clears them.
    pub fn update(&mut self, off: u16, mask: u32, on: bool) {
        let v = self.u32(off);
        self.set_u32(off, if on { v | mask } else { v & !mask });
    }

    /// Adds a capability of `len` bytes, its header included; returns its
    /// offset.
    pub fn cap(&mut self, id: u8, len: u16) -> u16 {
        let off = self.next_cap;
        assert!(off + len <= EXT_CAPS, "standard capabilities overflow");
        self.reg(off, u32::from(id), 0);
        if let Some(prev) = self.last_cap {
            self.set_bits(prev, u32::from(off) << 8);
        } else {
            self.reg(CAP_PTR, u32::from(off), 0);
            self.set_bits(COMMAND, STATUS_CAP_LIST);
        }
        self.last_cap = Some(off);
        self.next_cap = off + len.next_multiple_of(4);
        off
    }

    /// Whether it has any extended capability.
    pub const fn has_ext_caps(&self) -> bool {
        self.last_ext.is_some()
    }

    /// Adds an extended capability of `len` bytes, its header included; returns
    /// its offset.
    pub fn ext_cap(&mut self, id: u16, version: u32, len: u16) -> u16 {
        let off = self.next_ext;
        self.reg(off, u32::from(id) | version << 16, 0);
        if let Some(prev) = self.last_ext {
            self.set_bits(prev, u32::from(off) << 20);
        }
        self.last_ext = Some(off);
        self.next_ext = off + len.next_multiple_of(4);
        off
    }

    /// A memory BAR register at `off` for `size` bytes, a power of two, with
    /// type bits `flags`; a 64-bit one takes the next register too.
    pub fn bar(&mut self, off: u16, size: u64, flags: u32) {
        let mask = !(size - 1);
        self.reg(off, flags, mask as u32 & !0xf);
        if flags & BAR_64 != 0 {
            self.reg(off + 4, 0, (mask >> 32) as u32);
        }
    }

    /// Where software put the BAR at `off`.
    pub fn bar_address(&self, off: u16) -> u64 {
        let lo = self.u32(off);
        let hi = if lo & BAR_64 != 0 {
            self.u32(off + 4)
        } else {
            0
        };
        u64::from(hi) << 32 | u64::from(lo & !0xf)
    }

    /// Whether the function answers memory requests.
    pub fn mem_enabled(&self) -> bool {
        self.u32(COMMAND) & CMD_MEM != 0
    }

    /// The offset into BAR `off`'s `size` bytes of an access at `addr`, if
    /// memory decode is on and the access falls within it.
    pub fn decode(&self, off: u16, size: u64, addr: u64, len: usize) -> Option<u64> {
        let base = self.bar_address(off);
        let at = addr.checked_sub(base)?;
        (self.mem_enabled() && base != 0 && at + len as u64 <= size).then_some(at)
    }

    /// The PCI Express Capability, version 2, with a hot-plug slot if
    /// `slot`, which starts powered off.
    pub fn pcie_cap(&mut self, kind: PortType, port: u8, slot: Option<u16>) -> u16 {
        use pcie::{
            ARI_FORWARDING, DEVCAP, DEVCAP2, DEVCTL, DEVCTL2, LEN, LINKCAP, LINKCAP2, LINKCTL,
            LINKCTL2, MPSS_512, ROOTCTL, SLOT_POWER_OFF, SLOTCAP, SLOTCTL,
        };
        let off = self.cap(CAP_PCIE, LEN);
        let downstream = matches!(kind, PortType::RootPort | PortType::Downstream);
        let caps = 2 | (kind as u32) << 4 | u32::from(slot.is_some()) << 8;
        self.set_bits(off, caps << 16);
        let bridge = downstream || kind == PortType::Upstream;
        let mpss = if bridge { MPSS_512 } else { 0 };
        self.reg(off + DEVCAP, 1 << 15 | mpss, 0);
        self.reg(off + DEVCTL, 0x2810, 0x7fff);
        self.w1c(off + DEVCTL, 0xf << 16);
        let reporting = if downstream {
            pcie::SURPRISE_DOWN_REPORTING | 1 << 20
        } else {
            0
        };
        let linkcap = u32::from(port) << 24 | reporting | 0x11;
        self.reg(off + LINKCAP, linkcap, 0);
        self.reg(off + LINKCTL, 0x0011 << 16 | 1 << 28, 0x0fdb);
        if let Some(n) = slot {
            // Attention Button, Power Controller, Attention and Power
            // Indicators, Hot-Plug Capable, No Command Completed Support.
            let slotcap = u32::from(n) << 19 | 1 << 18 | 0x5b;
            self.reg(off + SLOTCAP, slotcap, 0);
            self.reg(off + SLOTCTL, SLOT_POWER_OFF, 0x1fff);
            self.w1c(off + SLOTCTL, 0x011f << 16);
        }
        if kind == PortType::RootPort {
            self.reg(off + ROOTCTL, 0, 0x1f);
        }
        if downstream {
            self.reg(off + DEVCAP2, ARI_FORWARDING, 0);
            self.reg(off + DEVCTL2, 0, ARI_FORWARDING | 0x1f);
        }
        self.reg(off + LINKCAP2, 0x2, 0);
        self.reg(off + LINKCTL2, 0x1, 0xf);
        off
    }

    /// MSI, one 64-bit message, no per-vector masking.
    pub fn msi_cap(&mut self) -> u16 {
        let off = self.cap(CAP_MSI, 16);
        self.set_bits(off, msi::ADDR_64);
        self.set_rw(off, msi::ENABLE | 7 << msi::MME_SHIFT);
        self.reg(off + 4, 0, 0xffff_fffc);
        self.reg(off + 8, 0, !0);
        self.reg(off + 12, 0, 0xffff);
        off
    }

    /// The address and data the guest gave the MSI capability at `cap`; None
    /// if it is not enabled.
    pub fn msi_message(&self, cap: u16) -> Option<(u64, u32)> {
        if self.u32(cap) & msi::ENABLE == 0 {
            return None;
        }
        let addr = u64::from(self.u32(cap + 8)) << 32 | u64::from(self.u32(cap + 4));
        Some((addr, self.u32(cap + 12) & 0xffff))
    }

    /// MSI-X with the table and Pending Bit Array in BAR `bir`.
    pub fn msix_cap(&mut self, vectors: u16, bir: u32, table: u32, pba: u32) -> u16 {
        let off = self.cap(CAP_MSIX, msix::LEN);
        self.set_bits(off, u32::from(vectors - 1) << 16);
        self.set_rw(off, msix::ENABLE | msix::FUNCTION_MASK);
        self.reg(off + msix::TABLE, table | bir, 0);
        self.reg(off + msix::PBA, pba | bir, 0);
        off
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pci_spec::{BAR0, EXT_CAP_ARI, EXT_CAP_SRIOV};

    const ID: PciId = PciId {
        vendor: 0x1234,
        device: 0x5678,
        class: 0x0006_0400,
        revision: 1,
    };

    fn write(c: &mut ConfigSpace, off: u16, value: u32) {
        c.write(off, &value.to_le_bytes());
    }

    #[test]
    fn writes_respect_masks() {
        let mut c = ConfigSpace::bridge(ID);
        write(&mut c, BUS_NUMBERS, !0);
        assert_eq!(c.u32(BUS_NUMBERS), 0x00ff_ffff);
        write(&mut c, super::ID, 0);
        assert_eq!(c.u32(super::ID), 0x5678_1234);
        c.write(BUS_NUMBERS + 1, &[0x05]);
        assert_eq!(c.u32(BUS_NUMBERS), 0x00ff_05ff);
        let mut b = [0; 2];
        c.read(BUS_NUMBERS + 1, &mut b);
        assert_eq!(b, [0x05, 0xff]);
    }

    #[test]
    fn status_bits_clear_on_write_one() {
        let mut c = ConfigSpace::bridge(ID);
        let pcie = c.pcie_cap(PortType::Downstream, 0, Some(3));
        let slot = pcie + pcie::SLOTCTL;
        c.update(slot, 0x0108 << 16, true);
        write(&mut c, slot, 0x0008 << 16 | 0x20);
        assert_eq!(c.u32(slot), 0x0100 << 16 | 0x20);
    }

    #[test]
    fn reset_restores_what_construction_set() {
        let mut c = ConfigSpace::bridge(ID);
        let pcie = c.pcie_cap(PortType::RootPort, 0, Some(1));
        let slot = pcie + pcie::SLOTCTL;
        write(&mut c, slot, 0x20);
        write(&mut c, BUS_NUMBERS, 0x0002_0100);
        c.reset();
        assert_eq!(c.u32(slot), pcie::SLOT_POWER_OFF);
        assert_eq!(c.u32(BUS_NUMBERS), 0);
        assert_ne!(c.u32(COMMAND) & STATUS_CAP_LIST, 0);
    }

    #[test]
    fn capabilities_chain() {
        let mut c = ConfigSpace::endpoint(ID, 0, 0);
        let a = c.pcie_cap(PortType::Integrated, 0, None);
        let b = c.msi_cap();
        assert_eq!(c.u32(CAP_PTR), u32::from(a));
        assert_eq!(c.u32(a) >> 8 & 0xff, u32::from(b));
        assert_eq!(c.u32(b) >> 8 & 0xff, 0);
        assert_ne!(c.u32(COMMAND) & STATUS_CAP_LIST, 0);
        let ari = c.ext_cap(EXT_CAP_ARI, 1, 8);
        let sriov = c.ext_cap(EXT_CAP_SRIOV, 1, 0x40);
        assert_eq!(ari, EXT_CAPS);
        assert_eq!(c.u32(ari) >> 20, u32::from(sriov));
    }

    #[test]
    fn bars_size_and_decode() {
        let mut c = ConfigSpace::endpoint(ID, 0, 0);
        c.bar(BAR0, 0x4000, 0);
        c.bar(BAR0 + 8, 1 << 33, BAR_64 | 0b1000);
        write(&mut c, BAR0, !0);
        assert_eq!(c.u32(BAR0), 0xffff_c000);
        write(&mut c, BAR0 + 8, !0);
        write(&mut c, BAR0 + 12, !0);
        assert_eq!(c.u32(BAR0 + 8), 0x0000_000c);
        assert_eq!(c.u32(BAR0 + 12), 0xffff_fffe);
        write(&mut c, BAR0 + 8, 0);
        write(&mut c, BAR0 + 12, 0x10);
        assert_eq!(c.bar_address(BAR0 + 8), 0x10_0000_0000);

        write(&mut c, BAR0, 0xc000_0000);
        assert_eq!(c.decode(BAR0, 0x4000, 0xc000_0010, 4), None, "decode off");
        write(&mut c, COMMAND, CMD_MEM);
        assert_eq!(c.decode(BAR0, 0x4000, 0xc000_0010, 4), Some(0x10));
        assert_eq!(c.decode(BAR0, 0x4000, 0xc000_3ffe, 4), None);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;
    use pci_spec::BAR0;

    const ID: PciId = PciId {
        vendor: 0,
        device: 0,
        class: 0,
        revision: 0,
    };

    #[kani::proof]
    #[kani::unwind(6)]
    fn a_write_reaches_only_the_bytes_and_bits_it_may() {
        let mut c = ConfigSpace::endpoint(ID, 0, 0);
        let (before, rw, w1c) = (kani::any(), kani::any(), kani::any());
        c.reg(BAR0, before, rw);
        c.w1c(BAR0, w1c);

        let bytes: [u8; 4] = kani::any();
        let at: usize = kani::any_where(|n| *n < 4);
        let len = kani::any_where(|n| *n <= 4 - at);
        c.write(BAR0 + at as u16, &bytes[..len]);

        let after = c.u32(BAR0);
        let bit: usize = kani::any_where(|b| *b < 32);
        let of = |v: u32| v >> bit & 1 != 0;
        let written = (at..at + len)
            .contains(&(bit / 8))
            .then(|| bytes[bit / 8 - at] >> (bit % 8) & 1 != 0);
        let expected = match written {
            Some(true) if of(w1c) => false,
            Some(b) if of(rw) => b,
            _ => of(before),
        };
        assert_eq!(of(after), expected);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn a_bar_is_aligned_and_decodes_only_its_own_bytes() {
        let wide: bool = kani::any();
        let shift: u32 = kani::any_where(|s| (12..if wide { 64 } else { 32 }).contains(s));
        let size = 1_u64 << shift;
        let mut c = ConfigSpace::endpoint(ID, 0, 0);
        c.bar(BAR0, size, if wide { BAR_64 } else { 0 });
        c.write(BAR0, &kani::any::<[u8; 4]>());
        c.write(BAR0 + 4, &kani::any::<[u8; 4]>());
        c.write(COMMAND, &kani::any::<[u8; 2]>());

        let base = c.bar_address(BAR0);
        assert_eq!(base & (size - 1), 0);
        let addr: u64 = kani::any();
        let len: usize = kani::any_where(|n| (1..=4096).contains(n));
        let within =
            addr >= base && u128::from(addr) + len as u128 <= u128::from(base) + u128::from(size);
        let expected = (c.mem_enabled() && base != 0 && within).then(|| addr - base);
        assert_eq!(c.decode(BAR0, size, addr, len), expected);
    }
}
