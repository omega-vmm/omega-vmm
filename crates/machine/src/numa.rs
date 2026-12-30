//! The NUMA nodes as the guest sees them: each one's vCPUs, its share of
//! RAM in guest physical address order, and its distances. A die is in one
//! node, since its cores share a last-level cache.

use crate::Topology;
use anyhow::{Context, Result, bail, ensure};
use std::ops::Range;

/// The distance from a node to itself, and the default to another.
const LOCAL: u8 = 10;
const REMOTE: u8 = 20;

/// A NUMA node: its vCPUs, its memory and its distance to the others.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub cpus: Vec<u8>,
    pub memory: Vec<Range<u64>>,
    /// Where memory may be plugged in.
    pub hotplug: Option<Range<u64>>,
    pub distances: Vec<u8>,
}

/// The nodes that `given` describes, which have all of `topology`'s vCPUs and
/// of `ram`; none if it is empty.
pub fn nodes<T: Topology>(
    given: &[vm_config::Node],
    topology: T,
    ram: &[Range<u64>],
) -> Result<Vec<Node>> {
    let count = given.len();
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut owner = vec![None; topology.count().into()];
    let mut ram = ram.iter().cloned();
    let mut piece = ram.next().unwrap_or_default();
    let mut nodes = Vec::new();
    for (i, n) in given.iter().enumerate() {
        for &cpu in &n.cpus.0 {
            let slot = (owner.get_mut(usize::from(cpu)))
                .with_context(|| format!("NUMA node {i}: no CPU {cpu}"))?;
            if let Some(other) = slot.replace(i) {
                bail!("CPU {cpu} is in NUMA nodes {other} and {i}");
            }
        }
        let mut memory = Vec::new();
        let mut left = n.memory.0;
        while left > 0 {
            if piece.is_empty() {
                piece = ram.next().expect("as much RAM as the nodes have");
            }
            let take = left.min(piece.end - piece.start);
            memory.push(piece.start..piece.start + take);
            piece.start += take;
            left -= take;
        }
        let distances = if n.distances.is_empty() {
            (0..count)
                .map(|j| if i == j { LOCAL } else { REMOTE })
                .collect()
        } else {
            n.distances.clone()
        };
        ensure!(
            distances.len() == count,
            "NUMA node {i}: {} distances for {count} nodes",
            distances.len()
        );
        for (j, &d) in distances.iter().enumerate() {
            let ok = if i == j { d == LOCAL } else { d > LOCAL };
            ensure!(
                ok,
                "NUMA node {i}: distance {d} to node {j}; \
                 to itself it is {LOCAL}, to others more"
            );
        }
        nodes.push(Node {
            cpus: n.cpus.0.clone(),
            memory,
            hotplug: None,
            distances,
        });
    }
    let mut die_node = Vec::new();
    for (cpu, node) in (0..).zip(owner) {
        let node = node.with_context(|| format!("CPU {cpu} is in no NUMA node"))?;
        let die = usize::from(topology.die(cpu));
        if die == die_node.len() {
            die_node.push((cpu, node));
        }
        let (first, other) = die_node[die];
        ensure!(
            node == other,
            "CPUs {first} and {cpu} share a {llc} but are in NUMA nodes {other} and {node}; \
             give each node whole {llc}s, as with --cpus {llc}s=N",
            llc = T::LLC
        );
    }
    Ok(nodes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{aarch64, x86_64};
    use vm_config::flags;

    /// Between two pieces of RAM, for devices.
    const HOLE: Range<u64> = 3 << 30..4 << 30;

    /// The nodes of a VM with `cpus` that is given `nodes`.
    fn nodes_of<T: Topology>(cpus: &str, nodes: &[&str]) -> Result<Vec<Node>> {
        let given: Vec<vm_config::Node> =
            nodes.iter().map(|n| flags::numa_node(n).unwrap()).collect();
        let topology = T::new(cpus.parse().unwrap()).unwrap();
        let memory: u64 = given.iter().map(|n| n.memory.0).sum();
        let low = memory.min(HOLE.start);
        let high = HOLE.end..HOLE.end + memory - low;
        let ram: Vec<_> = [0..low, high]
            .into_iter()
            .filter(|r| !r.is_empty())
            .collect();
        super::nodes(&given, topology, &ram)
    }

    #[test]
    fn memory_is_shared_out_in_address_order() {
        let nodes = nodes_of::<x86_64::Topology>(
            "sockets=2,cores=2",
            &["cpus=0-1,memory=2G", "cpus=2-3,memory=2G,distances=21:10"],
        )
        .unwrap();
        let g = 1_u64 << 30;
        let memory = |n: &Node| {
            n.memory
                .iter()
                .map(|r| (r.start, r.end))
                .collect::<Vec<_>>()
        };
        assert_eq!(memory(&nodes[0]), [(0, 2 * g)]);
        assert_eq!(memory(&nodes[1]), [(2 * g, 3 * g), (4 * g, 5 * g)]);
        assert_eq!(nodes[0].distances, [10, 20]);
        assert_eq!(nodes[1].distances, [21, 10]);
        assert_eq!(nodes[1].cpus, [2, 3]);
    }

    #[test]
    fn nodes_must_cover_the_vm() {
        cover::<x86_64::Topology>("die");
        cover::<aarch64::Topology>("socket");
    }

    fn cover<T: Topology>(llc: &str) {
        let err = |cpus, nodes: &[&str]| nodes_of::<T>(cpus, nodes).unwrap_err().to_string();
        assert_eq!(err("2", &["cpus=0,memory=1G"]), "CPU 1 is in no NUMA node");
        let two = ["cpus=0-1,memory=1G", "cpus=1,memory=1G"];
        assert!(err("2", &two).contains("NUMA nodes 0 and 1"));
        assert!(err("2", &["cpus=0-2,memory=1G"]).contains("no CPU 2"));
        assert!(err("1", &["cpus=0,memory=1G,distances=10:20"]).contains("2 distances"));
        let near = ["cpus=0,memory=1G", "cpus=1,memory=1G,distances=10:10"];
        assert!(err("sockets=2", &near).contains("distance 10 to node 0"));
        let split = ["cpus=0-2,memory=1G", "cpus=3,memory=1G"];
        assert!(err("4", &split).starts_with(&format!("CPUs 0 and 3 share a {llc}")));
        assert!(
            nodes_of::<T>(
                "sockets=2,cores=2",
                &["cpus=0-1,memory=1G", "cpus=2-3,memory=1G"]
            )
            .is_ok()
        );
        assert_eq!(nodes_of::<T>("1", &[]).unwrap(), []);
    }
}
