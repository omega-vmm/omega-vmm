//! Virtio 1.4 (cs01) as the specification defines it: the PCI transport's
//! structures, split virtqueues, the feature bits and what each needs, the
//! IOMMU's and the memory device's requests, the socket device's packets; and, in
//! `platform`, what this project asks beyond it.

#![deny(missing_docs)]

pub mod features;
pub mod iommu;
pub mod mem;
pub mod platform;
pub mod ring;
pub mod transport;
pub mod vsock;
