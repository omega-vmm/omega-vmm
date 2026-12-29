//! virtio-net.

use crate::metrics::assert_counted;
use anyhow::Result;
use e2e_harness::{Peer, Vm};

#[test]
fn a_net_on_a_socket_reaches_its_peer() -> Result<()> {
    let peer = Peer::new()?;
    let vm = Vm::boot(&format!(
        "--cpus 2 --root-port id=rp0 --net socket={peer},bus=rp0"
    ))?;
    assert_pings(&vm)?;
    vm.power_off()
}

/// On omega-mq0 of tools/tap-pair.sh, which no other test may use: they run
/// at the same time.
#[cfg(target_os = "linux")]
#[test]
fn a_net_attaches_the_tap_queues_its_guest_uses() -> Result<()> {
    // Of 4 queue pairs a guest of 2 vCPUs uses 2.
    let vm = Vm::boot("--cpus 2 --root-port id=rp0 --net tap=omega-mq0,queues=4,bus=rp0")?;
    assert_pings(&vm)?;
    let mut queues = 0;
    for queue in std::fs::read_dir("/sys/class/net/omega-mq0/queues")? {
        let name = queue?.file_name();
        queues += usize::from(name.to_string_lossy().starts_with("rx-"));
    }
    assert_eq!(queues, 2, "tap queues attached");
    vm.power_off()
}

fn assert_pings(vm: &Vm) -> Result<()> {
    vm.exec("e2e-guest virtio-net")?;
    assert_counted(
        vm,
        &[
            "virtio_net_receive_packets_total{",
            "virtio_net_receive_bytes_total{",
            "virtio_net_transmit_packets_total{",
            "virtio_net_transmit_bytes_total{",
        ],
    )
}
