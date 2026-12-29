//! What omega-vmm counts as a guest runs.

use anyhow::Result;
use e2e_harness::Vm;

#[test]
fn a_running_guest_is_counted() -> Result<()> {
    let vm = Vm::boot("--cpus 2 --root-port id=rp0")?;
    vm.remote("inject-error rp0 bad-tlp")?;
    let mut samples = vec![
        r#"{reason="mmio",device="pci_config",access="read"}"#,
        r#"pcie_port_errors_total{port="rp0",error="bad-tlp"} 1"#,
        // arm64 has no I/O ports.
        if cfg!(target_arch = "x86_64") {
            r#"{reason="io",device="serial",access="write"}"#
        } else {
            r#"{reason="mmio",device="serial",access="write"}"#
        },
    ];
    if cfg!(target_os = "linux") {
        samples.extend([
            r#"kvm_vcpu_exits_total{vcpu="0"}"#,
            r#"kvm_vcpu_exits_total{vcpu="1"}"#,
            r#"kvm_vcpu_halt_wait_seconds_count{vcpu="0"}"#,
            // What the KVM of each counts for itself.
            if cfg!(target_arch = "x86_64") {
                "kvm_vm_pages_4k "
            } else {
                r#"kvm_vcpu_mmio_exit_user_total{vcpu="0"}"#
            },
        ]);
    }
    assert_counted(&vm, &samples)?;
    vm.power_off()
}

/// That for each of `samples` a metric with it in its line is not 0.
pub(crate) fn assert_counted(vm: &Vm, samples: &[&str]) -> Result<()> {
    let metrics = vm.metrics()?;
    for sample in samples {
        let mut lines = metrics.lines().filter(|line| line.contains(sample));
        assert!(lines.any(|line| !line.ends_with(" 0")), "no {sample}");
    }
    Ok(())
}
