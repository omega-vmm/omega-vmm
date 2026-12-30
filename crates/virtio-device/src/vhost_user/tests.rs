use super::backend::{F_PROTOCOL_FEATURES, PATIENCE, PROTOCOL_F_MQ, PROTOCOL_F_REPLY_ACK, Request};
use super::mock::{FILL, GOOD, Mock, Odd, Script, alias};
use super::{VhostUser, VhostUserConfig};
use crate::device::COMMON_FEATURES as COMMON;
use crate::tests::Bench;
use pci_spec::{CMD_BUS_MASTER, CMD_MEM, COMMAND};
use pci_testing::{Function, HOST, HOST_SIZE, NOWHERE, iova};
use std::io;
use std::ops::Range;
use std::path::Path;
use std::time::{Duration, Instant};
use virtio_bindings::virtio_config::{
    VIRTIO_CONFIG_S_NEEDS_RESET, VIRTIO_F_ACCESS_PLATFORM, VIRTIO_F_VERSION_1,
};
use virtio_bindings::virtio_ids::VIRTIO_ID_RNG;
use virtio_bindings::virtio_ring::{VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC};
use virtio_spec::features::bit;
use virtio_spec::platform::REQUIRED;
use virtio_testing::{Driver, Virtio};
use vm_memory::GuestMemoryMmap;

pub(crate) const RAM: Range<u64> = HOST..HOST + HOST_SIZE;

/// A device and its backend, which settle together.
#[derive(Debug)]
pub(crate) struct Served {
    bench: Bench,
    pub(crate) mock: Mock,
}

impl Served {
    fn new(script: Script) -> Self {
        Self::with(script, connect)
    }

    /// The device is what `connect` makes of the backend's socket and the RAM.
    pub(crate) fn with(
        script: Script,
        connect: impl FnOnce(&Path, &GuestMemoryMmap) -> io::Result<VhostUser>,
    ) -> Self {
        let mock = Mock::new(script);
        let mem = guest_ram::shared(&[RAM]).unwrap();
        // The driver gives addresses at which the device finds its RAM.
        let ram = alias(&mem, iova(HOST));
        let dev = connect(&mock.path, &ram).unwrap();
        Self {
            bench: Bench::with_ram(Box::new(dev), &ram, mem),
            mock,
        }
    }

    fn settle(&self) {
        self.bench.dev.settle();
        self.mock.settle();
        self.bench.dev.settle();
    }
}

fn connect(path: &Path, ram: &GuestMemoryMmap) -> io::Result<VhostUser> {
    let config = VhostUserConfig {
        name: "test".into(),
        device_type: VIRTIO_ID_RNG,
        class_code: 0xff_0000,
        features: 0,
        queue_sizes: vec![256; 2],
        space: Vec::new(),
    };
    VhostUser::connect(path, config, ram)
}

impl Function for Served {
    fn cfg_read(&mut self, reg: u16) -> u32 {
        self.bench.cfg_read(reg)
    }

    fn cfg_write(&mut self, reg: u16, be: u8, data: u32) {
        self.bench.cfg_write(reg, be, data);
        self.settle();
    }

    fn mem_read(&mut self, addr: u64, be: u8) -> u32 {
        self.bench.mem_read(addr, be)
    }

    fn mem_write(&mut self, addr: u64, be: u8, data: u32) {
        self.bench.mem_write(addr, be, data);
        self.settle();
    }

    fn ram_read(&mut self, addr: u64, data: &mut [u8]) {
        self.bench.ram_read(addr, data);
    }

    fn ram_write(&mut self, addr: u64, data: &[u8]) {
        self.bench.ram_write(addr, data);
    }

    fn take_msis(&mut self) -> Vec<u32> {
        self.bench.take_msis()
    }
}

