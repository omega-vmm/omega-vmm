//! What virtio 1.4 asks of a network device (5.1).

use crate::driver::ACK_DRIVER;
use crate::driver::net::{
    FLAGS, FRAME_MAX, GSO_TYPE, GUEST_OFFLOADS, HDR_LEN, Net, RX_BUF, RXQ, TXQ,
};
use crate::{Buf, Driver};
use pci_testing::{Function, Wire, pattern};
use virtio_bindings::virtio_net::{
    VIRTIO_NET_CTRL_MQ, VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET, VIRTIO_NET_ERR, VIRTIO_NET_F_CTRL_VQ,
    VIRTIO_NET_F_GUEST_ANNOUNCE, VIRTIO_NET_F_MQ, VIRTIO_NET_F_MRG_RXBUF, VIRTIO_NET_F_MTU,
    VIRTIO_NET_F_STATUS, VIRTIO_NET_OK, VIRTIO_NET_S_ANNOUNCE, VIRTIO_NET_S_LINK_UP,
};
use virtio_spec::features::bit;

/// What the chip offers.
pub const FEATURES: u64 = virtio_spec::platform::CHIP;

/// Offsets in `struct virtio_net_config` (5.1.4).
const STATUS: u64 = 6;
const MAX_VIRTQUEUE_PAIRS: u64 = 8;
const MTU: u64 = 10;

/// A frame of nothing but broadcast, which goes nowhere.
pub fn nop<F: Function>(d: &mut Driver<F>) -> (Vec<Buf>, u32) {
    let b = [&[0; HDR_LEN][..], &[0xff; 60]].concat();
    (vec![d.data(&b, 0)], 0)
}

const SIZES: [usize; 12] = [14, 15, 16, 17, 60, 61, 63, 64, 65, 128, 1000, FRAME_MAX];

/// 5.1.4.1: `status` holds only the bits defined, `VIRTIO_NET_S_ANNOUNCE`
/// only with `VIRTIO_NET_F_GUEST_ANNOUNCE`.
///
/// `max_virtqueue_pairs` is
/// 1 to 0x8000 with `VIRTIO_NET_F_MQ`, and `mtu` 68 to 65535 with
/// `VIRTIO_NET_F_MTU`; 5.1.2: a receive and transmit queue for each pair,
/// then the control queue with `VIRTIO_NET_F_CTRL_VQ`. 2.5.2: all before
/// `FEATURES_OK`.
pub fn device_configuration<F: Function>(new: fn() -> F) {
    let mut d = Driver::new(new());
    let offered = d.device_features();
    let has = |f: u32| offered & bit(f) != 0;
    if has(VIRTIO_NET_F_STATUS) {
        let status = d.device_cfg(STATUS, 2) as u32;
        let mut defined = VIRTIO_NET_S_LINK_UP;
        if has(VIRTIO_NET_F_GUEST_ANNOUNCE) {
            defined |= VIRTIO_NET_S_ANNOUNCE;
        }
        assert_eq!(status & !defined, 0, "status {status:#x}");
    }
    let pairs = if has(VIRTIO_NET_F_MQ) {
        let pairs = d.device_cfg(MAX_VIRTQUEUE_PAIRS, 2) as usize;
        assert!((1..=0x8000).contains(&pairs), "max_virtqueue_pairs {pairs}");
        pairs
    } else {
        1
    };
    if has(VIRTIO_NET_F_MTU) {
        let mtu = d.device_cfg(MTU, 2);
        assert!((68..=65535).contains(&mtu), "mtu {mtu}");
    }
    let ctrl = usize::from(has(VIRTIO_NET_F_CTRL_VQ));
    assert_eq!(d.vqs.len(), 2 * pairs + ctrl, "queues");
}

