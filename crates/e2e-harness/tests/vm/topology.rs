//! The CPU topology and the NUMA nodes that Linux finds.

use anyhow::{Context, Result};
use e2e_harness::{TempFile, Vm};

const SOCKETS: usize = 2;
/// arm64 has none, as `refused` checks.
const DIES: usize = if cfg!(target_arch = "x86_64") { 2 } else { 1 };
const CORES: usize = 2;
const THREADS: usize = 2;

/// How many CPUs each has.
const CORE: usize = THREADS;
const DIE: usize = CORE * CORES;
const PACKAGE: usize = DIE * DIES;
const ALL: usize = PACKAGE * SOCKETS;

/// omega-vmm's arguments for these CPUs, and a node for each socket.
fn shape() -> String {
    format!(
        "--cpus sockets={SOCKETS},dies={DIES},cores={CORES},threads={THREADS} \
         --numa cpus={},memory=512M,distances=10:31 \
         --numa cpus={},memory=512M,distances=31:10",
        group(0, PACKAGE),
        group(PACKAGE, PACKAGE)
    )
}

/// The CPUs that `cpu` is among, in groups of `size`, as Linux lists them.
fn group(cpu: usize, size: usize) -> String {
    let first = cpu / size * size;
    format!("{first}-{}", first + size - 1)
}

/// That the file `path` of each CPU's directory says what `want` does.
fn assert_each(vm: &Vm, path: &str, want: impl Fn(usize) -> String) -> Result<()> {
    let last = ALL - 1;
    let got = vm.sh(&format!(
        "cd /sys/devices/system/cpu; for n in $(seq 0 {last}); do cat cpu$n/{path}; done"
    ))?;
    let want: Vec<String> = (0..ALL).map(want).collect();
    assert_eq!(got.lines().collect::<Vec<_>>(), want, "{path}");
    Ok(())
}

#[test]
fn cpus_share_what_their_place_says() -> Result<()> {
    let vm = Vm::boot(&shape())?;
    let online = vm.read("/sys/devices/system/cpu/online")?;
    assert_eq!(online, group(0, ALL));

    // Linux takes of arm64's package an ID that is only unique.
    if cfg!(target_arch = "x86_64") {
        assert_each(&vm, "topology/physical_package_id", |n| {
            (n / PACKAGE).to_string()
        })?;
        assert_each(&vm, "topology/die_id", |n| (n % PACKAGE / DIE).to_string())?;
    }
    assert_each(&vm, "topology/thread_siblings_list", |n| group(n, CORE))?;
    assert_each(&vm, "topology/core_siblings_list", |n| group(n, PACKAGE))?;

    let l2 = cache(&vm, 2)?.context("no L2")?;
    assert_each(&vm, &format!("{l2}/shared_cpu_list"), |n| group(n, CORE))?;
    match cache(&vm, 3)? {
        Some(l3) => assert_each(&vm, &format!("{l3}/shared_cpu_list"), |n| group(n, DIE))?,
        None => assert!(hides_l3(&vm)?, "no L3"),
    }

    assert_eq!(domains(&vm)?, (0..ALL).map(balanced).collect::<Vec<_>>());
    vm.power_off()
}

#[test]
fn a_node_has_its_cpus_distances_and_devices() -> Result<()> {
    let image = TempFile::new(b"", 1 << 20)?;
    let vm = Vm::boot(&format!(
        "{} --root-port id=rp0 --root-port id=rp1,numa=1,iommu=on \
         --disk path={image},serial=far,bus=rp1",
        shape()
    ))?;
    let node = |path: &str| vm.read(&format!("/sys/devices/system/node/{path}"));
    assert_eq!(node("online")?, "0-1");
    assert_eq!(node("node0/cpulist")?, group(0, PACKAGE));
    assert_eq!(node("node1/cpulist")?, group(PACKAGE, PACKAGE));
    assert_eq!(node("node0/distance")?, "10 31");
    assert_eq!(node("node1/distance")?, "31 10");
    // Of the PCI function whose virtio device the disk is.
    let disk = vm.disk("far")?;
    let numa_node = format!("/sys/block/{disk}/device/../numa_node");
    assert_eq!(vm.read(&numa_node)?, "1");
    vm.power_off()
}

/// The directory of the last of CPU 0's caches at `level`, in the CPU's.
fn cache(vm: &Vm, level: u8) -> Result<Option<String>> {
    let mut found = None;
    for index in caches(vm)? {
        if vm.read(&format!("/sys/devices/system/cpu/cpu0/{index}/level"))? == level.to_string() {
            found = Some(index);
        }
    }
    Ok(found)
}

fn caches(vm: &Vm) -> Result<Vec<String>> {
    let mut names = vm.list("/sys/devices/system/cpu/cpu0/cache")?;
    names.retain(|name| name.starts_with("index"));
    names.sort();
    Ok(names.iter().map(|name| format!("cache/{name}")).collect())
}

/// Whether Linux 6.8 shows no L3, though the PPTT has one. KVM makes up an
/// arm64 guest's `CLIDR_EL1`, and on some hosts gives it an L1 of
/// instructions alone, not of data too as the PPTT says; Linux then counts a
/// cache too many, and drops the last. KVM resets the register as a CPU
/// starts, so omega-vmm cannot set it right.
fn hides_l3(vm: &Vm) -> Result<bool> {
    let mut l1 = Vec::new();
    for index in caches(vm)? {
        let of = |name| vm.read(&format!("/sys/devices/system/cpu/cpu0/{index}/{name}"));
        if of("level")? == "1" {
            l1.push(of("type")?);
        }
    }
    Ok(cfg!(target_arch = "aarch64") && l1 == ["Instruction"])
}

/// The CPUs among which the scheduler balances the load of each, a mask for
/// each domain, the smallest first: what the caches and the topology are for.
fn domains(vm: &Vm) -> Result<Vec<Vec<u128>>> {
    // cpuN ..., then of each of its domains: domainN MASK ...
    let mut cpus: Vec<Vec<u128>> = Vec::new();
    for line in vm.read("/proc/schedstat")?.lines() {
        if line.starts_with("cpu") {
            cpus.push(Vec::new());
        } else if line.starts_with("domain") {
            let mask = line.split(' ').nth(1).context("a domain's CPUs")?;
            let mask = u128::from_str_radix(&mask.replace(',', ""), 16)?;
            cpus.last_mut().context("a domain of no CPU")?.push(mask);
        }
    }
    Ok(cpus)
}

/// What `domains` should be, of `cpu`.
fn balanced(cpu: usize) -> Vec<u128> {
    let mask = |size: usize| ((1_u128 << size) - 1) << (cpu / size * size);
    let mut masks: Vec<u128> = [CORE, DIE, PACKAGE, ALL].map(mask).into();
    // Linux leaves out a domain like the one within it.
    masks.dedup();
    masks
}