const VIRTIO: Virtio<Served> = Virtio {
    new: || Served::new(GOOD),
    id: VIRTIO_ID_RNG as u16,
    features: COMMON,
    sizes: &[256; 2],
    nop_queue: 1,
    nop: |d| (vec![d.buffer(8, true)], 8),
    drain: |_| (),
};

/// One that does not say how requests went, and has no ring features.
const PLAIN: Virtio<Served> = Virtio {
    new: || {
        Served::new(Script {
            features: bit(VIRTIO_F_VERSION_1) | F_PROTOCOL_FEATURES,
            protocol: PROTOCOL_F_MQ,
            ..GOOD
        })
    },
    features: REQUIRED,
    ..VIRTIO
};

/// All but what a broken ring does: the backend finds it, and has no way to
/// say so.
macro_rules! conformance {
    ($module:ident, $virtio:expr) => {
        mod $module {
            use super::*;

            virtio_testing::virtio_platform_tests!($virtio);

            virtio_testing::tests!(transport, &$virtio;
                pci_identity,
                structure_capabilities,
                pci_configuration_access,
                common_configuration_out_of_reset,
                queues_past_the_last_are_unavailable,
                queue_registers_hold_what_the_driver_writes,
                offered_features_are_defined_and_complete,
                features_ok_for_every_valid_subset,
                status_holds_what_the_driver_sets,
                device_configuration_is_readable_before_features_ok,
                events_map_to_any_vector,
                used_buffer_notifications_take_the_queue_vector,
                a_masked_vector_holds_its_message,
                nothing_without_bus_master,
                nothing_before_driver_ok,
                a_disabled_queue_is_never_used,
                spurious_notifications_are_harmless,
                reset_restores_the_defaults,
                nothing_after_reset,
            );

            virtio_testing::tests!(ring, &$virtio;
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
            );
        }
    };
}

conformance!(conformance, VIRTIO);
conformance!(conformance_of_a_plain_backend, PLAIN);

fn needs_reset(d: &mut Driver<Served>) -> bool {
    d.status() & VIRTIO_CONFIG_S_NEEDS_RESET != 0
}

fn wait_for(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "it never happens");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Whether the backend is gone, as the driver hears, for good.
fn assert_gone(d: &mut Driver<Served>) {
    wait_for(|| needs_reset(d));
    d.reset();
    assert!(!needs_reset(d));
    d.restart();
    assert!(needs_reset(d));
}

fn ready(script: Script) -> Driver<Served> {
    Driver::ready(Served::new(script), REQUIRED)
}

fn odd(at: Request, odd: Odd) -> Script {
    Script {
        odd: Some((at, odd)),
        ..GOOD
    }
}

#[test]
fn buffers_are_filled_until_reset() {
    let mut d = ready(GOOD);
    assert_eq!(d.dev.mock.running(), 2);
    let buf = d.buffer(100, true);
    assert_eq!(d.run(1, &[buf]), 100);
    assert_eq!(d.mem(buf.addr, 100), [FILL; 100]);
    d.reset();
    assert_eq!(d.dev.mock.running(), 0, "stopped before the reset is done");
    d.restart();
    assert_eq!(d.run(1, &[buf]), 100);
}

/// `ACCESS_PLATFORM` is between the driver and the VMM, even if the backend
/// offers it.
#[test]
fn the_backend_hears_of_no_platform_feature() {
    for more in [0, bit(VIRTIO_F_ACCESS_PLATFORM)] {
        let features = GOOD.features | more;
        let mut d = Driver::ready(Served::new(Script { features, ..GOOD }), COMMON);
        let accepted = d.dev.mock.state.lock().unwrap().features;
        assert_eq!(
            accepted,
            COMMON & !bit(VIRTIO_F_ACCESS_PLATFORM) | F_PROTOCOL_FEATURES
        );
        assert!(!needs_reset(&mut d));
    }
}

