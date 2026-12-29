use crate::prometheus::Text;
use machine::{Bus, Labels, Target};
use metrics::{Durations, Histogram};
use std::sync::Arc;
use std::time::Duration;

const NAME: &str = "vmm_vcpu_exit_duration_seconds";

/// Whether a vCPU read or wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    Read,
    Write,
}

/// How long a vCPU's exits to the VMM kept it from the guest, by the target
/// on the bus and the access.
#[derive(Debug)]
pub(crate) struct ExitDurations(Vec<[Histogram; 2]>);

impl ExitDurations {
    pub(crate) fn new(bus: &Bus) -> Self {
        Self(bus.labels().iter().map(|_| Default::default()).collect())
    }

    /// By the vCPU's own thread.
    pub(crate) fn record(&self, target: Target, access: Access, duration: Duration) {
        self.0[target.index()][access as usize].record(duration);
    }
}

/// Writes the durations of all the vCPUs together: a histogram for each
/// would be most of the metrics, and KVM itself counts each one's exits.
/// `targets` are the bus's.
pub(crate) fn write(targets: &[Labels], vcpus: &[Arc<ExitDurations>], out: &mut Text) {
    out.metric(NAME, "histogram");
    for (n, Labels { reason, device }) in targets.iter().enumerate() {
        for (access, label) in [(Access::Read, "read"), (Access::Write, "write")] {
            let labels = format!(r#"reason="{reason}",device="{device}",access="{label}""#);
            let parts = vcpus.iter().map(|v| &v.0[n][access as usize]);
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

    #[test]
    fn what_happened_on_any_vcpu() {
        let bus = Bus::new(&[]).unwrap();
        let vcpus: Vec<_> = (0..2).map(|_| Arc::new(ExitDurations::new(&bus))).collect();
        for vcpu in &vcpus {
            vcpu.record(Target::NO_PORT, Access::Write, Duration::from_micros(3));
        }
        let mut out = Text::default();
        write(bus.labels(), &vcpus, &mut out);
        let counts: Vec<_> = (out.lines().into_iter())
            .filter(|l| l.contains("_count"))
            .collect();
        let labels = r#"reason="io",device="none",access="write""#;
        assert_eq!(counts, [format!("{NAME}_count{{{labels}}} 2")]);
    }
}