/// 5.1.9.2: a transmitted frame goes out as it is, the device writing
/// nothing back.
pub fn frames_go_out<F: Function + Wire>(new: fn() -> F) {
    let mut n = Net::new(new());
    for (i, len) in SIZES.into_iter().enumerate() {
        let f = pattern(i as u64, len);
        assert_eq!(n.send(&f), [f], "{len} bytes");
    }
}

/// 5.1.9.2.2: the device ignores flags it does not know, and without
/// `VIRTIO_NET_HDR_F_NEEDS_CSUM` or a GSO type, the checksum and GSO fields.
pub fn unused_header_fields_are_ignored<F: Function + Wire>(new: fn() -> F) {
    let mut n = Net::new(new());
    let mut hdr = [0x5a; HDR_LEN];
    hdr[FLAGS] = 0x80;
    hdr[GSO_TYPE] = 0;
    let f = pattern(30, 200);
    assert_eq!(n.send_with(&hdr, &f), [f]);
}

/// 5.1.9.4.1: a received frame comes behind a header with `num_buffers`
/// set and no offloads claimed.
pub fn frames_come_in<F: Function + Wire>(new: fn() -> F) {
    let mut n = Net::new(new());
    for (i, len) in SIZES.into_iter().enumerate() {
        let f = pattern(i as u64, len);
        n.post(1);
        n.arrive(&f);
        assert_eq!(n.recv(), Some(f), "{len} bytes");
    }
}

/// 5.1.9.2: one notification sends every frame made available.
pub fn one_notification_sends_every_frame<F: Function + Wire>(new: fn() -> F) {
    let mut n = Net::new(new());
    let frames: Vec<Vec<u8>> = (0..5).map(|i| pattern(i, 60 + i as usize)).collect();
    for f in &frames {
        let b = [&[0; HDR_LEN][..], f].concat();
        let buf = n.d.data(&b, 0);
        n.d.add(TXQ, &[buf]);
    }
    n.d.kick(TXQ);
    assert_eq!(n.d.dev.sent(), frames);
    assert_eq!(n.d.drain(TXQ).len(), frames.len());
}

/// 2.7.4.1: header and frame may come in pieces of any size, at any byte,
/// either way.
pub fn frames_may_span_descriptors_at_any_byte<F: Function + Wire>(new: fn() -> F) {
    let mut n = Net::new(new());
    let f = pattern(4, 300);
    let hdr = n.d.data(&[0; HDR_LEN], 3);
    let halves = hdr.pieces(5);
    let pieces = [
        n.d.data(&f[..5], 1),
        n.d.data(&f[5..40], 2),
        n.d.data(&f[40..], 3),
    ];
    let bufs = [halves.as_slice(), &pieces].concat();
    assert_eq!(n.d.run(TXQ, &bufs), 0);
    assert_eq!(n.d.dev.sent(), std::slice::from_ref(&f));

    let into = n.d.alloc(RX_BUF as u64 + 8, 4) + 1;
    let rx =
        [(0, 7), (7, 30), (37, RX_BUF - 37)].map(|(at, len)| Buf::writable(into + at, len as u32));
    n.post_chain(rx.to_vec());
    n.arrive(&f);
    assert_eq!(n.recv(), Some(f));
}

/// 2.7.7.2: whether a received frame raises the receive queue's vector is
/// up to what the driver asked when the device used its buffer.
pub fn receive_interrupts_follow_the_driver_at_completion<F: Function + Wire>(new: fn() -> F) {
    let mut n = Net::new(new());
    let vector = u32::from(RXQ) + 1;
    n.d.quiet(RXQ, true);
    n.post(2);
    n.arrive(&pattern(8, 60));
    assert!(n.recv().is_some());
    assert_eq!(n.d.dev.take_msis(), [0_u32; 0]);

    n.d.quiet(RXQ, false);
    n.arrive(&pattern(9, 60));
    assert!(n.recv().is_some());
    assert_eq!(n.d.dev.take_msis(), [vector]);
}

