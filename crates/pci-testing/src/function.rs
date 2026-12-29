use crate::{BAR0, VF_BAR0};
use pci_spec::{
    BAR0 as BAR0_REG, CMD_BUS_MASTER, CMD_MEM, COMMAND, EXT_CAP_SRIOV, find_ext_cap, sriov,
};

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
