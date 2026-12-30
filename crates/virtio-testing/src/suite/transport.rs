//! What virtio 1.4 asks of every device on the PCI transport (4.1) and of
//! every device's status, features, configuration and reset (2.1-2.5).

use super::{LIVE, NONE, Virtio};
use crate::Driver;
use crate::driver::ACK_DRIVER;
use pci_spec::{CMD_BUS_MASTER, CMD_MEM, COMMAND, EXT_CAP_SRIOV, EXT_CAPS, ID, SUBSYSTEM};
use pci_testing::{BAR0, Function, PAGE, iova};
use virtio_bindings::virtio_config::{
    VIRTIO_CONFIG_S_ACKNOWLEDGE, VIRTIO_CONFIG_S_DRIVER, VIRTIO_CONFIG_S_DRIVER_OK,
    VIRTIO_CONFIG_S_FEATURES_OK, VIRTIO_CONFIG_S_NEEDS_RESET, VIRTIO_F_SR_IOV, VIRTIO_F_VERSION_1,
};
use virtio_spec::features::{self, TRANSPORT, bit, closed, closure};
use virtio_spec::transport::common::{
    CONFIG_GENERATION, CONFIG_MSIX_VECTOR, DEVICE_FEATURE, DEVICE_FEATURE_SELECT, DEVICE_STATUS,
    DRIVER_FEATURE, DRIVER_FEATURE_SELECT, LEN, NUM_QUEUES, QUEUE_DESC, QUEUE_DEVICE, QUEUE_DRIVER,
    QUEUE_ENABLE, QUEUE_MSIX_VECTOR, QUEUE_NOTIFY_OFF, QUEUE_SELECT, QUEUE_SIZE,
};
use virtio_spec::transport::{self, ISR_CONFIG, ISR_QUEUE, NO_VECTOR, VENDOR_ID, device_id, first};

/// The size of the memory BAR at `bar`, 0 if none.
fn bar_size<F: Function>(dev: &mut F, bar: u8) -> u64 {
    let reg = pci_spec::BAR0 + 4 * u16::from(bar);
    let old = dev.cfg_read(reg);
    if old & 1 != 0 {
        return 0;
    }
    dev.cfg_write(reg, 0xf, !0);
    let mask = u64::from(dev.cfg_read(reg) & !0xf);
    dev.cfg_write(reg, 0xf, old);
    if mask == 0 {
        return 0;
    }
    let high = if old & pci_spec::BAR_64 != 0 {
        let reg = reg + 4;
        let old = dev.cfg_read(reg);
        dev.cfg_write(reg, 0xf, !0);
        let mask = dev.cfg_read(reg);
        dev.cfg_write(reg, 0xf, old);
        u64::from(mask) << 32
    } else {
        0xffff_ffff_0000_0000
    };
    (!(high | mask)).wrapping_add(1)
}

/// 4.1.2.1: the vendor and device IDs; and as it recommends for a device
/// with no transitional ID, revision 1 or more and subsystem ID 0x40 or
/// more.
pub fn pci_identity<F: Function>(dev: &Virtio<F>) {
    let mut f = (dev.new)();
    let id = f.cfg_read(ID);
    assert_eq!(id & 0xffff, u32::from(VENDOR_ID), "vendor ID");
    assert_eq!(id >> 16, u32::from(device_id(dev.id.into())), "device ID");
    assert!(f.cfg_read(pci_spec::CLASS) & 0xff >= 1, "revision ID");
    assert!(f.cfg_read(SUBSYSTEM) >> 16 >= 0x40, "subsystem ID");
}

