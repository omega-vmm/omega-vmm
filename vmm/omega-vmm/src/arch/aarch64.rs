//! arm64: a server as Arm's Base Boot Requirements have it, described by
//! ACPI, but that Linux starts as if its EFI stub had run already.

pub(crate) mod acpi;
pub(crate) mod boot;
mod clock;
mod efi;
mod image;
pub(crate) mod layout;
pub(crate) mod platform;
pub(crate) mod topology;
pub(crate) mod vtd;
