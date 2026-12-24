//! What the VMM and KVM count of the running VM, in Prometheus's text
//! format. Every count starts again when the guest reboots.

use crate::kvm_stats::KvmStats;
use crate::vcpu_exits::{self, ExitDurations};
use std::fmt::{Display, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A histogram's buckets are up to 2^FIRST ns, or 64 ns, and up to twice
/// that and so on, to 2^LAST ns, or 1 s; one more is for what is longer.
const FIRST: u32 = 6;
const LAST: u32 = 30;
const BUCKETS: usize = (LAST - FIRST + 2) as usize;

/// The metrics of the VM while it runs.
#[derive(Debug, Default)]
pub(crate) struct Metrics(Mutex<Option<Running>>);

#[derive(Debug)]
pub(crate) struct Running {
    /// Each vCPU's.
    pub exits: Vec<Arc<ExitDurations>>,
    /// The VM's, and its vCPUs'; none that KVM does not give.
    pub kvm: Vec<KvmStats>,
}

impl Metrics {
    pub(crate) fn set(&self, running: Option<Running>) {
        *self.0.lock().unwrap() = running;
    }

    pub(crate) fn text(&self) -> String {
        let mut out = Text::default();
        if let Some(running) = &*self.0.lock().unwrap() {
            vcpu_exits::write(&running.exits, &mut out);
            running.kvm.iter().for_each(|stats| stats.write(&mut out));
        }
        out.0
    }
}

/// Durations. One thread at a time may record: it uses no atomic
/// read-modify-write, so what two record at once may be lost.
#[derive(Debug, Default)]
pub(crate) struct Histogram {
    buckets: [AtomicU64; BUCKETS],
    sum_ns: AtomicU64,
}

impl Histogram {
    pub(crate) fn record(&self, duration: Duration) {
        let ns = duration.as_nanos() as u64;
        let power = ns.next_power_of_two().trailing_zeros();
        let bucket = power.clamp(FIRST, LAST + 1) - FIRST;
        add(&self.buckets[bucket as usize], 1);
        add(&self.sum_ns, ns);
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
                *count += bucket.load(Ordering::Relaxed);
            }
            sum_ns += part.sum_ns.load(Ordering::Relaxed);
        }
        if counts.iter().any(|&n| n > 0) {
            let bounds = (FIRST..=LAST).map(|power| seconds(1 << power));
            out.histogram(name, labels, bounds, &counts, seconds(sum_ns));
        }
    }
}

fn add(counter: &AtomicU64, n: u64) {
    let value = counter.load(Ordering::Relaxed).wrapping_add(n);
    counter.store(value, Ordering::Relaxed);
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
    fn nothing_while_no_vm_runs() {
        assert_eq!(Metrics::default().text(), "");
    }
}
