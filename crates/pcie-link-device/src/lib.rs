//! Devices at the far end of a PCI Express link. Each function's DMA is
//! translated by its Requester ID, the PFs' and those of the VFs they have
//! enabled. A function the IOMMU lets use ATS gets Translation Completions
//! and Invalidate Requests. Requests for a peer's BAR route to it.

use log::warn;
use pci::config_space::{copy_lanes, lanes};
use pci::dma::{self, DeviceTlb, Requester};
use pci::{Access, Bdf, ConfigRequest, MsiSender};
use pci_fabric::routing::{self, AcsViolation, Destination, Routing};
use pci_fabric::{ErrorMessage, PciDevice};
use pci_spec::aer::Severity;
use pci_spec::ats::Translation;
use pci_spec::{self as spec, sriov};
use pcie_link::tlp::{self, Completion, CplStatus, DeviceRequest, Request};
use pcie_link::{Addr, DownstreamPort, Route, Upstream};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::Duration;
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, Permissions};

/// How long a device that is still starting has to listen.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The most Error Messages that wait for the hierarchy to route them: a
/// root port only keeps the first of each severity, and whether more came.
const ERRORS_MAX: usize = 64;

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

/// Guest memory as each function reaches it, by function number: the
/// device is device 0 on its bus.
type Functions = RwLock<BTreeMap<u8, dma::Memory>>;

fn memory(ram: &GuestMemoryMmap, link: &Arc<DownstreamPort>) -> dma::Memory {
    let atc = Box::new(Atc(Arc::downgrade(link)));
    let requester = Requester::new(ram.clone(), None).with_device_tlb(atc);
    dma::Memory::new(ram, requester)
}

/// The Address Translation Caches of the device on a link.
#[derive(Debug)]
struct Atc(Weak<DownstreamPort>);

impl DeviceTlb for Atc {
    fn invalidate(&self, function: Bdf, addr: u64, size: u64) -> io::Result<()> {
        match self.0.upgrade() {
            Some(link) if !link.is_closed() => link.invalidate(function, addr, size),
            _ => Ok(()),
        }
    }
}

/// What the device's requests reach.
struct Router {
    link: Arc<OnceLock<Weak<DownstreamPort>>>,
    routing: Arc<RwLock<Routing>>,
    functions: Arc<Functions>,
    ram: GuestMemoryMmap,
    msi_sender: MsiSender,
    msi: RangeInclusive<u64>,
    errors: Arc<Mutex<Vec<ErrorMessage>>>,
    events: Box<dyn Fn(Event) + Send>,
}

/// What a link reports to the VMM, from a thread that cannot lock the
/// hierarchy.
#[derive(Debug)]
pub enum Event {
    /// The far end closed the link.
    Gone,
    AcsViolation(AcsViolation),
    /// The device sent an Error Message, for `route_errors` to route.
    Error,
    /// `port` received a poisoned TLP of `header`.
    Poisoned {
        port: String,
        header: [u32; 4],
    },
}

impl Router {
    fn memory(&self, requester: Bdf) -> Option<dma::Memory> {
        let mem = self
            .functions
            .read()
            .unwrap()
            .get(&requester.devfn)
            .cloned();
        if mem.is_none() {
            warn!("DMA from {requester}, which is not a function");
        }
        mem
    }

    /// `requester`'s IOMMU, if it lets the function use ATS.
    fn ats(&self, requester: Bdf) -> Option<Arc<Requester>> {
        let iommu = self.memory(requester).map(|m| Arc::clone(m.iommu()));
        let iommu = iommu.filter(|i| i.ats());
        if iommu.is_none() {
            warn!("{requester} may not use ATS");
        }
        iommu
    }