#[test]
fn only_what_the_backend_has_is_offered() {
    for lacking in [VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC] {
        let features = GOOD.features & !bit(lacking) | 1 << 50;
        let served = Served::new(Script { features, ..GOOD });
        assert_eq!(
            Driver::new(served).device_features(),
            COMMON & !bit(lacking)
        );
    }
}

/// The queues stop while the device is no bus master, and go on from where
/// they were.
#[test]
fn queues_pause_and_go_on() {
    let mut d = ready(GOOD);
    let buf = d.buffer(8, true);
    for _ in 0..5 {
        d.run(1, &[buf]);
    }
    for _ in 0..2 {
        d.dev.cfg_write(COMMAND, 0x3, CMD_MEM);
        assert_eq!(d.dev.mock.running(), 0);
        for _ in 0..3 {
            d.add(1, &[buf]);
        }
        d.kick(1);
        assert_eq!(d.take_used(1), None);
        d.dev.cfg_write(COMMAND, 0x3, CMD_MEM | CMD_BUS_MASTER);
        assert_eq!(d.dev.mock.running(), 2);
        assert_eq!(d.drain(1).len(), 3);
    }
    assert!(!needs_reset(&mut d));
}

/// A backend that stops between using a chain and signalling so may forget
/// to.
#[test]
fn no_interrupt_is_lost_to_a_pause() {
    let mut d = ready(GOOD);
    d.dev.mock.state.lock().unwrap().mute = true;
    let buf = d.buffer(8, true);
    d.run(1, &[buf]);
    assert!(d.dev.take_msis().is_empty());
    for msis in [&[2][..], &[]] {
        d.dev.cfg_write(COMMAND, 0x3, CMD_MEM);
        assert!(d.dev.take_msis().is_empty());
        d.dev.cfg_write(COMMAND, 0x3, CMD_MEM | CMD_BUS_MASTER);
        assert_eq!(d.dev.take_msis(), msis);
    }
}

/// It starts them only once it is a bus master.
#[test]
fn a_device_that_is_no_bus_master_does_not_start() {
    let mut d = Driver::new(Served::new(GOOD));
    d.dev.cfg_write(COMMAND, 0x3, CMD_MEM);
    d.start(REQUIRED);
    assert_eq!(d.dev.mock.running(), 0);
    d.dev.cfg_write(COMMAND, 0x3, CMD_MEM | CMD_BUS_MASTER);
    assert_eq!(d.dev.mock.running(), 2);
}

#[test]
fn a_ring_out_of_memory_needs_a_reset() {
    let mut d = Driver::new(Served::new(GOOD));
    let good = d.vqs[1];
    d.vqs[1].used = NOWHERE;
    d.start(REQUIRED);
    assert!(needs_reset(&mut d));
    assert_eq!(d.dev.mock.running(), 0);
    // It is the driver that was wrong.
    d.reset();
    d.vqs[1] = good;
    d.start(REQUIRED);
    let buf = d.buffer(8, true);
    assert_eq!(d.run(1, &[buf]), 8);
}

#[test]
fn a_backend_that_dies_is_gone() {
    let mut d = ready(GOOD);
    d.dev.mock.kill();
    assert_gone(&mut d);
}

#[test]
fn a_backend_that_speaks_unasked_is_gone() {
    let mut d = ready(GOOD);
    d.dev.mock.say(&[1, 5, 0]);
    assert_gone(&mut d);
}

#[test]
fn a_backend_that_does_not_start_is_gone() {
    for script in [
        odd(Request::SetMemTable, Odd::Refuse),
        odd(Request::SetMemTable, Odd::HangUp),
        odd(Request::SetFeatures, Odd::Refuse),
        odd(Request::SetVringKick, Odd::HangUp),
        odd(Request::SetVringEnable, Odd::Refuse),
        // To another request, of another version, no reply, and too long.
        odd(Request::SetVringNum, Odd::Reply(&[9, 5, 8, 0, 0])),
        odd(Request::SetVringNum, Odd::Reply(&[8, 6, 8, 0, 0])),
        odd(Request::SetVringNum, Odd::Reply(&[8, 1, 8, 0, 0])),
        odd(Request::SetVringNum, Odd::Reply(&[8, 5, !0, 0, 0])),
    ] {
        assert_gone(&mut ready(script));
    }
}

