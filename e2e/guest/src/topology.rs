//! The VMM's CPU topology and NUMA nodes, as the host boots them.
//!
//! Sockets of dies of cores of threads, vCPU n thread n % threads of its
//! core; a node per socket, each at `distance` from the others; and
//! virtio-blk below a root port on the last node.

use crate::check::{expect, ok};
use crate::pci;
use crate::sys::{attr, names, output};
use anyhow::{Context, Result, ensure};
use std::fs;
use std::path::Path;
use virtio_bindings::virtio_ids::VIRTIO_ID_BLOCK;

#[derive(clap::Args, Debug)]
pub struct Shape {
    #[arg(long)]
    sockets: u8,
    #[arg(long)]
    dies: u8,
    #[arg(long)]
    cores: u8,
    #[arg(long)]
    threads: u8,
}

/// `len` CPUs from `first`, as Linux lists them.
fn list(first: u8, len: u8) -> String {
    match len {
        1 => first.to_string(),
        _ => format!("{first}-{}", first + len - 1),
    }
}

/// Whether Linux 6.8 shows no L3 for the caches of `dir`, though the PPTT
/// has one. KVM makes up an arm64 guest's `CLIDR_EL1`, and on some hosts gives
/// it an L1 of instructions alone, not of data too as the PPTT says; Linux
/// then counts a cache too many, and drops the last. KVM resets the register
/// as a CPU starts, so omega-vmm cannot set it right.
fn hides_l3(dir: &Path) -> bool {
    let l1: Vec<String> = (names(dir).iter())
        .filter(|name| attr(&dir.join(name), "level").is_ok_and(|l| l == "1"))
        .filter_map(|name| attr(&dir.join(name), "type").ok())
        .collect();
    cfg!(target_arch = "aarch64") && l1 == ["Instruction"]
}

/// That the scheduler balances load among each CPU's neighbours of each of
/// `sizes`, the smallest first: what the caches and the topology are for.
fn domains(sizes: [u8; 4]) -> Result<()> {
    let stats = fs::read_to_string("/proc/schedstat")?;
    // cpuN ..., then of each of its domains: domainN MASK ...
    let mut got: Vec<Vec<u128>> = Vec::new();
    for line in stats.lines() {
        if line.starts_with("cpu") {
            got.push(Vec::new());
        } else if line.starts_with("domain") {
            let mask = line.split(' ').nth(1).context("a domain's CPUs")?;
            let mask = u128::from_str_radix(&mask.replace(',', ""), 16)?;
            got.last_mut().context("a domain of no CPU")?.push(mask);
        }
    }
    let want: Vec<Vec<u128>> = (0..sizes[3])
        .map(|cpu| {
            let span = |of: u8| ((1 << of) - 1) << (cpu / of * of);
            let mut spans: Vec<u128> = sizes.into_iter().map(span).collect();
            // Linux leaves out a domain like the one within it.
            spans.dedup();
            spans
        })
        .collect();
    let show = |cpus: &[Vec<u128>]| {
        let cpus = cpus.iter().map(|spans| {
            let spans: Vec<String> = spans.iter().map(|s| format!("{s:x}")).collect();
            spans.join("<")
        });
        cpus.collect::<Vec<_>>().join(" ")
    };
    expect("scheduling domains", &show(&got), &show(&want))
}

/// The name of the last cache of `cpu` at `level`, such as index2.
fn cache(cpu: &Path, level: &str) -> Result<String> {
    let dir = cpu.join("cache");
    let at = |name: &String| attr(&dir.join(name), "level").is_ok_and(|l| l == level);
    (names(&dir).into_iter().rfind(at)).with_context(|| format!("no L{level} cache"))
}

pub fn run(shape: &Shape, distance: u8) -> Result<()> {
    let core = shape.threads;
    let die = core * shape.cores;
    let package = die * shape.dies;
    let count = package * shape.sockets;
    let cpus = Path::new("/sys/devices/system/cpu");
    expect("CPUs online", &attr(cpus, "online")?, &list(0, count))?;

    // Each attribute of every CPU, in order, against what the shape says.
    let each = |name: &str, path: &str, want: &dyn Fn(u8) -> String| -> Result<()> {
        let mut got = Vec::new();
        for n in 0..count {
            got.push(attr(&cpus.join(format!("cpu{n}")), path)?);
        }
        let want: Vec<String> = (0..count).map(want).collect();
        expect(name, &got.join(" "), &want.join(" "))
    };
    let first = |n: u8, of: u8| n / of * of;
    if cfg!(target_arch = "x86_64") {
        each("packages", "topology/physical_package_id", &|n| {
            (n / package).to_string()
        })?;
        each("dies", "topology/die_id", &|n| {
            (n % package / die).to_string()
        })?;
    } else {
        // Linux takes no die from arm64's PPTT, and of the package an ID
        // that is only unique: who shares a package is checked below.
        ensure!(shape.dies == 1, "arm64 has no dies");
    }
    each("SMT siblings", "topology/thread_siblings_list", &|n| {
        list(first(n, core), core)
    })?;
    each("package siblings", "topology/core_siblings_list", &|n| {
        list(first(n, package), package)
    })?;
    let mut levels = vec![("2", "L2 sharing", core)];
    if hides_l3(&cpus.join("cpu0/cache")) {
        ok("L1 is of instructions alone, as KVM has it here: no L3 to check in sysfs");
    } else {
        levels.push(("3", "L3 sharing", die));
    }
    for (level, name, of) in levels {
        // KVM gives an arm64 guest an L1 without a data cache, so the index
        // of a level is not the same everywhere.
        let index = cache(&cpus.join("cpu0"), level)?;
        each(name, &format!("cache/{index}/shared_cpu_list"), &|n| {
            list(first(n, of), of)
        })?;
    }

    domains([core, die, package, count])?;

    // `_OSC` grants what the root ports have, of all that Linux asks for.
    let log = output("busybox", &["dmesg"])?;
    let controls = (log.lines())
        .find_map(|l| l.split_once("_OSC: OS now controls "))
        .context("no controls granted by _OSC")?;
    let has = "[PCIeHotplug PME AER PCIeCapability]";
    expect("_OSC controls", controls.1.trim(), has)?;

    let nodes = Path::new("/sys/devices/system/node");
    expect(
        "NUMA nodes",
        &attr(nodes, "online")?,
        &list(0, shape.sockets),
    )?;
    for s in 0..shape.sockets {
        let node = nodes.join(format!("node{s}"));
        expect(
            &format!("node{s} CPUs"),
            &attr(&node, "cpulist")?,
            &list(s * package, package),
        )?;
        let distances: Vec<String> = (0..shape.sockets)
            .map(|t| if s == t { 10 } else { distance }.to_string())
            .collect();
        expect(
            &format!("node{s} distances"),
            &attr(&node, "distance")?,
            &distances.join(" "),
        )?;
    }
    let blk = pci::virtio(VIRTIO_ID_BLOCK)?;
    let last = (shape.sockets - 1).to_string();
    expect("virtio-blk's node", &attr(&blk, "numa_node")?, &last)?;
    expect("virtio-blk's driver", &pci::driver(&blk), "virtio-pci")
}
