use crate::Vfio;
use crate::function::Function;
use log::debug;
use pci::dma::{BarMemory, Requester};
use pci::{Access, Bdf, ConfigRequest, MsiSender};
use pci_fabric::PciDevice;
use pci_spec as spec;
use pci_spec::sriov;
use std::io;
use std::sync::Arc;
use vm_memory::GuestMemoryMmap;

/// VF BARs are at least a page apart.
const VF_STRIDE: u64 = 4096;

/// A PF and the VFs it can enable: VF n is routing ID n + 1.
#[derive(Debug)]
pub struct VfioDevice {
    name: String,
    pf: Function,
    vfs: Vec<Function>,
    sriov: Option<u16>,
    active: usize,
}

impl VfioDevice {
    /// `name` is for the log. Fails if a function cannot reach all of `ram`.
    pub fn new(
        name: String,
        pf: Box<dyn Vfio>,
        vfs: Vec<Box<dyn Vfio>>,
        msi_sender: &MsiSender,
        ram: &GuestMemoryMmap,
    ) -> io::Result<Self> {
        let mut pf = Function::new(pf, false, msi_sender, ram)?;
        let vfs: Vec<_> = vfs
            .into_iter()
            .map(|d| Function::new(d, true, msi_sender, ram))
            .collect::<io::Result<_>>()?;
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
        Ok(Self {
            name,
            pf,
            vfs,
            sriov,
            active: 0,
        })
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
                debug!("{}: VF {n} off", self.name);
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

impl PciDevice for VfioDevice {
    fn config_request(&mut self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool {
        let ConfigRequest::Type0 { function: n, .. } = to else {
            return false;
        };
        let write = access.is_write();
        let Some(f) = self.function(n) else {
            return false;
        };
        f.config_request(off, access);
        if let Some(cap) = self.sriov
            && n == 0
            && write
            && (cap..cap + sriov::LEN).contains(&off)
        {
            self.sync_vfs(cap);
        }
        true
    }

    fn memory_request(&mut self, addr: u64, mut access: Access<'_>) -> bool {
        let vfs = &mut self.vfs[..self.active];
        self.pf.memory_request(addr, access.reborrow())
            || vfs
                .iter_mut()
                .any(|f| f.memory_request(addr, access.reborrow()))
    }

    fn reset(&mut self) {
        self.pf.reset();
        self.vfs.iter_mut().for_each(Function::reset);
        self.active = 0;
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

    fn bar_memory(&self, out: &mut Vec<BarMemory>) {
        self.pf.bar_memory(out);
        (self.vfs[..self.active].iter()).for_each(|vf| vf.bar_memory(out));
    }
}

#[cfg(test)]
mod tests;
