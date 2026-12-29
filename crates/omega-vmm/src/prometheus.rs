//! What the VMM and the hypervisor count, in Prometheus's text format. The
//! counts of vCPUs, and the hypervisor's, start again when the guest reboots.

use crate::vcpu_exits::{self, ExitDurations};
use machine::Labels;
use metrics::{Count, Counter, Durations, Value};
use std::fmt::{Debug, Display, Write};
use std::sync::{Arc, Mutex};

/// How often the guest rebooted, and the metrics of the VM while it runs.
#[derive(Debug, Default)]
pub(crate) struct Metrics {
    pub reboots: Counter,
    running: Mutex<Option<Running>>,
}

/// The metrics of the VM while it runs.
#[derive(Debug)]
pub(crate) struct Running {
    /// What the exits may be to.
    pub labels: Vec<Labels>,
    /// Each vCPU's.
    pub exits: Vec<Arc<ExitDurations>>,
    /// The VM's, and its vCPUs', where the hypervisor has some.
    pub hypervisor: Vec<Box<dyn Statistics>>,
}

/// What a hypervisor counts.
pub(crate) trait Statistics: Debug + Send {
    fn write(&self, out: &mut Text);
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
        // A metric's samples go together, each with its own labels: a disk
        // that two devices share is one.
        devices.sort_by(|a, b| (a.name, &a.labels).cmp(&(b.name, &b.labels)));
        devices.dedup_by(|b, a| {
            let same = a.name == b.name && a.labels == b.labels;
            if same {
                a.value.add(&b.value);
            }
            same
        });
        for metric in devices.chunk_by(|a, b| a.name == b.name) {
            let kind = match metric[0].value {
                Value::Total(_) => "counter",
                Value::Durations(_) => "histogram",
            };
            out.metric(metric[0].name, kind);
            for Count {
                name,
                labels,
                value,
            } in metric
            {
                let labels = text(labels);
                match value {
                    Value::Total(n) => out.sample(name, &labels, n),
                    Value::Durations(d) => out.durations(name, &labels, d),
                }
            }
        }
        if let Some(running) = &*self.running.lock().unwrap() {
            vcpu_exits::write(&running.labels, &running.exits, &mut out);
            running
                .hypervisor
                .iter()
                .for_each(|stats| stats.write(&mut out));
        }
        out.0
    }
}

fn text(labels: &[(&str, String)]) -> String {
    let label = |(key, value): &(&str, String)| {
        let value = value.replace('\\', r"\\").replace('"', "\\\"");
        format!("{key}=\"{}\"", value.replace('\n', r"\n"))
    };
    labels.iter().map(label).collect::<Vec<_>>().join(",")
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

    pub(crate) fn durations(&mut self, name: &str, labels: &str, d: &Durations) {
        let bounds = Durations::bounds().map(|b| b.as_secs_f64());
        self.histogram(name, labels, bounds, &d.counts, d.sum.as_secs_f64());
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
    use std::time::Duration;

    #[test]
    fn durations() {
        let mut out = Text::default();
        let mut d = Durations::default();
        d.counts[0] = 2;
        d.counts[1] = 1;
        d.sum = Duration::from_nanos(200);
        out.durations("d", "a=\"b\"", &d);
        let lines = out.lines();
        assert_eq!(lines[0], r#"d_bucket{a="b",le="0.000000064"} 2"#);
        assert_eq!(lines[1], r#"d_bucket{a="b",le="0.000000128"} 3"#);
        let end = [
            r#"d_bucket{a="b",le="1.073741824"} 3"#,
            r#"d_bucket{a="b",le="+Inf"} 3"#,
            r#"d_sum{a="b"} 0.0000002"#,
            r#"d_count{a="b"} 3"#,
        ];
        assert_eq!(lines[lines.len() - 4..], end);
    }

    #[test]
    fn what_devices_count_is_grouped_by_metric() {
        let count = |name, port: &str| Count {
            name,
            labels: vec![("port", port.to_owned())],
            value: Value::Total(1),
        };
        let metrics = Metrics::default();
        metrics.reboots.add(2);
        let devices = vec![
            count("b", "y"),
            count("a", "\"\\\n"),
            count("b", "x"),
            count("b", "y"),
        ];
        let expected = r#"
# TYPE vmm_guest_reboots_total counter
vmm_guest_reboots_total 2
# TYPE a counter
a{port="\"\\\n"} 1
# TYPE b counter
b{port="x"} 1
b{port="y"} 2
"#;
        assert_eq!(metrics.text(devices), expected.trim_start());
    }
}
