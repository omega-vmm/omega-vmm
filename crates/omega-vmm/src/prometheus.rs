//! What the VMM counts, in Prometheus's text format. The counts of vCPUs
//! start again when the guest reboots.

use metrics::{Count, Counter, Text, Value};

/// How often the guest rebooted, and the metrics of the VM while it runs.
#[derive(Debug, Default)]
pub(crate) struct Metrics {
    pub reboots: Counter,
    pub hypervisor: hypervisor::Metrics,
}

impl Metrics {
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
                Value::Level(_) => "gauge",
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
                    Value::Total(n) | Value::Level(n) => out.sample(name, &labels, n),
                    Value::Durations(d) => out.durations(name, &labels, d),
                }
            }
        }
        self.hypervisor.write(&mut out);
        out.as_str().to_owned()
    }
}

fn text(labels: &[(&str, String)]) -> String {
    let label = |(key, value): &(&str, String)| {
        let value = value.replace('\\', r"\\").replace('"', "\\\"");
        format!("{key}=\"{}\"", value.replace('\n', r"\n"))
    };
    labels.iter().map(label).collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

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
