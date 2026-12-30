//! The virtio suites the chips pass, against the VMM's own devices.

use super::{
    Blk, BlkConfig, Console, Endpoints, Iommu, Net, Rng, VirtioDevice, VirtioPci, Vsock,
    blk::{DISCARD_MAX, FEATURES as BLK, QUEUE_SIZE, ZERO_MAX},
    device::COMMON_FEATURES as COMMON,
    iommu::FEATURES as IOMMU,
    net::FEATURES as NET,
    net::MQ_FEATURES as MQ,
    net::SOCKET_FEATURES,
    vsock::FEATURES as VSOCK,
};
use metrics::Value;
use pci::Bdf;
use pci::config_space::PortType;
use pci::dma::{Mapping, Ram, Requester};
use pci::{Access, ConfigRequest, Msis, recording_msi_sender};
use pci_fabric::PciDevice;
use pci_spec::{CMD_MEM, COMMAND};
use pci_testing::{Function, HOST, HOST_SIZE, IOVA, MSI_WINDOW, PAGE, Wire, iova};
use seccomp::Seccomp;
use std::fs::File;
use std::io::{PipeWriter, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixDatagram;
use std::sync::{Arc, mpsc};
use std::time::Duration;
use virtio_bindings::virtio_blk::{
    VIRTIO_BLK_F_DISCARD, VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_F_MQ, VIRTIO_BLK_F_RO,
    VIRTIO_BLK_F_WRITE_ZEROES, VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK, VIRTIO_BLK_S_UNSUPP,
    VIRTIO_BLK_T_DISCARD, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_WRITE_ZEROES,
};
use virtio_bindings::virtio_config::VIRTIO_CONFIG_S_NEEDS_RESET;
use virtio_bindings::virtio_ids::{
    VIRTIO_ID_BLOCK, VIRTIO_ID_CONSOLE, VIRTIO_ID_IOMMU, VIRTIO_ID_NET, VIRTIO_ID_RNG,
    VIRTIO_ID_VSOCK,
};
use virtio_bindings::virtio_net::{
    VIRTIO_NET_CTRL_MQ, VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET, VIRTIO_NET_ERR, VIRTIO_NET_F_MRG_RXBUF,
    VIRTIO_NET_OK,
};
use virtio_bindings::virtio_ring::{VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC};
use virtio_spec::features::bit;
use virtio_spec::iommu::{T_UNMAP, UNMAP_LEN};
use virtio_spec::platform::REQUIRED;
use virtio_testing::driver::blk::{Blk as _, SECTOR};
use virtio_testing::driver::net::{HDR_LEN as VNET_HDR_LEN, RX_BUF, RXQ, TXQ};
use virtio_testing::suite::{blk, net};
use virtio_testing::{Buf, Driver, Virtio};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap, Permissions};

/// A device alone with RAM at `HOST`, which it reaches at `IOVA`.
#[derive(Debug)]
pub(crate) struct Bench {
    pub(crate) dev: VirtioPci,
    mem: GuestMemoryMmap,
    msis: Msis,
    /// The far end of a network device's wire.
    wire: Option<UnixDatagram>,
    /// What is before each frame on the wire: a virtio header, or nothing.
    wire_header: usize,
    /// Whether to wait for the device after every write.
    settles: bool,
}

/// `len` bytes of the device's addresses from `iova(at)`, at `gpa`.
pub(crate) const fn mapping(at: u64, len: u64, gpa: u64) -> Mapping {
    Mapping {
        iova: iova(at),
        len,
        gpa,
        perm: Permissions::ReadWrite,
    }
}

impl Bench {
    pub(crate) fn new(dev: Box<dyn VirtioDevice>) -> Self {
        let mem =
            GuestMemoryMmap::from_ranges(&[(GuestAddress(HOST), HOST_SIZE as usize)]).unwrap();
        let bench = Self::with_ram(dev, &mem, mem.clone());
        bench.requester().set([mapping(HOST, HOST_SIZE, HOST)]);
        bench
    }

    /// The device reaches `ram`, and the driver `mem`.
    pub(crate) fn with_ram<R: Into<Ram>>(
        dev: Box<dyn VirtioDevice>,
        ram: R,
        mem: GuestMemoryMmap,
    ) -> Self {
        let (msi_sender, msis) = recording_msi_sender();
        let dev = VirtioPci::new(
            dev,
            PortType::Integrated,
            &ram.into(),
            msi_sender,
            Seccomp::default(),
        )
        .unwrap();
        Self {
            dev,
            mem,
            msis,
            wire: None,
            wire_header: VNET_HDR_LEN,
            settles: true,
        }
    }

    pub(crate) fn requester(&self) -> Arc<Requester> {
        let mut requesters = Vec::new();
        self.dev.requesters(Bdf::new(0, 0, 0), &mut requesters);
        requesters.remove(0).1
    }

    /// Has the device reach the page at `at` at `gpa`, or nowhere.
    fn remap(&self, at: u64, gpa: Option<u64>) {
        let end = at + PAGE;
        let rest = [
            mapping(HOST, at - HOST, HOST),
            mapping(end, HOST + HOST_SIZE - end, end),
        ];
        let page = gpa.map(|gpa| mapping(at, PAGE, gpa));
        self.requester().set(rest.into_iter().chain(page));
    }

    fn access(&mut self, addr: u64, be: u8, access: Access<'_>) {
        let at = u64::from(be.trailing_zeros());
        let n = (8 - be.leading_zeros() - be.trailing_zeros()) as usize;
        let access = match access {
            Access::Read(d) => Access::Read(&mut d[at as usize..at as usize + n]),
            Access::Write(d) => Access::Write(&d[at as usize..at as usize + n]),
        };
        let write = access.is_write();
        self.dev.memory_request(addr + at, access);
        if write && self.settles {
            self.dev.settle();
        }
    }
}

const FN0: ConfigRequest = ConfigRequest::Type0 {
    bus: 0,
    function: 0,
};

impl Function for Bench {
    fn cfg_read(&mut self, reg: u16) -> u32 {
        let mut b = [0; 4];
        self.dev.config_request(FN0, reg, Access::Read(&mut b));
        u32::from_le_bytes(b)
    }

