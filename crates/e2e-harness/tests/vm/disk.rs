//! virtio-blk.

use crate::metrics::assert_counted;
use anyhow::Result;
use e2e_harness::{TempFile, Vm};

/// Through Linux's driver, then through VFIO, to see the IOMMU keep the
/// device to what is mapped for it, then through Linux's driver again.
#[test]
fn a_disk_behind_an_iommu_reaches_only_what_is_mapped() -> Result<()> {
    const SECTORS: u64 = 4096;
    let image = TempFile::new(b"", SECTORS << 9)?;
    let vm = Vm::boot(&format!(
        "--cpus 2 --root-port id=rp0,iommu=on --disk path={image},serial=vmm0,bus=rp0"
    ))?;
    vm.exec(&format!(
        "e2e-guest virtio-blk --serial vmm0 --sectors {SECTORS}"
    ))?;
    assert_counted(
        &vm,
        &[
            r#"op="read"} "#,
            r#"op="write"} "#,
            "virtio_blk_request_duration_seconds_count{",
            r#"virtio_queue_notifications_total{device="disk "#,
            r#"virtio_queue_used_total{device="disk "#,
            r#"virtio_queue_interrupts_total{device="disk "#,
        ],
    )?;
    vm.power_off()
}
