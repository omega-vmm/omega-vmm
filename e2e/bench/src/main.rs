//! How fast the VMM's virtio devices are, beside another build's: virtio-blk,
//! also behind each IOMMU, virtio-net on the tap omega-mq0, and
//! virtio-vsock. Numbers are of this machine as it is now, so runs of the
//! two alternate, and the median of each is what counts.

use anyhow::{Context, Result};
use clap::Parser;
use e2e_harness::{TempFile, Vm};
use e2e_protocol::{Line, bench, echo};
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

const DISK: usize = 1 << 30;
/// What virtio-net is measured on: the peer of a socket would have to
/// speak TCP itself, and be what is measured.
const TAPS: bool = cfg!(target_os = "linux");
/// What `--iommu` takes on this machine: VT-d is of x86-64 alone.
const IOMMUS: &[&str] = if cfg!(target_arch = "x86_64") {
    &["virtio", "intel"]
} else {
    &["virtio"]
};

/// Measures the VMM's virtio devices. The disk is a file in TMPDIR, to be in
/// memory.
#[derive(Parser, Debug)]
#[command(name = "cargo xtask bench")]
struct Args {
    #[arg(long, default_value_t = 3)]
    runs: usize,
    /// Another omega-vmm to compare with.
    #[arg(long, value_name = "PROGRAM")]
    base: Option<PathBuf>,
}

fn main() -> Result<()> {
    let Args { runs, base } = Args::parse();
    let vmms: Vec<PathBuf> = std::iter::once(e2e_harness::vmm()).chain(base).collect();
    if TAPS {
        let tcp = TcpListener::bind((*echo::ADDR.ip(), bench::PORT))
            .context("the host's address on its taps, as tools/tap-pair.sh sets up")?;
        thread::spawn(move || {
            for stream in tcp.incoming().flatten() {
                drop(stream.set_nodelay(true));
                thread::spawn(move || serve(stream));
            }
        });
    } else {
        eprintln!("bench: no taps on this system, so virtio-net is left out");
    }
    let mut results: Vec<Vec<Measured>> = vec![Vec::new(); vmms.len()];
    for run in 0..runs {
        // Each goes first in turn, in case that matters.
        for n in 0..vmms.len() {
            let n = (n + run) % vmms.len();
            results[n].extend(guest(&vmms[n])?);
        }
    }
    let mut names: Vec<&str> = Vec::new();
    for m in &results[0] {
        if !names.contains(&&*m.name) {
            names.push(&m.name);
        }
    }
    for name in names {
        let (this, unit) = median(&results[0], name).context("a result")?;
        print!("{name:32} {this:>11} {unit:14}");
        if let Some((base, _)) = results.get(1).and_then(|r| median(r, name)) {
            print!(" base {base:>11} {:+6.1}%", (this / base - 1.0) * 100.0);
        }
        println!();
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct Measured {
    name: String,
    value: f64,
    unit: String,
}

fn median(results: &[Measured], name: &str) -> Option<(f64, String)> {
    let mut of: Vec<_> = results.iter().filter(|m| m.name == name).collect();
    of.sort_by(|a, b| a.value.total_cmp(&b.value));
    let m = of.get(of.len() / 2)?;
    Some((m.value, m.unit.clone()))
}

/// What guests of `vmm` measure: every device, then the disk behind each
/// IOMMU.
fn guest(vmm: &Path) -> Result<Vec<Measured>> {
    // Written, for a hole reads faster than data.
    let disk = TempFile::new(&vec![0xa5; DISK], DISK as u64)?;
    let args = format!("--cpus 4 --memory 2G --disk path={disk},queues=4,bus=rp0");
    let (net, command) = if TAPS {
        ("--net tap=omega-mq0,queues=4", "e2e-guest bench")
    } else {
        ("", "e2e-guest bench --no-net")
    };
    let mut vm = Vm::boot_on(vmm, &format!("{args} {net} --root-port id=rp0"))?;
    let host = UnixListener::bind(format!("{}_{}", vm.vsock().display(), bench::PORT))?;
    thread::spawn(move || {
        for stream in host.incoming().flatten() {
            thread::spawn(move || serve(stream));
        }
    });
    let mut results = measure(&mut vm, command, "")?;
    vm.power_off()?;

    for &iommu in IOMMUS {
        let args = format!("{args} --root-port id=rp0,iommu=on --iommu {iommu}");
        let mut vm = Vm::boot_on(vmm, &args)?;
        if iommu == "intel" {
            // Flushing the IOTLB from a timer, as Linux does unless told not to.
            vm.sh("for t in /sys/kernel/iommu_groups/*/type; do echo DMA-FQ > $t; done")?;
        }
        let prefix = format!("{iommu}-iommu-");
        results.extend(measure(&mut vm, "e2e-guest bench --disk", &prefix)?);
        vm.power_off()?;
    }
    Ok(results)
}

/// The results of `command`, their names after `prefix`.
fn measure(vm: &mut Vm, command: &str, prefix: &str) -> Result<Vec<Measured>> {
    vm.set_patience(Duration::from_mins(5));
    (vm.exec(command)?.lines())
        .filter_map(|line| match Line::parse(line)? {
            Line::Ok(result) => Some(result),
            Line::Fail(_) | Line::Step(_) | Line::Exit(_) => None,
        })
        .map(|result| {
            let measured = || {
                let (name, value) = result.split_once(" = ")?;
                let (value, unit) = value.split_once(' ')?;
                Some(Measured {
                    name: format!("{prefix}{name}"),
                    value: value.parse().ok()?,
                    unit: unit.to_owned(),
                })
            };
            measured().with_context(|| format!("not a result: {result}"))
        })
        .collect()
}

/// Does what the guest asks of the host, until it closes `stream`.
fn serve(mut stream: impl Read + Write) -> io::Result<()> {
    let mut what = [0];
    stream.read_exact(&mut what)?;
    let mut data = vec![0; bench::CHUNK];
    loop {
        let n = if what[0] == bench::SEND {
            data.len()
        } else {
            stream.read(&mut data)?
        };
        if n == 0 {
            return Ok(());
        }
        if what[0] != bench::DISCARD {
            stream.write_all(&data[..n])?;
        }
    }
}
