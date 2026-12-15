use crate::ROOT;
use crate::tlp::{self, Completion, CplStatus, DeviceRequest};
use log::{debug, warn};
use pci_spec::Bdf;

/// What a device's requests reach: memory, and an MSI window among it.
pub trait Host {
    /// False if `requester` cannot read all of it.
    fn read(&mut self, requester: Bdf, addr: u64, data: &mut [u8]) -> bool;
    fn write(&mut self, requester: Bdf, addr: u64, data: &[u8]);
    fn is_msi(&self, addr: u64) -> bool;
    fn msi(&mut self, addr: u64, data: u32);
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
    match req {
        DeviceRequest::Write {
            requester,
            addr,
            data,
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
        } => {
            let mut data = vec![0; len];
            if host.read(requester, addr, &mut data) {
                tlp::read_completions(ROOT, requester, tag, addr, &data)
            } else {
                let ur = Completion {
                    completer: ROOT,
                    status: CplStatus::UnsupportedRequest,
                    byte_count: len as u16,
                    requester,
                    tag,
                    lower_addr: addr as u8,
                    data: Vec::new(),
                };
                vec![ur.encode()]
            }
        }
    }
}
