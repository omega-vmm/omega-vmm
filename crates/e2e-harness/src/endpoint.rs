//! What is on the other end of `--pcie-link`.

use crate::temp::TempDir;
use anyhow::Result;
use pci_spec::{Bdf, CLASS};
use pcie_link::tlp::{self, Completion, CplStatus, Request};
use pcie_link::{Addr, Message, Stream};
use std::fmt;
use std::io;
use std::sync::mpsc::{self, Receiver};
use std::thread;

/// A PCI function that no driver takes, served as another process would.
///
/// It prints as its address, for one `--pcie-link` to connect to. Dropped,
/// it is gone from its slot as if its process had died.
#[derive(Debug)]
pub struct Endpoint {
    addr: Addr,
    /// The link, once omega-vmm has connected.
    link: Receiver<Stream>,
    _dir: TempDir,
}

impl Endpoint {
    /// Its vendor and device ID, as in sysfs's `modalias`.
    pub const ID: &str = "v00001234d0000E2E0";

    pub fn new() -> Result<Self> {
        let dir = TempDir::new()?;
        let addr = Addr::Unix(dir.0.join("link"));
        let listener = addr.listen()?;
        let (tx, link) = mpsc::channel();
        thread::spawn(move || -> io::Result<()> {
            let link = listener.accept()?;
            // Nobody takes it if the endpoint is dropped, which ends this.
            if tx.send(link.try_clone()?).is_ok() {
                serve(link)?;
            }
            Ok(())
        });
        Ok(Self {
            addr,
            link,
            _dir: dir,
        })
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if let Ok(link) = self.link.try_recv() {
            drop(link.shutdown());
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.addr.fmt(f)
    }
}

/// Answers what comes down `link` until it closes.
fn serve(mut link: Stream) -> io::Result<()> {
    while let Some(message) = Message::read(&mut link)? {
        let reply = match message {
            Message::Reset => Some(Message::Reset),
            Message::Tlp(tlp) => complete(&tlp).map(Message::Tlp),
        };
        if let Some(reply) = reply {
            reply.write(&mut link)?;
        }
    }
    Ok(())
}

/// The completion of `request`, if it takes one: function 0 has an ID and a
/// class, nothing to write and no memory.
fn complete(request: &[u32]) -> Option<Vec<u32>> {
    let refused = || tlp::unsupported_request(Bdf::new(0, 0, 0), request);
    let Ok((decoded, requester, tag)) = Request::decode(request) else {
        return refused();
    };
    let (completer, data) = match decoded {
        Request::CfgRd { bdf, reg, .. } if bdf.devfn == 0 => {
            let data = match reg {
                0 => 0xe2e0_1234,
                // Unassigned.
                CLASS => 0xff00_0000,
                _ => 0,
            };
            (bdf, vec![data])
        }
        Request::CfgWr { bdf, .. } if bdf.devfn == 0 => (bdf, Vec::new()),
        Request::CfgRd { .. }
        | Request::CfgWr { .. }
        | Request::MemRd { .. }
        | Request::MemWr { .. }
        | Request::Invalidate { .. } => return refused(),
    };
    let completion = Completion {
        completer,
        status: CplStatus::Success,
        byte_count: 4,
        requester,
        tag,
        data,
        ..Completion::default()
    };
    Some(completion.encode())
}
