//! A network device's driver (virtio 1.4, 5.1): frames out on a transmit
//! queue and in on a receive queue, of queue pair 0 or, for a device of
//! more, any (5.1.2).

use crate::{Buf, Driver};
use pci_testing::{Function, HOST, Wire};
use std::collections::HashMap;
use virtio_bindings::virtio_net::{
    VIRTIO_NET_F_GUEST_CSUM, VIRTIO_NET_F_GUEST_ECN, VIRTIO_NET_F_GUEST_TSO4,
    VIRTIO_NET_F_GUEST_TSO6, VIRTIO_NET_F_GUEST_UFO, VIRTIO_NET_F_MRG_RXBUF, virtio_net_hdr_v1,
};
use virtio_spec::features::bit;
use virtio_spec::ring;

pub const RXQ: u16 = 0;
pub const TXQ: u16 = 1;

/// receiveq and transmitq of queue pair `pair` (5.1.2).
pub const fn rxq(pair: u16) -> u16 {
    2 * pair + RXQ
}

pub const fn txq(pair: u16) -> u16 {
    2 * pair + TXQ
}
/// `struct virtio_net_hdr` without `VIRTIO_NET_F_HASH_REPORT` (5.1.9).
pub const HDR_LEN: usize = size_of::<virtio_net_hdr_v1>();
/// A receive buffer as Linux posts them without mergeable buffers, room
/// for a VLAN tag past the 1526 bytes 5.1.9.3 asks for.
pub const RX_BUF: usize = HDR_LEN + 1518;
/// The largest frame without segmentation offloads (5.1.9.3).
pub const FRAME_MAX: usize = 1514;

/// Offloads that let the device give the driver frames longer than
/// `FRAME_MAX` or not checksummed, which `Net` does not take.
pub const GUEST_OFFLOADS: u64 = bit(VIRTIO_NET_F_GUEST_CSUM)
    | bit(VIRTIO_NET_F_GUEST_TSO4)
    | bit(VIRTIO_NET_F_GUEST_TSO6)
    | bit(VIRTIO_NET_F_GUEST_ECN)
    | bit(VIRTIO_NET_F_GUEST_UFO)
    | bit(54)
    | bit(55);

/// Offsets in `struct virtio_net_hdr` (5.1.9).
pub const FLAGS: usize = 0;
pub const GSO_TYPE: usize = 1;
const NUM_BUFFERS: usize = 10;

/// The driver of a network device.
#[derive(Debug)]
pub struct Net<F> {
    pub d: Driver<F>,
    /// Each queue pair's receive chains posted, by head.
    pub rx: Vec<HashMap<u16, Vec<Buf>>>,
}

impl<F: Function + Wire> Net<F> {
    /// With every feature offered but guest offloads.
    pub fn new(dev: F) -> Self {
        Self::new_in(dev, HOST)
    }

    /// `new`, its rings and buffers in the host's RAM from `ram`, as
    /// `Driver::new_in`.
    pub fn new_in(dev: F, ram: u64) -> Self {
        let mut d = Driver::new_in(dev, ram);
        let offered = d.device_features();
        d.start(offered & !GUEST_OFFLOADS);
        let pairs = d.vqs.len() / 2;
        Self {
            d,
            rx: vec![HashMap::new(); pairs],
        }
    }

    pub fn post_chain(&mut self, bufs: Vec<Buf>) {
        self.post_chain_on(0, bufs);
    }

    pub fn post_chain_on(&mut self, pair: u16, bufs: Vec<Buf>) {
        let head = self.d.add(rxq(pair), &bufs);
        self.rx[usize::from(pair)].insert(head, bufs);
        self.d.kick(rxq(pair));
    }

    /// `n` chains of one buffer of `len` bytes.
    pub fn post_of(&mut self, n: usize, len: usize) {
        for _ in 0..n {
            let buf = self.d.buffer(len, true);
            self.post_chain(vec![buf]);
        }
    }

    pub fn post(&mut self, n: usize) {
        self.post_on(0, n);
    }

    pub fn post_on(&mut self, pair: u16, n: usize) {
        for _ in 0..n {
            let buf = self.d.buffer(RX_BUF, true);
            self.post_chain_on(pair, vec![buf]);
        }
    }

