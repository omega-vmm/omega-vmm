use super::*;
use pci::dma::{self, Memory};
use pci_testing::{HOST, HOST_SIZE};
use std::collections::BTreeSet;
use vm_memory::{Bytes, GuestAddress};

const BLOCK: u64 = 2 << 20;
const START: u64 = 1 << 32;
const BLOCKS: u64 = 8;

/// The address of block `n`.
const fn at(n: u64) -> u64 {
    START + n * BLOCK
}

/// The blocks that vCPUs reach, with the order that each comes and goes in.
#[derive(Debug)]
struct Vcpus {
    mapped: Mutex<BTreeSet<u64>>,
    /// Which block fails to be mapped, or to be unmapped.
    fails: Mutex<Option<u64>>,
    /// What a device reaches.
    device: Memory,
}

impl Vcpus {
    fn check(&self, gpa: u64) -> io::Result<()> {
        let failed = *self.fails.lock().unwrap() == Some(gpa);
        if failed {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        Ok(())
    }
}

impl HotplugBlocks for Vcpus {
    fn map(&self, gpa: u64) -> io::Result<()> {
        self.check(gpa)?;
        assert!(reaches(&self.device, gpa), "after the devices");
        self.mapped.lock().unwrap().insert(gpa);
        Ok(())
    }

