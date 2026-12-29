//! The platform devices outside the PCI hierarchy.

pub(crate) mod line;
pub(crate) mod serial;

use std::ops::Range;
use vm_device::resources::Resource;

pub(crate) const fn mmio(range: &Range<u64>) -> Resource {
    Resource::MmioAddressRange {
        base: range.start,
        size: range.end - range.start,
    }
}