/// The reset is done all the same, in time.
#[test]
fn a_backend_that_does_not_stop_is_gone() {
    for script in [
        odd(Request::GetVringBase, Odd::Silence),
        odd(Request::GetVringBase, Odd::HangUp),
        odd(Request::GetVringBase, Odd::Trickle),
        // Of another queue, and past any index.
        odd(Request::GetVringBase, Odd::Reply(&[11, 5, 8, 7, 0])),
        odd(Request::GetVringBase, Odd::Reply(&[11, 5, 8, 0, 0x1_0000])),
    ] {
        let mut d = ready(script);
        let began = Instant::now();
        d.reset();
        assert!(began.elapsed() < PATIENCE + Duration::from_secs(2));
        d.restart();
        assert_gone(&mut d);

        let mut d = ready(script);
        d.dev.cfg_write(COMMAND, 0x3, CMD_MEM);
        assert!(needs_reset(&mut d), "as it pauses");
    }
}

/// What `script` is refused for.
fn refused(script: Script) -> String {
    let mock = Mock::new(script);
    let ram = guest_ram::shared(&[RAM]).unwrap();
    let began = Instant::now();
    let refused = connect(&mock.path, &ram).unwrap_err();
    assert!(began.elapsed() < PATIENCE + Duration::from_secs(2));
    refused.to_string()
}

#[test]
fn backends_that_will_not_do_are_refused() {
    let without = |feature: u64| Script {
        features: GOOD.features & !feature,
        ..GOOD
    };
    let few = |queues, protocol| Script {
        protocol,
        queues,
        ..GOOD
    };
    let features = Request::GetFeatures;
    for (script, why) in [
        (without(bit(VIRTIO_F_VERSION_1)), "lacks VIRTIO_F_VERSION_1"),
        (without(F_PROTOCOL_FEATURES), "F_PROTOCOL_FEATURES"),
        (few(1, GOOD.protocol), "1 queues, and the device needs 2"),
        (few(2, PROTOCOL_F_REPLY_ACK), "1 queues"),
        (odd(Request::SetOwner, Odd::Refuse), "refused SetOwner"),
        (odd(features, Odd::HangUp), "hung up"),
        (odd(features, Odd::Silence), "does not answer GetFeatures"),
        (odd(features, Odd::Trickle), "does not answer GetFeatures"),
        (odd(features, Odd::Reply(&[2, 5, 8, 0, 0])), "no reply to"),
        (odd(features, Odd::Reply(&[1, 5, 4, 0])), "no reply to"),
    ] {
        let said = refused(script);
        assert!(said.contains(why), "{said}");
    }
}

#[test]
fn nobody_there_is_not_waited_for_long() {
    let ram = guest_ram::shared(&[RAM]).unwrap();
    let path = std::env::temp_dir().join(format!("nobody-{}", std::process::id()));
    let refused = connect(&path, &ram).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::NotFound);
    assert!(refused.to_string().contains("nobody"), "{refused}");
}

#[test]
fn the_backend_needs_shared_memory() {
    let ram = guest_ram::private(&[RAM]).unwrap();
    let refused = connect(Path::new("/nonexistent"), &ram).unwrap_err();
    assert!(refused.to_string().contains("shared guest memory"));
}

/// Unplugged while it runs.
#[test]
fn a_device_that_drops_stops_its_queues() {
    let d = ready(GOOD);
    let mock = d.dev.mock.clone();
    drop(d);
    assert_eq!(mock.running(), 0);
    let requests = &mock.state.lock().unwrap().requests;
    assert_eq!(requests[requests.len() - 2..], [Request::GetVringBase; 2]);
}