    fn cfg_write(&mut self, reg: u16, be: u8, data: u32) {
        let bytes = data.to_le_bytes();
        for i in (0..4).filter(|i| be & 1 << i != 0) {
            let access = Access::Write(&bytes[i..=i]);
            self.dev.config_request(FN0, reg + i as u16, access);
        }
        if self.settles {
            self.dev.settle();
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
        let header = vec![0; self.wire_header];
        wire.send(&[&header, frame].concat()).unwrap();
        self.dev.settle();
    }

    fn sent(&mut self) -> Vec<Vec<u8>> {
        let wire = self.wire.as_ref().unwrap();
        let mut frames = Vec::new();
        let mut buf = vec![0; 65536];
        while let Ok(n) = wire.recv(&mut buf) {
            frames.push(buf[self.wire_header..n].to_vec());
        }
        frames
    }
}

fn console_bench() -> Bench {
    let (console, _) = Console::new(Box::new(std::io::sink()), false).unwrap();
    Bench::new(Box::new(console))
}

const MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];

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
    let mut bench = Bench::new(Box::new(Net::from_files("test", MAC, taps)));
    bench.wire = Some(wires.remove(0));
    (bench, wires)
}

fn net_bench() -> Bench {
    net_device(1).0
}

fn two_pair_bench() -> Bench {
    net_device(2).0
}

const SECTORS: u64 = 2048;
const SERIAL: &str = "0001";
/// Of a disk that may be written, on a file system that frees blocks.
const RANGES: u64 = bit(VIRTIO_BLK_F_DISCARD) | bit(VIRTIO_BLK_F_WRITE_ZEROES);

