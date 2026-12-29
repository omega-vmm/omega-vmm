//! A PCI Express link between processes, over a Unix socket or TCP: TLPs
//! both ways, and the fundamental reset PERST# signals.
//!
//! Each message is a header DW, its kind in bits 31:24 and the DWs after
//! it in 23:0, then those DWs; every DW is big-endian, byte 0 first on the
//! wire as for a TLP. A device answers `Reset` with `Reset` once out of
//! reset.

#![deny(missing_docs)]

mod addr;
mod downstream_port;
#[cfg(target_os = "macos")]
mod macos;
mod message;
mod stream;
pub mod tlp;
mod upstream;

pub use addr::{Addr, AddrParseError};
pub use downstream_port::DownstreamPort;
pub use message::Message;
pub use stream::{Listener, Stream};
pub use upstream::{Route, Upstream, serve};

/// The root complex\'s Requester and Completer ID.
pub const ROOT: pci_spec::Bdf = pci_spec::Bdf::new(0, 0, 0);

#[cfg(test)]
mod tests;
