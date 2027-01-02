use crate::function::{Functions, memory};
use crate::router::{Event, Router};
use log::warn;
use pci::config_space::{copy_lanes, lanes};
use pci::dma::{self, Ram, Readers, Requester};
use pci::{Access, Bdf, ConfigRequest, MsiSender};
use pci_fabric::routing::Current;
use pci_fabric::{ErrorMessage, Peer};
use pci_spec::{self as spec, sriov};
use pcie_link::tlp::{self, Completion, CplStatus, Request};
use pcie_link::{Addr, DownstreamPort};
use std::collections::BTreeSet;
use std::io;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// How long a device that is still starting has to listen.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The device at the far end of a link, as the hierarchy sees it. Nothing
/// is locked while a request waits for it.
#[derive(Debug)]
pub struct LinkDevice {
    addr: Addr,
    pub(crate) link: Arc<DownstreamPort>,
    ram: Ram,
    /// The function numbers of the PFs: 0, and those the guest has found.
    pfs: Mutex<BTreeSet<u8>>,
    functions: Arc<Functions>,
    /// How often the VFs have been read, or disabled by a reset, and which
    /// of those `functions` has: reads take turns to begin, not to end.
    vfs_read: AtomicU64,
    vfs_known: Mutex<u64>,
    /// The Error Messages the device has sent, yet to be routed.
    errors: Arc<Mutex<Vec<ErrorMessage>>>,
    /// Its requests that reach memory.
    serving: Arc<Readers>,
    /// For one thread at a time to wait for them.
    settling: Mutex<()>,
}

impl LinkDevice {
    /// A write to `msi` is an interrupt. Calls `events`, from another
    /// thread, if the far end closes the link, a port blocks a request or
    /// the device has an error.
    /// The device's requests for its peers route as `routing` says.
    pub fn connect(
        addr: Addr,
        msi_sender: MsiSender,
        ram: &Ram,
        msi: RangeInclusive<u64>,
        routing: Arc<Current>,
        events: Box<dyn Fn(Event) + Send>,
    ) -> io::Result<Arc<Self>> {
        let functions = Arc::new(Functions::default());
        let errors = Arc::default();
        let this = Arc::new(OnceLock::new());
        let serving = Arc::default();
        let up = Router {
            device: Arc::clone(&this),
            routing,
            functions: Arc::clone(&functions),
            ram: ram.all().clone(),
            translated: dma::memory(ram),
            msi_sender,
            msi,
            errors: Arc::clone(&errors),
            events,
            serving: Arc::clone(&serving),
            in_flight: None,
            max_payload: tlp::MIN_PAYLOAD,
        };
        let link = DownstreamPort::connect(&addr, CONNECT_TIMEOUT, up)
            .map_err(|e| io::Error::new(e.kind(), format!("{addr}: {e}")))?;
        let link = Arc::new(link);
        (functions.write().unwrap()).insert(0, memory(ram, &link));
        let device = Arc::new(Self {
            addr,
            link,
            ram: ram.clone(),
            pfs: Mutex::new(BTreeSet::from([0])),
            functions,
            vfs_read: AtomicU64::new(0),
            vfs_known: Mutex::new(0),
            errors,
            serving,
            settling: Mutex::new(()),
        });
        this.set(Arc::downgrade(&device)).expect("a new link");
        Ok(device)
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
        let read = self.vfs_read.fetch_add(1, Ordering::Relaxed) + 1;
        let pfs = self.pfs.lock().unwrap().clone();
        let at = pfs.iter().map(|&devfn| Bdf { bus, devfn });
        let vfs: Vec<u8> = at.flat_map(|pf| self.vfs(pf)).collect();
        let mut known = self.vfs_known.lock().unwrap();
        if read < *known {
            // Another vCPU's write came after, and it has read them since.
            return;
        }
        *known = read;
        let mut functions = self.functions.write().unwrap();
        functions.retain(|f, _| pfs.contains(f) || vfs.contains(f));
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

impl Peer for LinkDevice {
    fn config_request(&self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool {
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
                if reg == spec::ID && dw != !0 && self.pfs.lock().unwrap().insert(function) {
                    let memory = memory(&self.ram, &self.link);
                    self.functions.write().unwrap().insert(function, memory);
                }
                copy_lanes(dw, off, data);
                true
            }
            Access::Write(data) => {
                let data = lanes(off, data).0;
                let done = self.request(&Request::CfgWr { bdf, reg, be, data });
                let pf = self.pfs.lock().unwrap().contains(&function);
                if done.is_some() && pf && reg >= spec::EXT_CAPS {
                    self.sync_vfs(bus);
                }
                done.is_some()
            }
        }
    }

    /// Reads the device does not claim complete as all ones.
    fn memory_request(&self, addr: u64, mut access: Access<'_>) {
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
    }

    fn forward(&self, tlp: Vec<u32>) -> io::Result<()> {
        self.link.forward(tlp)
    }

    fn is_closed(&self) -> bool {
        self.link.is_closed()
    }

    fn close(&self) {
        self.link.close();
    }

    /// Which disables the VFs.
    fn begin_reset(&self) {
        self.link.begin_reset();
        let mut known = self.vfs_known.lock().unwrap();
        *known = self.vfs_read.fetch_add(1, Ordering::Relaxed) + 1;
        let pfs = self.pfs.lock().unwrap().clone();
        (self.functions.write().unwrap()).retain(|f, _| pfs.contains(f));
        self.errors.lock().unwrap().clear();
    }

    fn send_reset(&self) {
        if let Err(e) = self.link.send_reset() {
            warn!("{}: reset: {e}", self.addr);
        }
    }

    fn await_reset(&self) {
        if let Err(e) = self.link.await_reset() {
            warn!("{}: reset: {e}", self.addr);
        }
    }

    fn settle(&self) {
        let _settling = self.settling.lock().unwrap();
        self.serving.synchronize();
    }

    fn take_errors(&self, out: &mut Vec<ErrorMessage>) {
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