    fn unmap(&self, gpa: u64) -> io::Result<()> {
        self.check(gpa)?;
        assert!(!reaches(&self.device, gpa), "before the devices");
        self.mapped.lock().unwrap().remove(&gpa);
        Ok(())
    }
}

fn reaches(mem: &Memory, at: u64) -> bool {
    mem.read_obj::<u8>(GuestAddress(at)).is_ok()
}

fn setup() -> (Arc<HotplugMemory>, Arc<Vcpus>) {
    let region = START..at(BLOCKS);
    let all = guest_ram::private(&[HOST..HOST + HOST_SIZE, region.clone()]).unwrap();
    let ram = Ram::with_hotplug(all, region.clone(), BLOCK);
    let vcpus = Arc::new(Vcpus {
        mapped: Mutex::default(),
        fails: Mutex::default(),
        device: dma::memory(&ram),
    });
    let blocks = Arc::<Vcpus>::clone(&vcpus);
    let memory = HotplugMemory::new(ram, region, BLOCK, blocks, 3);
    (Arc::new(memory), vcpus)
}

fn request(kind: u16, addr: u64, blocks: u16) -> [u8; REQ_LEN] {
    let mut req = [0; REQ_LEN];
    req[..2].copy_from_slice(&kind.to_le_bytes());
    req[REQ_ADDR..REQ_ADDR + 8].copy_from_slice(&addr.to_le_bytes());
    req[REQ_NB_BLOCKS..REQ_NB_BLOCKS + 2].copy_from_slice(&blocks.to_le_bytes());
    req
}

/// What a request for `blocks` from block `n` on gets.
fn ask(m: &HotplugMemory, kind: u16, n: u64, blocks: u16) -> u16 {
    answer(m, &request(kind, at(n), blocks)).0
}

fn answer(m: &HotplugMemory, req: &[u8]) -> (u16, u16) {
    let resp = m.answer(req);
    let u16_at = |at: usize| u16::from_le_bytes([resp[at], resp[at + 1]]);
    (u16_at(0), u16_at(RESP_STATE))
}

fn mapped(vcpus: &Vcpus) -> Vec<u64> {
    let mapped = vcpus.mapped.lock().unwrap();
    mapped.iter().map(|gpa| (gpa - START) / BLOCK).collect()
}

#[test]
fn memory_comes_and_goes_as_requested() {
    let (m, vcpus) = setup();
    assert_eq!(ask(&m, REQ_PLUG, 0, 1), RESP_NACK, "none requested");
    m.request(4 * BLOCK).unwrap();
    assert_eq!(ask(&m, REQ_PLUG, 1, 3), RESP_ACK);
    assert_eq!(ask(&m, REQ_PLUG, 4, 2), RESP_NACK, "too much");
    assert_eq!((m.plugged(), mapped(&vcpus)), (3 * BLOCK, vec![1, 2, 3]));
    let state = |n, blocks| answer(&m, &request(REQ_STATE, at(n), blocks));
    assert_eq!(state(1, 3), (RESP_ACK, STATE_PLUGGED));
    assert_eq!(state(4, 4), (RESP_ACK, STATE_UNPLUGGED));
    assert_eq!(state(0, 2), (RESP_ACK, STATE_MIXED));

    // What is there stays until the driver takes it out.
    m.request(BLOCK).unwrap();
    assert_eq!((m.requested(), m.plugged()), (BLOCK, 3 * BLOCK));
    let device = &vcpus.device;
    device.write_obj(7_u32, GuestAddress(at(2))).unwrap();
    assert_eq!(ask(&m, REQ_UNPLUG, 2, 2), RESP_ACK);
    assert_eq!((m.plugged(), mapped(&vcpus)), (BLOCK, vec![1]));
    assert!(reaches(device, at(1)) && !reaches(device, at(2)));

    // It comes back as new memory.
    m.request(2 * BLOCK).unwrap();
    assert_eq!(ask(&m, REQ_PLUG, 2, 1), RESP_ACK);
    assert_eq!(device.read_obj::<u32>(GuestAddress(at(2))).unwrap(), 0);

    assert_eq!(answer(&m, &request(REQ_UNPLUG_ALL, 0, 0)), (RESP_ACK, 0));
    assert_eq!((m.plugged(), mapped(&vcpus)), (0, vec![]));
    assert_eq!(m.requested(), 2 * BLOCK);
}

#[test]
fn requests_that_make_no_sense_change_nothing() {
    let (m, vcpus) = setup();
    m.request(BLOCKS * BLOCK).unwrap();
    assert_eq!(ask(&m, REQ_PLUG, 2, 2), RESP_ACK);
    for kind in [REQ_PLUG, REQ_UNPLUG, REQ_STATE] {
        for (addr, blocks) in [
            (at(2), 0),
            (at(2) + 0x1000, 1),
            (at(2) - 1, 1),
            (0, 1),
            (START - BLOCK, 2),
            (at(BLOCKS), 1),
            (at(BLOCKS - 1), 2),
            (START, u16::MAX),
            (!0 << 21, 1),
            (!0 << 21, u16::MAX),
        ] {
            let got = answer(&m, &request(kind, addr, blocks));
            assert_eq!(got, (RESP_ERROR, 0), "{kind} {addr:#x} {blocks}");
        }
    }
    assert_eq!(ask(&m, REQ_PLUG, 1, 2), RESP_ERROR, "one is already");
    assert_eq!(ask(&m, REQ_UNPLUG, 3, 2), RESP_ERROR, "one is not");
    assert_eq!(ask(&m, 4, 2, 1), RESP_ERROR, "no such request");
    assert_eq!(
        answer(&m, &request(REQ_UNPLUG_ALL, 0, 0)[..23]).0,
        RESP_ERROR
    );
    assert_eq!((m.plugged(), mapped(&vcpus)), (2 * BLOCK, vec![2, 3]));
    assert!(m.request(BLOCK / 2).is_err());
    assert!(m.request((BLOCKS + 1) * BLOCK).is_err());
}

/// The driver is to try again, not to give up.
#[test]
fn what_the_host_cannot_do_changes_nothing() {
    let (m, vcpus) = setup();
    m.request(4 * BLOCK).unwrap();
    let fail = |n: Option<u64>| *vcpus.fails.lock().unwrap() = n.map(at);
    fail(Some(2));
    assert_eq!(ask(&m, REQ_PLUG, 1, 3), RESP_BUSY);
    assert_eq!((m.plugged(), mapped(&vcpus)), (0, vec![]));
    assert!(!reaches(&vcpus.device, at(1)));
    fail(None);
    assert_eq!(ask(&m, REQ_PLUG, 1, 3), RESP_ACK);
    let last = GuestAddress(at(3));
    vcpus.device.write_obj(7_u32, last).unwrap();
    fail(Some(2));
    for (kind, n, blocks) in [(REQ_UNPLUG, 1, 3), (REQ_UNPLUG_ALL, 0, 0)] {
        assert_eq!(ask(&m, kind, n, blocks), RESP_BUSY);
        assert_eq!((m.plugged(), mapped(&vcpus)), (3 * BLOCK, vec![1, 2, 3]));
    }
    assert_eq!(vcpus.device.read_obj::<u32>(last).unwrap(), 7, "as it was");
    fail(None);
    assert_eq!(ask(&m, REQ_UNPLUG_ALL, 0, 0), RESP_ACK);
}

mod driver {
    use super::*;
    use crate::device::COMMON_FEATURES;
    use crate::tests::{Bench, mapping};
    use pci_testing::Function;
    use virtio_bindings::virtio_config::VIRTIO_CONFIG_S_NEEDS_RESET;
    use virtio_spec::platform::REQUIRED;
    use virtio_spec::transport::ISR_CONFIG;
    use virtio_spec::transport::common::{CONFIG_GENERATION, CONFIG_MSIX_VECTOR};
    use virtio_testing::{Buf, Driver};

