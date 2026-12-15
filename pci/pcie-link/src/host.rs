use crate::ROOT;
use crate::ats::Translation;
use crate::tlp::{self, Completion, CplStatus, DeviceRequest};
use log::{debug, warn};
use pci_spec::Bdf;

/// Where the hierarchy above a link sends a memory request from below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// To the Root Complex, which completes it as `read`, `write` and their
    /// translated forms do.
    RootComplex,
    /// The hierarchy sent it on to the peer it is for, which completes it.
    Forwarded,
    /// It goes nowhere: a read completes with this status.
    Rejected(CplStatus),
}

/// What a device's requests reach: memory, and an MSI window among it; and
/// if it is a Translation Agent, the translations it gives.
///
/// A hierarchy with peers below it also routes requests to them, and their
/// completions back.
pub trait Host {
    /// Where `req`, a memory read or write, goes; by default to the Root
    /// Complex.
    fn route(&mut self, req: &DeviceRequest) -> Route {
        _ = req;
        Route::RootComplex
    }
    /// Routes `cpl`, for a peer's request, by its Requester ID; by default
    /// it reaches no one.
    fn route_completion(&mut self, cpl: Completion) {
        warn!("dropped: {cpl} for {}", cpl.requester);
    }
    /// False if `requester` cannot read all of it.
    fn read(&mut self, requester: Bdf, addr: u64, data: &mut [u8]) -> bool;
    fn write(&mut self, requester: Bdf, addr: u64, data: &[u8]);
    fn is_msi(&self, addr: u64) -> bool;
    fn msi(&mut self, addr: u64, data: u32);
    /// The translation of the page at `addr` for `requester`, for writing
    /// too if `write`; `Translation::NONE` if it has none. None if it is
    /// no Translation Agent, as by default: the request is unsupported.
    fn translate(&mut self, requester: Bdf, addr: u64, write: bool) -> Option<Translation> {
        _ = (requester, addr, write);
        None
    }
    /// As `read`, at an address `translate` gave; by default none may be.
    fn read_translated(&mut self, requester: Bdf, addr: u64, data: &mut [u8]) -> bool {
        _ = (requester, addr, data);
        false
    }
    /// As `write`, at an address `translate` gave; by default dropped.
    fn write_translated(&mut self, requester: Bdf, addr: u64, data: &[u8]) {
        warn!(
            "dropped: translated MWr {addr:#x} {} bytes from {requester}",
            data.len()
        );
    }
    /// `requester` completed the Invalidate Requests whose `ITag`s are the
    /// bits `itags` sets.
    fn invalidated(&mut self, requester: Bdf, itags: u32) {
        warn!("unexpected Invalidate Completion from {requester} itags {itags:#x}");
    }
    /// The link went down without the port taking it down: the device is
    /// gone.
    fn link_down(&mut self) {}
}

/// Returns the completions to send back.
pub fn serve<H: Host + ?Sized>(host: &mut H, tlp: &[u32]) -> Vec<Vec<u32>> {
    let req = match DeviceRequest::decode(tlp) {
        Ok(req) => req,
        Err(e) => {
            warn!("dropped: {e}");
            return Vec::new();
        }
    };
    debug!("<- {req}");
    if let DeviceRequest::Read { .. } | DeviceRequest::Write { .. } = req {
        match host.route(&req) {
            Route::RootComplex => {}
            Route::Forwarded => return Vec::new(),
            Route::Rejected(status) => return rejected(&req, status),
        }
    }
    match req {
        DeviceRequest::Write {
            requester,
            addr,
            data,
            translated: true,
        } => {
            host.write_translated(requester, addr, &data);
            Vec::new()
        }
        DeviceRequest::Write {
            requester,
            addr,
            data,
            translated: false,
        } => {
            if !host.is_msi(addr) {
                host.write(requester, addr, &data);
            } else if let Ok(d) = <[u8; 4]>::try_from(data.as_slice()) {
                host.msi(addr, u32::from_le_bytes(d));
            } else {
                warn!(
                    "MSI to {addr:#x} from {requester} with {} bytes",
                    data.len()
                );
            }
            Vec::new()
        }
        DeviceRequest::Read {
            requester,
            tag,
            addr,
            len,
            translated,
        } => {
            let mut data = vec![0; len];
            let done = if translated {
                host.read_translated(requester, addr, &mut data)
            } else {
                host.read(requester, addr, &mut data)
            };
            if done {
                tlp::read_completions(ROOT, requester, tag, addr, &data)
            } else {
                vec![failed(requester, tag, addr, len, CplStatus::UnsupportedRequest)]
            }
        }
        DeviceRequest::Translate {
            requester,
            tag,
            addr,
            write,
        } => {
            let translation = host.translate(requester, addr, write);
            vec![tlp::translation_completion(
                ROOT,
                requester,
                tag,
                translation,
            )]
        }
        DeviceRequest::InvalidateCompletion {
            requester, itags, ..
        } => {
            host.invalidated(requester, itags);
            Vec::new()
        }
    }
}

/// What becomes of `req` that goes nowhere: a read completes with `status`,
/// and a write is dropped.
fn rejected(req: &DeviceRequest, status: CplStatus) -> Vec<Vec<u32>> {
    warn!("{status:?}: {req}");
    match *req {
        DeviceRequest::Read {
            requester,
            tag,
            addr,
            len,
            ..
        } => vec![failed(requester, tag, addr, len, status)],
        DeviceRequest::Write { .. }
        | DeviceRequest::Translate { .. }
        | DeviceRequest::InvalidateCompletion { .. } => Vec::new(),
    }
}

/// The completion of a read of `len` bytes at `addr` that failed with `status`.
fn failed(requester: Bdf, tag: u8, addr: u64, len: usize, status: CplStatus) -> Vec<u32> {
    let cpl = Completion {
        completer: ROOT,
        status,
        byte_count: len as u16,
        requester,
        tag,
        lower_addr: addr as u8,
        data: Vec::new(),
    };
    cpl.encode()
}
