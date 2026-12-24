use crate::layout::{ACPI_SHUTDOWN, COM1, ECAM, PCI_CONFIG_IO, VTD};
use crate::metrics::Text;
use std::sync::Arc;
use std::time::Duration;
use vmm_pci::{Durations, Histogram};

const NAME: &str = "vmm_vcpu_exit_duration_seconds";

/// What a vCPU's access is to, by the address map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Device {
    Serial,
    AcpiShutdown,
    ConfigIo,
    NoIo,
    Ecam,
    PciMemory,
    Vtd,
    NoMmio,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    Read,
    Write,
}

impl Device {
    const ALL: [Self; 8] = [
        Self::Serial,
        Self::AcpiShutdown,
        Self::ConfigIo,
        Self::NoIo,
        Self::Ecam,
        Self::PciMemory,
        Self::Vtd,
        Self::NoMmio,
    ];

    /// `claimed` if a device took the access.
    pub(crate) fn at_port(port: u16, claimed: bool) -> Self {
        match port {
            _ if !claimed => Self::NoIo,
            p if COM1.contains(&p) => Self::Serial,
            p if PCI_CONFIG_IO.contains(&p) => Self::ConfigIo,
            p if ACPI_SHUTDOWN.contains(&p) => Self::AcpiShutdown,
            _ => Self::NoIo,
        }
    }

    /// `claimed` if a device took the access.
    pub(crate) fn at_address(addr: u64, claimed: bool) -> Self {
        match addr {
            _ if !claimed => Self::NoMmio,
            a if ECAM.contains(&a) => Self::Ecam,
            a if VTD.contains(&a) => Self::Vtd,
            _ => Self::PciMemory,
        }
    }

    /// The exit's reason and the device, as labels.
    const fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Serial => ("io", "serial"),
            Self::AcpiShutdown => ("io", "acpi_shutdown"),
            Self::ConfigIo => ("io", "pci_config"),
            Self::NoIo => ("io", "none"),
            Self::Ecam => ("mmio", "pci_config"),
            Self::PciMemory => ("mmio", "pci_memory"),
            Self::Vtd => ("mmio", "vtd"),
            Self::NoMmio => ("mmio", "none"),
        }
    }
}

/// How long a vCPU's exits to the VMM kept it from the guest.
#[derive(Debug, Default)]
pub(crate) struct ExitDurations([[Histogram; 2]; Device::ALL.len()]);

impl ExitDurations {
    /// By the vCPU's own thread.
    pub(crate) fn record(&self, device: Device, access: Access, duration: Duration) {
        self.0[device as usize][access as usize].record(duration);
    }
}

/// Writes the durations of all the vCPUs together: a histogram for each
/// would be most of the metrics, and KVM counts each one's exits.
pub(crate) fn write(vcpus: &[Arc<ExitDurations>], out: &mut Text) {
    out.metric(NAME, "histogram");
    for device in Device::ALL {
        let (reason, name) = device.names();
        for (access, label) in [(Access::Read, "read"), (Access::Write, "write")] {
            let labels = format!(r#"reason="{reason}",device="{name}",access="{label}""#);
            let parts = vcpus.iter().map(|v| &v.0[device as usize][access as usize]);
            let all: Durations = parts.map(Histogram::get).sum();
            if !all.is_empty() {
                out.durations(NAME, &labels, &all);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_by_address() {
        assert_eq!(Device::at_port(0x3f8, true), Device::Serial);
        assert_eq!(Device::at_port(0x3f8, false), Device::NoIo);
        assert_eq!(Device::at_port(0xcfc, true), Device::ConfigIo);
        assert_eq!(Device::at_address(ECAM.start, true), Device::Ecam);
        assert_eq!(Device::at_address(ECAM.end, false), Device::NoMmio);
        for (i, device) in Device::ALL.into_iter().enumerate() {
            assert_eq!(device as usize, i);
        }
    }

    #[test]
    fn what_happened_on_any_vcpu() {
        let vcpus: Vec<_> = (0..2).map(|_| Arc::<ExitDurations>::default()).collect();
        for vcpu in &vcpus {
            vcpu.record(Device::Ecam, Access::Write, Duration::from_micros(3));
        }
        let mut out = Text::default();
        write(&vcpus, &mut out);
        let counts: Vec<_> = (out.lines().into_iter())
            .filter(|l| l.contains("_count"))
            .collect();
        let labels = r#"reason="mmio",device="pci_config",access="write""#;
        assert_eq!(counts, [format!("{NAME}_count{{{labels}}} 2")]);
    }
}
