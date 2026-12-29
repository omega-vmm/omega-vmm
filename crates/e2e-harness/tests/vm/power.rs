//! Shutting down, rebooting, and stopping omega-vmm.

use anyhow::{Context, Result, ensure};
use e2e_harness::{TempFile, Vm};

/// The power button is an input device, whose key Linux tells who has it
/// open.
#[test]
fn shutdown_presses_the_power_button() -> Result<()> {
    let vm = Vm::boot("")?;
    let inputs = vm.list("/sys/class/input")?;
    let button = (inputs.iter().filter(|name| name.starts_with("event")))
        .find(|name| {
            let name = vm.read(&format!("/sys/class/input/{name}/device/name"));
            name.is_ok_and(|name| name == "Power Button")
        })
        .context("no power button")?;
    // The shell has it open before it goes on, and head waits for a struct
    // input_event: a time of 16 bytes, then type, code and value.
    vm.sh(&format!(
        "exec 3</dev/input/{button}; head -c 24 <&3 >/tmp/event 2>&1 &"
    ))?;
    vm.remote("shutdown --no-wait")?;
    vm.eventually(|| {
        let event = vm.sh(r#"hexdump -v -s 16 -e '1/2 "%d" 1/2 " %d" 1/4 " %d"' /tmp/event"#)?;
        // EV_KEY, KEY_POWER, pressed.
        ensure!(event.trim() == "1 116 1", "the event: {event:?}");
        Ok(())
    });
    vm.power_off()
}

#[test]
fn a_reboot_keeps_the_disk_behind_virtio_iommu() -> Result<()> {
    a_reboot_keeps_the_disk("virtio")
}

#[cfg(target_arch = "x86_64")]
#[test]
fn a_reboot_keeps_the_disk_behind_vtd() -> Result<()> {
    a_reboot_keeps_the_disk("intel")
}

fn a_reboot_keeps_the_disk(iommu: &str) -> Result<()> {
    const BOOT: &str = "/proc/sys/kernel/random/boot_id";
    let image = TempFile::new(b"", 1 << 20)?;
    let vm = Vm::boot_to_reboot(&format!(
        "--cpus 4 --iommu {iommu} --root-port id=rp0,iommu=on --disk path={image},bus=rp0"
    ))?;
    let first = vm.read(BOOT)?;
    vm.sh("echo mark > /dev/vda && sync")?;
    vm.reboot()?;
    assert_ne!(vm.read(BOOT)?, first, "the same boot");
    assert_eq!(vm.exec("head -c 4 /dev/vda")?, "mark");
    vm.power_off()
}

#[test]
fn sigterm_stops_the_vm_and_removes_its_sockets() -> Result<()> {
    let vm = Vm::boot("")?;
    let sockets = [vm.api(), vm.vsock()];
    for socket in &sockets {
        assert!(socket.exists(), "no {}", socket.display());
    }
    let status = vm.terminate()?;
    assert!(status.success(), "omega-vmm: {status}");
    for socket in &sockets {
        assert!(!socket.exists(), "{} is left", socket.display());
    }
    Ok(())
}