/// 4.1.4: a common configuration, notification, ISR status and PCI
/// configuration access capability.
///
/// Each is `cap_len` long enough for its fields (4.1.4.2), and each
/// structure within its BAR, aligned and long enough for every queue
/// (4.1.4.3.1, 4.1.4.4.1, 4.1.4.6.1).
pub fn structure_capabilities<F: Function>(dev: &Virtio<F>) {
    let mut f = (dev.new)();
    let caps = transport::caps(|reg| f.cfg_read(reg));
    for cap in &caps {
        let need = match cap.cfg_type {
            transport::NOTIFY_CFG => transport::NOTIFY_CAP_LEN,
            transport::PCI_CFG => transport::PCI_CAP_LEN,
            _ => transport::CAP_LEN,
        };
        assert!(u16::from(cap.cap_len) >= need, "cap_len of {cap:?}");
        let mapped = (transport::COMMON_CFG..=transport::DEVICE_CFG).contains(&cap.cfg_type);
        if mapped {
            assert!(cap.bar <= 5, "BAR of {cap:?}");
            let size = bar_size(&mut f, cap.bar);
            let end = u64::from(cap.offset) + u64::from(cap.length);
            assert!(end <= size, "{cap:?} within its BAR of {size:#x} bytes");
        }
    }
    for t in [
        transport::COMMON_CFG,
        transport::NOTIFY_CFG,
        transport::ISR_CFG,
        transport::PCI_CFG,
    ] {
        assert!(first(&caps, t).is_some(), "a capability of cfg_type {t}");
    }

    let common = first(&caps, transport::COMMON_CFG).unwrap();
    assert_eq!(common.offset % 4, 0, "common configuration aligned");
    assert!(
        u64::from(common.length) >= LEN,
        "common configuration length"
    );
    let isr = first(&caps, transport::ISR_CFG).unwrap();
    assert!(isr.length >= 1, "ISR status length");
    if let Some(device) = first(&caps, transport::DEVICE_CFG) {
        assert_eq!(device.offset % 4, 0, "device configuration aligned");
    }

    let notify = first(&caps, transport::NOTIFY_CFG).unwrap();
    assert_eq!(notify.offset % 2, 0, "notification structure aligned");
    let m = notify.multiplier;
    assert!(
        m == 0 || m.is_power_of_two() && m.is_multiple_of(2),
        "multiplier {m}"
    );
    let mut d = Driver::new(f);
    for q in 0..dev.queues() {
        d.set_common(QUEUE_SELECT, u64::from(q));
        let off = d.common(QUEUE_NOTIFY_OFF);
        let need = off * u64::from(m) + 2;
        assert!(
            u64::from(notify.length) >= need,
            "queue {q}'s notify address"
        );
    }
}

/// 4.1.4.9.1: an access to `pci_cfg_data` is one of `cap.length` bytes at
/// `cap.offset` in BAR `cap.bar`, read or write.
pub fn pci_configuration_access<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.driver();
    let common = d.common_offset();
    d.set_common(DEVICE_FEATURE_SELECT, 1);
    let high = d.pci_cfg_read(common + DEVICE_FEATURE, 4);
    assert_eq!(
        u64::from(high),
        dev.features >> 32,
        "device_feature, selected by BAR"
    );
    let num_queues = d.pci_cfg_read(common + NUM_QUEUES, 2);
    assert_eq!(num_queues, u32::from(dev.queues()), "a 2-byte access");

    d.pci_cfg_write(common + DEVICE_FEATURE_SELECT, 4, 0);
    assert_eq!(d.common(DEVICE_FEATURE_SELECT), 0, "written by window");
    assert_eq!(
        u64::from(d.pci_cfg_read(common + DEVICE_FEATURE, 4)),
        dev.features & 0xffff_ffff
    );
    d.pci_cfg_write(common + DEVICE_STATUS, 1, VIRTIO_CONFIG_S_ACKNOWLEDGE);
    assert_eq!(d.status(), VIRTIO_CONFIG_S_ACKNOWLEDGE, "a 1-byte write");
    assert_eq!(
        d.pci_cfg_read(common + DEVICE_STATUS, 1),
        VIRTIO_CONFIG_S_ACKNOWLEDGE
    );
}

