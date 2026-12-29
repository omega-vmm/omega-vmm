//! What virtio 1.4 asks of a device's split virtqueues (2.6, 2.7), shown
//! with each device's nop request.

use crate::Virtio;
use crate::driver::ACK_DRIVER;
use crate::{Buf, Driver};
use pci_testing::{Function, NOWHERE, PAGE};
use virtio_bindings::virtio_config::VIRTIO_CONFIG_S_NEEDS_RESET;
use virtio_bindings::virtio_ring::{
    VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC, VRING_AVAIL_F_NO_INTERRUPT,
    VRING_DESC_F_NEXT, VRING_DESC_F_WRITE, VRING_USED_F_NO_NOTIFY,
};
use virtio_spec::ring::need_event;
use virtio_spec::transport::ISR_CONFIG;

const fn bit(feature: u32) -> u64 {
    1 << feature
}

/// For a feature the device does not offer, that it refuses it (2.2.2).
fn refuses<F: Function>(dev: &Virtio<F>, feature: u32) {
    let mut d = dev.driver();
    d.set_status(ACK_DRIVER);
    assert!(!d.negotiate(dev.insisted() | bit(feature)));
}

/// The nop's buffers in pieces of at most `n` bytes, with an empty
/// descriptor before each readable one if `empty`.
fn framed<F: Function>(d: &mut Driver<F>, bufs: &[Buf], n: u32, empty: bool) -> Vec<Buf> {
    let mut out = Vec::new();
    for b in bufs {
        for piece in b.pieces(n) {
            if empty && !piece.write {
                out.push(d.buffer(0, false));
            }
            out.push(piece);
        }
    }
    out
}

/// 2.7.8.2: a used element names the chain's head and the bytes written;
/// 2.7.5.1: the device writes no device-readable buffer and no descriptor,
/// and 2.7.6: nothing of the driver's available ring.
pub fn the_device_writes_only_used_elements_and_writable_buffers<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.ready(8);
    for _ in 0..10 {
        let (bufs, len) = (dev.nop)(&mut d);
        let readable: Vec<_> = bufs.iter().filter(|b| !b.write).copied().collect();
        let head = d.add(q, &bufs);
        let vq = d.vqs[usize::from(q)];
        let snapshot = |d: &mut Driver<F>| {
            let mut s = d.mem(vq.desc, PAGE as usize);
            s.extend(d.mem(vq.avail, PAGE as usize));
            for b in &readable {
                s.extend(d.mem(b.addr, b.len as usize));
            }
            s
        };
        let before = snapshot(&mut d);
        d.kick(q);
        assert_eq!(snapshot(&mut d), before);
        assert_eq!(d.take_used(q), Some((u32::from(head), len)));
    }
}

/// 2.7.13: one notification serves every chain made available before it,
/// the device using them in any order (2.7.14), and the ring wraps.
pub fn one_notification_serves_every_chain<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.ready(8);
    let n = dev.nops_per_ring(&mut d);
    for round in 0..6 {
        let mut nops: Vec<(u32, u32)> = (0..n)
            .map(|_| dev.add_nop(&mut d))
            .map(|(head, len)| (u32::from(head), len))
            .collect();
        d.kick(q);
        let mut used = d.drain(q);
        nops.sort_unstable();
        used.sort_unstable();
        assert_eq!(used, nops, "round {round}");
        (dev.drain)(&mut d.dev);
    }
}

/// 2.7.6, 2.7.8: the rings' free-running indices wrap at 65536. The
/// chains share one nop's buffers.
pub fn ring_indices_wrap_at_65536<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let size = 8;
    let mut d = dev.ready(size);
    let n = dev.nops_per_ring(&mut d);
    let (bufs, len) = (dev.nop)(&mut d);
    let mut done = 0_u32;
    while done < 0x1_0000 + u32::from(size) {
        for _ in 0..n {
            d.add(q, &bufs);
        }
        d.kick(q);
        let used = d.drain(q);
        assert_eq!(used.len(), usize::from(n), "after {done}");
        assert!(used.iter().all(|&(_, l)| l == len), "after {done}");
        done += u32::from(n);
        (dev.drain)(&mut d.dev);
    }
    assert_eq!(d.used_ring(q).1, done as u16);
    dev.assert_nop(&mut d);
}

/// 2.7: the descriptor table needs 16-byte alignment, the available ring
/// 2 and the used ring 4, no more.
pub fn rings_need_only_their_alignment<F: Function>(dev: &Virtio<F>) {
    let q = usize::from(dev.nop_queue);
    let mut d = dev.driver();
    d.vqs[q] = d.ring(dev.qsize().min(64));
    d.vqs[q].desc += 16;
    d.vqs[q].avail += 2;
    d.vqs[q].used += 4;
    d.start(dev.features);
    for _ in 0..2 * d.vqs[q].size {
        dev.assert_nop(&mut d);
        (dev.drain)(&mut d.dev);
    }
}

