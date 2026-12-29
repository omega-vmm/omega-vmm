//! x86-64: a PC without a BIOS.

pub(crate) mod acpi;
pub(crate) mod boot;
pub(crate) mod cpuid;
pub(crate) mod layout;
pub(crate) mod platform;
mod power;
pub(crate) mod topology;
pub(crate) mod vtd;
