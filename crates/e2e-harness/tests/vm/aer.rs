//! Advanced Error Reporting, as Linux hears of it.

use anyhow::{Result, ensure};
use e2e_harness::Vm;

/// A root port, and the ports of a switch below it, whose messages it
/// passes on.
#[test]
fn an_error_is_reported_by_the_port_that_detects_it() -> Result<()> {
    const PORTS: [(&str, &str); 3] = [
        ("rp0", "/sys/bus/pci/devices/0000:00:01.0"),
        ("sw0.0", "/sys/bus/pci/devices/0000:02:00.0"),
        ("sw0.1", "/sys/bus/pci/devices/0000:02:01.0"),
    ];
    // By another port each, and as Linux names them.
    const ERRORS: [(&str, &str, &str); 3] = [
        ("receiver-error", "correctable", "RxErr"),
        ("bad-tlp", "correctable", "BadTLP"),
        ("completion-timeout", "nonfatal", "CmpltTO"),
    ];
    let vm = Vm::boot("--root-port id=rp0 --switch id=sw0,bus=rp0,ports=2")?;
    for ((id, port), (error, severity, name)) in PORTS.into_iter().zip(ERRORS) {
        vm.remote(&format!("inject-error {id} {error}"))?;
        vm.eventually(|| reported(&vm, port, severity, name));
    }
    // And by no other.
    for (n, (id, port)) in PORTS.into_iter().enumerate() {
        for (m, (_, severity, name)) in ERRORS.into_iter().enumerate() {
            let count = count(&vm, port, severity, name)?;
            assert_eq!(count, u32::from(n == m), "{name} of {id}");
        }
    }
    vm.power_off()
}

/// Fails unless Linux has heard of one error `name` from the port that is
/// `port` in sysfs.
pub(crate) fn reported(vm: &Vm, port: &str, severity: &str, name: &str) -> Result<()> {
    let count = count(vm, port, severity, name)?;
    ensure!(count == 1, "{count} {name} from {port}");
    Ok(())
}

fn count(vm: &Vm, port: &str, severity: &str, name: &str) -> Result<u32> {
    // "RxErr 0", and so on, a line each.
    let counts = vm.read(&format!("{port}/aer_dev_{severity}"))?;
    let line = counts.lines().find_map(|line| line.strip_prefix(name));
    let Some(count) = line else {
        anyhow::bail!("no {name} in {counts}");
    };
    Ok(count.trim().parse()?)
}
