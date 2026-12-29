//! The host's side of a PCI function under test: `Function`, what a test
//! drives one through; where the host puts BAR0, its RAM and MSIs; and
//! how it sets a function up.

#![deny(missing_docs)]

use pci_spec::{
    BAR0 as BAR0_REG, CAP_MSIX, CMD_BUS_MASTER, CMD_MEM, COMMAND, EXT_CAP_SRIOV, find_cap,
    find_ext_cap, msix, sriov,
};
use std::ops::Range;

/// One PCI function as a host sees it out of reset.
///
/// RAM is at `HOST` and nothing else is in memory; the function reaches
/// that RAM by DMA at `IOVA`. An access returns once the function has done
/// the work it starts.
pub trait Function {
    /// The configuration DW at `reg`.
    fn cfg_read(&mut self, reg: u16) -> u32;
    /// Writes the bytes of `data` that byte enables `be` select to the
    /// configuration DW at `reg`.
    fn cfg_write(&mut self, reg: u16, be: u8, data: u32);
    /// The memory DW at `addr`, its bytes in `be` read.
    fn mem_read(&mut self, addr: u64, be: u8) -> u32;
    /// Writes the bytes of `data` in `be` to the memory DW at `addr`.
    fn mem_write(&mut self, addr: u64, be: u8, data: u32);
    /// Fills `data` from host RAM at `addr`.
    fn ram_read(&mut self, addr: u64, data: &mut [u8]);
    /// Writes `data` to host RAM at `addr`.
    fn ram_write(&mut self, addr: u64, data: &[u8]);
    /// The data of each MSI-X message sent since the last call.
    fn take_msis(&mut self) -> Vec<u32>;
}

/// The far end of a network device's wire.
pub trait Wire {
    /// Returns once the device has taken the frame or dropped it.
    fn arrive(&mut self, frame: &[u8]);
    /// The frames the device has sent since the last call.
    fn sent(&mut self) -> Vec<Vec<u8>>;
}

/// Where the host puts BAR0.
pub const BAR0: u64 = 0x8000_0000;
/// Where the host puts the VFs' BARs: VF n's at `n - 1` times BAR0's size
/// past it.
pub const VF_BAR0: u64 = 0x9000_0000;
/// The host's RAM.
pub const HOST: u64 = 0x1000_0000;
/// The size of the host's RAM.
pub const HOST_SIZE: u64 = 4 << 20;
/// The first address past the host's RAM, where DMA reaches nothing.
pub const NOWHERE: u64 = HOST + HOST_SIZE;
/// The host's page size.
pub const PAGE: u64 = 4096;
/// Where a write is an MSI, as on x86.
pub const MSI_WINDOW: Range<u64> = 0xfee0_0000..0xfef0_0000;

/// Where a function's DMA reaches host RAM: elsewhere than the driver has
/// it, as an IOMMU would put it, so a device that took the driver's
/// addresses for its own would miss.
pub const IOVA: u64 = 0x1_0000_0000;

/// Where the function reaches host address `addr`.
pub const fn iova(addr: u64) -> u64 {
    addr - HOST + IOVA
}

/// Puts BAR0 at `BAR0` and turns memory decoding on.
pub fn enable_bar0<F: Function>(f: &mut F) {
    f.cfg_write(BAR0_REG, 0xf, BAR0 as u32);
    f.cfg_write(COMMAND, 0x3, CMD_MEM);
}

/// `enable_bar0`, and bus mastering on.
pub fn enable_master<F: Function>(f: &mut F) {
    enable_bar0(f);
    f.cfg_write(COMMAND, 0x3, CMD_MEM | CMD_BUS_MASTER);
}

/// Enables `n` VFs with memory on; returns the SR-IOV capability.
pub fn enable_vfs<F: Function>(f: &mut F, n: u16) -> u16 {
    let cap = find_ext_cap(|reg| f.cfg_read(reg), EXT_CAP_SRIOV).expect("an SR-IOV capability");
    f.cfg_write(cap + sriov::VF_BAR0, 0xf, VF_BAR0 as u32);
    f.cfg_write(cap + sriov::NUM_VFS, 0x3, n.into());
    f.cfg_write(cap + sriov::CTRL, 0x1, sriov::VF_ENABLE | sriov::VF_MEM);
    cap
}

/// A function's MSI-X capability, and its table and Pending Bit Array,
/// which must be in BAR0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Msix {
    /// The capability's offset.
    pub cap: u16,
    /// Table Size, plus one.
    pub vectors: u32,
    /// The table's address.
    pub table: u64,
    /// The Pending Bit Array's address.
    pub pba: u64,
}

impl Msix {
    /// The MSI-X capability of `f`.
    pub fn of<F: Function>(f: &mut F) -> Self {
        let cap = find_cap(|reg| f.cfg_read(reg), CAP_MSIX).expect("an MSI-X capability");
        let in_bar0 = |v: u32| {
            assert_eq!(v & 7, 0, "MSI-X structures in BAR0");
            BAR0 + u64::from(v)
        };
        Self {
            cap,
            vectors: msix::table_size(f.cfg_read(cap)),
            table: in_bar0(f.cfg_read(cap + msix::TABLE)),
            pba: in_bar0(f.cfg_read(cap + msix::PBA)),
        }
    }

    /// Masks or unmasks vector `v`.
    pub fn mask<F: Function>(&self, f: &mut F, v: u32, masked: bool) {
        let control = self.table + (msix::ENTRY * v as usize + msix::ENTRY_CONTROL) as u64;
        f.mem_write(control, 0xf, u32::from(masked) * msix::ENTRY_MASKED);
    }

    /// Whether vector `v`'s Pending Bit is set.
    pub fn pending<F: Function>(&self, f: &mut F, v: u32) -> bool {
        let dw = f.mem_read(self.pba + 4 * u64::from(v / 32), 0xf);
        dw & 1 << (v % 32) != 0
    }

    /// Sets or clears MSI-X Enable.
    pub fn set_enabled<F: Function>(&self, f: &mut F, on: bool) {
        f.cfg_write(self.cap, 0x8, if on { msix::ENABLE } else { 0 });
    }
}

/// Entry `v` of the MSI-X table at `table` sends `data` to `addr`, unless
/// masked.
pub fn set_msix_entry<F: Function>(
    f: &mut F,
    table: u64,
    v: u32,
    addr: u64,
    data: u32,
    masked: bool,
) {
    let entry = table + msix::ENTRY as u64 * u64::from(v);
    f.mem_write(entry, 0xf, addr as u32);
    f.mem_write(entry + 4, 0xf, (addr >> 32) as u32);
    f.mem_write(entry + 8, 0xf, data);
    f.mem_write(
        entry + msix::ENTRY_CONTROL as u64,
        0xf,
        u32::from(masked) * msix::ENTRY_MASKED,
    );
}

/// Turns MSI-X on, vector n sending data n to the MSI window.
pub fn enable_msix<F: Function>(f: &mut F) -> Msix {
    let m = Msix::of(f);
    for v in 0..m.vectors {
        set_msix_entry(f, m.table, v, MSI_WINDOW.start, v, false);
    }
    m.set_enabled(f, true);
    m
}

/// `len` bytes of xorshift64 from `seed`, so data written by one test
/// differs from another's.
pub fn pattern(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}
