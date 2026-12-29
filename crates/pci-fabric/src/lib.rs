//! A PCI Express hierarchy built the way hardware routes it: each bridge
//! forwards configuration requests by bus number and memory requests by its
//! windows, so anything on the far side of a link, a switch included, sees
//! only the requests a real link would carry.

mod aer;
mod bridge;
mod bus;
mod device;
mod ids;
pub mod port;
pub mod root;
pub mod routing;
pub mod switch;

pub use aer::ErrorMessage;
pub use bus::Bus;
pub use device::PciDevice;
pub(crate) use ids::{DOWNSTREAM_PORT, HOST_BRIDGE, ROOT_PORT, UPSTREAM_PORT};

#[cfg(test)]
mod tests;
