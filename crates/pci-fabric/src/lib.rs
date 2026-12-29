//! A PCI Express hierarchy built the way hardware routes it: each bridge
//! forwards configuration requests by bus number and memory requests by its
//! windows, so anything on the far side of a link, a switch included, sees
//! only the requests a real link would carry.

mod aer;
mod bridge;
mod bus;
mod device;
mod ids;
mod node;
mod peer;
pub mod port;
pub mod root;
pub mod routing;
pub mod switch;

pub use aer::ErrorMessage;
pub use device::{PciDevice, Slot};
pub(crate) use ids::{DOWNSTREAM_PORT, HOST_BRIDGE, ROOT_PORT, UPSTREAM_PORT};
pub use node::Node;
pub use peer::Peer;

#[cfg(test)]
mod tests;
