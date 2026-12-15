//! Endpoints with VFIO's interface: served over vfio-user, or on this host
//! and bound to vfio-pci. The device keeps its own configuration space;
//! the VMM keeps the BARs, which the client must place, and sends the
//! device's MSI and MSI-X messages, since VFIO signals interrupts as
//! eventfds, so it keeps the MSI-X table too. There is no I/O space. A
//! vfio-user PF given VF sockets gets SR-IOV and ARI capabilities, and each
//! VF socket serves one VF.

mod function;
mod host;
mod user;

pub use host::Host;
pub use user::Client;

use function::Function;
use log::{debug, warn};
use pci_spec as spec;
use pci_spec::sriov;
use std::fmt;
use std::io;
use std::os::fd::BorrowedFd;
use std::sync::Arc;
use vfio_bindings::bindings::vfio::VFIO_PCI_CONFIG_REGION_INDEX as CONFIG;
use vm_memory::GuestMemoryMmap;
use vmm_api::config;
use vmm_pci::dma::Mapper;
use vmm_pci::dma::Requester;
use vmm_pci::{Access, Bdf, ConfigRequest, Irq, PciDevice};

/// VF BARs are at least a page apart.
const VF_STRIDE: u64 = 4096;

/// A VFIO device, over vfio-user or on this host, as a function needs it.
pub trait Vfio: Send + fmt::Debug {
    /// Size of region `index`; 0 if the device has none.
    fn region_size(&self, index: u32) -> u64;
    fn read(&mut self, index: u32, off: u64, data: &mut [u8]) -> io::Result<()>;
    fn write(&mut self, index: u32, off: u64, data: &[u8]) -> io::Result<()>;
    /// Signals interrupt `n` of `index`, MSI or MSI-X, on `fds[n]`; none
    /// to stop.
    fn set_irqs(&mut self, index: u32, fds: &[BorrowedFd<'_>]) -> io::Result<()>;
    fn reset(&mut self) -> io::Result<()>;
    /// Tells the device of each mapping its DMA may use.
    fn mapper(&self) -> Box<dyn Mapper>;

    /// The DW of configuration space at `reg`; all ones if it cannot be read.
    fn config_u32(&mut self, reg: u16) -> u32 {
        let mut b = [0; 4];
        match self.read(CONFIG, u64::from(reg), &mut b) {
            Ok(()) => u32::from_le_bytes(b),
            Err(e) => {
                warn!("config read at {reg:#x}: {e}");
                !0
            }
        }
    }

    fn config_write(&mut self, off: u16, data: &[u8]) {
        if let Err(e) = self.write(CONFIG, u64::from(off), data) {
            warn!("config write at {off:#x}: {e}");
        }
    }
}

/// A PF and the VFs it can enable: VF n is routing ID n + 1.
#[derive(Debug)]
pub struct VfioDevice {
    config: config::Device,
    pf: Function,
    vfs: Vec<Function>,
    sriov: Option<u16>,
    active: usize,
}

impl VfioDevice {
    pub fn new(
        config: config::Device,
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
                debug!("{}: VF {n} off", self.config);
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

    fn device_config(&self) -> Option<config::Device> {
        Some(self.config.clone())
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
