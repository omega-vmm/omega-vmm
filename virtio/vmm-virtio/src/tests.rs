//! The virtio suites the chips pass, against the VMM's own devices.

use super::{
    Blk, Console, Net, VirtioDevice, VirtioPci, blk::FEATURES as BLK, net::FEATURES as NET,
    net::MQ_FEATURES as MQ,
};
use crate::config;
use crate::pci::config_space::PortType;
use crate::pci::{Access, Cfg, Device, Msis, recording_irq};
use pcie_tap::VNET_HDR_LEN;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixDatagram;
use virtio_bindings::virtio_blk::{VIRTIO_BLK_F_MQ, VIRTIO_BLK_F_RO};
use virtio_bindings::virtio_config::VIRTIO_F_VERSION_1;
use virtio_bindings::virtio_ids::{VIRTIO_ID_BLOCK, VIRTIO_ID_CONSOLE, VIRTIO_ID_NET};
use virtio_bindings::virtio_net::{
    VIRTIO_NET_CTRL_MQ, VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET, VIRTIO_NET_ERR, VIRTIO_NET_F_CTRL_VQ,
    VIRTIO_NET_F_MQ, VIRTIO_NET_OK,
};
use virtio_bindings::virtio_ring::{VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC};
use virtio_pci::transport::Virtio;
use virtio_pci::{Driver, Function, HOST, HOST_SIZE, Wire, blk, net};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

/// What every device offers.
const COMMON: u64 =
    1 << VIRTIO_F_VERSION_1 | 1 << VIRTIO_RING_F_EVENT_IDX | 1 << VIRTIO_RING_F_INDIRECT_DESC;

/// A device alone with RAM at `HOST`, settled after every write.
#[derive(Debug)]
struct Bench {
    dev: VirtioPci,
    mem: GuestMemoryMmap,
    msis: Msis,
    /// The far end of a network device's wire.
    wire: Option<UnixDatagram>,
}

impl Bench {
    fn new(dev: Box<dyn VirtioDevice>) -> Self {
        let mem =
            GuestMemoryMmap::from_ranges(&[(GuestAddress(HOST), HOST_SIZE as usize)]).unwrap();
        let (irq, msis) = recording_irq();
        let dev = VirtioPci::new(dev, PortType::Integrated, mem.clone(), irq).unwrap();
        Self {
            dev,
            mem,
            msis,
            wire: None,
        }
    }

    fn access(&mut self, addr: u64, be: u8, access: Access<'_>) {
        let at = u64::from(be.trailing_zeros());
        let n = (8 - be.leading_zeros() - be.trailing_zeros()) as usize;
        let access = match access {
            Access::Read(d) => Access::Read(&mut d[at as usize..at as usize + n]),
            Access::Write(d) => Access::Write(&d[at as usize..at as usize + n]),
        };
        let write = access.is_write();
        self.dev.mem(addr + at, access);
        if write {
            self.dev.settle();
        }
    }
}

impl Function for Bench {
    fn cfg_read(&mut self, reg: u16) -> u32 {
        let mut b = [0; 4];
        self.dev
            .cfg(Cfg::Type0 { function: 0 }, reg, Access::Read(&mut b));
        u32::from_le_bytes(b)
    }

    fn cfg_write(&mut self, reg: u16, be: u8, data: u32) {
        let bytes = data.to_le_bytes();
        for i in (0..4).filter(|i| be & 1 << i != 0) {
            let access = Access::Write(&bytes[i..=i]);
            self.dev
                .cfg(Cfg::Type0 { function: 0 }, reg + i as u16, access);
        }
    }

    fn mem_read(&mut self, addr: u64, be: u8) -> u32 {
        let mut b = [0; 4];
        self.access(addr, be, Access::Read(&mut b));
        u32::from_le_bytes(b)
    }

    fn mem_write(&mut self, addr: u64, be: u8, data: u32) {
        self.access(addr, be, Access::Write(&data.to_le_bytes()));
    }

    fn ram_read(&mut self, addr: u64, data: &mut [u8]) {
        self.mem.read_slice(data, GuestAddress(addr)).unwrap();
    }

    fn ram_write(&mut self, addr: u64, data: &[u8]) {
        self.mem.write_slice(data, GuestAddress(addr)).unwrap();
    }

