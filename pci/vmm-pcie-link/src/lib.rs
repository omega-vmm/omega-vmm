//! Endpoints at the far end of a PCI Express link. Configuration and
//! memory requests go down it as a root port sends them, a TLP for each
//! access but where it crosses a 4 KiB page; the device keeps its own BARs,
//! MSI-X tables and SR-IOV capability, and its DMA and MSIs come back up
//! it. Each function's DMA is translated by its Requester ID: the PF's, and
//! those of the VFs the PF has enabled. A function the IOMMU lets use
//! Address Translation Services has its Translation Requests answered from
//! its mappings, and its translated requests reach guest RAM; the IOMMU's
//! Device-TLB invalidations go down the link as Invalidate Requests. The
//! hierarchy routes the device's requests for its peers' memory to them,
//! and their completions back. If the link goes down, the device is gone.

use anyhow::Context;
use log::warn;
use pci_spec::{self as spec, sriov};
use pcie_link::ats::Translation;
use pcie_link::tlp::{self, Completion, CplStatus, DeviceRequest, Request};
use pcie_link::{DownstreamPort, Host, Route};
use std::collections::BTreeMap;
use std::io;
use std::ops::RangeInclusive;
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::time::Duration;
use vm_memory::{
    Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, IommuMemory, Permissions,
};
use vmm_api::config::{self, PcieLink};
use vmm_pci::dma::{self, DeviceTlb, Requester};
use vmm_pci::routing::{self, AcsViolation, Destination, Routing};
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
/// IOMMU mappings, or at the addresses they translate to, the MSI window,
/// and the devices on its peers' links.
struct Upward {
    /// The link the device's requests come up.
    link: Arc<OnceLock<Weak<DownstreamPort>>>,
    routing: Arc<RwLock<Routing>>,
    functions: Arc<Functions>,
    ram: GuestMemoryMmap,
    irq: Irq,
    msi: RangeInclusive<u64>,
    events: Box<dyn Fn(Event) + Send>,
}

/// What the link tells the VMM, from a thread that cannot lock the
/// hierarchy.
#[derive(Debug)]
pub enum Event {
    /// The far end closed the link: the device may be gone.
    Gone,
    /// A port blocked a request from the device.
    AcsViolation(AcsViolation),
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

impl Upward {
    /// Where the Root Complex sends a request from `requester` for `addr`
    /// that is not for memory or an interrupt: the peer that claims the
    /// address the IOMMU translates it to, unless `translated` already.
    fn root_complex(
        &self,
        routing: &Routing,
        requester: Bdf,
        addr: u64,
        translated: bool,
        iommu: bool,
        write: bool,
    ) -> Option<(Arc<DownstreamPort>, u64)> {
        if !translated && self.msi.contains(&addr) {
            return None;
        }
        let at = if translated || !iommu {
            addr
        } else {
            let mem = self.memory(requester)?;
            let (page, perm) = mem.iommu().translation(addr)?;
            let needed = if write {
                Permissions::Write
            } else {
                Permissions::Read
            };
            if !perm.allow(needed) {
                return None;
            }
            page | addr & 0xfff
        };
        if self.ram.address_in_range(GuestAddress(at)) {
            return None;
        }
        let peer = routing.downstream(at)?;
        (!translated || self.translates(requester)).then_some((peer, at))
    }
}

/// `req` sent on at `addr`, untranslated.
fn at(req: &DeviceRequest, addr: u64) -> DeviceRequest {
    match req.clone() {
        DeviceRequest::Read {
            requester,
            tag,
            len,
            ..
        } => DeviceRequest::Read {
            requester,
            tag,
            addr,
            len,
            translated: false,
        },
        DeviceRequest::Write {
            requester, data, ..
        } => DeviceRequest::Write {
            requester,
            addr,
            data,
            translated: false,
        },
        other @ (DeviceRequest::Translate { .. } | DeviceRequest::InvalidateCompletion { .. }) => {
            other
        }
    }
}

/// Sends `req`, as `sent`, down `peer`'s link.
fn forward(peer: &DownstreamPort, req: &DeviceRequest, sent: &DeviceRequest) -> Route {
    log::debug!("{req} -> peer");
    match peer.forward(sent.encode()) {
        Ok(()) => Route::Forwarded,
        Err(e) => {
            warn!("{req} to a peer: {e}");
            Route::Rejected(CplStatus::UnsupportedRequest)
        }
    }
}

impl Host for Upward {
    fn route(&mut self, req: &DeviceRequest) -> Route {
        let (requester, addr, translated, write) = match *req {
            DeviceRequest::Read {
                requester,
                addr,
                translated,
                ..
            } => (requester, addr, translated, false),
            DeviceRequest::Write {
                requester,
                addr,
                translated,
                ..
            } => (requester, addr, translated, true),
            DeviceRequest::Translate { .. } | DeviceRequest::InvalidateCompletion { .. } => {
                return Route::RootComplex;
            }
        };
        let Some(link) = self.link.get().and_then(Weak::upgrade) else {
            return Route::RootComplex;
        };
        let routing = self.routing.read().unwrap();
        match routing.upstream(&link, requester, addr, translated) {
            Destination::Peer(peer) => forward(&peer, req, req),
            Destination::Rejected(status) => Route::Rejected(status),
            Destination::AcsViolation { port } => {
                let mut header = [0; 4];
                let tlp = req.encode();
                let logged = tlp::header(&tlp);
                header[..logged.len()].copy_from_slice(logged);
                let completed = matches!(req, DeviceRequest::Read { .. });
                (self.events)(Event::AcsViolation(AcsViolation {
                    port,
                    header,
                    completed,
                }));
                Route::Rejected(CplStatus::CompleterAbort)
            }
            Destination::RootComplex { iommu } => {
                match self.root_complex(&routing, requester, addr, translated, iommu, write) {
                    Some((peer, at_addr)) => forward(&peer, req, &at(req, at_addr)),
                    None => Route::RootComplex,
                }
            }
        }
    }

    fn route_completion(&mut self, cpl: Completion) {
        let link = self.routing.read().unwrap().requester(cpl.requester);
        let sent = link.map_or_else(
            || Err(io::ErrorKind::NotFound.into()),
            |link| link.forward(cpl.encode()),
        );
        if let Err(e) = sent {
            warn!("{cpl} for {}: {e}", cpl.requester);
        }
    }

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
        (self.events)(Event::Gone);
    }
}

impl LinkDevice {
    /// A write to `msi` is an interrupt. Calls `events`, from another
    /// thread, if the far end closes the link or a port blocks a request.
    /// The device's requests for its peers route as `routing` says.
    pub fn connect(
        config: PcieLink,
        irq: Irq,
        ram: &GuestMemoryMmap,
        msi: RangeInclusive<u64>,
        routing: Arc<RwLock<Routing>>,
        events: Box<dyn Fn(Event) + Send>,
    ) -> anyhow::Result<Self> {
        let functions = Arc::new(Functions(RwLock::default()));
        let this = Arc::new(OnceLock::new());
        let up = Upward {
            link: Arc::clone(&this),
            routing,
            functions: Arc::clone(&functions),
            ram: ram.clone(),
            irq,
            msi,
            events,
        };
        let link = DownstreamPort::connect(&config.addr, CONNECT_TIMEOUT, up)
            .with_context(|| config.addr.to_string())?;
        let link = Arc::new(link);
        this.set(Arc::downgrade(&link)).expect("a new link");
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

    fn routing(&self) -> Option<routing::Node> {
        Some(routing::Node::Link(Arc::clone(&self.link)))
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
