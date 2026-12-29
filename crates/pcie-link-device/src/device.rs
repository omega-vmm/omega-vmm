use crate::function::{Functions, memory};
use crate::router::{Event, Router};
use log::warn;
use pci::config_space::{copy_lanes, lanes};
use pci::dma::Requester;
use pci::{Access, Bdf, ConfigRequest, MsiSender};
use pci_fabric::routing::{self, Routing};
use pci_fabric::{ErrorMessage, PciDevice};
use pci_spec::{self as spec, sriov};
use pcie_link::tlp::{self, Completion, CplStatus, Request};
use pcie_link::{Addr, DownstreamPort};
use std::collections::BTreeSet;
use std::io;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
use vm_memory::GuestMemoryMmap;

/// How long a device that is still starting has to listen.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The device at the far end of a link, as the hierarchy sees it.
#[derive(Debug)]
pub struct LinkDevice {
    addr: Addr,
    link: Arc<DownstreamPort>,
    ram: GuestMemoryMmap,
    /// The function numbers of the PFs: 0, and those the guest has found.
    pfs: BTreeSet<u8>,
    functions: Arc<Functions>,
    /// The Error Messages the device has sent, yet to be routed.
    errors: Arc<Mutex<Vec<ErrorMessage>>>,
}

impl LinkDevice {
    /// A write to `msi` is an interrupt. Calls `events`, from another
    /// thread, if the far end closes the link, a port blocks a request or
    /// the device has an error.
    /// The device's requests for its peers route as `routing` says.
    pub fn connect(
        addr: Addr,
        msi_sender: MsiSender,
        ram: &GuestMemoryMmap,
        msi: RangeInclusive<u64>,
        routing: Arc<RwLock<Routing>>,
        events: Box<dyn Fn(Event) + Send>,
    ) -> io::Result<Self> {
        let functions = Arc::new(Functions::default());
        let errors = Arc::default();
        let this = Arc::new(OnceLock::new());
        let up = Router {
            link: Arc::clone(&this),
            routing,
            functions: Arc::clone(&functions),
            ram: ram.clone(),
            msi_sender,
            msi,
            errors: Arc::clone(&errors),
            events,
        };
        let link = DownstreamPort::connect(&addr, CONNECT_TIMEOUT, up)
            .map_err(|e| io::Error::new(e.kind(), format!("{addr}: {e}")))?;
        let link = Arc::new(link);
        this.set(Arc::downgrade(&link)).expect("a new link");
        (functions.write().unwrap()).insert(0, memory(ram, &link));
        Ok(Self {
            addr,
            link,
            ram: ram.clone(),
            pfs: BTreeSet::from([0]),
            functions,
            errors,
        })
    }

    fn cfg_read(&self, bdf: Bdf, reg: u16) -> u32 {
        let cpl = self.request(&Request::CfgRd { bdf, reg, be: 0xf });
        cpl.and_then(|c| c.data.first().copied()).unwrap_or(!0)
    }

    /// The function numbers of the VFs that PF `pf` has enabled.
    fn vfs(&self, pf: Bdf) -> Vec<u8> {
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
            .map(|n| u32::from(pf.devfn) + offset + n * stride)
            .filter_map(|f| u8::try_from(f).ok())
            .collect()
    }

    /// Gives each enabled VF guest memory of its own, and takes it from
    /// each VF that is gone.
    fn sync_vfs(&self, bus: u8) {
        let pfs = self.pfs.iter().map(|&devfn| Bdf { bus, devfn });
        let vfs: Vec<u8> = pfs.flat_map(|pf| self.vfs(pf)).collect();
        let mut functions = self.functions.write().unwrap();
        functions.retain(|f, _| self.pfs.contains(f) || vfs.contains(f));
        for f in vfs {
            functions
                .entry(f)
                .or_insert_with(|| memory(&self.ram, &self.link));
        }
    }

    /// The completion, if successful and its data sound.
    fn request(&self, req: &Request) -> Option<Completion> {
        match self.link.request(req) {
            Ok(cpl) if cpl.status == CplStatus::Success && !cpl.poisoned => Some(cpl),
            Ok(_) => None,
            Err(e) => {
                warn!("{}: {req}: {e}", self.addr);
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
        let reg = off & !3;
        let be = tlp::byte_enables(usize::from(off & 3), access.size());
        match access {
            Access::Read(data) => {
                let Some(cpl) = self.request(&Request::CfgRd { bdf, reg, be }) else {
                    return false;
                };
                let dw = cpl.data.first().copied().unwrap_or(!0);
                // A VF's IDs read all ones, so a function with any is a PF.
                if reg == spec::ID && dw != !0 && self.pfs.insert(function) {
                    let memory = memory(&self.ram, &self.link);
                    self.functions.write().unwrap().insert(function, memory);
                }
                copy_lanes(dw, off, data);
                true
            }
            Access::Write(data) => {
                let data = lanes(off, data).0;
                let done = self.request(&Request::CfgWr { bdf, reg, be, data });
                if done.is_some() && self.pfs.contains(&function) && reg >= spec::EXT_CAPS {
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
                        warn!("{}: MWr {at:#x}: {e}", self.addr);
                    }
                }
            }
        }
        true
    }

    fn reset(&mut self) {
        if let Err(e) = self.link.reset() {
            warn!("{}: reset: {e}", self.addr);
        }
        let mut functions = self.functions.write().unwrap();
        functions.retain(|f, _| self.pfs.contains(f));
        self.errors.lock().unwrap().clear();
    }

    fn present(&self) -> bool {
        !self.link.is_closed()
    }

    fn routing(&self) -> Option<routing::Node> {
        Some(routing::Node::Link(Arc::clone(&self.link)))
    }

    fn route_errors(&mut self, _at: Bdf, out: &mut Vec<ErrorMessage>) {
        out.append(&mut self.errors.lock().unwrap());
    }

    fn requesters(&self, at: Bdf, out: &mut Vec<(Bdf, Arc<Requester>)>) {
        for (&f, mem) in self.functions.read().unwrap().iter() {
            let id = Bdf { devfn: f, ..at };
            out.push((id, Arc::clone(mem.iommu())));
        }
    }
}

#[cfg(test)]
mod tests;
