use crate::{BAR0, Function, MSI_WINDOW};
use pci_spec::{CAP_MSIX, find_cap, msix};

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