    /// The frames that come out on the wire.
    pub fn send(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        self.send_on(0, frame)
    }

    pub fn send_on(&mut self, pair: u16, frame: &[u8]) -> Vec<Vec<u8>> {
        self.send_with_on(pair, &[0; HDR_LEN], frame)
    }

    pub fn send_with(&mut self, hdr: &[u8; HDR_LEN], frame: &[u8]) -> Vec<Vec<u8>> {
        self.send_with_on(0, hdr, frame)
    }

    fn send_with_on(&mut self, pair: u16, hdr: &[u8; HDR_LEN], frame: &[u8]) -> Vec<Vec<u8>> {
        let b = [&hdr[..], frame].concat();
        let buf = self.d.data(&b, 2);
        assert_eq!(self.d.run(txq(pair), &[buf]), 0, "nothing written");
        self.d.dev.sent()
    }

    pub fn arrive(&mut self, frame: &[u8]) {
        self.d.dev.arrive(frame);
    }

    /// The bytes of the next used receive chain.
    fn take_chain(&mut self, pair: u16) -> Option<Vec<u8>> {
        let (id, len) = self.d.take_used(rxq(pair))?;
        let bufs = self.rx[usize::from(pair)]
            .remove(&(id as u16))
            .expect("a posted chain");
        let room: usize = bufs.iter().map(|b| b.len as usize).sum();
        assert!(len as usize <= room, "used length {len} of {room}");
        let mut b: Vec<u8> = bufs
            .iter()
            .flat_map(|buf| self.d.mem(buf.addr, buf.len as usize))
            .collect();
        b.truncate(len as usize);
        Some(b)
    }

    /// The next frame received, with the buffers it took. 5.1.9.4.1:
    /// `num_buffers` buffers hold it, all but the last full, and its
    /// header claims no offload the driver did not take.
    pub fn recv_spread(&mut self) -> Option<(Vec<u8>, usize)> {
        self.recv_spread_on(0)
    }

    fn recv_spread_on(&mut self, pair: u16) -> Option<(Vec<u8>, usize)> {
        let room = |net: &Self, head: u16| -> usize {
            net.rx[usize::from(pair)][&head]
                .iter()
                .map(|b| b.len as usize)
                .sum()
        };
        let head = self.peek_head(pair)?;
        let first_room = room(self, head);
        let mut b = self.take_chain(pair)?;
        assert!(b.len() >= HDR_LEN, "a header");
        assert_eq!(b[FLAGS], 0, "flags without VIRTIO_NET_F_GUEST_CSUM");
        assert_eq!(b[GSO_TYPE], 0, "VIRTIO_NET_HDR_GSO_NONE");
        let n = usize::from(u16::from_le_bytes([b[NUM_BUFFERS], b[NUM_BUFFERS + 1]]));
        if !self.d.has(VIRTIO_NET_F_MRG_RXBUF) {
            assert_eq!(n, 1, "num_buffers without VIRTIO_NET_F_MRG_RXBUF");
        }
        assert!(n >= 1, "num_buffers");
        let mut full = b.len() == first_room;
        for i in 1..n {
            assert!(full, "buffer {} of {n} full", i - 1);
            let head = self.peek_head(pair).expect("every buffer used together");
            let room = room(self, head);
            let more = self.take_chain(pair).unwrap();
            full = more.len() == room;
            b.extend(more);
        }
        Some((b.split_off(HDR_LEN), n))
    }

    pub fn recv(&mut self) -> Option<Vec<u8>> {
        self.recv_on(0)
    }

    pub fn recv_on(&mut self, pair: u16) -> Option<Vec<u8>> {
        self.recv_spread_on(pair).map(|(frame, _)| frame)
    }

    fn peek_head(&mut self, pair: u16) -> Option<u16> {
        let vq = self.d.vqs[usize::from(rxq(pair))];
        if self.d.used_ring(rxq(pair)).1 == vq.used_idx {
            return None;
        }
        let at = ring::used_elem(vq.used, vq.size, vq.used_idx);
        Some(self.d.mem16(at))
    }
}
