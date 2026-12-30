//! The virtqueues of the VMM's devices.

#![no_main]

use arbitrary::Arbitrary;
use guest_ram::HotplugBlocks;
use libfuzzer_sys::fuzz_target;
use pci::config_space::PortType;
use pci::dma;
use pci::{Access, Bdf, ConfigRequest, MsiSender};
use pci_fabric::PciDevice;
use seccomp::Seccomp;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixDatagram, UnixListener};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use virtio_device::{
    Blk, BlkConfig, Console, Endpoints, HotplugMemory, Iommu, Mem, Net, Rng, VirtioDevice,
    VirtioPci, Vsock,
};
use virtio_spec::platform::REQUIRED;
use virtio_spec::transport::common::{
    DEVICE_STATUS, DRIVER_FEATURE, DRIVER_FEATURE_SELECT, QUEUE_DESC, QUEUE_DEVICE, QUEUE_DRIVER,
    QUEUE_ENABLE, QUEUE_SELECT, QUEUE_SIZE,
};
use vm_memory::{Bytes, GuestAddress};

const RAM: u64 = 0x2_0000;
const BAR: u64 = 0x4000_0000;
const NOTIFY: u64 = 0x3000;
/// Each queue's rings, a page each, from here on.
const RINGS: u64 = 0x1_0000;
const FEATURES_OK: u64 = 0xb;
const DRIVER_OK: u64 = 0xf;

#[derive(Arbitrary, Debug)]
struct Input {
    device: Device,
    features: u64,
    data: Vec<(u16, Vec<u8>)>,
    queues: [Queue; 3],
    /// Chains made available once the device runs.
    later: Vec<(u8, u16)>,
}

#[derive(Arbitrary, Debug)]
enum Device {
    Blk,
    Console,
    Iommu,
    /// With this many blocks requested.
    Mem(u8),
    /// With frames to receive, of these lengths.
    Net(Vec<u16>),
    Rng,
    Vsock,
}

#[derive(Arbitrary, Debug)]
struct Queue {
    /// Where the driver puts a ring, in place of a page of its own.
    ring: Option<(u8, u64)>,
    log2_size: u8,
    descriptors: Vec<Descriptor>,
    available: Vec<u16>,
    flags: u16,
}

#[derive(Arbitrary, Debug)]
struct Descriptor {
    addr: u32,
    len: Length,
    flags: u16,
    next: u8,
}

#[derive(Arbitrary, Debug)]
enum Length {
    Short(u8),
    Any(u32),
}