    fn take_msis(&mut self) -> Vec<u32> {
        let msis = std::mem::take(&mut *self.msis.lock().unwrap());
        msis.into_iter().map(|(_, data)| data).collect()
    }
}

impl Wire for Bench {
    fn arrive(&mut self, frame: &[u8]) {
        let wire = self.wire.as_ref().unwrap();
        wire.send(&[&[0; VNET_HDR_LEN][..], frame].concat())
            .unwrap();
        self.dev.settle();
    }

    fn sent(&mut self) -> Vec<Vec<u8>> {
        let wire = self.wire.as_ref().unwrap();
        let mut frames = Vec::new();
        let mut buf = vec![0; 65536];
        while let Ok(n) = wire.recv(&mut buf) {
            frames.push(buf[VNET_HDR_LEN..n].to_vec());
        }
        frames
    }
}

fn console_bench() -> Bench {
    let (console, _) = Console::new(Box::new(std::io::sink()), false).unwrap();
    Bench::new(Box::new(console))
}

/// A device whose taps are datagram sockets, the first pair's far end its
/// wire; the far ends of the rest.
fn net_device(pairs: u8) -> (Bench, Vec<UnixDatagram>) {
    let (taps, mut wires): (Vec<_>, Vec<_>) = (0..pairs)
        .map(|_| {
            let (device_end, far) = UnixDatagram::pair().unwrap();
            device_end.set_nonblocking(true).unwrap();
            far.set_nonblocking(true).unwrap();
            (File::from(OwnedFd::from(device_end)), far)
        })
        .unzip();
    let config = config::Net {
        tap: "test".into(),
        mac: None,
        queues: pairs.try_into().unwrap(),
    };
    let mut bench = Bench::new(Box::new(Net::with(&config, taps, false)));
    bench.wire = Some(wires.remove(0));
    (bench, wires)
}

fn net_bench() -> Bench {
    net_device(1).0
}

fn two_pair_bench() -> Bench {
    net_device(2).0
}