/// 5.1.9.4.1: with `VIRTIO_NET_F_MRG_RXBUF`, a frame may spread over
/// buffers, `num_buffers` of them, each but the last used to its end.
pub fn mergeable_receive_buffers<F: Function + Wire>(new: fn() -> F) {
    let mut n = Net::new(new());
    if !n.d.has(VIRTIO_NET_F_MRG_RXBUF) {
        let mut d = Driver::new(new());
        d.set_status(ACK_DRIVER);
        assert!(
            !d.negotiate(FEATURES | bit(VIRTIO_NET_F_MRG_RXBUF)),
            "not offered"
        );
        return;
    }
    let len = 256;
    n.post_of(8, len);
    let f = pattern(11, 1000);
    n.arrive(&f);
    let (got, buffers) = n.recv_spread().expect("a frame");
    assert_eq!(got, f);
    assert_eq!(buffers, (HDR_LEN + f.len()).div_ceil(len));

    n.post_of(8, len);
    let f = pattern(12, 60);
    n.arrive(&f);
    assert_eq!(n.recv_spread(), Some((f, 1)));
}

/// 5.1.9.2, 5.1.9.4: what one device sends, another receives.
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

/// A command on the control queue: the ack and used length.
fn command<F: Function>(d: &mut Driver<F>, class: u8, cmd: u8, data: &[u8]) -> (u32, u32) {
    let ctrl = d.vqs.len() as u16 - 1;
    let out = d.data(&[&[class, cmd][..], data].concat(), 0);
    let ack = d.buffer(1, true);
    d.set_mem(ack.addr, &[0xff]);
    let len = d.run(ctrl, &[out, ack]);
    (u32::from(d.mem(ack.addr, 1)[0]), len)
}

/// 5.1.9.5: the device answers each command on the control queue in
/// `ack`, `VIRTIO_NET_ERR` for one it does not know.
///
/// 5.1.9.5.6: with
/// `VIRTIO_NET_F_MQ`, `VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET` takes 1 up to
/// `max_virtqueue_pairs`.
pub fn the_control_queue_answers<F: Function>(new: fn() -> F) {
    let mut d = Driver::new(new());
    let offered = d.device_features();
    if offered & bit(VIRTIO_NET_F_CTRL_VQ) == 0 {
        d.set_status(ACK_DRIVER);
        assert!(
            !d.negotiate(FEATURES | bit(VIRTIO_NET_F_CTRL_VQ)),
            "not offered"
        );
        return;
    }
    d.start(offered & !GUEST_OFFLOADS);
    assert_eq!(
        command(&mut d, 0xff, 0, &[]),
        (VIRTIO_NET_ERR, 1),
        "class 0xff"
    );
    if d.has(VIRTIO_NET_F_MQ) {
        let max = d.device_cfg(MAX_VIRTQUEUE_PAIRS, 2) as u16;
        let (mq, set) = (
            VIRTIO_NET_CTRL_MQ as u8,
            VIRTIO_NET_CTRL_MQ_VQ_PAIRS_SET as u8,
        );
        for (pairs, ack) in [(max, VIRTIO_NET_OK), (1, VIRTIO_NET_OK)] {
            assert_eq!(
                command(&mut d, mq, set, &pairs.to_le_bytes()),
                (ack, 1),
                "{pairs} pairs"
            );
        }
    }
}

/// The tests every network device passes, for the device `$new()` makes.
#[macro_export]
macro_rules! virtio_net_tests {
    ($new:expr) => {
        mod virtio_net {
            use super::*;

            $crate::tests!(net, $new;
                device_configuration,
                frames_go_out,
                unused_header_fields_are_ignored,
                frames_come_in,
                one_notification_sends_every_frame,
                frames_may_span_descriptors_at_any_byte,
                receive_interrupts_follow_the_driver_at_completion,
                mergeable_receive_buffers,
                two_devices_on_one_wire,
                the_control_queue_answers,
            );
        }
    };
}
