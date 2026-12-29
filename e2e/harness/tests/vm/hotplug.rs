//! Devices that come and go while the guest runs.

use anyhow::{Result, ensure};
use e2e_harness::Vm;

/// Its switch's port 1 is device 1 on the bus below the upstream port.
#[test]
fn a_disk_below_a_switch_works_until_unplugged() -> Result<()> {
    let vm = Vm::boot("--root-port id=rp0 --switch id=sw0,bus=rp0,ports=2")?;
    let mut image = b"hello".to_vec();
    image.resize(1 << 20, 0);
    let image = vm.file("hot.img", &image)?;

    vm.remote(&format!("plug sw0.1 --disk path={image},serial=hot"))?;
    let disk = vm.eventually(|| vm.disk("hot"));
    assert_eq!(vm.exec(&format!("head -c 5 /dev/{disk}"))?, "hello");
    let path = vm.resolve(&format!("/sys/block/{disk}"))?;
    assert!(path.contains("/0000:02:01.0/"), "not below sw0.1: {path}");

    vm.remote("unplug sw0.1")?;
    vm.eventually(|| {
        ensure!(vm.disk("hot").is_err(), "{disk} is still there");
        Ok(())
    });
    vm.power_off()
}
