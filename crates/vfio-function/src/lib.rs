//! A PCI function bound to vfio-pci, as a guest gets it: alone in an
//! iommufd I/O address space, and without its VFs.
//!
//! [`vfio_ioctls`] does the VFIO and iommufd work. This adds what a VMM
//! or device server needs beyond it: configuration space without the
//! SR-IOV capabilities, DMA mappings of memory shared as a file, and
//! interrupts signalled on eventfds it does not own.

#![cfg(target_os = "linux")]
#![deny(missing_docs)]

mod caps;
mod error;
mod function;
mod mmap;

pub use error::{FunctionError, Result};
pub use function::Function;
pub use vfio_ioctls::{DmaMapFlags, VfioDevice, VfioError};