/// A device on an unlinked file of `blk::SECTORS` sectors.
fn disk(readonly: bool, queues: u8) -> Bench {
    let dir = std::env::temp_dir();
    let path = dir.join(format!(
        "vmm-disk-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    File::create(&path)
        .unwrap()
        .set_len(blk::SECTORS * blk::SECTOR as u64)
        .unwrap();
    let config = config::Disk {
        path: path.clone(),
        readonly,
        queues: queues.try_into().unwrap(),
        serial: Some("0001".into()),
    };
    let blk = Blk::new(&config).unwrap();
    std::fs::remove_file(&path).unwrap();
    Bench::new(Box::new(blk))
}

fn disk_bench() -> Bench {
    disk(false, 1)
}

fn read_only_disk_bench() -> Bench {
    disk(true, 1)
}

fn two_queue_disk_bench() -> Bench {
    disk(false, 2)
}

/// Throws away the frames a nop sent.
fn drain_wire(bench: &mut Bench) {
    drop(bench.sent());
}

mod console {
    use super::*;

    const VIRTIO: Virtio<Bench> = Virtio {
        new: console_bench,
        id: VIRTIO_ID_CONSOLE as u16,
        features: COMMON,
        sizes: &[256; 2],
        nop_queue: 1,
        nop: |d| (vec![d.data(b"x", 0)], 0),
        drain: |_| (),
    };

    virtio_pci::virtio_conformance!(VIRTIO);
}

mod net_device {
    use super::*;

    const VIRTIO: Virtio<Bench> = Virtio {
        new: net_bench,
        id: VIRTIO_ID_NET as u16,
        features: NET | COMMON,
        sizes: &[256; 2],
        nop_queue: net::TXQ,
        nop: net::nop,
        drain: drain_wire,
    };

    virtio_pci::virtio_conformance!(VIRTIO);
    virtio_pci::virtio_net_tests!(net_bench);
}

mod two_pair_net_device {
    use super::*;

    const VIRTIO: Virtio<Bench> = Virtio {
        new: two_pair_bench,
        id: VIRTIO_ID_NET as u16,
        features: NET | MQ | COMMON,
        sizes: &[256, 256, 256, 256, 64],
        nop_queue: net::TXQ,
        nop: net::nop,
        drain: drain_wire,
    };

    virtio_pci::virtio_conformance!(VIRTIO);
    virtio_pci::virtio_net_tests!(two_pair_bench);
}

mod blk_device {
    use super::*;

    const VIRTIO: Virtio<Bench> = Virtio {
        new: disk_bench,
        id: VIRTIO_ID_BLOCK as u16,
        features: BLK | COMMON,
        sizes: &[blk::QSIZE],
        nop_queue: 0,
        nop: blk::nop,
        drain: |_| (),
    };

    virtio_pci::virtio_conformance!(VIRTIO);
    virtio_pci::virtio_blk_tests!(disk_bench);
}

mod read_only_blk_device {
    use super::*;

    const VIRTIO: Virtio<Bench> = Virtio {
        new: read_only_disk_bench,
        id: VIRTIO_ID_BLOCK as u16,
        features: BLK | 1 << VIRTIO_BLK_F_RO | COMMON,
        sizes: &[blk::QSIZE],
        nop_queue: 0,
        nop: blk::nop,
        drain: |_| (),
    };

    virtio_pci::virtio_transport_tests!(VIRTIO);

    #[test]
    fn a_read_only_device_refuses_writes() {
        blk::a_read_only_device_refuses_writes(read_only_disk_bench);
    }

    #[test]
    fn device_configuration() {
        blk::device_configuration(read_only_disk_bench);
    }
}

mod two_queue_blk_device {
    use super::*;

    const VIRTIO: Virtio<Bench> = Virtio {
        new: two_queue_disk_bench,
        id: VIRTIO_ID_BLOCK as u16,
        features: BLK | 1 << VIRTIO_BLK_F_MQ | COMMON,
        sizes: &[blk::QSIZE; 2],
        nop_queue: 1,
        nop: blk::nop,
        drain: |_| (),
    };

    virtio_pci::virtio_conformance!(VIRTIO);

    #[test]
    fn every_request_queue_serves_the_disk() {
        blk::every_request_queue_serves_the_disk(two_queue_disk_bench);
    }

    #[test]
    fn device_configuration() {
        blk::device_configuration(two_queue_disk_bench);
    }
}

mod queue_pairs {
    use super::*;

    const RX1: u16 = 2;
    const CTRL: u16 = 4;

    fn two_pairs() -> (Driver<Bench>, UnixDatagram) {
        let (bench, mut wires) = net_device(2);
        let mq = 1 << VIRTIO_NET_F_CTRL_VQ | 1 << VIRTIO_NET_F_MQ;
        (Driver::ready(bench, net::FEATURES | mq), wires.remove(0))
    }

    /// The device's ack.
    fn set_pairs(d: &mut Driver<Bench>, n: u16) -> u32 {
        let class = [
            VIRTIO_NET_CTRL_MQ as u8,
            VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET as u8,
        ];
        let command = d.data(&[&class[..], &n.to_le_bytes()].concat(), 0);
        let ack = d.buffer(1, true);
        d.run(CTRL, &[command, ack]);
        // Then the pairs see the change.
        d.dev.dev.settle();
        u32::from(d.mem(ack.addr, 1)[0])
    }

    /// Whether pair 1 takes a frame arriving for it.
    fn pair_1_receives(d: &mut Driver<Bench>, wire: &UnixDatagram) -> bool {
        let buf = d.buffer(net::RX_BUF, true);
        d.add(RX1, &[buf]);
        d.kick(RX1);
        wire.send(&[0; VNET_HDR_LEN + 60]).unwrap();
        d.dev.dev.settle();
        d.take_used(RX1).is_some()
    }

    /// 5.1.9.5.6.2: the device queues frames on receiveq1 alone until the
    /// driver sets more pairs, and on no more than it set.
    #[test]
    fn only_the_pairs_the_driver_uses_receive() {
        let (mut d, wire) = two_pairs();
        assert!(
            !pair_1_receives(&mut d, &wire),
            "the first pair alone at first"
        );
        assert_eq!(set_pairs(&mut d, 3), VIRTIO_NET_ERR);
        assert_eq!(set_pairs(&mut d, 2), VIRTIO_NET_OK);
        assert!(d.take_used(RX1).is_some(), "the frame that waited");
        assert!(pair_1_receives(&mut d, &wire));
        assert_eq!(set_pairs(&mut d, 1), VIRTIO_NET_OK);
        assert!(!pair_1_receives(&mut d, &wire));
    }
}
