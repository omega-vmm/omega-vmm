//! The host's side of a PCI function under test: `Function`, what a test
//! drives one through; where the host puts BAR0, its RAM and MSIs; and
//! how it sets a function up.

#![deny(missing_docs)]

mod function;
mod memory;
mod msix;

pub use function::{Function, Wire, enable_bar0, enable_master, enable_vfs};
pub use memory::{BAR0, HOST, HOST_SIZE, IOVA, MSI_WINDOW, NOWHERE, PAGE, VF_BAR0, iova, pattern};
pub use msix::{Msix, enable_msix, set_msix_entry};