/// Files the devices use, for every run.
static FILES: LazyLock<PathBuf> = LazyLock::new(|| {
    let dir = std::env::temp_dir().join(format!("omega-fuzz-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    File::create(dir.join("disk"))
        .unwrap()
        .set_len(1 << 16)
        .unwrap();
    dir
});

/// What the guest's vsock port 1 connects to.
static LISTENER: LazyLock<UnixListener> = LazyLock::new(|| {
    let listener = UnixListener::bind(FILES.join("vsock_1")).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
});

/// A block of virtio-mem's, of whole pages on any host.
const PAGES: u64 = 0x4000;

#[derive(Debug)]
struct NoVcpus;

impl HotplugBlocks for NoVcpus {
    fn map(&self, _: u64) -> io::Result<()> {
        Ok(())
    }
    fn unmap(&self, _: u64) -> io::Result<()> {
        Ok(())
    }
}

fn device(kind: &Device, endpoints: &Arc<Endpoints>) -> Box<dyn VirtioDevice> {
    match kind {
        Device::Blk => {
            let disk = BlkConfig {
                path: FILES.join("disk"),
                readonly: false,
                direct: false,
                queues: 1,
                serial: String::new(),
            };
            Box::new(Blk::new(disk).unwrap())
        }
        Device::Console => Box::new(Console::new(Box::new(io::sink()), false).unwrap().0),
        Device::Iommu => Box::new(Iommu::new(Arc::clone(endpoints))),
        Device::Mem(requested) => {
            let region = 1 << 32..(1 << 32) + 4 * PAGES;
            let all = guest_ram::private(&[0..PAGES, region.clone()]).unwrap();
            let ram = dma::Ram::with_hotplug(all, region.clone(), PAGES);
            let memory = HotplugMemory::new(ram, region, PAGES, Arc::new(NoVcpus), 0);
            memory.request(u64::from(requested % 5) * PAGES).unwrap();
            Box::new(Mem::new(Arc::new(memory)))
        }
        Device::Net(frames) => {
            // A socket stands in for the tap.
            let (tap, wire) = UnixDatagram::pair().unwrap();
            tap.set_nonblocking(true).unwrap();
            wire.set_nonblocking(true).unwrap();
            for &len in frames {
                drop(wire.send(&vec![0; len.into()]));
            }
            let taps = vec![OwnedFd::from(tap).into()];
            Box::new(Net::from_files("fuzz", [2, 0, 0, 0, 0, 1], taps))
        }
        Device::Rng => Box::new(Rng::new().unwrap()),
        Device::Vsock => {
            LazyLock::force(&LISTENER);
            Box::new(Vsock::new(3, FILES.join("vsock")).unwrap())
        }
    }
}

fuzz_target!(|input: Input| {
    let ram = guest_ram::shared(std::slice::from_ref(&(0..RAM))).unwrap();
    let endpoints = Arc::new(Endpoints::new(0xfee0_0000..=0xfeef_ffff, 256));
    let functions = [dma::memory(&ram), dma::memory(&ram)];
    endpoints.sync(vec![
        (Bdf::from_id(1), Arc::clone(functions[0].iommu())),
        (Bdf::from_id(2), Arc::clone(functions[1].iommu())),
    ]);
    let dev = device(&input.device, &endpoints);
    let features = dev.features() & input.features | REQUIRED;
    let msi_sender = MsiSender::new(|_, _| {});
    let mut dev = VirtioPci::new(
        dev,
        PortType::Integrated,
        &ram.clone().into(),
        msi_sender,
        Seccomp::Off,
    )
    .unwrap();

    let config = ConfigRequest::Type0 {
        bus: 0,
        function: 0,
    };
    dev.config_request(config, 0x10, Access::Write(&(BAR as u32).to_le_bytes()));
    dev.config_request(config, 0x04, Access::Write(&6_u16.to_le_bytes()));
    let mut set = |at: u64, value: u64, len: usize| {
        dev.memory_request(BAR + at, Access::Write(&value.to_le_bytes()[..len]));
    };
    for (n, half) in [features as u32, (features >> 32) as u32]
        .into_iter()
        .enumerate()
    {
        set(DRIVER_FEATURE_SELECT, n as u64, 4);
        set(DRIVER_FEATURE, half.into(), 4);
    }
    set(DEVICE_STATUS, FEATURES_OK, 1);

    for (at, bytes) in &input.data {
        drop(ram.write_slice(bytes, GuestAddress((*at).into())));
    }
    let rings = |n: usize| [0, 0x1000, 0x2000].map(|at| RINGS + n as u64 * 0x3000 + at);
    for (n, q) in input.queues.iter().enumerate() {
        let [table, avail, used] = rings(n);
        let size = 1_u64 << (q.log2_size % 8);
        for (i, d) in (0..256).zip(&q.descriptors) {
            let len = match d.len {
                Length::Short(len) => len.into(),
                Length::Any(len) => len,
            };
            let rest = u64::from(len) | u64::from(d.flags & 7) << 32 | u64::from(d.next) << 48;
            // Within RAM, but for an address that asks not to be.
            let addr = if d.addr >> 28 == 0xf {
                d.addr
            } else {
                d.addr % RAM as u32
            };
            ram.write_obj([u64::from(addr), rest], GuestAddress(table + i * 16))
                .unwrap();
        }
        for (i, head) in (0..size).zip(&q.available) {
            ram.write_obj(*head, GuestAddress(avail + 4 + i * 2))
                .unwrap();
        }
        let index = q.available.len() as u16;
        ram.write_obj([q.flags & 1, index], GuestAddress(avail))
            .unwrap();
        set(QUEUE_SELECT, n as u64, 2);
        set(QUEUE_SIZE, size, 2);
        let registers = [QUEUE_DESC, QUEUE_DRIVER, QUEUE_DEVICE];
        for (register, at) in registers.into_iter().zip([table, avail, used]) {
            set(register, at, 8);
        }
        if let Some((ring, at)) = q.ring {
            set(registers[usize::from(ring) % 3], at, 8);
        }
        set(QUEUE_ENABLE, 1, 2);
    }
    set(DEVICE_STATUS, DRIVER_OK, 1);
    for (n, head) in input.later {
        let n = usize::from(n % 3);
        let size = 1 << (input.queues[n].log2_size % 8);
        let avail = GuestAddress(rings(n)[1]);
        let [_, index] = ram.read_obj::<[u16; 2]>(avail).unwrap();
        let at = GuestAddress(avail.0 + 4 + u64::from(index % size) * 2);
        ram.write_obj(head, at).unwrap();
        ram.write_obj(index.wrapping_add(1), GuestAddress(avail.0 + 2))
            .unwrap();
        set(NOTIFY + n as u64 * 4, n as u64, 2);
    }
    // Reset waits for the workers.
    set(DEVICE_STATUS, 0, 1);
    while LISTENER.accept().is_ok() {}
});