/// A device on an unlinked file of `SECTORS` sectors.
fn disk(readonly: bool, queues: u8) -> Bench {
    let dir = std::env::temp_dir();
    let path = dir.join(format!(
        "vmm-disk-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    File::create(&path)
        .unwrap()
        .set_len(SECTORS * SECTOR as u64)
        .unwrap();
    let config = BlkConfig {
        path: path.clone(),
        readonly,
        direct: false,
        queues,
        serial: SERIAL.into(),
    };
    let blk = Blk::new(config).unwrap();
    std::fs::remove_file(&path).unwrap();
    Bench::new(Box::new(blk))
}

fn disk_bench() -> Bench {
    disk(false, 1)
}

/// The disk `new` serves, as `disk` makes it.
const fn on_disk(new: fn() -> Bench) -> blk::Disk<Bench> {
    blk::Disk {
        new,
        sectors: SECTORS,
        serial: SERIAL.as_bytes(),
    }
}

fn iommu_bench() -> Bench {
    let msi = MSI_WINDOW.start..=MSI_WINDOW.end - 1;
    Bench::new(Box::new(Iommu::new(Arc::new(Endpoints::new(msi, 16)))))
}

fn read_only_disk_bench() -> Bench {
    disk(true, 1)
}

fn two_queue_disk_bench() -> Bench {
    disk(false, 2)
}

/// The totals the device has counted whose names start with `name`.
fn totals(d: &Driver<Bench>, name: &str) -> Vec<u64> {
    let mut out = Vec::new();
    PciDevice::counts(&d.dev.dev, &mut out);
    (out.iter().filter(|c| c.name.starts_with(name)))
        .filter_map(|c| match c.value {
            Value::Total(n) => Some(n),
            Value::Level(_) | Value::Durations(_) => None,
        })
        .collect()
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

    virtio_testing::virtio_conformance!(VIRTIO);

    /// A worker that settles has nothing left to do: one that went on
    /// looking at the pipe never would.
    #[test]
    fn input_that_ends_leaves_the_worker_idle() {
        let (console, input) = Console::new(Box::new(std::io::sink()), true).unwrap();
        let mut input = input.unwrap();
        let mut d = Driver::ready(Bench::new(Box::new(console)), REQUIRED);
        let bufs = [0, 16, 16].map(|len| d.buffer(len, true));
        for buf in bufs {
            d.add(0, &[buf]);
        }
        d.kick(0);
        input.write_all(b"last").unwrap();
        drop(input);
        d.dev.dev.settle();
        let used: Vec<_> = d.drain(0).into_iter().map(|(_, len)| len).collect();
        assert_eq!(used, [0, 4]);
    }

    /// Whether a transmitted chain of `bufs` breaks the ring.
    fn breaks_the_ring(bufs: &[Buf]) -> bool {
        let mut d = Driver::ready(console_bench(), REQUIRED);
        d.add(VIRTIO.nop_queue, bufs);
        d.kick(VIRTIO.nop_queue);
        d.status() & VIRTIO_CONFIG_S_NEEDS_RESET != 0
    }

    #[test]
    fn buffers_outside_memory_break_the_ring() {
        let buf = |addr, len| Buf {
            addr,
            len,
            write: false,
        };
        assert!(breaks_the_ring(&[buf(HOST, !0)]), "4 GiB");
        assert!(
            breaks_the_ring(&[buf(!IOVA + HOST, 2)]),
            "past the last address"
        );
    }
}

/// Makes a chain of `n` buffers like `buf` available to queue `q`, in an
/// indirect table.
fn add_many(d: &mut Driver<Bench>, q: u16, buf: Buf, n: usize) {
    d.add_indirect(q, &[], &vec![buf; n], 0);
    d.kick(q);
}

const INDIRECT: u64 = REQUIRED | bit(VIRTIO_RING_F_INDIRECT_DESC);

fn needs_reset(d: &mut Driver<Bench>) -> bool {
    d.status() & VIRTIO_CONFIG_S_NEEDS_RESET != 0
}

/// A frame that no read takes would wait for ever, and the worker with it
/// look again and again.
fn too_many_buffers_break_the_ring(bench: fn() -> Bench, most: usize) {
    for (n, breaks) in [(most, false), (most + 1, true), (1600, true)] {
        let mut d = Driver::ready(bench(), INDIRECT);
        let buf = d.buffer(2, true);
        add_many(&mut d, RXQ, buf, n);
        d.dev.arrive(&[0x5a; 60]);
        assert_eq!(needs_reset(&mut d), breaks, "{n} buffers");
        let used = u64::from(!breaks);
        assert_eq!(totals(&d, "virtio_queue_used_total"), [used, 0]);
    }
}

/// macOS reads less than 2 GiB at once.
#[cfg(target_os = "macos")]
#[test]
fn too_long_buffers_break_the_ring() {
    for bench in [net_bench, socket_net_device::bench] {
        let mut d = Driver::ready(bench(), INDIRECT);
        let all = Buf::writable(HOST, HOST_SIZE as u32);
        add_many(&mut d, RXQ, all, 600);
        d.dev.arrive(&[0x5a; 60]);
        assert!(needs_reset(&mut d));
    }
}

fn too_many_buffers_to_send_are_dropped(bench: fn() -> Bench) {
    let mut d = Driver::ready(bench(), INDIRECT);
    let buf = d.buffer(1, false);
    add_many(&mut d, TXQ, buf, 1600);
    assert_eq!(totals(&d, "virtio_net_transmit_drop_total"), [1]);
    let (frame, _) = net::nop(&mut d);
    d.add(TXQ, &frame);
    d.kick(TXQ);
    assert_eq!(totals(&d, "virtio_net_transmit_packets_total"), [1]);
    assert!(!needs_reset(&mut d));
}

mod net_device {
    use super::*;

    const VIRTIO: Virtio<Bench> = Virtio {
        new: net_bench,
        id: VIRTIO_ID_NET as u16,
        features: NET | COMMON,
        sizes: &[256; 2],
        nop_queue: TXQ,
        nop: net::nop,
        drain: drain_wire,
    };

    virtio_testing::virtio_conformance!(VIRTIO);
    virtio_testing::virtio_net_tests!(net_bench);

    #[test]
    fn frames_are_counted() {
        let mut d = Driver::ready(net_bench(), REQUIRED);
        let counts = |d: &Driver<Bench>| totals(d, "virtio_net_");
        d.dev.arrive(&[0; 100]);
        assert_eq!(counts(&d), [0, 0, 1, 0, 0, 0], "no buffers");
        let buf = d.buffer(2048, true);
        d.add(RXQ, &[buf]);
        d.kick(RXQ);
        assert_eq!(counts(&d), [1, 100, 1, 0, 0, 0]);
        let (frame, _) = net::nop(&mut d);
        let len: u32 = frame.iter().map(|b| b.len).sum();
        d.add(TXQ, &frame);
        d.kick(TXQ);
        let bytes = u64::from(len) - VNET_HDR_LEN as u64;
        assert_eq!(counts(&d), [1, 100, 1, 1, bytes, 0]);
        let used = totals(&d, "virtio_queue_used_total");
        assert_eq!(used, [1, 1], "of each queue");
        assert_eq!(totals(&d, "virtio_queue_notifications_total"), [1, 1]);
        assert_eq!(totals(&d, "virtio_queue_interrupts_total"), [1, 1]);
    }

    /// The device holds the chains it has not used, which are never more
    /// than the queue's size.
    #[test]
    fn more_chains_than_the_queue_holds_break_the_ring() {
        let mut d = Driver::ready(net_bench(), REQUIRED | bit(VIRTIO_NET_F_MRG_RXBUF));
        let size = d.vqs[usize::from(RXQ)].size;
        let buf = d.buffer(1, true);
        let mut add = || {
            d.add(RXQ, &[buf]);
            d.kick(RXQ);
            d.status() & VIRTIO_CONFIG_S_NEEDS_RESET != 0
        };
        assert!((0..size).all(|_| !add()));
        assert!(add());
    }

    #[test]
    fn receive_buffers_past_what_a_read_takes_break_the_ring() {
        too_many_buffers_break_the_ring(net_bench, 1024);
    }

    #[test]
    fn a_frame_in_too_many_buffers_is_dropped() {
        too_many_buffers_to_send_are_dropped(net_bench);
    }

    /// A driver, and the page of the receive buffer the device holds.
    fn holding() -> (Driver<Bench>, u64) {
        let mut d = Driver::ready(net_bench(), REQUIRED | bit(VIRTIO_NET_F_MRG_RXBUF));
        let at = d.alloc(PAGE, PAGE);
        d.add(RXQ, &[Buf::writable(at, PAGE as u32)]);
        d.kick(RXQ);
        (d, at)
    }

    const FRAME: [u8; 60] = [0x5a; 60];

    #[test]
    fn a_held_buffer_follows_its_mapping() {
        let (mut d, at) = holding();
        let new = d.alloc(PAGE, PAGE);
        d.dev.remap(at, Some(new));
        d.dev.arrive(&FRAME);
        assert_eq!(d.mem(at, PAGE as usize), [0; PAGE as usize]);
        assert_eq!(d.mem(new + VNET_HDR_LEN as u64, FRAME.len()), FRAME);
    }

    #[test]
    fn a_held_buffer_no_longer_mapped_breaks_the_ring() {
        let (mut d, at) = holding();
        d.dev.remap(at, None);
        d.dev.arrive(&FRAME);
        assert_eq!(d.mem(at, PAGE as usize), [0; PAGE as usize]);
        assert_ne!(d.status() & VIRTIO_CONFIG_S_NEEDS_RESET, 0);
    }
}

mod socket_net_device {
    use super::*;
    use socket2::SockRef;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    const FRAME: [u8; 60] = [0x5a; 60];
    const LONG: Duration = Duration::from_secs(10);

    /// A directory for the sockets of one test, removed when this drops.
    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir = format!("vmm-net-{}-{n}", std::process::id());
            let dir = std::env::temp_dir().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("net.sock")
        }

        fn files(&self) -> Vec<PathBuf> {
            let files = std::fs::read_dir(&self.0).unwrap();
            files.map(|f| f.unwrap().path()).collect()
        }

        /// The other end, with room for `buffer` bytes.
        fn listen(&self, buffer: usize) -> UnixDatagram {
            let far = UnixDatagram::bind(self.path()).unwrap();
            SockRef::from(&far).set_recv_buffer_size(buffer).unwrap();
            far.set_read_timeout(Some(LONG)).unwrap();
            far
        }

        fn device(&self) -> Bench {
            let mut bench = Bench::new(Box::new(Net::connect(&self.path(), MAC).unwrap()));
            bench.wire_header = 0;
            bench
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.0));
        }
    }

    /// Takes the device's first datagram, and sends to where it is from.
    fn greeted(far: &UnixDatagram) -> PathBuf {
        let mut buf = [0; 64];
        let (n, from) = far.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"VFKT");
        let own = from.as_pathname().unwrap().to_owned();
        far.connect(&own).unwrap();
        own
    }

    pub(super) fn bench() -> Bench {
        let dir = Dir::new();
        let far = dir.listen(1 << 20);
        let mut bench = dir.device();
        greeted(&far);
        far.set_nonblocking(true).unwrap();
        bench.wire = Some(far);
        bench
    }

    const VIRTIO: Virtio<Bench> = Virtio {
        new: bench,
        id: VIRTIO_ID_NET as u16,
        features: SOCKET_FEATURES | COMMON,
        sizes: &[256; 2],
        nop_queue: TXQ,
        nop: net::nop,
        drain: drain_wire,
    };

    virtio_testing::virtio_conformance!(VIRTIO);
    virtio_testing::virtio_net_tests!(bench);

    /// Makes `frame` available to send, behind a header.
    fn add(d: &mut Driver<Bench>, frame: &[u8]) {
        let buf = d.data(&[&[0; VNET_HDR_LEN][..], frame].concat(), 0);
        d.add(TXQ, &[buf]);
    }

    #[test]
    fn receive_buffers_past_what_a_read_takes_break_the_ring() {
        // It does not read into those of the header.
        too_many_buffers_break_the_ring(bench, 1024 + VNET_HDR_LEN / 2);
    }

    #[test]
    fn a_frame_in_too_many_buffers_is_dropped() {
        too_many_buffers_to_send_are_dropped(bench);
    }

    fn wait_for(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + LONG;
        while !done() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn the_devices_path_is_beside_the_other_ends_until_it_goes() {
        let dir = Dir::new();
        // As a VMM that was killed leaves behind.
        drop(UnixDatagram::bind(dir.0.join("omega-00000000.sock")).unwrap());
        let far = dir.listen(1 << 16);
        let devices = [dir.device(), dir.device()];
        let own = [greeted(&far), greeted(&far)];
        assert_ne!(own[0], own[1]);
        assert!(own.iter().all(|own| dir.files().contains(own)));
        drop(devices);
        assert_eq!(dir.files().len(), 2, "{:?}", dir.files());
    }

    #[test]
    fn a_device_needs_the_other_end() {
        let dir = Dir::new();
        let error = |path: &Path| Net::connect(path, MAC).unwrap_err().to_string();
        assert!(error(&dir.path()).contains("net.sock: "));
        assert!(dir.files().is_empty());
        let long = PathBuf::from(format!("/tmp/{}/a", "x".repeat(90)));
        let e = error(&long);
        let max = if cfg!(target_os = "macos") { 103 } else { 107 };
        assert!(e.contains(&format!("longer than the {max} bytes")), "{e}");
    }

    /// Each is one datagram, of which the device has nothing left.
    #[test]
    fn what_is_not_a_whole_frame_is_dropped() {
        let mut d = Driver::ready(bench(), REQUIRED);
        let buf = d.buffer(RX_BUF, true);
        d.add(RXQ, &[buf]);
        d.kick(RXQ);
        d.dev.arrive(&[1; RX_BUF]);
        d.dev.arrive(&[2; 13]);
        d.dev.arrive(&[]);
        assert_eq!(d.take_used(RXQ), None);
        d.dev.arrive(&FRAME);
        let (_, len) = d.take_used(RXQ).unwrap();
        assert_eq!(len as usize, VNET_HDR_LEN + FRAME.len());
        let header = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0];
        assert_eq!(d.mem(buf.addr, VNET_HDR_LEN), header);
        assert_eq!(d.mem(buf.addr + VNET_HDR_LEN as u64, FRAME.len()), FRAME);
        assert_eq!(totals(&d, "virtio_net_receive_drop_total"), [3]);
        assert_eq!(totals(&d, "virtio_net_receive_packets_total"), [1]);
    }

    /// The other end takes them slower than the driver sends them.
    #[test]
    fn no_frame_is_lost_to_a_full_socket() {
        const FRAMES: u32 = 200;
        let dir = Dir::new();
        // On macOS, for two frames; Linux counts them.
        let far = dir.listen(4096);
        let mut bench = dir.device();
        bench.settles = false;
        greeted(&far);
        let mut d = Driver::ready(bench, REQUIRED);
        for n in 0..FRAMES {
            add(&mut d, &[&n.to_le_bytes()[..], &[0; 1400]].concat());
        }
        d.kick(TXQ);
        let mut buf = [0; 2048];
        for n in 0..FRAMES {
            assert_eq!(far.recv(&mut buf).unwrap(), 1404);
            assert_eq!(buf[..4], n.to_le_bytes());
            if n % 50 == 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        wait_for(|| totals(&d, "virtio_net_transmit_packets_total") == [u64::from(FRAMES)]);
        assert_eq!(totals(&d, "virtio_net_transmit_drop_total"), [0]);
    }

    /// macOS does not tell when a socket has room, so the device may not
    /// wait for ever.
    #[cfg(target_os = "macos")]
    #[test]
    fn frames_that_nobody_takes_are_dropped() {
        const FRAMES: u32 = 100;
        let dir = Dir::new();
        let far = dir.listen(4096);
        let mut bench = dir.device();
        bench.settles = false;
        greeted(&far);
        let mut d = Driver::ready(bench, REQUIRED);
        for _ in 0..FRAMES {
            add(&mut d, &[0; 1400]);
        }
        d.kick(TXQ);
        wait_for(|| totals(&d, "virtio_queue_used_total") == [0, u64::from(FRAMES)]);
        let sent = totals(&d, "virtio_net_transmit_packets_total")[0];
        let dropped = totals(&d, "virtio_net_transmit_drop_total")[0];
        assert_eq!(sent + dropped, u64::from(FRAMES));
        assert!((1..10).contains(&sent), "{sent}");
        // Once there is room, frames go out again.
        for _ in 0..sent {
            far.recv(&mut [0; 2048]).unwrap();
        }
        add(&mut d, &FRAME);
        d.kick(TXQ);
        let mut buf = [0; 2048];
        assert_eq!(far.recv(&mut buf).unwrap(), FRAME.len());
    }

    #[test]
    fn the_other_end_may_go_and_come_back() {
        let dir = Dir::new();
        let far = dir.listen(1 << 16);
        let mut d = Driver::ready(dir.device(), REQUIRED);
        greeted(&far);
        drop(far);
        std::fs::remove_file(dir.path()).unwrap();
        for _ in 0..3 {
            add(&mut d, &FRAME);
            d.kick(TXQ);
        }
        assert_eq!(totals(&d, "virtio_net_transmit_drop_total"), [3]);
        let far = dir.listen(1 << 16);
        wait_for(|| {
            add(&mut d, &FRAME);
            d.kick(TXQ);
            totals(&d, "virtio_net_transmit_packets_total") == [1]
        });
        greeted(&far);
        let mut buf = [0; 128];
        assert_eq!(far.recv(&mut buf).unwrap(), FRAME.len());
        let into = d.buffer(RX_BUF, true);
        d.add(RXQ, &[into]);
        d.kick(RXQ);
        far.send(&FRAME).unwrap();
        d.dev.dev.settle();
        assert_eq!(d.mem(into.addr + VNET_HDR_LEN as u64, FRAME.len()), FRAME);
    }
}

