use crate::LinkDevice;
use crate::function::Functions;
use log::warn;
use pci::dma::{self, InFlight, Readers, Requester};
use pci::{Bdf, MsiSender};
use pci_fabric::ErrorMessage;
use pci_fabric::Peer;
use pci_fabric::routing::{AcsViolation, Current, Destination, Routing};
use pci_spec::aer::Severity;
use pci_spec::ats::Translation;
use pcie_link::tlp::{self, Completion, CplStatus, DeviceRequest};
use pcie_link::{Route, Upstream};
use std::io;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, Permissions};

/// The most Error Messages that wait for the hierarchy to route them: a
/// root port only keeps the first of each severity, and whether more came.
const ERRORS_MAX: usize = 64;

/// What the device's requests reach.
pub(crate) struct Router {
    pub(crate) device: Arc<OnceLock<Weak<LinkDevice>>>,
    pub(crate) routing: Arc<Current>,
    pub(crate) functions: Arc<Functions>,
    pub(crate) ram: GuestMemoryMmap,
    /// For requests with addresses the IOMMU has translated.
    pub(crate) translated: dma::Memory,
    pub(crate) msi_sender: MsiSender,
    pub(crate) msi: RangeInclusive<u64>,
    pub(crate) errors: Arc<Mutex<Vec<ErrorMessage>>>,
    pub(crate) events: Box<dyn Fn(Event) + Send>,
    /// Requests that reach memory by a routing they have read: `settle`
    /// waits for them.
    pub(crate) serving: Arc<Readers>,
    /// The one `route` last let through.
    pub(crate) in_flight: Option<InFlight>,
    /// The Max Payload Size of the root port that one came through.
    pub(crate) max_payload: usize,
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
    fn device(&self) -> Option<Arc<LinkDevice>> {
        self.device.get()?.upgrade()
    }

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
    fn root_complex(
        &self,
        routing: &Routing,
        req: &DeviceRequest,
        iommu: bool,
    ) -> Option<(Arc<dyn Peer>, DeviceRequest)> {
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
        Some((peer, req.untranslated(at)))
    }
}

fn forward(peer: &dyn Peer, req: &DeviceRequest) -> Route {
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
        // Nor does it reach anything before it is in the hierarchy, or after.
        let Some(device) = self.device() else {
            return Route::Rejected(CplStatus::UnsupportedRequest);
        };
        let in_flight = self.serving.begin();
        if device.link.in_reset() {
            return Route::Rejected(CplStatus::UnsupportedRequest);
        }
        let link: Arc<dyn Peer> = device;
        let routing = self.routing.get();
        let (peer, req) = match routing.upstream(&link, requester, addr, translated) {
            Destination::Peer(peer) => (peer, req.clone()),
            Destination::UnsupportedRequest => {
                return Route::Rejected(CplStatus::UnsupportedRequest);
            }
            Destination::AcsViolation { port } => {
                (self.events)(Event::AcsViolation(AcsViolation {
                    port,
                    header: tlp::header(&req.encode()),
                    completed: matches!(req, DeviceRequest::Read { .. }),
                }));
                return Route::Rejected(CplStatus::CompleterAbort);
            }
            Destination::RootComplex { iommu, max_payload } => {
                let Some(forwarded) = self.root_complex(&routing, req, iommu) else {
                    self.in_flight = Some(in_flight);
                    self.max_payload = max_payload;
                    return Route::RootComplex;
                };
                forwarded
            }
        };
        // What waits for this device's requests is not to wait for the peer.
        drop(in_flight);
        forward(&*peer, &req)
    }

    fn max_payload(&self) -> usize {
        self.max_payload
    }

    fn served(&mut self) {
        self.in_flight = None;
    }

    fn route_completion(&mut self, cpl: Completion) {
        let link = self.routing.get().requester(cpl.requester);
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
        self.ats(requester).is_some()
            && self.translated.read_slice(data, GuestAddress(addr)).is_ok()
    }

    fn write_translated(&mut self, requester: Bdf, addr: u64, data: &[u8]) {
        if self.ats(requester).is_some()
            && let Err(e) = self.translated.write_slice(data, GuestAddress(addr))
        {
            warn!(
                "translated DMA write of {} bytes at {addr:#x}: {e}",
                data.len()
            );
        }
    }

    fn error(&mut self, source: Bdf, severity: Severity) {
        if self.device().is_some_and(|d| d.link.in_reset()) {
            return;
        }
        let mut errors = self.errors.lock().unwrap();
        if errors.len() < ERRORS_MAX {
            errors.push(ErrorMessage { severity, source });
            drop(errors);
            (self.events)(Event::Error);
        }
    }

    fn poisoned(&mut self, tlp: &[u32]) {
        let routing = self.routing.get();
        let Some(device) = self.device() else {
            return;
        };
        let link: Arc<dyn Peer> = device;
        if let Some(port) = routing.port(&link).map(str::to_owned) {
            let header = tlp::header(tlp);
            (self.events)(Event::Poisoned { port, header });
        }
    }

    fn link_down(&mut self) {
        (self.events)(Event::Gone);
    }
}