/// 4.1.4.3: the driver may make a queue any smaller power of 2.
pub fn any_queue_size_up_to_the_largest<F: Function>(dev: &Virtio<F>) {
    let mut size = 2;
    while size <= dev.qsize() {
        let mut d = dev.ready(size);
        for _ in 0..=size {
            dev.assert_nop(&mut d);
        }
        (dev.drain)(&mut d.dev);
        size *= 4;
    }
}

/// 2.7.4.1: the device assumes no arrangement of descriptors: a chain's
/// buffers come in pieces of any size, empty ones among them.
pub fn chains_may_be_framed_any_way<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.ready(dev.qsize());
    for (n, empty) in [(1, false), (3, true), (5, false), (64, true)] {
        let (bufs, len) = (dev.nop)(&mut d);
        let bufs = framed(&mut d, &bufs, n, empty);
        assert!(bufs.len() <= usize::from(dev.qsize()));
        assert_eq!(d.run(q, &bufs), len, "pieces of {n}");
        (dev.drain)(&mut d.dev);
    }
}

/// 2.7.7.2: without `VIRTIO_F_EVENT_IDX`, the device notifies the driver
/// of used buffers unless `flags` says not to, ignoring `used_event`;
/// 2.7.10.2: its own `flags` is 0 or 1.
pub fn used_buffer_notifications_follow_flags<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let vector = u32::from(q) + 1;
    let mut d = dev.ready_with(dev.features & !bit(VIRTIO_RING_F_EVENT_IDX), 8);
    d.set_used_event(q, 0x1234);
    for (quiet, msis) in [(false, &[vector][..]), (true, &[]), (false, &[vector])] {
        d.quiet(q, quiet);
        dev.assert_nop(&mut d);
        assert_eq!(d.dev.take_msis(), msis, "quiet {quiet}");
        let (flags, _) = d.used_ring(q);
        assert!(
            u32::from(flags) & !VRING_USED_F_NO_NOTIFY == 0,
            "used flags {flags:#x}"
        );
    }
}

/// 2.7.7.2: with `VIRTIO_F_EVENT_IDX`, the device notifies the driver as
/// the used index passes `used_event`, and not otherwise, ignoring
/// `flags`; 2.7.10.2: its own `flags` is 0.
pub fn used_buffer_notifications_follow_used_event<F: Function>(dev: &Virtio<F>) {
    if !dev.offers(VIRTIO_RING_F_EVENT_IDX) {
        return refuses(dev, VIRTIO_RING_F_EVENT_IDX);
    }
    let q = dev.nop_queue;
    let vector = u32::from(q) + 1;
    let mut d = dev.ready(8);
    d.vqs[usize::from(q)].quiet = true;
    d.set_avail_flags(q, VRING_AVAIL_F_NO_INTERRUPT);
    for ahead in [0_u16, 2, 5, 1] {
        let used = d.used_ring(q).1;
        let event = used.wrapping_add(ahead);
        d.set_used_event(q, event);
        for i in 0..=ahead + 1 {
            dev.assert_nop(&mut d);
            let want: &[u32] = if i == ahead { &[vector] } else { &[] };
            assert_eq!(d.dev.take_msis(), want, "used_event {event}, chain {i}");
        }
        assert_eq!(d.used_ring(q).0, 0, "used flags");
    }

    let used = d.used_ring(q).1;
    d.set_used_event(q, used.wrapping_add(1));
    for _ in 0..3 {
        dev.add_nop(&mut d);
    }
    d.kick(q);
    assert_eq!(d.drain(q).len(), 3);
    assert_eq!(d.dev.take_msis(), [vector], "once for chains used together");
}

/// 2.7.10: with `VIRTIO_F_EVENT_IDX`, a device waiting for chains asks,
/// by `avail_event`, to be notified of the next; a driver that notifies
/// only as asked loses none.
pub fn available_buffer_notifications_follow_avail_event<F: Function>(dev: &Virtio<F>) {
    if !dev.offers(VIRTIO_RING_F_EVENT_IDX) {
        return refuses(dev, VIRTIO_RING_F_EVENT_IDX);
    }
    let q = dev.nop_queue;
    let mut d = dev.ready(8);
    for round in 0..12_u16 {
        let old = d.vqs[usize::from(q)].avail_idx;
        let n = round % dev.nops_per_ring(&mut d) + 1;
        for _ in 0..n {
            dev.add_nop(&mut d);
        }
        let new = d.vqs[usize::from(q)].avail_idx;
        let event = d.avail_event(q);
        assert!(
            need_event(event, new, old),
            "round {round}: avail_event {event}"
        );
        d.kick(q);
        assert_eq!(d.drain(q).len(), usize::from(n), "round {round}");
        (dev.drain)(&mut d.dev);
    }
}

