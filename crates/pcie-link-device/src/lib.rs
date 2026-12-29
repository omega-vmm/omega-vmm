//! Devices at the far end of a PCI Express link. Each function's DMA is
//! translated by its Requester ID, the PFs' and those of the VFs they have
//! enabled. A function the IOMMU lets use ATS gets Translation Completions
//! and Invalidate Requests. Requests for a peer's BAR route to it.

mod device;
mod function;
mod router;

pub use device::LinkDevice;
pub use router::Event;
