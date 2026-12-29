//! What a test is told of a guest that stops answering.

use anyhow::Result;
use e2e_harness::Vm;

#[test]
fn a_panic_is_told_from_a_hang() -> Result<()> {
    let vm = Vm::boot("")?;
    let lost = vm.write("/proc/sysrq-trigger", "c").unwrap_err();
    let lost = format!("{lost:#}");
    assert!(lost.contains("the guest panicked"), "{lost}");
    Ok(())
}

#[test]
#[should_panic(expected = "the guest panicked")]
fn nothing_waits_for_a_guest_that_is_lost() {
    let vm = Vm::boot("").unwrap();
    vm.eventually(|| vm.write("/proc/sysrq-trigger", "c"));
}

#[test]
fn a_vmm_that_does_not_start_is_not_waited_for() {
    let refused = Vm::boot("--no-such-option").unwrap_err();
    let refused = format!("{refused:#}");
    assert!(refused.contains("omega-vmm exited"), "{refused}");
}
