//! Endpoints served over vfio-user. The device keeps its own configuration
//! space; the VMM keeps the BARs, which the client must place, and the
//! MSI-X table, since vfio-user signals interrupts as eventfds. A PF given
//! VF sockets gets SR-IOV and ARI capabilities, and each VF socket serves
//! one VF.

mod client;
mod function;
mod irqs;

pub use client::{Client, Vfio};

use function::Function;
use log::debug;
use omega_vmm_api::config::{self, VfioUser};
use pcie_spec as spec;
use pcie_spec::sriov;
use std::sync::Arc;
use vm_memory::GuestMemoryMmap;
use vmm_pci::dma::Requester;
use vmm_pci::{Access, Bdf, Cfg, Device, Irq};

/// VF BARs are at least a page apart.
const VF_STRIDE: u64 = 4096;

/// A vfio-user PF and the VFs it can enable: VF n is routing ID n + 1.
#[derive(Debug)]
pub struct VfioDevice {
    config: VfioUser,
    pf: Function,
    vfs: Vec<Function>,
    sriov: Option<u16>,
    active: usize,
}

impl VfioDevice {
    pub fn new(
        config: VfioUser,
        pf: Box<dyn Vfio>,
        vfs: Vec<Box<dyn Vfio>>,
        irq: &Irq,
        ram: &GuestMemoryMmap,
    ) -> Self {
        let mut pf = Function::new(pf, false, irq, ram);
        let vfs: Vec<_> = vfs
            .into_iter()
            .map(|d| Function::new(d, true, irq, ram))
            .collect();
        let sriov = vfs.first().map(|vf| {
            let s = &mut pf.shadow;
            s.ext_cap(spec::EXT_CAP_ARI, 1, 8);
            let cap = s.ext_cap(spec::EXT_CAP_SRIOV, 1, sriov::LEN);
            let n = vfs.len() as u32;
            s.reg(cap + sriov::CTRL, 0, 0x1f);
            s.reg(cap + sriov::VFS, n << 16 | n, 0);
            s.reg(cap + sriov::NUM_VFS, 0, 0xffff);
            s.reg(cap + sriov::ROUTING, 1 << 16 | 1, 0);
            s.reg(
                cap + sriov::VF_DEVICE,
                vf.shadow.u32(spec::ID) & 0xffff_0000,
                0,
            );
            s.reg(cap + sriov::PAGE_SIZES, 1, 0);
            s.reg(cap + sriov::PAGE_SIZE, 1, 1);
            for (i, b) in vf.bars.iter().enumerate().filter(|(_, b)| b.size != 0) {
                let off = cap + sriov::VF_BAR0 + 4 * i as u16;
                s.bar(off, b.size.max(VF_STRIDE), b.flags);
            }
            cap
        });
        Self {
            config,
            pf,
            vfs,
            sriov,
            active: 0,
        }
    }

    /// Starts and stops VFs, and places their BARs, as the PF's SR-IOV
    /// capability `cap` now says.
    fn sync_vfs(&mut self, cap: u16) {
        let s = &self.pf.shadow;
        let ctrl = s.u32(cap + sriov::CTRL);
        let num = (s.u32(cap + sriov::NUM_VFS) & 0xffff) as usize;
        let active = if ctrl & sriov::VF_ENABLE != 0 {
            num.min(self.vfs.len())
        } else {
            0
        };
        let decode = ctrl & sriov::VF_MEM != 0;
        let bases: [u64; 6] =
            std::array::from_fn(|i| s.bar_address(cap + sriov::VF_BAR0 + 4 * i as u16));
        for (n, vf) in self.vfs.iter_mut().enumerate() {
            if n >= active && n < self.active {
                debug!("{}: VF {n} off", self.config.socket.display());
                vf.reset();
            }
            let at = std::array::from_fn(|i| {
                let stride = vf.bars[i].size.max(VF_STRIDE);
                bases[i] + n as u64 * stride
            });
            vf.place_vf(n < active, decode, at);
        }
        self.active = active;
    }

    fn function(&mut self, n: u8) -> Option<&mut Function> {
        match usize::from(n) {
            0 => Some(&mut self.pf),
            n if n <= self.active => self.vfs.get_mut(n - 1),
            _ => None,
        }
    }
}

impl Device for VfioDevice {
    fn cfg(&mut self, to: Cfg, off: u16, access: Access<'_>) -> bool {
        let Cfg::Type0 { function: n } = to else {
            return false;
        };
        let write = access.is_write();
        let Some(f) = self.function(n) else {
            return false;
        };
        f.cfg(off, access);
        if let Some(cap) = self.sriov
            && n == 0
            && write
            && (cap..cap + sriov::LEN).contains(&off)
        {
            self.sync_vfs(cap);
        }
        true
    }

    fn mem(&mut self, addr: u64, mut access: Access<'_>) -> bool {
        let vfs = &mut self.vfs[..self.active];
        self.pf.mem(addr, access.reborrow())
            || vfs.iter_mut().any(|f| f.mem(addr, access.reborrow()))
    }

    fn reset(&mut self) {
        self.pf.reset();
        self.vfs.iter_mut().for_each(Function::reset);
        self.active = 0;
    }

    fn config(&self) -> Option<config::Device> {
        Some(config::Device::VfioUser(self.config.clone()))
    }

    /// VF n is at the PF's Routing ID plus the SR-IOV capability's First
    /// VF Offset, 1, plus n times its VF Stride, 1.
    fn requesters(&self, at: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        out.push((at, Arc::clone(&self.pf.dma)));
        for (n, vf) in self.vfs[..self.active].iter().enumerate() {
            let id = at.id().wrapping_add(1 + n as u16);
            out.push((Bdf::from_id(id), Arc::clone(&vf.dma)));
        }
    }
}

#[cfg(test)]
mod tests;