/// 4.1.4.3.1: out of reset, `device_feature` shows the offered bits from
/// bit 32 * `device_feature_select`, 0 past them.
///
/// `queue_size` is the
/// most each queue takes, a power of 2; no queue is enabled and no event
/// has a vector (4.1.5.1.2.1). 2.4.1: `device_status` is 0.
pub fn common_configuration_out_of_reset<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.driver();
    for sel in [0, 1, 2, 3, 0x8000_0000, 0xffff_ffff] {
        d.set_common(DEVICE_FEATURE_SELECT, sel);
        assert_eq!(d.common(DEVICE_FEATURE_SELECT), sel);
        let want = if sel < 2 {
            dev.features >> (32 * sel) & 0xffff_ffff
        } else {
            0
        };
        assert_eq!(
            d.common(DEVICE_FEATURE),
            want,
            "device_feature_select {sel}"
        );
    }
    assert_eq!(d.common(NUM_QUEUES), u64::from(dev.queues()));
    for q in 0..dev.queues() {
        d.set_common(QUEUE_SELECT, u64::from(q));
        assert_eq!(d.common(QUEUE_SELECT), u64::from(q));
        let size = d.common(QUEUE_SIZE);
        assert_eq!(size, u64::from(dev.sizes[usize::from(q)]), "queue {q}");
        assert!(size.is_power_of_two(), "queue {q}'s size");
        assert_eq!(d.common(QUEUE_MSIX_VECTOR), u64::from(NO_VECTOR));
        assert_eq!(d.common(QUEUE_ENABLE), 0);
    }
    assert_eq!(d.common(CONFIG_MSIX_VECTOR), u64::from(NO_VECTOR));
    assert_eq!(d.status(), 0);
}

/// 4.1.4.3.1: `queue_size` is 0 for a queue the device does not have, and
/// writes to such a queue's registers change no queue.
pub fn queues_past_the_last_are_unavailable<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.driver();
    for past in [u64::from(dev.queues()), 0xffff] {
        d.set_common(QUEUE_SELECT, past);
        assert_eq!(d.common(QUEUE_SELECT), past);
        assert_eq!(d.common(QUEUE_SIZE), 0, "queue {past}");
        d.set_common(QUEUE_SIZE, 16);
        d.set_common(QUEUE_MSIX_VECTOR, 0);
        d.set_common(QUEUE_DESC, 0x1000);
        d.set_common(QUEUE_ENABLE, 1);
        assert_eq!(d.common(QUEUE_SIZE), 0, "queue {past}");
    }
    for q in 0..dev.queues() {
        d.set_common(QUEUE_SELECT, u64::from(q));
        assert_eq!(d.common(QUEUE_SIZE), u64::from(dev.sizes[usize::from(q)]));
        assert_eq!(d.common(QUEUE_MSIX_VECTOR), u64::from(NO_VECTOR));
        assert_eq!(d.common(QUEUE_ENABLE), 0);
    }
}

/// 4.1.4.3: each queue keeps the size and areas written for it; 4.1.3.2:
/// the halves of a 64-bit field are written independently, in either
/// order.
pub fn queue_registers_hold_what_the_driver_writes<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.driver();
    let regs = [QUEUE_DESC, QUEUE_DRIVER, QUEUE_DEVICE];
    let value = |q: u16, i: usize| 0x0123_4567_89ab_c000 * (i as u64 + 1) + (u64::from(q) << 12);
    for q in 0..dev.queues() {
        d.set_common(QUEUE_SELECT, u64::from(q));
        d.set_common(QUEUE_SIZE, u64::from(dev.sizes[usize::from(q)] >> (q % 3)));
        for (i, &reg) in regs.iter().enumerate() {
            let v = value(q, i);
            let halves = if (usize::from(q) + i) % 2 == 0 {
                [0, 4]
            } else {
                [4, 0]
            };
            for at in halves {
                let addr = BAR0 + d.common_offset() + reg + at;
                d.dev.mem_write(addr, 0xf, (v >> (8 * at)) as u32);
            }
        }
    }
    for q in 0..dev.queues() {
        d.set_common(QUEUE_SELECT, u64::from(q));
        assert_eq!(
            d.common(QUEUE_SIZE),
            u64::from(dev.sizes[usize::from(q)] >> (q % 3))
        );
        for (i, &reg) in regs.iter().enumerate() {
            assert_eq!(d.common(reg), value(q, i), "queue {q} {reg:#x}");
        }
    }
}

