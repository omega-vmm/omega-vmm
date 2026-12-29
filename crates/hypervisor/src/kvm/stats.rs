//! KVM's binary statistics of a VM and its vCPUs, whichever the host's
//! kernel has: each says its own name, type and unit.

use crate::Statistics;
use kvm_bindings::{
    KVM_STATS_BASE_MASK, KVM_STATS_BASE_POW2, KVM_STATS_TYPE_CUMULATIVE, KVM_STATS_TYPE_INSTANT,
    KVM_STATS_TYPE_LOG_HIST, KVM_STATS_TYPE_MASK, KVM_STATS_TYPE_PEAK, KVM_STATS_UNIT_BYTES,
    KVM_STATS_UNIT_CYCLES, KVM_STATS_UNIT_MASK, KVM_STATS_UNIT_SECONDS,
};
use kvm_ioctls::{VcpuFd, VmFd};
use log::warn;
use metrics::Text;
use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::FileExt;

const KVM_GET_STATS_FD: libc::Ioctl = 0xaece;
/// The lengths of `struct kvm_stats_header`, and of `struct kvm_stats_desc`
/// before its name.
const HEADER: usize = 24;
const DESC: usize = 16;

/// The statistics of a VM, or of each of its vCPUs.
#[derive(Debug)]
pub(super) struct KvmStats {
    /// Each with its samples' labels.
    files: Vec<(String, File)>,
    stats: Vec<Stat>,
    /// Where the values are in each file, and their length.
    data: (u64, usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Counter,
    Gauge,
    /// Bucket 0 counts zeros, bucket n values from 2^(n-1) to below 2^n;
    /// `sum` is where their sum is, in the data.
    LogHistogram {
        buckets: usize,
        sum: usize,
    },
}

#[derive(Debug, PartialEq)]
struct Stat {
    name: String,
    kind: Kind,
    /// What a value of 1 is in the unit its name gives, if not 1.
    scale: Option<f64>,
    /// Where its value is, in the data.
    offset: usize,
}

impl KvmStats {
    pub(super) fn vm(vm: &VmFd) -> io::Result<Self> {
        Self::new("kvm_vm", vec![(String::new(), open(vm)?)])
    }

    /// By the vCPUs' numbers.
    pub(super) fn vcpus(vcpus: &[VcpuFd]) -> io::Result<Self> {
        let files = (vcpus.iter().enumerate())
            .map(|(n, vcpu)| Ok((format!("vcpu=\"{n}\""), open(vcpu)?)))
            .collect::<io::Result<_>>()?;
        Self::new("kvm_vcpu", files)
    }

