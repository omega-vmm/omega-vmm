//! The system call filters omega-vmm puts on itself.

use anyhow::Result;
use e2e_harness::{Peer, TempFile, Vm};
use std::fs;

#[test]
fn every_thread_has_a_filter() -> Result<()> {
    let image = TempFile::new(b"", 1 << 20)?;
    let peer = Peer::new()?;
    let vm = Vm::boot(&format!(
        "--cpus 2 --root-port id=rp0,iommu=on --root-port id=rp1 \
         --disk path={image},bus=rp0 --net socket={peer},bus=rp1"
    ))?;
    for thread in fs::read_dir(format!("/proc/{}/task", vm.pid()))? {
        let thread = thread?.path();
        let name = fs::read_to_string(thread.join("comm"))?;
        let status = fs::read_to_string(thread.join("status"))?;
        let filtered = status.lines().any(|line| line == "Seccomp:\t2");
        assert!(filtered, "thread {} has no filter", name.trim());
    }
    vm.power_off()
}