/// 2.2.2 and 6.2: a device offers `VIRTIO_F_VERSION_1`, and no bit this
/// specification does not define for the PCI transport or its type.
///
/// It offers no feature without those it needs, and `VIRTIO_F_SR_IOV` only
/// with an SR-IOV capability.
pub fn offered_features_are_defined_and_complete<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.driver();
    let offered = d.device_features();
    assert_eq!(offered, dev.features, "the features expected");
    assert_ne!(offered & bit(VIRTIO_F_VERSION_1), 0, "VIRTIO_F_VERSION_1");
    let t = features::of(dev.id);
    let undefined = offered & !(TRANSPORT | t.defined);
    assert_eq!(undefined, 0, "undefined feature bits {undefined:#x}");
    assert!(closed(offered, t.needs), "every feature with what it needs");
    let sriov = ext_cap(&mut d.dev, EXT_CAP_SRIOV);
    assert_eq!(
        offered & bit(VIRTIO_F_SR_IOV) != 0,
        sriov,
        "VIRTIO_F_SR_IOV"
    );
}

fn ext_cap<F: Function>(dev: &mut F, id: u16) -> bool {
    let mut at = EXT_CAPS;
    for _ in 0..(4096 - 256) / 4 {
        let head = dev.cfg_read(at);
        if head == 0 || head == !0 {
            return false;
        }
        if head as u16 == id {
            return true;
        }
        at = (head >> 20) as u16;
        if at < EXT_CAPS {
            return false;
        }
    }
    false
}

/// 2.2.2: the device takes any valid set of the features it offers with
/// those 6.2 lets it insist on, again after a reset.
///
/// 4.1.4.3.1: `driver_feature` reads back what was written. It refuses a
/// set with a feature it does not offer, or without `VIRTIO_F_VERSION_1`,
/// as 6.2 lets it.
pub fn features_ok_for_every_valid_subset<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.driver();
    let t = features::of(dev.id);
    let insisted = dev.insisted();
    let mut sets = vec![dev.features, insisted];
    sets.extend(
        (0..64)
            .filter(|&f| dev.offers(f))
            .map(|f| closure(f, dev.features, t.needs) | insisted),
    );
    for features in sets {
        for _ in 0..2 {
            d.reset();
            d.set_status(ACK_DRIVER);
            assert!(d.negotiate(features), "FEATURES_OK for {features:#x}");
            assert_eq!(d.status(), ACK_DRIVER | VIRTIO_CONFIG_S_FEATURES_OK);
            for sel in 0..2 {
                d.set_common(DRIVER_FEATURE_SELECT, sel);
                let half = features >> (32 * sel) & 0xffff_ffff;
                assert_eq!(d.common(DRIVER_FEATURE), half, "read back");
            }
        }
    }

    let unoffered = 1 << (!dev.features).trailing_zeros();
    for features in [
        dev.features & !bit(VIRTIO_F_VERSION_1),
        dev.features | unoffered,
    ] {
        d.reset();
        d.set_status(ACK_DRIVER);
        assert!(!d.negotiate(features), "no FEATURES_OK for {features:#x}");
        assert_eq!(d.status(), ACK_DRIVER, "the rest of the status kept");
    }
}

/// 2.1: `device_status` holds each bit the driver sets in turn.
pub fn status_holds_what_the_driver_sets<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.driver();
    let mut status = 0;
    for b in [
        VIRTIO_CONFIG_S_ACKNOWLEDGE,
        VIRTIO_CONFIG_S_DRIVER,
        VIRTIO_CONFIG_S_FEATURES_OK,
        VIRTIO_CONFIG_S_DRIVER_OK,
    ] {
        if b == VIRTIO_CONFIG_S_FEATURES_OK {
            assert!(d.negotiate(dev.features));
        } else {
            d.set_status(status | b);
        }
        status |= b;
        assert_eq!(d.status(), status);
    }
}

