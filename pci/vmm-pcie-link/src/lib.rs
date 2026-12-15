//! Endpoints at the far end of a TLP link. Configuration and memory
//! requests go down it as a root port sends them, a DW at a time; the
//! device keeps its own BARs, MSI-X tables and SR-IOV capability, and its
//! DMA and MSIs come back up it. Each function's DMA is translated by its
//! Requester ID: the PF's, and those of the VFs the PF has enabled. Over a
//! Unix socket each function's IOMMU mappings also go down the link, for a
//! device that reaches guest memory directly.

use anyhow::Context;
use log::warn;
use pci_spec::{self as spec, sriov};
use pcie_link::tlp::{self, Completion, CplStatus, Request};
use pcie_link::{DownstreamPort, Host, Map, Unmap};
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::ops::RangeInclusive;
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap, Permissions};
use vmm_api::config::{self, Tlp};
use vmm_pci::dma::{self, Mapper, Mapping, Requester};
use vmm_pci::{Access, Bdf, ConfigRequest, Irq, PciDevice};

/// How long a device that is still starting has to listen.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct TlpDevice {
    config: Tlp,
    link: Arc<DownstreamPort>,
    ram: GuestMemoryMmap,
    functions: Arc<Functions>,
}

/// Guest memory as each function reaches it, by function number: the
/// device is device 0 on its bus, so that is the Requester ID's low byte.
#[derive(Debug)]
struct Functions(RwLock<BTreeMap<u8, dma::Memory>>);

/// What the device's requests reach: guest memory through the requester's
/// IOMMU mappings, and the MSI window.
struct Upward {
    functions: Arc<Functions>,
    irq: Irq,
    msi: RangeInclusive<u64>,
}

impl Upward {
    fn memory(&self, requester: Bdf) -> Option<dma::Memory> {
        let functions = self.functions.0.read().unwrap();
        let mem = functions.get(&requester.devfn).cloned();
        if mem.is_none() {
            warn!("DMA from {requester}, which is not a function");
        }
        mem
    }
}

impl Host for Upward {
    fn read(&mut self, requester: Bdf, addr: u64, data: &mut [u8]) -> bool {
        let mem = self.memory(requester);
        mem.is_some_and(|m| m.read_slice(data, GuestAddress(addr)).is_ok())
    }

    fn write(&mut self, requester: Bdf, addr: u64, data: &[u8]) {
        if let Some(mem) = self.memory(requester)
            && let Err(e) = mem.write_slice(data, GuestAddress(addr))
        {
            warn!("DMA write of {} bytes at {addr:#x}: {e}", data.len());
        }
    }

    fn is_msi(&self, addr: u64) -> bool {
        self.msi.contains(&addr)
    }

    fn msi(&mut self, addr: u64, data: u32) {
        self.irq.msi(addr, data);
    }
}

/// Tells the device each mapping one of its functions reaches directly.
#[derive(Debug)]
struct LinkMapper {
    link: Weak<DownstreamPort>,
    function: u8,
}

impl LinkMapper {
    fn link(&self) -> io::Result<Arc<DownstreamPort>> {
        self.link
            .upgrade()
            .ok_or_else(|| io::ErrorKind::BrokenPipe.into())
    }
}

impl Mapper for LinkMapper {
    fn map(&mut self, m: &Mapping, file: &File, offset: u64) -> io::Result<()> {
        self.link()?.map(Map {
            function: self.function,
            iova: m.iova,
            len: m.len,
            read: matches!(m.perm, Permissions::Read | Permissions::ReadWrite),
            write: matches!(m.perm, Permissions::Write | Permissions::ReadWrite),
            memory: file.try_clone()?,
            offset,
        })
    }

    fn unmap(&mut self, iova: u64, len: u64) -> io::Result<()> {
        self.link()?.unmap(Unmap {
            function: self.function,
            iova,
            len,
        })
    }
}

impl TlpDevice {
    /// A write to `msi` is an interrupt.
    pub fn connect(
        config: Tlp,
        irq: Irq,
        ram: &GuestMemoryMmap,
        msi: RangeInclusive<u64>,
    ) -> anyhow::Result<Self> {
        let functions = Arc::new(Functions(RwLock::default()));
        let up = Upward {
            functions: Arc::clone(&functions),
            irq,
            msi,
        };
        let link = DownstreamPort::connect(&config.addr, CONNECT_TIMEOUT, up)
            .with_context(|| config.addr.to_string())?;
        let dev = Self {
            config,
            link: Arc::new(link),
            ram: ram.clone(),
            functions,
        };
        let pf = dev.memory(0);
        dev.functions.0.write().unwrap().insert(0, pf);
        Ok(dev)
    }

    /// Guest memory as `function` reaches it.
    fn memory(&self, function: u8) -> dma::Memory {
        if !self.link.shares_memory() {
            return dma::memory(&self.ram);
        }
        let mapper = LinkMapper {
            link: Arc::downgrade(&self.link),
            function,
        };
        dma::mapped_memory(&self.ram, Box::new(mapper))
    }

