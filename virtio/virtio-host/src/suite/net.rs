//! A virtio-net driver over `Driver`, and the tests every network device
//! passes.

use crate::{Buf, Driver, Function, Wire, pattern};
use std::collections::HashMap;
use virtio_bindings::virtio_config::VIRTIO_F_VERSION_1;
use virtio_bindings::virtio_net::virtio_net_hdr_v1;
use virtio_bindings::virtio_ring::VRING_AVAIL_F_NO_INTERRUPT;

pub const RXQ: u16 = 0;
pub const TXQ: u16 = 1;
pub const HDR_LEN: usize = size_of::<virtio_net_hdr_v1>();
pub const FEATURES: u64 = 1 << VIRTIO_F_VERSION_1;
/// A receive buffer as Linux posts them without mergeable buffers.
pub const RX_BUF: usize = HDR_LEN + 1518;
pub const FRAME_MAX: usize = 1514;

/// A frame of nothing but broadcast, which goes nowhere.
pub fn nop<F: Function>(d: &mut Driver<F>) -> (Vec<Buf>, u32) {
    let b = [&[0; HDR_LEN][..], &[0xff; 60]].concat();
    (vec![d.data(&b, 0)], 0)
}

#[derive(Debug)]
pub struct Net<F> {
    pub d: Driver<F>,
    pub rx: HashMap<u16, Vec<Buf>>,
}

impl<F: Function + Wire> Net<F> {
    pub fn new(dev: F) -> Self {
        Self {
            d: Driver::ready(dev, FEATURES),
            rx: HashMap::new(),
        }
    }

    pub fn post_chain(&mut self, bufs: Vec<Buf>) {
        let head = self.d.add(RXQ, &bufs);
        self.rx.insert(head, bufs);
        self.d.kick(RXQ);
    }

    pub fn post(&mut self, n: usize) {
        for _ in 0..n {
            let buf = self.d.buffer(RX_BUF, true);
            self.post_chain(vec![buf]);
        }
    }

    /// The frames that come out on the wire.
    pub fn send(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        let b = [&[0; HDR_LEN][..], frame].concat();
        let buf = self.d.data(&b, 2);
        assert_eq!(self.d.run(TXQ, &[buf]), 0);
        self.d.dev.sent()
    }

    pub fn arrive(&mut self, frame: &[u8]) {
        self.d.dev.arrive(frame);
    }

    pub fn recv(&mut self) -> Option<Vec<u8>> {
        let (id, len) = self.d.take_used(RXQ)?;
        let bufs = self.rx.remove(&(id as u16)).expect("a posted chain");
        let mut b: Vec<u8> = bufs
            .iter()
            .flat_map(|buf| self.d.mem(buf.addr, buf.len as usize))
            .collect();
        b.truncate(len as usize);
        assert!(b.len() >= HDR_LEN, "used length {len}");
        let num_buffers_1 = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0];
        assert_eq!(b[..HDR_LEN], num_buffers_1);
        Some(b.split_off(HDR_LEN))
    }
}

const SIZES: [usize; 8] = [14, 15, 16, 17, 60, 61, 1000, FRAME_MAX];

pub fn frames_go_out<F: Function + Wire>(new: fn() -> F) {
    let mut n = Net::new(new());
    for (i, len) in SIZES.into_iter().enumerate() {
        let f = pattern(i as u64, len);
        assert_eq!(n.send(&f), [f], "{len} bytes");
    }
}

pub fn frames_come_in<F: Function + Wire>(new: fn() -> F) {
    let mut n = Net::new(new());
    for (i, len) in SIZES.into_iter().enumerate() {
        let f = pattern(i as u64, len);
        n.post(1);
        n.arrive(&f);
        assert_eq!(n.recv(), Some(f), "{len} bytes");
    }
}

pub fn one_notification_sends_every_frame_in_order<F: Function + Wire>(new: fn() -> F) {
    let mut n = Net::new(new());
    let frames: Vec<Vec<u8>> = (0..5).map(|i| pattern(i, 60 + i as usize)).collect();
    for f in &frames {
        let b = [&[0; HDR_LEN][..], f].concat();
        let buf = n.d.data(&b, 0);
        n.d.add(TXQ, &[buf]);
    }
    n.d.kick(TXQ);
    assert_eq!(n.d.dev.sent(), frames);
}

pub fn frames_may_span_descriptors_at_any_byte<F: Function + Wire>(new: fn() -> F) {
    let mut n = Net::new(new());
    let f = pattern(4, 300);
    let hdr = n.d.data(&[0; HDR_LEN], 3);
    let pieces = [
        n.d.data(&f[..5], 1),
        n.d.data(&f[5..40], 2),
        n.d.data(&f[40..], 3),
    ];
    assert_eq!(n.d.run(TXQ, &[hdr, pieces[0], pieces[1], pieces[2]]), 0);
    assert_eq!(n.d.dev.sent(), std::slice::from_ref(&f));

    let into = n.d.alloc(RX_BUF as u64 + 8, 4) + 1;
    let rx = [(0, 7), (7, 30), (37, RX_BUF - 37)].map(|(at, len)| Buf {
        addr: into + at,
        len: len as u32,
        write: true,
    });
    n.post_chain(rx.to_vec());
    n.arrive(&f);
    assert_eq!(n.recv(), Some(f));
}

pub fn receive_interrupts_follow_the_flags_at_completion<F: Function + Wire>(new: fn() -> F) {
    let mut n = Net::new(new());
    let vector = u32::from(RXQ) + 1;
    n.d.set_avail_flags(RXQ, VRING_AVAIL_F_NO_INTERRUPT);
    n.post(2);
    n.arrive(&pattern(8, 60));
    assert!(n.recv().is_some());
    assert_eq!(n.d.dev.take_msis(), [0_u32; 0]);

    n.d.set_avail_flags(RXQ, 0);
    n.arrive(&pattern(9, 60));
    assert!(n.recv().is_some());
    assert_eq!(n.d.dev.take_msis(), [vector]);
}

pub fn two_devices_on_one_wire<F: Function + Wire>(new: fn() -> F) {
    let (mut a, mut b) = (Net::new(new()), Net::new(new()));
    b.post(1);
    a.post(1);
    let f = pattern(10, 98);
    for out in a.send(&f) {
        b.arrive(&out);
    }
    assert_eq!(b.recv(), Some(f.clone()));
    for out in b.send(&f) {
        a.arrive(&out);
    }
    assert_eq!(a.recv(), Some(f));
}

/// The tests above for the device `$new()` makes.
#[macro_export]
macro_rules! virtio_net_tests {
    ($new:expr) => {
        mod virtio_net {
            use super::*;

            $crate::tests!(net, $new;
                frames_go_out,
                frames_come_in,
                one_notification_sends_every_frame_in_order,
                frames_may_span_descriptors_at_any_byte,
                receive_interrupts_follow_the_flags_at_completion,
                two_devices_on_one_wire,
            );
        }
    };
}
