use crate::ROOT;
use crate::tlp::{self, Completion, CplStatus, DecodeError, DeviceRequest};
use log::{debug, warn};
use pci_spec::Bdf;
use pci_spec::aer::Severity;
use pci_spec::ats::Translation;

/// Where the hierarchy above a link sends a memory request from below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// To the Root Complex, which completes it with `Upstream`'s accessors.
    RootComplex,
    /// To the peer it is for, which completes it.
    Forwarded,
    /// Nowhere: a read completes with this status.
    Rejected(CplStatus),
}

/// The hierarchy above a link: memory with an MSI window, a Translation
/// Agent if it has one, and routes to the device's peers.
pub trait Upstream {
    /// Where `req`, a memory read or write, goes.
    fn route(&mut self, req: &DeviceRequest) -> Route {
        _ = req;
        Route::RootComplex
    }
    /// The Max Payload Size of the port that sends the completions of the
    /// request `route` was last given.
    fn max_payload(&self) -> usize {
        tlp::MIN_PAYLOAD
    }
    /// The request `route` was last given has been carried out, but for its
    /// completion.
    fn served(&mut self) {}
    /// Routes `cpl`, for a peer's request, by its Requester ID.
    fn route_completion(&mut self, cpl: Completion) {
        warn!("dropped: {cpl} for {}", cpl.requester);
    }
    /// Reads `data` from memory at `addr`; false if `requester` cannot
    /// read all of it.
    fn read(&mut self, requester: Bdf, addr: u64, data: &mut [u8]) -> bool;
    /// Writes `data` to memory at `addr`.
    fn write(&mut self, requester: Bdf, addr: u64, data: &[u8]);
    /// Whether `addr` is in the MSI window.
    fn is_msi(&self, addr: u64) -> bool;
    /// Delivers the MSI of `data` written to `addr`.
    fn msi(&mut self, addr: u64, data: u32);
    /// The translation of the page at `addr`; `Translation::NONE` if
    /// unmapped. None without a Translation Agent: Unsupported Request.
    fn translate(&mut self, requester: Bdf, addr: u64, write: bool) -> Option<Translation> {
        _ = (requester, addr, write);
        None
    }
    /// `read`, at a translated address.
    fn read_translated(&mut self, requester: Bdf, addr: u64, data: &mut [u8]) -> bool {
        _ = (requester, addr, data);
        false
    }
    /// `write`, at a translated address.
    fn write_translated(&mut self, requester: Bdf, addr: u64, data: &[u8]) {
        warn!(
            "dropped: translated MWr {addr:#x} {} bytes from {requester}",
            data.len()
        );
    }
    /// `requester` completed the Invalidate Requests whose `ITag`s `itags` sets.
    fn invalidated(&mut self, requester: Bdf, itags: u32) {
        warn!("unexpected Invalidate Completion from {requester} itags {itags:#x}");
    }
    /// `source` sent an Error Message for an error of `severity`.
    fn error(&mut self, source: Bdf, severity: Severity) {
        warn!("dropped: {severity:?} Error Message from {source}");
    }
    /// `tlp` came with data that is corrupt, which goes no further.
    fn poisoned(&mut self, tlp: &[u32]) {
        _ = tlp;
    }
    /// The link went down without the port taking it down.
    fn link_down(&mut self) {}
}

/// Serves a request from the device; returns the completions to send back.
pub fn serve<H: Upstream + ?Sized>(upstream: &mut H, tlp: &[u32]) -> Vec<Vec<u32>> {
    match DeviceRequest::decode(tlp) {
        Ok(req) => {
            let cpls = complete(upstream, &req);
            upstream.served();
            cpls
        }
        Err(e) => refuse(upstream, &e),
    }
}

/// Returns the completion to send back for what is no `DeviceRequest`. A
/// Malformed TLP gets none (2.3.1).
pub(crate) fn refuse<H: Upstream + ?Sized>(upstream: &mut H, e: &DecodeError) -> Vec<Vec<u32>> {
    warn!("dropped: {e}");
    match e {
        DecodeError::Malformed(_) => Vec::new(),
        DecodeError::Unexpected(tlp) => tlp::unsupported_request(ROOT, tlp).into_iter().collect(),
        DecodeError::Poisoned(tlp) => {
            upstream.poisoned(tlp);
            Vec::new()
        }
    }
}

pub(crate) fn complete<H: Upstream + ?Sized>(
    upstream: &mut H,
    req: &DeviceRequest,
) -> Vec<Vec<u32>> {
    debug!("<- {req}");
    if let DeviceRequest::Read { .. } | DeviceRequest::Write { .. } = req {
        match upstream.route(req) {
            Route::RootComplex => {}
            Route::Forwarded => return Vec::new(),
            Route::Rejected(status) => {
                warn!("{status:?}: {req}");
                return failed(req, status);
            }
        }
    }
    match *req {
        DeviceRequest::Write {
            requester,
            addr,
            ref data,
            translated: true,
        } => {
            upstream.write_translated(requester, addr, data);
        }
        DeviceRequest::Write {
            requester,
            addr,
            ref data,
            translated: false,
        } => match <[u8; 4]>::try_from(data.as_slice()) {
            _ if !upstream.is_msi(addr) => upstream.write(requester, addr, data),
            Ok(d) => upstream.msi(addr, u32::from_le_bytes(d)),
            Err(_) => warn!(
                "MSI to {addr:#x} from {requester} with {} bytes",
                data.len()
            ),
        },
        DeviceRequest::Read {
            requester,
            tag,
            addr,
            len,
            translated,
        } => {
            let mut data = vec![0; len];
            let done = if translated {
                upstream.read_translated(requester, addr, &mut data)
            } else {
                upstream.read(requester, addr, &mut data)
            };
            return if done {
                tlp::read_completions(ROOT, requester, tag, addr, &data, upstream.max_payload())
            } else {
                failed(req, CplStatus::UnsupportedRequest)
            };
        }
        DeviceRequest::Translate {
            requester,
            tag,
            addr,
            write,
        } => {
            let t = upstream.translate(requester, addr, write);
            return vec![tlp::translation_completion(ROOT, requester, tag, t)];
        }
        DeviceRequest::InvalidateCompletion {
            requester, itags, ..
        } => {
            upstream.invalidated(requester, itags);
        }
        DeviceRequest::Error {
            requester,
            severity,
        } => upstream.error(requester, severity),
    }
    Vec::new()
}

/// The completion of `req` with `status`, if it is a read.
fn failed(req: &DeviceRequest, status: CplStatus) -> Vec<Vec<u32>> {
    let &DeviceRequest::Read {
        requester,
        tag,
        addr,
        len,
        ..
    } = req
    else {
        return Vec::new();
    };
    let cpl = Completion {
        completer: ROOT,
        status,
        byte_count: len.max(1) as u16,
        requester,
        tag,
        lower_addr: addr as u8,
        ..Completion::default()
    };
    vec![cpl.encode()]
}
