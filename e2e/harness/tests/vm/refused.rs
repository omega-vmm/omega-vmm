//! What this host or its guests lack, asked for: omega-vmm must say so, and
//! exit. x86-64 Linux lacks nothing.

use e2e_harness::Vm;

fn refused(args: &str, why: &str) {
    let error = Vm::boot(args).expect_err(args);
    let error = format!("{error:#}");
    assert!(error.contains(why), "{args}: no {why:?} in {error}");
}

#[cfg(target_arch = "aarch64")]
#[test]
fn what_arm64_guests_lack() {
    // Linux 6.8 takes no die from the PPTT, which tells it the topology.
    refused("--cpus dies=2", "use sockets=N");
    refused("--iommu intel", "is for x86-64 guests");
}

#[cfg(target_os = "macos")]
#[test]
fn what_macos_lacks() {
    refused("--shared-memory", "need Linux");
    refused("--vfio device=0000:01:00.0", "need Linux");
    refused("--vfio-user socket=/nonexistent", "need Linux");
    refused("--net tap=tap0", "has no taps");
    refused("--seccomp on", "no system call filters");
    refused("--seccomp log", "no system call filters");
}
