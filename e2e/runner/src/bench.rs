//! `e2e bench`: how fast the VMM's virtio devices are, beside another
//! build's. Numbers are of this machine as it is now, so runs of the two
//! alternate, and the median of each is what counts.

use crate::{TAP, build, image};
use anyhow::{Context, Result, ensure};
use e2e_protocol::{Line, bench, echo, vsock};
use e2e_runner::{IOMMUS, Image, Run};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::thread;

const DISK: usize = 1 << 30;
/// What virtio-net is measured on: the peer of a socket would have to
/// speak TCP itself, and be what is measured.
const TAPS: bool = cfg!(target_os = "linux");

/// The median of `runs` runs of this checkout's VMM, and of `base`.
pub(crate) fn run(runs: usize, base: Option<PathBuf>) -> Result<u8> {
    let this = image()?;
    let vmms: Vec<Image> = std::iter::once(this.clone())
        .chain(base.map(|vmm| Image { vmm, ..this }))
        .collect();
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
    println!();
    for name in names {
        let (this, unit) = median(&results[0], name).context("a result")?;
        print!("{name:32} {this:>11} {unit:14}");
        if let Some((base, _)) = results.get(1).and_then(|r| median(r, name)) {
            print!(" base {base:>11} {:+6.1}%", (this / base - 1.0) * 100.0);
        }
        println!();
    }
    Ok(0)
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

/// What guests of `image` measure: every device, then the disk behind each
/// IOMMU.
fn guest(image: &Image) -> Result<Vec<Measured>> {
    let run = Run::new(image.clone(), &build().join("bench"))?;
    // Written, for a hole reads faster than data.
    let disk = run.tmp.join("disk.img");
    fs::write(&disk, vec![0xa5; DISK]).context("the disk")?;
    let disk = format!("path={},queues=4,bus=rp0", disk.display());
    let vsock = run.socket("vsock")?;
    let host = UnixListener::bind(format!("{vsock}_{}", bench::PORT))?;
    thread::spawn(move || {
        for stream in host.incoming().flatten() {
            thread::spawn(move || serve(stream));
        }
    });
    let args = ["--cpus", "4", "--memory", "2G", "--disk", &disk];
    let mut all = args.to_vec();
    let net = format!("tap={TAP},queues=4");
    let vsock = format!("cid={},socket={vsock}", vsock::CID);
    all.extend(["--root-port", "id=rp0", "--vsock", &vsock]);
    let command = if TAPS {
        all.extend(["--net", &net]);
        "e2e-guest bench"
    } else {
        "e2e-guest bench --no-net"
    };
    let mut results = boot(&run, command, &all, "")?;
    let bench = "e2e-guest bench --disk";
    // Flushing the IOTLB from a timer, as Linux does unless told not to.
    let lazy =
        format!("for t in /sys/kernel/iommu_groups/*/type; do echo DMA-FQ > $t; done; {bench}");
    for &iommu in IOMMUS {
        let command = if iommu == "intel" { &lazy } else { bench };
        let mut args = args.to_vec();
        args.extend(["--root-port", "id=rp0,iommu=on", "--iommu", iommu]);
        results.extend(boot(&run, command, &args, &format!("{iommu}-iommu-"))?);
    }
    Ok(results)
}

/// The results of `command`, their names after `prefix`.
fn boot(run: &Run, command: &str, args: &[&str], prefix: &str) -> Result<Vec<Measured>> {
    let status = run.boot(command, args)?.wait()?;
    ensure!(status == 0, "{command}: exit {status}");
    let console = File::open(run.out.join("console.log"))?;
    let console = io::read_to_string(console)?;
    (console.lines())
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