mod two_pair_net_device {
    use super::*;

    const VIRTIO: Virtio<Bench> = Virtio {
        new: two_pair_bench,
        id: VIRTIO_ID_NET as u16,
        features: NET | MQ | COMMON,
        sizes: &[256, 256, 256, 256, 64],
        nop_queue: TXQ,
        nop: net::nop,
        drain: drain_wire,
    };

    virtio_testing::virtio_conformance!(VIRTIO);
    virtio_testing::virtio_net_tests!(two_pair_bench);
}

mod blk_device {
    use super::*;

    const VIRTIO: Virtio<Bench> = Virtio {
        new: disk_bench,
        id: VIRTIO_ID_BLOCK as u16,
        features: BLK | RANGES | COMMON,
        sizes: &[QUEUE_SIZE],
        nop_queue: 0,
        nop: blk::nop,
        drain: |_| (),
    };

    virtio_testing::virtio_conformance!(VIRTIO);
    virtio_testing::virtio_blk_tests!(on_disk(disk_bench));

    /// Once an unmapping returns, no request reaches what it unmapped.
    /// A device in the middle of a read into the buffer, which waits for
    /// a write to the pipe.
    fn reading() -> (Driver<Bench>, Buf, PipeWriter) {
        let config = BlkConfig {
            path: "pipe".into(),
            readonly: true,
            direct: false,
            queues: 1,
            serial: String::new(),
        };
        let (file, disk) = std::io::pipe().unwrap();
        let file = File::from(OwnedFd::from(file));
        let blk = Blk::with(config, file, SECTOR as u64).unwrap();
        let mut bench = Bench::new(Box::new(blk));
        bench.settles = false;
        let mut d = Driver::ready(bench, REQUIRED | bit(VIRTIO_RING_F_EVENT_IDX));
        let buf = d.buffer(SECTOR, true);
        let bufs = [d.header(VIRTIO_BLK_T_IN, 0), buf, d.status_buf()];
        d.add(0, &bufs);
        d.kick(0);
        let taken = d.vqs[0].avail_event();
        while d.mem(taken, 2) != [1, 0] {
            std::thread::yield_now();
        }
        (d, buf, disk)
    }

