use crate::metrics::Text;
use crate::platform::{self, SERIAL_EXIT};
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
    MsiFrame,
    Clock,
    NoMmio,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    Read,
    Write,
}

impl Device {
    const ALL: [Self; 10] = [
        Self::Serial,
        Self::AcpiShutdown,
        Self::ConfigIo,
        Self::NoIo,
        Self::Ecam,
        Self::PciMemory,
        Self::Vtd,
        Self::MsiFrame,
        Self::Clock,
        Self::NoMmio,
    ];

    /// `claimed` if a device took the access.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn at_port(port: u16, claimed: bool) -> Self {
        if claimed {
            platform::device_at_port(port)
        } else {
            Self::NoIo
        }
    }

    /// `claimed` if a device took the access.
    pub(crate) fn at_address(addr: u64, claimed: bool) -> Self {
        if claimed {
            platform::device_at_address(addr)
        } else {
            Self::NoMmio
        }
    }

    /// The exit's reason and the device, as labels.
    const fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Serial => (SERIAL_EXIT, "serial"),
            Self::AcpiShutdown => ("io", "acpi_shutdown"),
            Self::ConfigIo => ("io", "pci_config"),
            Self::NoIo => ("io", "none"),
            Self::Ecam => ("mmio", "pci_config"),
            Self::PciMemory => ("mmio", "pci_memory"),
            Self::Vtd => ("mmio", "vtd"),
            Self::MsiFrame => ("mmio", "msi_frame"),
            Self::Clock => ("mmio", "clock"),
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
/// would be most of the metrics, and KVM itself counts each one's exits.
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
mod bus_map;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hypervisor::Arch;
    use vmm_machine::Arch as _;

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn devices_by_port() {
        assert_eq!(Device::at_port(0x3f8, true), Device::Serial);
        assert_eq!(Device::at_port(0x3f8, false), Device::NoIo);
        assert_eq!(Device::at_port(0xcfc, true), Device::ConfigIo);
    }

    #[test]
    fn devices_by_address() {
        assert_eq!(Device::at_address(Arch::MAP.ecam.start, true), Device::Ecam);
        assert_eq!(
            Device::at_address(Arch::MAP.ecam.end, false),
            Device::NoMmio
        );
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
