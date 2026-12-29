//! What the firmware leaves of PCI Express to Linux.

use anyhow::{Context, Result};
use e2e_harness::Vm;

/// `_OSC` grants what the root ports have, of all that Linux asks for.
#[test]
fn linux_controls_what_root_ports_have() -> Result<()> {
    let vm = Vm::boot("--root-port id=rp0")?;
    let log = vm.exec("dmesg")?;
    let (_, controls) = (log.lines())
        .find_map(|line| line.split_once("_OSC: OS now controls "))
        .context("no controls granted by _OSC")?;
    assert_eq!(controls.trim(), "[PCIeHotplug PME AER PCIeCapability]");
    vm.power_off()
}