/// 2.7.5.3: with `VIRTIO_F_INDIRECT_DESC`, a chain's buffers may be in an
/// indirect table, after direct descriptors or alone.
///
/// The device ignores
/// the write flag of the descriptor that points to it (2.7.5.3.2).
pub fn indirect_tables_hold_chains<F: Function>(dev: &Virtio<F>) {
    if !dev.offers(VIRTIO_RING_F_INDIRECT_DESC) {
        return refuses(dev, VIRTIO_RING_F_INDIRECT_DESC);
    }
    let q = dev.nop_queue;
    let mut d = dev.ready(8);
    for (direct, flags) in [
        (0, 0),
        (1, 0),
        (0, VRING_DESC_F_WRITE),
        (2, VRING_DESC_F_WRITE),
    ] {
        let (bufs, len) = (dev.nop)(&mut d);
        let bufs = framed(&mut d, &bufs, 4, false);
        let direct = direct.min(bufs.len() - 1);
        let head = d.add_indirect(q, &bufs[..direct], &bufs[direct..], flags);
        d.kick(q);
        let used = d.take_used(q);
        assert_eq!(
            used,
            Some((u32::from(head), len)),
            "{direct} direct, flags {flags}"
        );
        (dev.drain)(&mut d.dev);
    }
}

/// 2.1.2: a device in an error state that a reset is needed to leave sets
/// `DEVICE_NEEDS_RESET`, notifies a configuration change, and uses no
/// more buffers; a reset clears it.
fn assert_needs_reset<F: Function>(dev: &Virtio<F>, d: &mut Driver<F>) {
    let q = dev.nop_queue;
    d.kick(q);
    assert_ne!(d.status() & VIRTIO_CONFIG_S_NEEDS_RESET, 0, "needs reset");
    assert_eq!(d.dev.take_msis(), [0], "the configuration vector");
    assert_eq!(d.isr() & ISR_CONFIG, ISR_CONFIG);
    assert_eq!(d.take_used(q), None);
    d.restart();
    dev.assert_nop(d);
}

/// 2.7.6: a head is a descriptor index, less than the queue size.
pub fn a_head_past_the_queue_needs_reset<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.ready(8);
    d.publish(dev.nop_queue, 8);
    assert_needs_reset(dev, &mut d);
}

/// 2.7.5.2: a chain is no longer than the queue, so has no loop.
pub fn a_descriptor_loop_needs_reset<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.ready(8);
    let buf = d.buffer(16, false);
    d.set_desc(q, 0, buf, VRING_DESC_F_NEXT, 1);
    d.set_desc(q, 1, buf, VRING_DESC_F_NEXT, 0);
    d.publish(q, 0);
    assert_needs_reset(dev, &mut d);
}

/// 2.7.5: `next` is a descriptor index, less than the queue size.
pub fn a_next_past_the_queue_needs_reset<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.ready(8);
    let buf = d.buffer(16, false);
    d.set_desc(q, 0, buf, VRING_DESC_F_NEXT, 8);
    d.publish(q, 0);
    assert_needs_reset(dev, &mut d);
}

/// 2.7.4.2: device-writable descriptors come after device-readable ones.
pub fn a_readable_descriptor_after_a_writable_one_needs_reset<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.ready(8);
    let w = d.buffer(16, true);
    let r = d.buffer(16, false);
    d.add(q, &[w, r]);
    assert_needs_reset(dev, &mut d);
}

/// 2.7: the rings are in memory the device can reach.
pub fn an_unreachable_ring_needs_reset<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.driver();
    d.vqs[usize::from(q)].desc = NOWHERE;
    d.start(dev.features);
    d.publish(q, 0);
    assert_needs_reset(dev, &mut d);
}

/// The virtqueue tests for the device `$virtio` describes.
#[macro_export]
macro_rules! virtio_ring_tests {
    ($virtio:expr) => {
        mod virtio_ring {
            use super::*;

            $crate::tests!(ring, &$virtio;
                the_device_writes_only_used_elements_and_writable_buffers,
                one_notification_serves_every_chain,
                ring_indices_wrap_at_65536,
                rings_need_only_their_alignment,
                any_queue_size_up_to_the_largest,
                chains_may_be_framed_any_way,
                used_buffer_notifications_follow_flags,
                used_buffer_notifications_follow_used_event,
                available_buffer_notifications_follow_avail_event,
                indirect_tables_hold_chains,
                a_head_past_the_queue_needs_reset,
                a_descriptor_loop_needs_reset,
                a_next_past_the_queue_needs_reset,
                a_readable_descriptor_after_a_writable_one_needs_reset,
                an_unreachable_ring_needs_reset,
            );
        }
    };
}

/// The transport and virtqueue tests for the device `$virtio` describes.
#[macro_export]
macro_rules! virtio_conformance {
    ($virtio:expr) => {
        $crate::virtio_transport_tests!($virtio);
        $crate::virtio_ring_tests!($virtio);
        $crate::virtio_platform_tests!($virtio);
    };
}
