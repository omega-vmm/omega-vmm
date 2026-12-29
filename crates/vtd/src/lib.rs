//! An Intel VT-d DMA remapping hardware unit.
//!
//! It has legacy root and context tables, second-level page tables of 3 or 4
//! levels, pass-through and queued invalidation; it has no interrupt
//! remapping, fault recording or scalable mode.
//!
//! A function's requests have it walk the tables for what its IOTLB lacks.
//! A function with a `dma::Mapper` makes none that it sees, so with Caching
//! Mode the driver invalidates every entry it changes, present or not, and
//! the unit walks the tables again as it does. Every invalidation reaches
//! every function, whatever its domain: domains need not then be kept as the
//! driver last had them. A function whose context allows Device-TLBs may use
//! Address Translation Services, and Device-TLB invalidations reach its
//! cache.

mod event;
mod registers;
mod tables;
mod unit;

pub use registers::SIZE;
pub use unit::RemappingUnit;

#[cfg(test)]
mod tests;