    /// The host may have no fsync for the file, as it has none for a pipe,
    /// or for one on a file system that cannot be written.
    #[test]
    fn a_read_only_disk_has_nothing_to_flush() {
        let config = BlkConfig {
            path: "pipe".into(),
            readonly: true,
            direct: false,
            queues: 1,
            serial: String::new(),
        };
        let (file, _disk) = std::io::pipe().unwrap();
        let file = File::from(OwnedFd::from(file));
        let blk = Blk::with(config, file, SECTOR as u64).unwrap();
        let bench = Bench::new(Box::new(blk));
        let mut d = Driver::ready(bench, REQUIRED | bit(VIRTIO_BLK_F_FLUSH));
        assert_eq!(d.request(VIRTIO_BLK_T_FLUSH, 0, &[]), (VIRTIO_BLK_S_OK, 1));
    }

    #[test]
    fn an_unmapping_waits_for_requests_in_flight() {
        let (mut d, buf, disk) = reading();
        // Closed before the device waits for the read, if the test fails.
        let mut disk = disk;
        let requester = d.dev.requester();
        let (tx, unmapped) = mpsc::channel();
        std::thread::spawn(move || {
            requester.set([]);
            tx.send(()).unwrap();
        });
        let early = unmapped.recv_timeout(Duration::from_millis(200));
        assert!(early.is_err(), "the read may still write");
        disk.write_all(&[7; SECTOR]).unwrap();
        unmapped.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(d.mem(buf.addr, SECTOR), [7; SECTOR]);
    }

    /// 7.5.1.1.3: once Bus Master Enable reads as clear, no request of the
    /// device's is still to come.
    #[test]
    fn clearing_bus_master_enable_waits_for_requests_in_flight() {
        let (mut d, buf, mut disk) = reading();
        let written = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            disk.write_all(&[7; SECTOR]).unwrap();
        });
        d.dev.cfg_write(COMMAND, 0x3, CMD_MEM);
        assert_eq!(d.mem(buf.addr, SECTOR), [7; SECTOR]);
        assert!(d.take_used(0).is_some());
        assert_eq!(d.dev.take_msis(), [1]);
        written.join().unwrap();
    }

    #[test]
    fn a_request_in_too_many_buffers_fails() {
        let mut d = Driver::ready(disk_bench(), INDIRECT);
        let status = d.status_buf();
        let mut bufs = vec![d.header(VIRTIO_BLK_T_IN, 0)];
        bufs.extend(vec![d.buffer(1, true); 3 * SECTOR]);
        bufs.push(status);
        d.add_indirect(0, &[], &bufs, 0);
        d.kick(0);
        assert_eq!(d.mem(status.addr, 1), [VIRTIO_BLK_S_IOERR as u8]);
        assert_eq!(d.take_used(0).map(|(_, len)| len), Some(1));
        assert_eq!(d.read(0, SECTOR).0, VIRTIO_BLK_S_OK);
    }

    #[test]
    fn requests_are_counted() {
        let mut d = Driver::ready(disk_bench(), REQUIRED);
        assert_eq!(d.write(0, &[1; 2 * SECTOR]), VIRTIO_BLK_S_OK);
        assert_eq!(d.read(0, SECTOR).0, VIRTIO_BLK_S_OK);
        assert_eq!(d.read(u64::MAX, SECTOR).0, VIRTIO_BLK_S_IOERR);
        let sector = SECTOR as u64;
        assert_eq!(totals(&d, "virtio_blk_bytes_total"), [sector, 2 * sector]);
        assert_eq!(totals(&d, "virtio_blk_errors_total"), [0, 1]);
        assert_eq!(d.range(VIRTIO_BLK_T_DISCARD, 0, 1, 0), VIRTIO_BLK_S_UNSUPP);
        assert_eq!(totals(&d, "virtio_blk_errors_total"), [0, 2]);
        d.features |= RANGES;
        d.restart();
        for _ in 0..2 {
            assert_eq!(d.range(VIRTIO_BLK_T_WRITE_ZEROES, 0, 1, 0), VIRTIO_BLK_S_OK);
        }
        assert_eq!(d.range(VIRTIO_BLK_T_DISCARD, 0, 1, 0), VIRTIO_BLK_S_OK);
        let mut counts = Vec::new();
        PciDevice::counts(&d.dev.dev, &mut counts);
        let requests: Vec<u64> = (counts.iter())
            .filter_map(|c| match &c.value {
                Value::Durations(d) => Some(d.counts.iter().sum()),
                Value::Total(_) | Value::Level(_) => None,
            })
            .collect();
        assert_eq!(
            requests,
            [1, 1, 0, 1, 2],
            "reads, writes, flushes, discards and write zeroes"
        );
    }

    #[test]
    fn ranges_have_limits() {
        let mut d = Driver::new(disk_bench());
        let limits = [36, 40, 48, 52].map(|at| d.device_cfg(at, 4) as u32);
        assert_eq!(limits, [DISCARD_MAX, 1, ZERO_MAX, 1]);
        assert_eq!(d.device_cfg(56, 1), 1, "write_zeroes_may_unmap");
    }
}