/// 2.1.1: no bit clears but by a reset; and 3.1.1: the features stay as the
/// device accepted them.
pub fn only_a_reset_undoes_a_step<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.ready(8);
    let status = d.status();
    d.set_status(ACK_DRIVER);
    assert_eq!(d.status(), status);
    d.set_common(DRIVER_FEATURE_SELECT, 0);
    let features = d.common(DRIVER_FEATURE);
    d.set_common(DRIVER_FEATURE, !features & 0xffff_ffff);
    assert_eq!(d.common(DRIVER_FEATURE), features);
    dev.assert_nop(&mut d);
    d.restart();
    dev.assert_nop(&mut d);
}

/// 2.5.2: the device configuration reads the same before
/// `FEATURES_OK` as after `DRIVER_OK`, and 4.1.4.3.1: with nothing
/// changed, so does `config_generation`.
pub fn device_configuration_is_readable_before_features_ok<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.driver();
    let words = d.device_len().min(64) / 4;
    let snapshot = |d: &mut Driver<F>| {
        let generation = d.common(CONFIG_GENERATION);
        let words: Vec<u64> = (0..words).map(|i| d.device_cfg(4 * i, 4)).collect();
        assert_eq!(
            d.common(CONFIG_GENERATION),
            generation,
            "no change while read"
        );
        (generation, words)
    };
    let before = snapshot(&mut d);
    d.set_status(ACK_DRIVER);
    assert_eq!(snapshot(&mut d), before, "after DRIVER");
    d.start(dev.features);
    assert_eq!(snapshot(&mut d), before, "after DRIVER_OK");
}

/// 4.1.5.1.2.1: any event maps to any vector the device has and reads it
/// back; a vector it lacks reads back as `NO_VECTOR`, as does
/// `NO_VECTOR`, which unmaps it.
pub fn events_map_to_any_vector<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.driver();
    let vectors = u64::from(d.msix.vectors);
    for q in 0..dev.queues() {
        d.set_common(QUEUE_SELECT, u64::from(q));
        for reg in [CONFIG_MSIX_VECTOR, QUEUE_MSIX_VECTOR] {
            for v in 0..vectors {
                d.set_common(reg, v);
                assert_eq!(d.common(reg), v, "queue {q} {reg:#x}");
            }
            for v in [vectors, 0x7ff, 0xfffe, u64::from(NO_VECTOR)] {
                d.set_common(reg, 0);
                d.set_common(reg, v);
                assert_eq!(d.common(reg), u64::from(NO_VECTOR), "vector {v}");
            }
        }
    }
}

/// 4.1.5.3: a used buffer notification goes to the queue's vector,
/// whichever it is, and to none for `NO_VECTOR` (4.1.5.3.1).
pub fn used_buffer_notifications_take_the_queue_vector<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.ready(8);
    for v in 0..d.msix.vectors {
        d.set_vector(q, v as u16);
        dev.assert_nop(&mut d);
        assert_eq!(d.dev.take_msis(), [v], "vector {v}");
    }
    d.set_vector(q, NO_VECTOR);
    dev.assert_nop(&mut d);
    assert_eq!(d.dev.take_msis(), NONE, "NO_VECTOR");
}

/// PCI, which 4.1.1 holds the device to: a message for a masked vector
/// waits in its Pending Bit until the vector is unmasked.
pub fn a_masked_vector_holds_its_message<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.ready(8);
    let v = u32::from(q) + 1;
    d.mask(v, true);
    dev.assert_nop(&mut d);
    assert_eq!(d.dev.take_msis(), NONE, "masked");
    assert!(d.pending(v), "pending");
    d.mask(v, false);
    assert_eq!(d.dev.take_msis(), [v], "sent on unmask");
    assert!(!d.pending(v));
}

/// PCI, which 4.1.1 holds the device to: without Bus Master Enable, it
/// makes no memory request.
///
/// So it uses no buffer and sends no message; what it was asked for
/// meanwhile it does once it is a bus master again.
pub fn nothing_without_bus_master<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.ready(8);
    dev.assert_nop(&mut d);
    d.dev.take_msis();
    d.dev.cfg_write(COMMAND, 0x3, CMD_MEM);
    let (head, len) = dev.add_nop(&mut d);
    d.kick(q);
    assert_eq!(d.take_used(q), None);
    assert_eq!(d.dev.take_msis(), NONE);
    assert_eq!(d.status(), LIVE);
    d.dev.cfg_write(COMMAND, 0x3, CMD_MEM | CMD_BUS_MASTER);
    assert_eq!(d.take_used(q), Some((u32::from(head), len)));
    assert_eq!(d.dev.take_msis(), [u32::from(q) + 1]);
}