    const INACCESSIBLE: u64 = REQUIRED | bit(F_UNPLUGGED_INACCESSIBLE);

    fn ready(features: u64) -> (Driver<Bench>, Arc<HotplugMemory>) {
        let (memory, _) = setup();
        let bench = Bench::new(Box::new(Mem::new(Arc::clone(&memory))));
        (Driver::ready(bench, features), memory)
    }

    /// Its answer has nowhere to go, but the memory is gone, with nothing
    /// waiting for itself.
    #[test]
    fn a_request_may_be_in_the_memory_that_it_unplugs() {
        let (m, _) = setup();
        m.request(BLOCK).unwrap();
        assert_eq!(ask(&m, REQ_PLUG, 0, 1), RESP_ACK);
        let (dev, ram) = (Box::new(Mem::new(Arc::clone(&m))), m.ram.clone());
        let bench = Bench::with_ram(dev, ram, m.ram.all().clone());
        let mapped = [mapping(HOST, HOST_SIZE, HOST), mapping(START, BLOCK, START)];
        bench.requester().set(mapped);
        let mut d = Driver::ready(bench, INACCESSIBLE);
        let buf = |addr, len: usize, write| Buf {
            addr,
            len: len as u32,
            write,
        };
        d.set_mem(START, &request(REQ_UNPLUG, START, 1));
        d.add(
            0,
            &[
                buf(START, REQ_LEN, false),
                buf(at(0) + 0x1000, RESP_LEN, true),
            ],
        );
        d.kick(0);
        assert_ne!(d.status() & VIRTIO_CONFIG_S_NEEDS_RESET, 0);
        assert_eq!(m.plugged(), 0);
    }

    fn run(d: &mut Driver<Bench>, req: &[u8]) -> Vec<u8> {
        let (req, resp) = (d.data(req, 0), d.buffer(RESP_LEN, true));
        assert_eq!(d.run(0, &[req, resp]), RESP_LEN as u32);
        d.mem(resp.addr, RESP_LEN)
    }

    #[test]
    fn requests_through_the_queue() {
        let (mut d, m) = ready(INACCESSIBLE);
        assert_eq!(d.device_features(), COMMON_FEATURES | FEATURES);
        m.request(2 * BLOCK).unwrap();
        let config: [u64; config::LEN / 8] = std::array::from_fn(|i| d.device_cfg(8 * i as u64, 8));
        let len = BLOCKS * BLOCK;
        assert_eq!(config, [BLOCK, 3, START, len, len, 0, 2 * BLOCK]);
        assert_eq!(run(&mut d, &request(REQ_PLUG, START, 2)), [0; RESP_LEN]);
        assert_eq!(d.device_cfg(config::PLUGGED_SIZE as u64, 8), 2 * BLOCK);
        assert_eq!(run(&mut d, &[0; 3])[0], RESP_ERROR as u8);

        let req = d.data(&request(REQ_UNPLUG, START, 1), 0);
        let short = d.buffer(RESP_LEN - 1, true);
        assert_eq!(d.run(0, &[req, short]), 0, "nor is it done");
        assert_eq!(m.plugged(), 2 * BLOCK);
        d.reset();
        assert_eq!(m.plugged(), 2 * BLOCK, "the guest uses it yet");
    }

    #[test]
    fn a_request_of_the_vmms_is_a_change_of_the_configuration() {
        let (mut d, m) = ready(INACCESSIBLE);
        d.set_common(CONFIG_MSIX_VECTOR, 0);
        d.dev.take_msis();
        let before = d.common(CONFIG_GENERATION);
        m.request(BLOCK).unwrap();
        assert_eq!(d.dev.take_msis().len(), 1);
        assert_eq!(d.isr() & ISR_CONFIG, ISR_CONFIG);
        assert_ne!(d.common(CONFIG_GENERATION), before);
        m.request(BLOCK).unwrap();
        assert_eq!(d.dev.take_msis().len(), 1, "to try again");
        d.reset();
        m.request(0).unwrap();
        assert_eq!(d.dev.take_msis().len(), 0, "no driver");
    }

    #[test]
    fn a_driver_must_leave_alone_what_is_not_plugged_in() {
        let (mut d, _) = ready(REQUIRED);
        assert_ne!(d.status() & VIRTIO_CONFIG_S_NEEDS_RESET, 0);
    }
}