mod iommu_device {
    use super::*;

    /// An unmap of a domain that does not exist.
    fn nop(d: &mut Driver<Bench>) -> (Vec<Buf>, u32) {
        let mut unmap = vec![0; UNMAP_LEN];
        unmap[0] = T_UNMAP;
        (vec![d.data(&unmap, 0), d.buffer(4, true)], 4)
    }

    const VIRTIO: Virtio<Bench> = Virtio {
        new: iommu_bench,
        id: VIRTIO_ID_IOMMU as u16,
        features: IOMMU | COMMON,
        sizes: &[256; 2],
        nop_queue: 0,
        nop,
        drain: |_| (),
    };

    virtio_testing::virtio_conformance!(VIRTIO);
}

mod read_only_blk_device {
    use super::*;

    const VIRTIO: Virtio<Bench> = Virtio {
        new: read_only_disk_bench,
        id: VIRTIO_ID_BLOCK as u16,
        features: BLK | bit(VIRTIO_BLK_F_RO) | COMMON,
        sizes: &[QUEUE_SIZE],
        nop_queue: 0,
        nop: blk::nop,
        drain: |_| (),
    };

    virtio_testing::virtio_transport_tests!(VIRTIO);

    #[test]
    fn a_read_only_device_refuses_writes() {
        blk::a_read_only_device_refuses_writes(&on_disk(read_only_disk_bench));
    }

    #[test]
    fn device_configuration() {
        blk::device_configuration(&on_disk(read_only_disk_bench));
    }

    #[test]
    fn a_read_only_device_frees_and_zeroes_nothing() {
        blk::ranges_not_negotiated_are_unsupported(&on_disk(read_only_disk_bench));
        let mut d = Driver::new(read_only_disk_bench());
        for at in [36, 40, 44, 48, 52, 56] {
            assert_eq!(d.device_cfg(at, 4), 0, "at {at}");
        }
    }
}

mod two_queue_blk_device {
    use super::*;

    const VIRTIO: Virtio<Bench> = Virtio {
        new: two_queue_disk_bench,
        id: VIRTIO_ID_BLOCK as u16,
        features: BLK | RANGES | bit(VIRTIO_BLK_F_MQ) | COMMON,
        sizes: &[QUEUE_SIZE; 2],
        nop_queue: 1,
        nop: blk::nop,
        drain: |_| (),
    };

    virtio_testing::virtio_conformance!(VIRTIO);

    #[test]
    fn every_request_queue_serves_the_disk() {
        blk::every_request_queue_serves_the_disk(&on_disk(two_queue_disk_bench));
    }

    #[test]
    fn device_configuration() {
        blk::device_configuration(&on_disk(two_queue_disk_bench));
    }
}

mod queue_pairs {
    use super::*;

    const RX1: u16 = 2;
    const CTRL: u16 = 4;

