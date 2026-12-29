use crate::Durations;
use std::fmt::{self, Display, Write};

/// Prometheus's text format, version 0.0.4.
#[derive(Debug, Default)]
pub struct Text(String);

impl Text {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Starts metric `name`, a `counter`, `gauge` or `histogram`: all its
    /// samples follow.
    pub fn metric(&mut self, name: &str, kind: &str) {
        self.line(format_args!("# TYPE {name} {kind}"));
    }

    /// `labels` are KEY="VALUE",... or empty.
    pub fn sample<V: Display>(&mut self, name: &str, labels: &str, value: V) {
        if labels.is_empty() {
            self.line(format_args!("{name} {value}"));
        } else {
            self.line(format_args!("{name}{{{labels}}} {value}"));
        }
    }

    /// `counts` has one more bucket than there are `bounds`, each the
    /// greatest value of its bucket.
    pub fn histogram<B: Iterator<Item = f64>>(
        &mut self,
        name: &str,
        labels: &str,
        bounds: B,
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

    pub fn durations(&mut self, name: &str, labels: &str, d: &Durations) {
        let bounds = Durations::bounds().map(|b| b.as_secs_f64());
        self.histogram(name, labels, bounds, &d.counts, d.sum.as_secs_f64());
    }

    fn line(&mut self, line: fmt::Arguments<'_>) {
        writeln!(self.0, "{line}").expect("a String takes any text");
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
        let lines = out.as_str().lines().collect::<Vec<_>>();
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
}
