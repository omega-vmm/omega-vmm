//! Endpoints at the far end of a PCI Express link. Configuration and
//! memory requests go down it as a root port sends them, a TLP for each
//! access but where it crosses a 4 KiB page; the device keeps its own BARs,
//! MSI-X tables and SR-IOV capability, and its DMA and MSIs come back up
//! it. Each function's DMA is translated by its Requester ID: the PF's, and
//! those of the VFs the PF has enabled. A function the IOMMU lets use
//! Address Translation Services has its Translation Requests answered from
//! its mappings, and its translated requests reach guest RAM; the IOMMU's
//! Device-TLB invalidations go down the link as Invalidate Requests. If the
//! link goes down, the device is gone.

use anyhow::Context;
use log::warn;
use pci_spec::{self as spec, sriov};
use pcie_link::ats::Translation;
use pcie_link::tlp::{self, Completion, CplStatus, Request};
use pcie_link::{DownstreamPort, Host};
use std::collections::BTreeMap;
use std::io;
use std::ops::RangeInclusive;
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap, IommuMemory, Permissions};
use vmm_api::config::{self, PcieLink};
use vmm_pci::dma::{self, DeviceTlb, Requester};
use vmm_pci::{Access, Bdf, ConfigRequest, Irq, PciDevice};

/// How long a device that is still starting has to listen.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct LinkDevice {
    config: PcieLink,
    link: Arc<DownstreamPort>,
    ram: GuestMemoryMmap,
    functions: Arc<Functions>,
}

/// Guest memory as each function reaches it, by function number: the
/// device is device 0 on its bus, so that is the Requester ID's low byte.
#[derive(Debug)]
struct Functions(RwLock<BTreeMap<u8, dma::Memory>>);

/// Guest memory as a function of the device on `link` reaches it.
fn memory(ram: &GuestMemoryMmap, link: &Arc<DownstreamPort>) -> dma::Memory {
    let atc = Box::new(Atc(Arc::downgrade(link)));
    let requester = Requester::new(ram.clone(), None).with_device_tlb(atc);
    IommuMemory::new(ram.clone(), requester, true, ())
}

/// The Address Translation Caches of the device on a link.
#[derive(Debug)]
struct Atc(Weak<DownstreamPort>);

impl DeviceTlb for Atc {
    fn invalidate(&self, function: Bdf, addr: u64, size: u64) -> io::Result<()> {
        match self.0.upgrade() {
            Some(link) if !link.is_closed() => link.invalidate(function, addr, size),
            // A device that is gone caches nothing.
            _ => Ok(()),
        }
    }
}

/// What the device's requests reach: guest memory through the requester's
/// IOMMU mappings, or at the addresses they translate to, and the MSI
/// window.
struct Upward {
    functions: Arc<Functions>,
    ram: GuestMemoryMmap,
    irq: Irq,
    msi: RangeInclusive<u64>,
    gone: Box<dyn Fn() + Send>,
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

    /// Whether `requester` may make translated requests.
    fn translates(&self, requester: Bdf) -> bool {
        let ats = self.memory(requester).is_some_and(|m| m.iommu().ats());
        if !ats {
            warn!("translated request from {requester}, which may not use ATS");
        }
        ats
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

    fn translate(&mut self, requester: Bdf, addr: u64, write: bool) -> Option<Translation> {
        let mem = self.memory(requester)?;
        if !mem.iommu().ats() {
            warn!("Translation Request from {requester}, which may not use ATS");
            return None;
        }
        let page = mem.iommu().translation(addr);
        Some(page.map_or(Translation::NONE, |(gpa, perm)| Translation {
            addr: gpa,
            size: 0x1000,
            read: perm.allow(Permissions::Read),
            write: write && perm.allow(Permissions::Write),
            untranslated_only: false,
        }))
    }

    fn read_translated(&mut self, requester: Bdf, addr: u64, data: &mut [u8]) -> bool {
        self.translates(requester) && self.ram.read_slice(data, GuestAddress(addr)).is_ok()
    }

    fn write_translated(&mut self, requester: Bdf, addr: u64, data: &[u8]) {
        if self.translates(requester)
            && let Err(e) = self.ram.write_slice(data, GuestAddress(addr))
        {
            warn!(
                "translated DMA write of {} bytes at {addr:#x}: {e}",
                data.len()
            );
        }
    }

    fn link_down(&mut self) {
        (self.gone)();
    }
}

impl LinkDevice {
    /// A write to `msi` is an interrupt. Calls `gone` if the far end
    /// closes the link, from another thread.
    pub fn connect(
        config: PcieLink,
        irq: Irq,
        ram: &GuestMemoryMmap,
        msi: RangeInclusive<u64>,
        gone: Box<dyn Fn() + Send>,
    ) -> anyhow::Result<Self> {
        let functions = Arc::new(Functions(RwLock::default()));
        let up = Upward {
            functions: Arc::clone(&functions),
            ram: ram.clone(),
            irq,
            msi,
            gone,
        };
        let link = DownstreamPort::connect(&config.addr, CONNECT_TIMEOUT, up)
            .with_context(|| config.addr.to_string())?;
        let link = Arc::new(link);
        (functions.0.write().unwrap()).insert(0, memory(ram, &link));
        Ok(Self {
            config,
            link,
            ram: ram.clone(),
            functions,
        })
    }

    fn cfg_read(&self, bdf: Bdf, reg: u16) -> u32 {
        let cpl = self.request(&Request::CfgRd { bdf, reg, be: 0xf });
        cpl.and_then(|c| c.data.first().copied()).unwrap_or(!0)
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
        let mut functions = self.functions.0.write().unwrap();
        functions.retain(|&f, _| f == 0 || vfs.contains(&f));
        for f in vfs {
            functions
                .entry(f)
                .or_insert_with(|| memory(&self.ram, &self.link));
        }
    }

    /// The completion, if successful.
    fn request(&self, req: &Request) -> Option<Completion> {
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

impl PciDevice for LinkDevice {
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
                let Some(cpl) = self.request(&Request::CfgRd { bdf, reg, be }) else {
                    return false;
                };
                let value = cpl.data.first().copied().unwrap_or(!0).to_le_bytes();
                data.copy_from_slice(&value[at..at + n]);
                true
            }
            Access::Write(data) => {
                let mut value = [0; 4];
                value[at..at + n].copy_from_slice(data);
                let data = u32::from_le_bytes(value);
                let done = self.request(&Request::CfgWr { bdf, reg, be, data });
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
        for (at, bytes) in tlp::pages(addr, access.size()) {
            match &mut access {
                Access::Read(data) => {
                    let cpl = self.request(&Request::read(at, bytes.len()));
                    match cpl.and_then(|c| c.bytes(at, bytes.len())) {
                        Some(read) => data[bytes].copy_from_slice(&read),
                        None => data[bytes].fill(0xff),
                    }
                }
                Access::Write(data) => {
                    if let Err(e) = self.link.post(&Request::write(at, &data[bytes])) {
                        warn!("{}: MWr {at:#x}: {e}", self.config.addr);
                    }
                }
            }
        }
        true
    }

    fn reset(&mut self) {
        if let Err(e) = self.link.reset() {
            warn!("{}: reset: {e}", self.config.addr);
        }
        self.functions.0.write().unwrap().retain(|&f, _| f == 0);
    }

    fn present(&self) -> bool {
        !self.link.is_closed()
    }

    fn device_config(&self) -> Option<config::Device> {
        Some(config::Device::PcieLink(self.config.clone()))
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
