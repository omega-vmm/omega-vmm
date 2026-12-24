//! What the VMM and KVM count, in Prometheus's text format. The counts of
//! vCPUs, and KVM's, start again when the guest reboots.

use crate::kvm_stats::KvmStats;
use crate::vcpu_exits::{self, ExitDurations};
use std::fmt::{Display, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use vmm_pci::{Count, Counter};

/// A histogram's buckets are up to 2^FIRST ns, or 64 ns, and up to twice
/// that and so on, to 2^LAST ns, or 1 s; one more is for what is longer.
const FIRST: u32 = 6;
const LAST: u32 = 30;
const BUCKETS: usize = (LAST - FIRST + 2) as usize;

#[derive(Debug, Default)]
pub(crate) struct Metrics {
    pub reboots: Counter,
    running: Mutex<Option<Running>>,
}

/// The metrics of the VM while it runs.
#[derive(Debug)]
pub(crate) struct Running {
    /// Each vCPU's.
    pub exits: Vec<Arc<ExitDurations>>,
    /// The VM's, and its vCPUs'; none that KVM does not give.
    pub kvm: Vec<KvmStats>,
}

impl Metrics {
    pub(crate) fn set(&self, running: Option<Running>) {
        *self.running.lock().unwrap() = running;
    }

    /// With what the `devices` count.
    pub(crate) fn text(&self, mut devices: Vec<Count>) -> String {
        const REBOOTS: &str = "vmm_guest_reboots_total";
        let mut out = Text::default();
        out.metric(REBOOTS, "counter");
        out.sample(REBOOTS, "", self.reboots.get());
        // A metric's samples go together.
        devices.sort_by_key(|c| c.name);
        for metric in devices.chunk_by(|a, b| a.name == b.name) {
            out.metric(metric[0].name, "counter");
            for count in metric {
                out.sample(count.name, &labels(&count.labels), count.value);
            }
        }
        if let Some(running) = &*self.running.lock().unwrap() {
            vcpu_exits::write(&running.exits, &mut out);
            running.kvm.iter().for_each(|stats| stats.write(&mut out));
        }
        out.0
    }
}

fn labels(labels: &[(&str, String)]) -> String {
    let label = |(key, value): &(&str, String)| {
        let value = value.replace('\\', r"\\").replace('"', "\\\"");
        format!("{key}=\"{}\"", value.replace('\n', r"\n"))
    };
    labels.iter().map(label).collect::<Vec<_>>().join(",")
}

/// Durations. One thread at a time may record, as with a `Counter`.
#[derive(Debug, Default)]
pub(crate) struct Histogram {
    buckets: [Counter; BUCKETS],
    sum_ns: Counter,
}

impl Histogram {
    pub(crate) fn record(&self, duration: Duration) {
        let ns = duration.as_nanos() as u64;
        let power = ns.next_power_of_two().trailing_zeros();
        let bucket = power.clamp(FIRST, LAST + 1) - FIRST;
        self.buckets[bucket as usize].add(1);
        self.sum_ns.add(ns);
    }

    /// Writes `parts` as one histogram, `name`, unless all are empty.
    pub(crate) fn write<'a>(
        parts: impl Iterator<Item = &'a Self>,
        name: &str,
        labels: &str,
        out: &mut Text,
    ) {
        let mut counts = [0; BUCKETS];
        let mut sum_ns = 0;
        for part in parts {
            for (count, bucket) in counts.iter_mut().zip(&part.buckets) {
                *count += bucket.get();
            }
            sum_ns += part.sum_ns.get();
        }
        if counts.iter().any(|&n| n > 0) {
            let bounds = (FIRST..=LAST).map(|power| seconds(1 << power));
            out.histogram(name, labels, bounds, &counts, seconds(sum_ns));
        }
    }
}

const fn seconds(ns: u64) -> f64 {
    Duration::from_nanos(ns).as_secs_f64()
}

/// Prometheus's text format, version 0.0.4.
#[derive(Debug, Default)]
pub(crate) struct Text(String);

impl Text {
    /// Starts metric `name`, a `counter`, `gauge` or `histogram`: all its
    /// samples follow.
    pub(crate) fn metric(&mut self, name: &str, kind: &str) {
        self.line(format_args!("# TYPE {name} {kind}"));
    }

    /// `labels` are KEY="VALUE",... or empty.
    pub(crate) fn sample(&mut self, name: &str, labels: &str, value: impl Display) {
        if labels.is_empty() {
            self.line(format_args!("{name} {value}"));
        } else {
            self.line(format_args!("{name}{{{labels}}} {value}"));
        }
    }

    /// `counts` has one more bucket than there are `bounds`, each the
    /// greatest value of its bucket.
    pub(crate) fn histogram(
        &mut self,
        name: &str,
        labels: &str,
        bounds: impl Iterator<Item = f64>,
        counts: &[u64],
        sum: f64,
    ) {
        let bounds = bounds.map(|b| b.to_string()).chain(["+Inf".to_owned()]);
        let comma = if labels.is_empty() { "" } else { "," };
        let mut total = 0;
        for (bound, count) in bounds.zip(counts) {
            total += count;
            let labels = format!("{labels}{comma}le=\"{bound}\"");
            self.sample(&format!("{name}_bucket"), &labels, total);
        }
        self.sample(&format!("{name}_sum"), labels, sum);
        self.sample(&format!("{name}_count"), labels, total);
    }

    fn line(&mut self, line: std::fmt::Arguments<'_>) {
        writeln!(self.0, "{line}").expect("a String takes any text");
    }
}

#[cfg(test)]
impl Text {
    pub(crate) fn lines(&self) -> Vec<&str> {
        self.0.lines().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_histogram() {
        let h = Histogram::default();
        let mut out = Text::default();
        Histogram::write([&h].into_iter(), "d", "", &mut out);
        assert_eq!(out.lines(), [""; 0]);
        for ns in [0, 64, 65, 1 << 30, (1 << 30) + 1, u64::MAX >> 1] {
            h.record(Duration::from_nanos(ns));
        }
        Histogram::write([&h].into_iter(), "d", "a=\"b\"", &mut out);
        let lines = out.lines();
        assert_eq!(lines.len(), BUCKETS + 2);
        assert_eq!(lines[0], r#"d_bucket{a="b",le="0.000000064"} 2"#);
        assert_eq!(lines[1], r#"d_bucket{a="b",le="0.000000128"} 3"#);
        assert_eq!(lines[BUCKETS - 2], r#"d_bucket{a="b",le="1.073741824"} 4"#);
        assert_eq!(lines[BUCKETS - 1], r#"d_bucket{a="b",le="+Inf"} 6"#);
        assert_eq!(lines[BUCKETS + 1], r#"d_count{a="b"} 6"#);
    }

    #[test]
    fn what_devices_count_is_grouped_by_metric() {
        let count = |name, port: &str| Count {
            name,
            labels: vec![("port", port.to_owned())],
            value: 1,
        };
        let metrics = Metrics::default();
        metrics.reboots.add(2);
        let devices = vec![count("b", "x"), count("a", "\"\\\n"), count("b", "y")];
        let expected = r#"
# TYPE vmm_guest_reboots_total counter
vmm_guest_reboots_total 2
# TYPE a counter
a{port="\"\\\n"} 1
# TYPE b counter
b{port="x"} 1
b{port="y"} 1
"#;
        assert_eq!(metrics.text(devices), expected.trim_start());
    }
}
