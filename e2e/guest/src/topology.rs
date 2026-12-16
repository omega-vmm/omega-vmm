//! The VMM's CPU topology and NUMA nodes, as the host boots them: sockets
//! of dies of cores of threads, vCPU n thread n % threads of its core; a
//! node per socket, each at `distance` from the others; and virtio-blk
//! below a root port on the last node.

use crate::check::expect;
use crate::pci;
use crate::sys::attr;
use anyhow::Result;
use std::path::Path;
use virtio_bindings::virtio_ids::VIRTIO_ID_BLOCK;

#[derive(clap::Args, Debug)]
pub(crate) struct Shape {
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

pub(crate) fn run(shape: &Shape, distance: u8) -> Result<()> {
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
    each("packages", "topology/physical_package_id", &|n| {
        (n / package).to_string()
    })?;
    each("dies", "topology/die_id", &|n| {
        (n % package / die).to_string()
    })?;
    each("SMT siblings", "topology/thread_siblings_list", &|n| {
        list(first(n, core), core)
    })?;
    each("package siblings", "topology/core_siblings_list", &|n| {
        list(first(n, package), package)
    })?;
    each("L2 sharing", "cache/index2/shared_cpu_list", &|n| {
        list(first(n, core), core)
    })?;
    each("L3 sharing", "cache/index3/shared_cpu_list", &|n| {
        list(first(n, die), die)
    })?;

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