    fn new(prefix: &str, files: Vec<(String, File)>) -> io::Result<Self> {
        let (_, first) = files.first().ok_or(io::ErrorKind::InvalidInput)?;
        let mut header = [0; HEADER];
        first.read_exact_at(&mut header, 0)?;
        let field = |n: usize| u32_at(&header, 4 * n);
        let (name_len, count) = (field(1) as usize, field(2) as usize);
        let mut descs = vec![0; count * (DESC + name_len)];
        first.read_exact_at(&mut descs, field(4).into())?;
        let (stats, len) = parse(prefix, &descs, DESC + name_len);
        Ok(Self {
            files,
            stats,
            data: (field(5).into(), len),
        })
    }
}

impl Statistics for KvmStats {
    fn write(&self, out: &mut Text) {
        let (at, len) = self.data;
        let mut values = Vec::new();
        for (labels, file) in &self.files {
            let mut data = vec![0; len];
            if let Err(e) = file.read_exact_at(&mut data, at) {
                return warn!("KVM's statistics: {e}");
            }
            values.push((labels.as_str(), data));
        }
        self.stats.iter().for_each(|s| s.write(&values, out));
    }
}

fn open(fd: &impl AsRawFd) -> io::Result<File> {
    // SAFETY: the ioctl takes no argument.
    let stats = unsafe { libc::ioctl(fd.as_raw_fd(), KVM_GET_STATS_FD, 0) };
    if stats < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the ioctl returned a new file descriptor, which nothing else
    // owns.
    Ok(unsafe { File::from_raw_fd(stats) })
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// The statistics that `descs`, each `size` long, describe, and the length
/// of their data. Names end as Prometheus's do, in the unit, and `_total`
/// for a counter; a histogram takes in the statistic of its sum.
fn parse(prefix: &str, descs: &[u8], size: usize) -> (Vec<Stat>, usize) {
    let mut stats = Vec::new();
    let mut end = 0;
    for desc in descs.chunks_exact(size) {
        let flags = u32_at(desc, 0);
        let exponent = i16::from_ne_bytes([desc[4], desc[5]]);
        let values = usize::from(u16::from_ne_bytes([desc[6], desc[7]]));
        let offset = u32_at(desc, 8) as usize;
        let name = CStr::from_bytes_until_nul(&desc[DESC..]).unwrap_or_default();
        let name = name.to_string_lossy();
        let kind = match flags & KVM_STATS_TYPE_MASK {
            KVM_STATS_TYPE_CUMULATIVE if values == 1 => Kind::Counter,
            KVM_STATS_TYPE_INSTANT | KVM_STATS_TYPE_PEAK if values == 1 => Kind::Gauge,
            KVM_STATS_TYPE_LOG_HIST if (1..=64).contains(&values) => Kind::LogHistogram {
                buckets: values,
                sum: 0,
            },
            // KVM has no linear histogram.
            _ => continue,
        };
        let unit = match flags & KVM_STATS_UNIT_MASK {
            KVM_STATS_UNIT_BYTES => "_bytes",
            KVM_STATS_UNIT_SECONDS => "_seconds",
            KVM_STATS_UNIT_CYCLES => "_cycles",
            _ => "",
        };
        let base = if flags & KVM_STATS_BASE_MASK == KVM_STATS_BASE_POW2 {
            2.0_f64
        } else {
            10.0
        };
        let name = name.trim_end_matches("_hist").trim_end_matches("_ns");
        end = end.max(offset + 8 * values);
        stats.push(Stat {
            name: format!("{prefix}_{name}{unit}"),
            kind,
            scale: (exponent != 0).then(|| base.powi(exponent.into())),
            offset,
        });
    }
    let sums: Vec<_> = (stats.iter())
        .filter(|s| s.kind == Kind::Counter)
        .map(|s| (s.name.clone(), s.offset))
        .collect();
    // Prometheus has no histogram without a sum.
    stats.retain_mut(|stat| match &mut stat.kind {
        Kind::LogHistogram { sum, .. } => {
            let found = sums.iter().find(|(name, _)| *name == stat.name);
            found.is_some_and(|&(_, offset)| {
                *sum = offset;
                true
            })
        }
        Kind::Counter | Kind::Gauge => true,
    });
    let histograms: Vec<_> = (stats.iter())
        .filter(|s| matches!(s.kind, Kind::LogHistogram { .. }))
        .map(|s| s.name.clone())
        .collect();
    stats.retain(|s| s.kind != Kind::Counter || !histograms.contains(&s.name));
    for stat in stats.iter_mut().filter(|s| s.kind == Kind::Counter) {
        stat.name.push_str("_total");
    }
    (stats, end)
}

impl Stat {
    /// Writes its samples, from the labels and the data of each file.
    fn write(&self, files: &[(&str, Vec<u8>)], out: &mut Text) {
        let name = &self.name;
        let (kind, histogram) = match self.kind {
            Kind::Counter => ("counter", None),
            Kind::Gauge => ("gauge", None),
            Kind::LogHistogram { buckets, sum } => ("histogram", Some((buckets, sum))),
        };
        out.metric(name, kind);
        for (labels, data) in files {
            if let Some((buckets, sum)) = histogram {
                let counts: Vec<_> = (0..buckets)
                    .map(|n| u64_at(data, self.offset + 8 * n))
                    .collect();
                let bounds = (0..buckets - 1).map(|n| self.scaled((1 << n) - 1));
                out.histogram(
                    name,
                    labels,
                    bounds,
                    &counts,
                    self.scaled(u64_at(data, sum)),
                );
            } else {
                let value = u64_at(data, self.offset);
                if self.scale.is_some() {
                    out.sample(name, labels, self.scaled(value));
                } else {
                    out.sample(name, labels, value);
                }
            }
        }
    }

    #[expect(clippy::cast_precision_loss, reason = "as Prometheus stores it")]
    fn scaled(&self, value: u64) -> f64 {
        value as f64 * self.scale.unwrap_or(1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: usize = DESC + 16;

    fn desc(flags: u32, exponent: i16, values: u16, offset: u32, name: &str) -> Vec<u8> {
        let mut desc = flags.to_ne_bytes().to_vec();
        desc.extend(exponent.to_ne_bytes());
        desc.extend(values.to_ne_bytes());
        desc.extend(offset.to_ne_bytes());
        desc.extend([0; 4]);
        desc.extend(name.as_bytes());
        desc.resize(SIZE, 0);
        desc
    }

    #[test]
    fn each_kind_of_statistic() {
        let seconds = KVM_STATS_UNIT_SECONDS;
        let descs = [
            desc(KVM_STATS_TYPE_CUMULATIVE, 0, 1, 0, "exits"),
            desc(seconds, -9, 1, 8, "wait_ns"),
            desc(KVM_STATS_TYPE_LOG_HIST | seconds, -9, 3, 16, "wait_hist"),
            desc(KVM_STATS_TYPE_INSTANT, 0, 1, 40, "blocking"),
            desc(seconds, -9, 1, 48, "other_ns"),
            desc(15, 0, 1, 56, "unknown"),
        ]
        .concat();
        let (stats, len) = parse("kvm_vcpu", &descs, SIZE);
        assert_eq!(len, 56);
        let data: Vec<u8> = [7_u64, 1 << 30, 1, 2, 4, 1, 1 << 29]
            .into_iter()
            .flat_map(u64::to_ne_bytes)
            .collect();
        let mut out = Text::default();
        let files = [("vcpu=\"0\"", data)];
        for stat in &stats {
            stat.write(&files, &mut out);
        }
        let expected = r#"
# TYPE kvm_vcpu_exits_total counter
kvm_vcpu_exits_total{vcpu="0"} 7
# TYPE kvm_vcpu_wait_seconds histogram
kvm_vcpu_wait_seconds_bucket{vcpu="0",le="0"} 1
kvm_vcpu_wait_seconds_bucket{vcpu="0",le="0.000000001"} 3
kvm_vcpu_wait_seconds_bucket{vcpu="0",le="+Inf"} 7
kvm_vcpu_wait_seconds_sum{vcpu="0"} 1.073741824
kvm_vcpu_wait_seconds_count{vcpu="0"} 7
# TYPE kvm_vcpu_blocking gauge
kvm_vcpu_blocking{vcpu="0"} 1
# TYPE kvm_vcpu_other_seconds_total counter
kvm_vcpu_other_seconds_total{vcpu="0"} 0.536870912"#;
        assert_eq!(
            out.as_str().lines().collect::<Vec<_>>(),
            expected.trim_start().lines().collect::<Vec<_>>()
        );
    }
}