/// 4.1.4.5.1: with MSI-X off, the device sets the queue interrupt bit of
/// `ISR status` for a used buffer notification, and the configuration
/// interrupt bit for a configuration change; a read clears them.
pub fn isr_status_without_msix<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.ready(8);
    d.set_msix(false);
    dev.assert_nop(&mut d);
    assert_eq!(d.isr(), ISR_QUEUE);
    assert_eq!(d.isr(), 0, "a read clears it");

    dev.break_ring(&mut d);
    assert_ne!(d.status() & VIRTIO_CONFIG_S_NEEDS_RESET, 0);
    assert_eq!(d.isr() & ISR_CONFIG, ISR_CONFIG);
    assert_eq!(d.isr(), 0, "a read clears it");
    assert_eq!(d.dev.take_msis(), NONE, "no MSI-X");
}

/// 2.1.2: a device that needs a reset says so in `device_status` and sends
/// a configuration change notification.
///
/// 4.1.4.5.1: the configuration bit is set in `ISR status`. It goes to
/// `config_msix_vector`, whichever it is (4.1.5.4), and to none for
/// `NO_VECTOR` (4.1.5.4.1).
pub fn needs_reset_notifies_the_configuration_vector<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.ready(8);
    let last = d.msix.vectors - 1;
    d.set_common(CONFIG_MSIX_VECTOR, u64::from(last));
    dev.break_ring(&mut d);
    assert_eq!(d.status(), LIVE | VIRTIO_CONFIG_S_NEEDS_RESET);
    assert_eq!(d.isr() & ISR_CONFIG, ISR_CONFIG);
    assert_eq!(d.dev.take_msis(), [last]);

    d.restart();
    dev.assert_nop(&mut d);
    d.set_common(CONFIG_MSIX_VECTOR, u64::from(NO_VECTOR));
    d.dev.take_msis();
    dev.break_ring(&mut d);
    assert_ne!(d.status() & VIRTIO_CONFIG_S_NEEDS_RESET, 0);
    assert_eq!(d.dev.take_msis(), NONE, "NO_VECTOR");
}

/// 2.1.2: the device uses no buffer and sends no notification before
/// `DRIVER_OK`, even when notified.
pub fn nothing_before_driver_ok<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.driver();
    dev.up_to_driver_ok(&mut d);
    let (head, len) = dev.add_nop(&mut d);
    d.kick(q);
    assert_eq!(d.take_used(q), None);
    assert_eq!(d.dev.take_msis(), NONE);
    let status = d.status();
    d.set_status(status | VIRTIO_CONFIG_S_DRIVER_OK);
    d.kick(q);
    assert_eq!(d.take_used(q), Some((u32::from(head), len)));
}

/// 2.6, 4.1.4.3: a queue the driver did not enable is never used.
pub fn a_disabled_queue_is_never_used<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.driver();
    d.set_status(ACK_DRIVER);
    assert!(d.negotiate(dev.features));
    d.features = dev.features;
    let vq = d.vqs[usize::from(q)];
    d.set_common(QUEUE_SELECT, u64::from(q));
    d.set_common(QUEUE_MSIX_VECTOR, 0);
    d.set_common(QUEUE_DESC, iova(vq.desc));
    d.set_common(QUEUE_DRIVER, iova(vq.avail));
    d.set_common(QUEUE_DEVICE, iova(vq.used));
    d.set_status(LIVE);
    dev.add_nop(&mut d);
    d.kick(q);
    assert_eq!(d.take_used(q), None);
    assert_eq!(d.dev.take_msis(), NONE);
    assert_eq!(d.status(), LIVE);
}

