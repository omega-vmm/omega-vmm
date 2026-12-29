//! Devices that come and go while the guest runs.
//!
//! Buses are numbered as they are found: a switch in the first root port has
//! its upstream port on bus 1 and its downstream ports on bus 2, port N as
//! device N.

use crate::metrics::assert_counted;
use anyhow::{Result, ensure};
use e2e_harness::{Endpoint, TempFile, Vm};

const LEN: u64 = 1 << 20;

#[test]
fn a_disk_below_a_switch_works_until_unplugged() -> Result<()> {
    let image = TempFile::new(b"hello", LEN)?;
    let vm = Vm::boot("--root-port id=rp0 --switch id=sw0,bus=rp0,ports=2")?;
    vm.remote(&format!("plug sw0.1 --disk path={image},serial=hot"))?;
    let disk = vm.eventually(|| vm.disk("hot"));
    assert_reads(&vm, &disk, "hello")?;
    assert_below(&vm, &disk, "/0000:02:01.0/")?;

    vm.remote("unplug sw0.1")?;
    vm.eventually(|| gone(&vm, "hot"));
    vm.power_off()
}

#[test]
fn a_switch_comes_and_goes_with_its_disks() -> Result<()> {
    let first = TempFile::new(b"first", LEN)?;
    let second = TempFile::new(b"second", LEN)?;
    let vm = Vm::boot("--root-port id=rp0")?;
    vm.remote(&format!(
        "plug rp0 --switch id=sw0,ports=2 --disk path={first},serial=first,bus=sw0.0 \
         --disk path={second},serial=second,bus=sw0.1"
    ))?;
    for (serial, port) in [("first", "/0000:02:00.0/"), ("second", "/0000:02:01.0/")] {
        let disk = vm.eventually(|| vm.disk(serial));
        assert_reads(&vm, &disk, serial)?;
        assert_below(&vm, &disk, port)?;
    }

    vm.remote("unplug rp0")?;
    vm.eventually(|| {
        gone(&vm, "first")?;
        gone(&vm, "second")?;
        let devices = vm.list("/sys/bus/pci/devices")?;
        ensure!(!devices.contains(&"0000:01:00.0".to_owned()), "{devices:?}");
        Ok(())
    });
    vm.power_off()
}

/// The first disk leaves the second slot nothing of the 2 MiB that Linux
/// itself would give the root port.
#[test]
fn a_switch_plugged_in_with_a_disk_takes_another() -> Result<()> {
    fill_a_switch(2)
}

/// Which does not fit in 2 MiB at all: Linux finds the root port more.
#[test]
fn a_switch_plugged_in_with_a_disk_takes_three_more() -> Result<()> {
    fill_a_switch(4)
}

/// Plugs in a switch with a disk in its first slot, then one in each other,
/// reading all of them each time.
fn fill_a_switch(slots: usize) -> Result<()> {
    let images = (0..slots)
        .map(|port| TempFile::new(format!("disk{port}").as_bytes(), LEN))
        .collect::<Result<Vec<_>, _>>()?;
    let vm = Vm::boot("--root-port id=rp0")?;
    for (port, image) in images.iter().enumerate() {
        let disk = format!("--disk path={image},serial=disk{port}");
        vm.remote(&if port == 0 {
            format!("plug rp0 --switch id=sw0,ports={slots} {disk},bus=sw0.0")
        } else {
            format!("plug sw0.{port} {disk}")
        })?;
        for serial in (0..=port).map(|n| format!("disk{n}")) {
            let disk = vm.eventually(|| vm.disk(&serial));
            assert_reads(&vm, &disk, &serial)?;
        }
    }
    vm.power_off()
}

#[test]
fn a_disk_below_two_switches_works_until_unplugged() -> Result<()> {
    let image = TempFile::new(b"deep", LEN)?;
    let vm = Vm::boot(
        "--root-port id=rp0 --switch id=sw0,bus=rp0,ports=2 --switch id=sw1,bus=sw0.1,ports=2",
    )?;
    vm.remote(&format!("plug sw1.1 --disk path={image},serial=deep"))?;
    let disk = vm.eventually(|| vm.disk("deep"));
    assert_reads(&vm, &disk, "deep")?;
    assert_below(&vm, &disk, "/0000:02:01.0/")?;

    vm.remote("unplug sw1.1")?;
    vm.eventually(|| gone(&vm, "deep"));
    vm.power_off()
}

