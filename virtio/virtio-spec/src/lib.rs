//! Virtio 1.4 (cs01) as the specification defines it: the PCI transport's
//! structures, split virtqueues, the feature bits and what each needs, and
//! the IOMMU device's requests; and, in `platform`, what this project asks
//! beyond it.

pub mod features;
pub mod iommu;
pub mod platform;
pub mod ring;
pub mod transport;