    /// Takes guest memory from the functions `keep` rejects. Their mappings
    /// go once the lock is free: the link's reader may need it to serve a
    /// request ahead of the device's answer.
    fn retain(&self, keep: impl Fn(u8) -> bool) {
        let gone: Vec<dma::Memory> = {
            let mut functions = self.functions.0.write().unwrap();
            let fs: Vec<u8> = functions.keys().copied().filter(|&f| !keep(f)).collect();
            fs.iter().filter_map(|f| functions.remove(f)).collect()
        };
        for mem in gone {
            mem.iommu().set([]);
        }
    }

    fn cfg_read(&self, bdf: Bdf, reg: u16) -> u32 {
        let cpl = self.request(Request::CfgRd { bdf, reg, be: 0xf });
        cpl.and_then(|c| c.data).unwrap_or(!0)
    }

    /// The function numbers of the VFs the PF on `bus` has enabled.
    fn vfs(&self, bus: u8) -> Vec<u8> {
        let pf = Bdf::new(bus, 0, 0);
        let read = |reg| self.cfg_read(pf, reg);
        let Some(cap) = spec::find_ext_cap(read, spec::EXT_CAP_SRIOV) else {
            return Vec::new();
        };
        if self.cfg_read(pf, cap + sriov::CTRL) & sriov::VF_ENABLE == 0 {
            return Vec::new();
        }
        let total = self.cfg_read(pf, cap + sriov::VFS) >> 16;
        let num = self.cfg_read(pf, cap + sriov::NUM_VFS) & 0xffff;
        let routing = self.cfg_read(pf, cap + sriov::ROUTING);
        let (offset, stride) = (routing & 0xffff, routing >> 16);
        (0..num.min(total))
            .map(|n| offset + n * stride)
            .filter_map(|f| u8::try_from(f).ok())
            .collect()
    }

    /// Gives each enabled VF guest memory of its own, and takes it from
    /// each VF that is gone.
    fn sync_vfs(&self, bus: u8) {
        let vfs = self.vfs(bus);
        self.retain(|f| f == 0 || vfs.contains(&f));
        let new: Vec<u8> = {
            let functions = self.functions.0.read().unwrap();
            vfs.into_iter()
                .filter(|f| !functions.contains_key(f))
                .collect()
        };
        for f in new {
            let mem = self.memory(f);
            self.functions.0.write().unwrap().insert(f, mem);
        }
    }

    /// The completion, if successful.
    fn request(&self, req: Request) -> Option<Completion> {
        match self.link.request(req) {
            Ok(cpl) if cpl.status == CplStatus::Success => Some(cpl),
            Ok(_) => None,
            Err(e) => {
                warn!("{}: {req}: {e}", self.config.addr);
                None
            }
        }
    }
}

impl PciDevice for TlpDevice {
    fn config_request(&mut self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool {
        let ConfigRequest::Type0 { bus, function } = to else {
            return false;
        };
        let bdf = Bdf {
            bus,
            devfn: function,
        };
        let (reg, at, n) = (off & !3, usize::from(off & 3), access.size());
        let be = tlp::byte_enables(at, n);
        match access {
            Access::Read(data) => {
                let Some(cpl) = self.request(Request::CfgRd { bdf, reg, be }) else {
                    return false;
                };
                let value = cpl.data.unwrap_or(!0).to_le_bytes();
                data.copy_from_slice(&value[at..at + n]);
                true
            }
            Access::Write(data) => {
                let mut value = [0; 4];
                value[at..at + n].copy_from_slice(data);
                let data = u32::from_le_bytes(value);
                let done = self.request(Request::CfgWr { bdf, reg, be, data });
                if done.is_some() && function == 0 && reg >= spec::EXT_CAPS {
                    self.sync_vfs(bus);
                }
                done.is_some()
            }
        }
    }

    /// The port forwards only what is below it, and the device on its link
    /// takes it all: reads it does not claim complete as all ones.
    fn memory_request(&mut self, addr: u64, mut access: Access<'_>) -> bool {
        let mut done = 0;
        for (dw, at, n) in tlp::dws(addr, access.size()) {
            let be = tlp::byte_enables(at, n);
            let bytes = done..done + n;
            match &mut access {
                Access::Read(data) => {
                    let cpl = self.request(Request::MemRd { addr: dw, be });
                    let value = cpl.and_then(|c| c.data).unwrap_or(!0).to_le_bytes();
                    data[bytes].copy_from_slice(&value[at..at + n]);
                }
                Access::Write(data) => {
                    let mut value = [0; 4];
                    value[at..at + n].copy_from_slice(&data[bytes]);
                    let data = u32::from_le_bytes(value);
                    if let Err(e) = self.link.post(Request::MemWr { addr: dw, be, data }) {
                        warn!("{}: MWr {dw:#x}: {e}", self.config.addr);
                    }
                }
            }
            done += n;
        }
        true
    }

    fn reset(&mut self) {
        if let Err(e) = self.link.reset() {
            warn!("{}: reset: {e}", self.config.addr);
        }
        self.retain(|f| f == 0);
    }

    fn device_config(&self) -> Option<config::Device> {
        Some(config::Device::Tlp(self.config.clone()))
    }

    fn requesters(&self, at: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        for (&f, mem) in self.functions.0.read().unwrap().iter() {
            let id = Bdf { devfn: f, ..at };
            out.push((id, Arc::clone(mem.iommu())));
        }
    }
}

#[cfg(test)]
mod tests;