/// Out goes a device without a driver: Linux's for virtio waits for ever for
/// one that is gone to say it has reset.
#[test]
fn a_device_swapped_for_a_disk_is_the_disk() -> Result<()> {
    let endpoint = Endpoint::new()?;
    let image = TempFile::new(b"new", LEN)?;
    let vm = Vm::boot(&format!(
        "--root-port id=rp0 --pcie-link addr={endpoint},bus=rp0"
    ))?;
    let slot = "/sys/bus/pci/devices/0000:00:01.0";
    endpoint_below(&vm, slot)?;

    vm.remote(&format!("plug rp0 --disk path={image},serial=new"))?;
    let disk = vm.eventually(|| vm.disk("new"));
    assert_reads(&vm, &disk, "new")?;
    assert!(endpoint_below(&vm, slot).is_err(), "both are there");
    vm.power_off()
}

/// As when its process dies. The disk beside it is to notice nothing.
#[test]
fn a_device_gone_without_warning_leaves_its_slot_usable() -> Result<()> {
    let image = TempFile::new(b"beside", LEN)?;
    let endpoint = Endpoint::new()?;
    let vm = Vm::boot(&format!(
        "--root-port id=rp0 --switch id=sw0,bus=rp0,ports=2 \
         --disk path={image},serial=beside,bus=sw0.0 --pcie-link addr={endpoint},bus=sw0.1"
    ))?;
    let slot = "/sys/bus/pci/devices/0000:02:01.0";
    endpoint_below(&vm, slot)?;

    drop(endpoint);
    vm.eventually(|| {
        ensure!(endpoint_below(&vm, slot).is_err(), "it is still there");
        Ok(())
    });
    vm.eventually(|| crate::aer::reported(&vm, slot, "fatal", "SDES"));
    assert_counted(
        &vm,
        &[r#"pcie_port_errors_total{port="sw0.1",error="surprise-down-error"} 1"#],
    )?;
    assert_reads(&vm, &vm.disk("beside")?, "beside")?;

    // Linux 6.8 can deadlock if one comes while it recovers from the error.
    vm.eventually(|| {
        let recovered = vm.exec("dmesg")?.contains("AER: device recovery");
        ensure!(recovered, "it still recovers from the error");
        Ok(())
    });
    let endpoint = Endpoint::new()?;
    vm.remote(&format!("plug sw0.1 --pcie-link addr={endpoint}"))?;
    vm.eventually(|| endpoint_below(&vm, slot));
    vm.power_off()
}

/// That the guest's `disk` starts with `text`, read past the page cache.
fn assert_reads(vm: &Vm, disk: &str, text: &str) -> Result<()> {
    let start = vm.sh(&format!(
        "dd if=/dev/{disk} bs=4096 count=1 iflag=direct 2>/dev/null | head -c {}",
        text.len()
    ))?;
    assert_eq!(start, text, "{disk}");
    Ok(())
}

/// That `disk` is below the port at `address`.
fn assert_below(vm: &Vm, disk: &str, address: &str) -> Result<()> {
    let path = vm.resolve(&format!("/sys/block/{disk}"))?;
    assert!(path.contains(address), "{path}");
    Ok(())
}

fn gone(vm: &Vm, serial: &str) -> Result<()> {
    ensure!(vm.disk(serial).is_err(), "{serial} is still there");
    Ok(())
}

/// Fails unless an `Endpoint` is below the port that is `slot` in sysfs.
fn endpoint_below(vm: &Vm, slot: &str) -> Result<()> {
    for name in vm.list(slot)? {
        // Its directory is named for its address; others have no modalias.
        let id = vm.read(&format!("{slot}/{name}/modalias"));
        if id.is_ok_and(|id| id.contains(Endpoint::ID)) {
            return Ok(());
        }
    }
    anyhow::bail!("no endpoint below {slot}")
}