    fn two_pairs() -> (Driver<Bench>, UnixDatagram) {
        let (bench, mut wires) = net_device(2);
        (Driver::ready(bench, REQUIRED | MQ), wires.remove(0))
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
        let buf = d.buffer(RX_BUF, true);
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

mod rng_device {
    use super::*;
    use crate::rng::CHUNK;

    fn bench() -> Bench {
        Bench::new(Box::new(Rng::new().unwrap()))
    }

    const VIRTIO: Virtio<Bench> = Virtio {
        new: bench,
        id: VIRTIO_ID_RNG as u16,
        features: COMMON,
        sizes: &[256],
        nop_queue: 0,
        nop: |d| (vec![d.buffer(8, true)], 8),
        drain: |_| (),
    };

    virtio_testing::virtio_conformance!(VIRTIO);

    /// Two requests, the first over two buffers: all of each is written,
    /// and no two parts alike.
    #[test]
    fn requests_get_different_bytes() {
        let mut d = Driver::ready(bench(), REQUIRED);
        let bufs = [32, 32, 64].map(|len| d.buffer(len, true));
        assert_eq!(d.run(0, &bufs[..2]), 64);
        assert_eq!(d.run(0, &bufs[2..]), 64);
        let mut parts = vec![vec![0; 32]];
        for buf in bufs {
            let bytes = d.mem(buf.addr, buf.len as usize);
            parts.extend(bytes.chunks(32).map(<[u8]>::to_vec));
        }
        parts.sort_unstable();
        parts.dedup();
        assert_eq!(parts.len(), 5);
    }

    /// Nothing past `CHUNK` is written.
    #[test]
    fn a_long_request_is_cut_short() {
        let mut d = Driver::ready(bench(), REQUIRED);
        let buf = d.buffer(2 * CHUNK as usize, true);
        let past = buf.addr + CHUNK;
        d.set_mem(past, &[0xa5; CHUNK as usize]);
        assert_eq!(d.run(0, &[buf]), CHUNK as u32);
        assert_eq!(d.mem(past, CHUNK as usize), [0xa5; CHUNK as usize]);
    }

    /// The driver is to give no readable buffer (5.4.6.1), but one might.
    #[test]
    fn a_request_with_no_room_gets_nothing() {
        let mut d = Driver::ready(bench(), REQUIRED);
        let buf = d.data(b"seed", 0);
        assert_eq!(d.run(0, &[buf]), 0);
        assert_eq!(d.mem(buf.addr, 4), b"seed");
    }
}

mod vsock_device {
    use super::*;
    use crate::vsock::connect;
    use socket2::{Domain, SockAddr, Socket, Type};
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};
    use virtio_spec::vsock::{
        HOST_CID, Header, OP_CREDIT_UPDATE, OP_REQUEST, OP_RESPONSE, OP_RST, OP_RW, OP_SHUTDOWN,
        RX, SHUTDOWN_F_RECEIVE, SHUTDOWN_F_SEND, TX, TYPE_STREAM,
    };

    const CID: u32 = 3;
    /// The guest's port.
    const PORT: u32 = 50_000;

    /// A device listening on a fresh socket, and the socket.
    fn device() -> (Bench, PathBuf) {
        static N: AtomicU32 = AtomicU32::new(0);
        let socket = std::env::temp_dir().join(format!(
            "vmm-vsock-{}-{}.sock",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let vsock = Vsock::new(CID, socket.clone()).unwrap();
        (Bench::new(Box::new(vsock)), socket)
    }

    fn bench() -> Bench {
        device().0
    }

    /// A reset of a connection nobody has, which the device ignores.
    fn nop(d: &mut Driver<Bench>) -> (Vec<Buf>, u32) {
        let h = Header {
            src_cid: CID.into(),
            dst_cid: HOST_CID,
            kind: TYPE_STREAM,
            op: OP_RST,
            ..Header::default()
        };
        (vec![d.data(&h.to_bytes(), 0)], 0)
    }

    const VIRTIO: Virtio<Bench> = Virtio {
        new: bench,
        id: VIRTIO_ID_VSOCK as u16,
        features: VSOCK | COMMON,
        sizes: &[256; 3],
        nop_queue: TX,
        nop,
        drain: |_| (),
    };

    virtio_testing::virtio_conformance!(VIRTIO);

    /// A driver with a buffer of `buf_alloc` bytes for each connection.
    struct Guest {
        d: Driver<Bench>,
        socket: PathBuf,
        buf_alloc: u32,
        fwd_cnt: u32,
        posted: HashMap<u32, Buf>,
    }

    impl Guest {
        fn new(buf_alloc: u32) -> Self {
            let (bench, socket) = device();
            Self {
                d: Driver::ready(bench, REQUIRED),
                socket,
                buf_alloc,
                fwd_cnt: 0,
                posted: HashMap::new(),
            }
        }

        /// A packet from the guest's `PORT` to host port `port`.
        fn send(&mut self, port: u32, op: u16, flags: u32, data: &[u8]) {
            let h = Header {
                src_cid: CID.into(),
                dst_cid: HOST_CID,
                src_port: PORT,
                dst_port: port,
                len: data.len() as u32,
                kind: TYPE_STREAM,
                op,
                flags,
                buf_alloc: self.buf_alloc,
                fwd_cnt: self.fwd_cnt,
            };
            let packet = self.d.data(&[&h.to_bytes()[..], data].concat(), 0);
            self.d.run(TX, &[packet]);
        }

        /// The next packet for the guest, within `wait`.
        fn try_recv(&mut self, wait: Duration) -> Option<(Header, Vec<u8>)> {
            let buf = self.d.buffer(4096, true);
            let head = self.d.add(RX, &[buf]);
            self.posted.insert(head.into(), buf);
            self.d.kick(RX);
            let deadline = Instant::now() + wait;
            let (id, len) = loop {
                if let Some(used) = self.d.take_used(RX) {
                    break used;
                }
                if Instant::now() > deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            let buf = self.posted.remove(&id).unwrap();
            let packet = self.d.mem(buf.addr, len as usize);
            let h = Header::from_bytes(packet[..Header::LEN].try_into().unwrap());
            assert_eq!(
                (h.src_cid, h.dst_cid, h.dst_port),
                (HOST_CID, CID.into(), PORT)
            );
            assert_eq!(h.len as usize, packet.len() - Header::LEN);
            Some((h, packet[Header::LEN..].to_vec()))
        }

        fn recv(&mut self) -> (Header, Vec<u8>) {
            self.try_recv(Duration::from_secs(5)).expect("a packet")
        }

        /// Connects to a host program listening on host port `port`.
        fn connect(&mut self, port: u32) -> UnixStream {
            let listener = UnixListener::bind(format!("{}_{port}", self.socket.display())).unwrap();
            self.send(port, OP_REQUEST, 0, &[]);
            let (h, _) = self.recv();
            assert_eq!((h.op, h.src_port), (OP_RESPONSE, port));
            listener.accept().unwrap().0
        }
    }

    #[test]
    fn device_configuration() {
        let mut g = Guest::new(0);
        assert_eq!(g.d.device_cfg(0, 8), u64::from(CID));
    }

    /// The guest is owed a reset for each packet, and gives no buffers.
    #[test]
    fn the_device_waits_for_buffers_for_what_it_owes() {
        let mut g = Guest::new(4096);
        let h = Header {
            src_cid: CID.into(),
            dst_cid: HOST_CID,
            src_port: PORT,
            kind: TYPE_STREAM,
            op: OP_RW,
            ..Header::default()
        };
        let packet = g.d.data(&h.to_bytes(), 0);
        let mut taken = 0;
        for _ in 0..2 {
            for _ in 0..200 {
                g.d.add(TX, &[packet]);
            }
            g.d.kick(TX);
            while g.d.take_used(TX).is_some() {
                taken += 1;
            }
        }
        assert_eq!(taken, 256, "as many as may wait");
        for _ in 0..400 {
            assert_eq!(g.recv().0.op, OP_RST);
        }
        while g.d.take_used(TX).is_some() {
            taken += 1;
        }
        assert_eq!(taken, 400, "the rest once there are buffers");
    }

    /// A host program that does not accept must not stop the device.
    #[test]
    fn a_host_program_too_busy_to_accept_is_refused() {
        let mut g = Guest::new(4096);
        let path = format!("{}_81", g.socket.display());
        let listener = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        listener.bind(&SockAddr::unix(&path).unwrap()).unwrap();
        listener.listen(0).unwrap();
        // As many as it lets wait, which the host decides.
        let waiting: Vec<_> = std::iter::from_fn(|| connect(&path).ok()).collect();
        assert!(!waiting.is_empty());
        g.send(81, OP_REQUEST, 0, &[]);
        assert_eq!(g.recv().0.op, OP_RST);
        drop(waiting);
    }

    #[test]
    fn the_guest_connects_to_a_host_program() {
        let mut g = Guest::new(1 << 16);
        let mut host = g.connect(1234);
        g.send(1234, OP_RW, 0, b"ping");
        let mut b = [0; 4];
        host.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"ping");
        host.write_all(b"pong").unwrap();
        let (h, data) = g.recv();
        assert_eq!((h.op, data.as_slice()), (OP_RW, &b"pong"[..]));
        drop(host);
        let (h, _) = g.recv();
        assert_eq!((h.op, h.flags), (OP_SHUTDOWN, SHUTDOWN_F_SEND));
        g.send(1234, OP_SHUTDOWN, SHUTDOWN_F_RECEIVE | SHUTDOWN_F_SEND, &[]);
        assert_eq!(g.recv().0.op, OP_RST);
    }

    #[test]
    fn a_request_nobody_listens_for_is_reset() {
        let mut g = Guest::new(1 << 16);
        g.send(9, OP_REQUEST, 0, &[]);
        assert_eq!(g.recv().0.op, OP_RST);
        g.send(9, OP_RW, 0, b"x");
        assert_eq!(g.recv().0.op, OP_RST, "no connection");
    }

    #[test]
    fn a_host_program_connects_to_the_guest() {
        let mut g = Guest::new(1 << 16);
        let mut host = UnixStream::connect(&g.socket).unwrap();
        host.write_all(b"CONNECT 50000\nhello").unwrap();
        let (h, _) = g.recv();
        assert_eq!(h.op, OP_REQUEST);
        assert!(h.src_port >= 1 << 30, "{}", h.src_port);
        let local = h.src_port;
        g.send(local, OP_RESPONSE, 0, &[]);
        let mut line = String::new();
        BufReader::new(&host).read_line(&mut line).unwrap();
        assert_eq!(line, format!("OK {local}\n"));
        let (h, data) = g.recv();
        assert_eq!((h.op, data.as_slice()), (OP_RW, &b"hello"[..]));
        g.send(local, OP_RW, 0, b"hi");
        let mut b = [0; 2];
        host.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"hi");
    }

    #[test]
    fn a_host_program_may_send_and_close_before_the_guest_accepts() {
        let mut g = Guest::new(1 << 16);
        let mut host = UnixStream::connect(&g.socket).unwrap();
        host.write_all(b"CONNECT 50000\nhello").unwrap();
        drop(host);
        let local = g.recv().0.src_port;
        g.send(local, OP_RESPONSE, 0, &[]);
        let (h, data) = g.recv();
        assert_eq!((h.op, data.as_slice()), (OP_RW, &b"hello"[..]));
        let (h, _) = g.recv();
        assert_eq!((h.op, h.flags), (OP_SHUTDOWN, SHUTDOWN_F_SEND));
    }

    #[test]
    fn a_host_program_without_a_command_is_dropped() {
        let g = Guest::new(1 << 16);
        let mut host = UnixStream::connect(&g.socket).unwrap();
        host.write_all(b"HELLO\n").unwrap();
        host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(host.read(&mut [0; 8]).unwrap(), 0);
    }

    /// 5.10.6.3: the device sends no more than the guest has room for.
    #[test]
    fn the_device_keeps_to_the_guests_credit() {
        let mut g = Guest::new(4);
        let mut host = g.connect(1234);
        host.write_all(b"abcdefgh").unwrap();
        let (h, data) = g.recv();
        assert_eq!((h.op, data.as_slice()), (OP_RW, &b"abcd"[..]));
        assert!(g.try_recv(Duration::from_millis(200)).is_none());
        g.fwd_cnt = 4;
        g.send(1234, OP_CREDIT_UPDATE, 0, &[]);
        let (h, data) = g.recv();
        assert_eq!((h.op, data.as_slice()), (OP_RW, &b"efgh"[..]));
    }

    /// One read may fill many buffers, and leave the last short and others
    /// unused, which later data then fills.
    #[test]
    fn a_stream_goes_on_in_the_buffers_there_are() {
        const CREDIT: usize = 30_001;
        let mut g = Guest::new(CREDIT as u32);
        let mut host = g.connect(1234);
        let posted: Vec<_> = (0..32)
            .map(|_| {
                let buf = g.d.buffer(4096, true);
                (g.d.add(RX, &[buf]).into(), buf)
            })
            .collect();
        g.posted.extend(posted);
        let sent: Vec<u8> = (0..100_000_u32).map(|i| (i % 251) as u8).collect();
        // On a thread, as a stream may not hold all of it.
        let writer = std::thread::spawn({
            let sent = sent.clone();
            move || {
                host.write_all(&sent).unwrap();
                host
            }
        });
        let mut got = Vec::new();
        while got.len() < sent.len() {
            let (h, data) = g.recv();
            assert_eq!(h.op, OP_RW);
            got.extend(data);
            let granted = g.fwd_cnt as usize + CREDIT;
            assert!(got.len() <= granted);
            if got.len() == granted {
                assert!(g.try_recv(Duration::from_millis(50)).is_none());
                g.fwd_cnt = got.len() as u32;
                g.send(1234, OP_CREDIT_UPDATE, 0, &[]);
            }
        }
        assert_eq!(got, sent);
        writer.join().unwrap();
    }

    #[test]
    fn the_device_grants_credit_as_the_host_program_reads() {
        let mut g = Guest::new(1 << 16);
        let mut host = g.connect(1234);
        let chunk = vec![7; 64 << 10];
        g.send(1234, OP_RW, 0, &chunk);
        let mut b = vec![0; chunk.len()];
        host.read_exact(&mut b).unwrap();
        g.send(1234, OP_RW, 0, &chunk);
        host.read_exact(&mut b).unwrap();
        let (h, _) = g.recv();
        assert_eq!((h.op, h.fwd_cnt), (OP_CREDIT_UPDATE, 128 << 10));
    }
}