    /// The peer the Root Complex sends `req` down to, at the address the
    /// IOMMU translates it to.
    fn root_complex(&self, routing: &Routing, req: &DeviceRequest, iommu: bool) -> Option<Route> {
        let (requester, addr, translated) = req.memory()?;
        if !translated && self.msi.contains(&addr) {
            return None;
        }
        let at = if translated || !iommu {
            addr
        } else {
            let (page, perm) = self.memory(requester)?.iommu().translation(addr)?;
            let write = matches!(req, DeviceRequest::Write { .. });
            let needed = if write {
                Permissions::Write
            } else {
                Permissions::Read
            };
            perm.allow(needed).then_some(page | addr & 0xfff)?
        };
        if self.ram.address_in_range(GuestAddress(at)) {
            return None;
        }
        let peer = routing.downstream(at)?;
        if translated && self.ats(requester).is_none() {
            return None;
        }
        Some(forward(&peer, &req.untranslated(at)))
    }
}

fn forward(peer: &DownstreamPort, req: &DeviceRequest) -> Route {
    log::debug!("{req} -> peer");
    match peer.forward(req.encode()) {
        Ok(()) => Route::Forwarded,
        Err(e) => {
            warn!("{req} to a peer: {e}");
            Route::Rejected(CplStatus::UnsupportedRequest)
        }
    }
}

impl Upstream for Router {
    fn route(&mut self, req: &DeviceRequest) -> Route {
        let Some((requester, addr, translated)) = req.memory() else {
            return Route::RootComplex;
        };
        let Some(link) = self.link.get().and_then(Weak::upgrade) else {
            return Route::RootComplex;
        };
        let routing = self.routing.read().unwrap();
        match routing.upstream(&link, requester, addr, translated) {
            Destination::Peer(peer) => forward(&peer, req),
            Destination::UnsupportedRequest => Route::Rejected(CplStatus::UnsupportedRequest),
            Destination::AcsViolation { port } => {
                (self.events)(Event::AcsViolation(AcsViolation {
                    port,
                    header: tlp::header(&req.encode()),
                    completed: matches!(req, DeviceRequest::Read { .. }),
                }));
                Route::Rejected(CplStatus::CompleterAbort)
            }
            Destination::RootComplex { iommu } => {
                (self.root_complex(&routing, req, iommu)).unwrap_or(Route::RootComplex)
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
        self.msi_sender.send(addr, data);
    }

    fn translate(&mut self, requester: Bdf, addr: u64, write: bool) -> Option<Translation> {
        let page = self.ats(requester)?.translation(addr);
        Some(page.map_or(Translation::NONE, |(gpa, perm)| Translation {
            addr: gpa,
            size: 0x1000,
            read: perm.allow(Permissions::Read),
            write: write && perm.allow(Permissions::Write),
            untranslated_only: false,
        }))
    }

    fn read_translated(&mut self, requester: Bdf, addr: u64, data: &mut [u8]) -> bool {
        self.ats(requester).is_some() && self.ram.read_slice(data, GuestAddress(addr)).is_ok()
    }

    fn write_translated(&mut self, requester: Bdf, addr: u64, data: &[u8]) {
        if self.ats(requester).is_some()
            && let Err(e) = self.ram.write_slice(data, GuestAddress(addr))
        {
            warn!(
                "translated DMA write of {} bytes at {addr:#x}: {e}",
                data.len()
            );
        }
    }

    fn error(&mut self, source: Bdf, severity: Severity) {
        let mut errors = self.errors.lock().unwrap();
        if errors.len() < ERRORS_MAX {
            errors.push(ErrorMessage { severity, source });
            drop(errors);
            (self.events)(Event::Error);
        }
    }

    fn poisoned(&mut self, tlp: &[u32]) {
        let link = self.link.get().and_then(Weak::upgrade);
        let routing = self.routing.read().unwrap();
        if let Some(port) = link.and_then(|link| routing.port(&link).map(str::to_owned)) {
            let header = tlp::header(tlp);
            (self.events)(Event::Poisoned { port, header });
        }
    }

    fn link_down(&mut self) {
        (self.events)(Event::Gone);
    }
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
