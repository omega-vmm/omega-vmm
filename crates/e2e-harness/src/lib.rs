//! End-to-end tests as plain `#[test]`s: each boots a `Vm` of its own, acts
//! on it from the host, and asks the guest what came of it.
//!
//! All of a test is on the host, in one function. The guest runs
//! `guest-agent`, which reads, writes and runs what it is asked to, over
//! vsock; the console is only a log.
//!
//! What the host did, what the guest answered and what the console and
//! omega-vmm said are one `timeline`, by the host's clock. The end of it is
//! printed, which `cargo test` shows of a test that fails, and all of it is
//! in build/e2e/.

mod endpoint;
mod peer;
mod temp;
mod timeline;
mod ubuntu;
mod vm;

pub use endpoint::Endpoint;
pub use peer::Peer;
pub use temp::TempFile;
pub use vm::{Vm, build, vmm};
