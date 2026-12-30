//! What a PCI device and the hierarchy it is in share: accesses and
//! configuration requests, configuration space, the interrupts and doorbells
//! of a function, and the guest memory that its DMA reaches.

#![deny(missing_docs)]

mod access;
pub mod config_space;
pub mod dma;
mod doorbell;
mod msi_sender;
pub mod msix;

pub use access::{Access, ConfigRequest};
pub use doorbell::{Doorbell, Doorbells};
pub use msi_sender::{MsiSender, Msis, recording_msi_sender};
pub use pci_spec::Bdf;
