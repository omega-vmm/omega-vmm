//! The host's side of `guest-agent`: a `Client` asks it, through the Unix
//! socket of the VM's vsock, to run programs and to read and write files in
//! the guest.
//!
//! It does not trust the guest. An answer has to come in time and be no
//! longer than there is room for, and nothing on the host is named by one.

mod client;
mod error;
mod stream;

pub use client::{Client, Input, Output};
pub use error::ClientError;
pub use guest_agent::{Start, Status, User};
