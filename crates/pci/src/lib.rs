//! What a PCI device and the hierarchy it is in share: accesses and
//! configuration requests, configuration space, the interrupts and doorbells
//! of a function, and the guest memory that its DMA reaches.

#![deny(missing_docs)]

mod access;
pub mod config_space;
pub mod dma;
mod doorbell;
pub mod eventfd_irqs;
mod irq;
pub mod msi;
pub mod msix;
mod vectors;

pub use access::{Access, ConfigRequest};
pub use doorbell::{Doorbell, IoEvents};
pub use irq::{Irq, Msis, recording_irq};
pub use pci_spec::Bdf;