/// 2.7.10.2: notifications with nothing new are harmless, on any queue.
pub fn spurious_notifications_are_harmless<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.ready(8);
    for _ in 0..2 {
        for q in 0..dev.queues() {
            d.kick(q);
            assert_eq!(d.take_used(q), None, "queue {q}");
        }
    }
    assert_eq!(d.status(), LIVE);
    assert_eq!(d.dev.take_msis(), NONE);
    dev.assert_nop(&mut d);
}

/// 2.4.1 and 4.1.4.3.1: after a reset, `device_status` reads 0, no queue
/// is enabled and no event has a vector; 4.1.4.3: each queue offers its
/// largest size again.
pub fn reset_restores_the_defaults<F: Function>(dev: &Virtio<F>) {
    let mut d = dev.ready(8);
    dev.assert_nop(&mut d);
    d.reset();
    assert_eq!(d.common(CONFIG_MSIX_VECTOR), u64::from(NO_VECTOR));
    for q in 0..dev.queues() {
        d.set_common(QUEUE_SELECT, u64::from(q));
        assert_eq!(d.common(QUEUE_SIZE), u64::from(dev.sizes[usize::from(q)]));
        assert_eq!(d.common(QUEUE_MSIX_VECTOR), u64::from(NO_VECTOR));
        assert_eq!(d.common(QUEUE_ENABLE), 0);
    }
    d.restart();
    dev.assert_nop(&mut d);
}

/// 2.4.1: once reset, the device touches no queue and sends no
/// notification until the driver starts it again, even for chains the
/// driver made available before or after.
pub fn nothing_after_reset<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.ready(8);
    dev.assert_nop(&mut d);
    dev.add_nop(&mut d);
    let vq = d.vqs[usize::from(q)];
    d.dev.take_msis();
    d.reset();
    let used = d.mem(vq.used, PAGE as usize);
    dev.add_nop(&mut d);
    d.kick(q);
    d.set_status(ACK_DRIVER);
    assert!(d.negotiate(dev.features));
    d.kick(q);
    assert_eq!(d.mem(vq.used, PAGE as usize), used, "the old used ring");
    assert_eq!(d.dev.take_msis(), NONE);
    d.restart();
    dev.assert_nop(&mut d);
}

/// 2.1.2: a device that sets `DEVICE_NEEDS_RESET` keeps it until reset,
/// using no buffer meanwhile, and works again once reset.
pub fn needs_reset_lasts_until_reset<F: Function>(dev: &Virtio<F>) {
    let q = dev.nop_queue;
    let mut d = dev.ready(8);
    dev.break_ring(&mut d);
    d.dev.take_msis();
    for _ in 0..2 {
        dev.add_nop(&mut d);
        d.kick(q);
        assert_ne!(d.status() & VIRTIO_CONFIG_S_NEEDS_RESET, 0);
        assert_eq!(d.take_used(q), None);
    }
    d.restart();
    dev.assert_nop(&mut d);
}

/// The transport tests for the device `$virtio` describes.
#[macro_export]
macro_rules! virtio_transport_tests {
    ($virtio:expr) => {
        mod virtio_transport {
            use super::*;

            $crate::tests!(transport, &$virtio;
                pci_identity,
                structure_capabilities,
                pci_configuration_access,
                common_configuration_out_of_reset,
                queues_past_the_last_are_unavailable,
                queue_registers_hold_what_the_driver_writes,
                offered_features_are_defined_and_complete,
                features_ok_for_every_valid_subset,
                status_holds_what_the_driver_sets,
                only_a_reset_undoes_a_step,
                device_configuration_is_readable_before_features_ok,
                events_map_to_any_vector,
                used_buffer_notifications_take_the_queue_vector,
                a_masked_vector_holds_its_message,
                nothing_without_bus_master,
                isr_status_without_msix,
                needs_reset_notifies_the_configuration_vector,
                nothing_before_driver_ok,
                a_disabled_queue_is_never_used,
                spurious_notifications_are_harmless,
                reset_restores_the_defaults,
                nothing_after_reset,
                needs_reset_lasts_until_reset,
            );
        }
    };
}
