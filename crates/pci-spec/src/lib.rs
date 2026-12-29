//! PCI and PCI Express as the specifications define them: configuration
//! registers by byte offset, their bits, and the capabilities' layouts.

#![deny(missing_docs)]

pub mod acs;
pub mod aer;
pub mod ats;
mod bdf;
mod capabilities;
mod header;
pub mod msi;
pub mod msix;
pub mod pcie;
pub mod sriov;

pub use bdf::Bdf;
pub use capabilities::{caps, ext_caps, find_cap, find_ext_cap};
pub use header::*;

#[cfg(test)]
mod tests;
