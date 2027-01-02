use super::bridge::Bridge;
use super::port::{Port, State};
use super::root::RootComplex;
use super::switch::Switch;
use super::{DOWNSTREAM_PORT, ErrorMessage, PciDevice, Peer, ROOT_PORT, UPSTREAM_PORT};
use metrics::Value;
use pci::config_space::{ConfigSpace, PciId, PortType};
use pci::dma::Requester;
use pci::recording_msi_sender;
use pci::{Access, Bdf, ConfigRequest};
use pci_spec::aer::Error;
use pci_spec::{self as spec, aer, pcie};
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const EP: PciId = PciId {
    vendor: 0x1234,
    device: 0xbeef,
    class: 0x0012_0000,
    revision: 1,
};

#[derive(Debug)]
struct Endpoint {
    cfg: ConfigSpace,
    ram: Vec<u8>,
    resets: Arc<Mutex<u32>>,
}

impl Endpoint {
    fn boxed() -> (Box<Self>, Arc<Mutex<u32>>) {
        let mut cfg = ConfigSpace::endpoint(EP, 0x1234, 0xbeef);
        cfg.pcie_cap(PortType::Integrated, 0, None);
        cfg.bar(spec::BAR0, 0x1000, 0);
        let resets = Arc::new(Mutex::new(0));
        let ep = Self {
            cfg,
            ram: vec![0; 0x1000],
            resets: Arc::clone(&resets),
        };
        (Box::new(ep), resets)
    }
}

impl PciDevice for Endpoint {
    fn config_request(&mut self, to: ConfigRequest, off: u16, access: Access<'_>) -> bool {
        let ours = matches!(to, ConfigRequest::Type0 { function: 0, .. });
        if ours {
            self.cfg.access(off, access);
        }
        ours
    }

    fn memory_request(&mut self, addr: u64, access: Access<'_>) -> bool {
        let Some(at) = self.cfg.decode(spec::BAR0, 0x1000, addr, access.size()) else {
            return false;
        };
        let ram = &mut self.ram[at as usize..][..access.size()];
        match access {
            Access::Read(data) => data.copy_from_slice(ram),
            Access::Write(data) => ram.copy_from_slice(data),
        }
        true
    }

    fn reset(&mut self) {
        *self.resets.lock().unwrap() += 1;
    }
}

const ECAM: Range<u64> = 0xe000_0000..0xf000_0000;

fn ecam(bdf: Bdf, reg: u16) -> u64 {
    ECAM.start | u64::from(bdf.bus) << 20 | u64::from(bdf.devfn) << 12 | u64::from(reg)
}

fn read(rc: &RootComplex, bdf: Bdf, reg: u16) -> u32 {
    let mut b = [0; 4];
    rc.mmio(ecam(bdf, reg), Access::Read(&mut b));
    u32::from_le_bytes(b)
}

fn write(rc: &RootComplex, bdf: Bdf, reg: u16, value: u32) {
    rc.mmio(ecam(bdf, reg), Access::Write(&value.to_le_bytes()));
}

/// Gives a bridge its buses and a 1 MiB memory window at `window`.
fn open_bridge(rc: &RootComplex, bdf: Bdf, secondary: u8, subordinate: u8, window: u32) {
    let buses = u32::from(subordinate) << 16 | u32::from(secondary) << 8 | u32::from(bdf.bus);
    write(rc, bdf, spec::BUS_NUMBERS, buses);
    write(rc, bdf, spec::MEM_WINDOW, window | window >> 16);
    write(rc, bdf, spec::COMMAND, spec::CMD_MEM);
}

fn ids(id: PciId) -> u32 {
    u32::from(id.device) << 16 | u32::from(id.vendor)
}

#[test]
fn routes_through_a_switch() {
    let (msi_sender, _) = recording_msi_sender();
    let mut sw = Switch::new("sw0", 2, 1, &msi_sender);
    let (ep, _) = Endpoint::boxed();
    sw.port_mut("sw0.1").unwrap().insert(ep, ());
    let mut rp = Port::root("rp0", 3, msi_sender, false);
    rp.insert(sw, ());
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change().add(0, rp).unwrap();

    let root = Bdf::new(0, 1, 0);
    assert_eq!(read(&rc, root, 0), ids(ROOT_PORT));
    assert_eq!(read(&rc, Bdf::new(1, 0, 0), 0), !0, "no buses assigned yet");

    open_bridge(&rc, root, 1, 4, 0xc000_0000);
    let up = Bdf::new(1, 0, 0);
    assert_eq!(read(&rc, up, 0), ids(UPSTREAM_PORT));
    assert_eq!(
        read(&rc, Bdf::new(1, 1, 0), 0),
        !0,
        "only device 0 is on a link"
    );
    open_bridge(&rc, up, 2, 4, 0xc000_0000);
    assert_eq!(read(&rc, Bdf::new(2, 0, 0), 0), ids(DOWNSTREAM_PORT));
    let down = Bdf::new(2, 1, 0);
    assert_eq!(read(&rc, down, 0), ids(DOWNSTREAM_PORT));
    assert_eq!(read(&rc, Bdf::new(2, 2, 0), 0), !0);
    open_bridge(&rc, down, 3, 3, 0xc000_0000);

    let ep = Bdf::new(3, 0, 0);
    assert_eq!(read(&rc, ep, 0), ids(EP));
    write(&rc, ep, spec::BAR0, 0xc000_0000);
    write(&rc, ep, spec::COMMAND, spec::CMD_MEM);
    rc.mmio(0xc000_0010, Access::Write(&[1, 2, 3, 4]));
    let mut b = [0; 4];
    rc.mmio(0xc000_0010, Access::Read(&mut b));
    assert_eq!(b, [1, 2, 3, 4]);

    write(&rc, Bdf::new(2, 1, 0), spec::COMMAND, 0);
    rc.mmio(0xc000_0010, Access::Read(&mut b));
    assert_eq!(b, [0xff; 4], "the port no longer forwards memory");
}

#[test]
fn firmware_numbers_buses_with_room_for_hot_plug() {
    let (msi_sender, _) = recording_msi_sender();
    let mut sw = Switch::new("sw0", 2, 1, &msi_sender);
    let (ep, _) = Endpoint::boxed();
    sw.port_mut("sw0.0").unwrap().insert(ep, ());
    let mut rp0 = Port::root("rp0", 3, msi_sender.clone(), false);
    rp0.insert(sw, ());
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change().add(0, rp0).unwrap();
    rc.change()
        .add(0, Port::root("rp1", 4, msi_sender, false))
        .unwrap();
    rc.change().number_buses().unwrap();

    let buses = |rc: &RootComplex, b: Bdf| read(rc, b, spec::BUS_NUMBERS) & 0xff_ffff;
    assert_eq!(buses(&rc, Bdf::new(0, 1, 0)), 0x22_01_00, "rp0: 1 to 34");
    assert_eq!(buses(&rc, Bdf::new(1, 0, 0)), 0x22_02_01, "sw0: 2 to 34");
    assert_eq!(buses(&rc, Bdf::new(2, 0, 0)), 0x12_03_02, "sw0.0: 3 to 18");
    assert_eq!(buses(&rc, Bdf::new(2, 1, 0)), 0x22_13_02, "sw0.1: 19 to 34");
    assert_eq!(buses(&rc, Bdf::new(0, 2, 0)), 0x32_23_00, "rp1: 35 to 50");
    assert_eq!(read(&rc, Bdf::new(3, 0, 0), 0), ids(EP));
}

#[test]
fn firmware_shares_memory_among_root_ports() {
    const GIB: u64 = 1 << 30;
    let rc: RootComplex = RootComplex::new(ECAM);
    for (numa, id) in [(0, "rp0"), (0, "rp1"), (1, "rp2")] {
        let port = Port::root(id, 1, recording_msi_sender().0, false);
        rc.change().add(numa, port).unwrap();
    }
    rc.change().number_buses().unwrap();
    // Node 0's is not aligned as its ports' windows are to be.
    let windows = [255 * GIB..512 * GIB, 512 * GIB..768 * GIB];
    rc.change().assign_memory(&windows);

    let window = |b: Bdf| {
        let low = read(&rc, b, spec::PREF_WINDOW);
        assert_eq!(low & 0x000f_000f, 0x0001_0001, "64-bit");
        let of = |high: u16, low: u32| u64::from(read(&rc, b, high)) << 32 | u64::from(low);
        of(spec::PREF_BASE_HI, (low & 0xfff0) << 16)
            ..of(spec::PREF_LIMIT_HI, low & 0xfff0_0000) + 0x10_0000
    };
    let ports = rc.hierarchy().ports();
    let of_ports: Vec<Range<u64>> = (ports.iter()).map(|p| window(p.address.unwrap())).collect();
    let expected = [
        256 * GIB..320 * GIB,
        320 * GIB..384 * GIB,
        512 * GIB..640 * GIB,
    ];
    assert_eq!(of_ports, expected);
}

#[test]
fn ari_forwarding_reaches_other_device_numbers() {
    let (msi_sender, _) = recording_msi_sender();
    let rc: RootComplex = RootComplex::new(ECAM);
    let mut rp = Port::root("rp0", 1, msi_sender, false);
    let (ep, _) = Endpoint::boxed();
    rp.insert(ep, ());
    rc.change().add(0, rp).unwrap();
    let root = Bdf::new(0, 1, 0);
    open_bridge(&rc, root, 1, 1, 0xc000_0000);
    let cap = read(&rc, root, spec::CAP_PTR) as u16;
    assert_ne!(
        read(&rc, root, cap + pcie::DEVCAP2) & pcie::ARI_FORWARDING,
        0
    );
    assert_eq!(read(&rc, Bdf::new(1, 0, 0), 0), ids(EP));
    assert_eq!(read(&rc, Bdf::new(1, 1, 0), 0), !0);
    write(&rc, root, cap + pcie::DEVCTL2, pcie::ARI_FORWARDING);
    // Forwarded now; the endpoint itself has no such function.
    assert_eq!(read(&rc, Bdf::new(1, 1, 0), 0), !0);
}

#[test]
fn the_os_sets_the_payload_size_of_a_port() {
    let mut port = Bridge::new(ROOT_PORT, PortType::RootPort, 1, None);
    let cap = port.cfg.u32(spec::CAP_PTR) as u16;
    assert_eq!(port.reg(pcie::DEVCAP) & 7, pcie::MPSS_512);
    assert_eq!(port.routing().max_payload, 128);
    // No more than it supports.
    for (field, bytes) in [(1, 256), (2, 512), (5, 512), (0, 128)] {
        let devctl = 0x2810_u32 | field << 5;
        port.access(cap + pcie::DEVCTL, Access::Write(&devctl.to_le_bytes()));
        assert_eq!(port.routing().max_payload, bytes, "{field}");
    }
}

#[test]
fn configuration_mechanism_1() {
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.pio(0xcf8, Access::Write(&(1_u32 << 31).to_le_bytes()));
    let mut b = [0; 2];
    rc.pio(0xcfe, Access::Read(&mut b));
    assert_eq!(u16::from_le_bytes(b), 0x0e00);
    rc.pio(0xcf8, Access::Write(&(1_u32 << 31 | 1 << 11).to_le_bytes()));
    let mut b = [0; 4];
    rc.pio(0xcfc, Access::Read(&mut b));
    assert_eq!(b, [0xff; 4]);
}

/// Data Link Layer State Changed Enable.
const SLOT_EVENTS: u32 = pcie::SLOT_ABP | pcie::SLOT_PDC | pcie::SLOT_HPIE | pcie::SLOT_DLLSCE;

#[test]
fn hot_plug_and_attention_button_eject() {
    let (msi_sender, msis) = recording_msi_sender();
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change()
        .add(0, Port::root("rp0", 7, msi_sender, false))
        .unwrap();
    let root = Bdf::new(0, 1, 0);
    open_bridge(&rc, root, 1, 1, 0xc000_0000);
    let pcie = read(&rc, root, spec::CAP_PTR) as u16;
    let msi = (read(&rc, root, pcie) >> 8 & 0xff) as u16;
    let slot = pcie + pcie::SLOTCTL;
    assert_eq!(read(&rc, root, pcie + pcie::SLOTCAP) >> 19, 7);
    assert_eq!(read(&rc, root, slot), pcie::SLOT_POWER_OFF, "empty and off");

    write(&rc, root, msi + 4, 0xfee0_0000);
    write(&rc, root, msi + 12, 0x31);
    write(&rc, root, msi, spec::msi::ENABLE);
    write(&rc, root, slot, pcie::SLOT_POWER_OFF | SLOT_EVENTS);

    let (ep, resets) = Endpoint::boxed();
    rc.change().port_mut("rp0").unwrap().plug(ep, ()).unwrap();
    assert_eq!(*msis.lock().unwrap(), [(0xfee0_0000, 0x31)]);
    let status = read(&rc, root, slot) >> 16;
    assert_eq!(
        status, 0x49,
        "presence detected and changed, button pressed"
    );
    assert_eq!(
        read(&rc, Bdf::new(1, 0, 0), 0),
        !0,
        "link down until powered"
    );

    write(
        &rc,
        root,
        slot,
        0x49 << 16 | pcie::SLOT_POWER_OFF | SLOT_EVENTS,
    );
    assert_eq!(read(&rc, root, slot) >> 16, 0x40);
    assert_eq!(*resets.lock().unwrap(), 0);
    write(&rc, root, slot, SLOT_EVENTS);
    assert_eq!(read(&rc, root, slot) >> 16, 0x140, "link state changed");
    assert_ne!(read(&rc, root, pcie + pcie::LINKCTL) & pcie::LINK_ACTIVE, 0);
    assert_eq!(*resets.lock().unwrap(), 1);
    assert_eq!(msis.lock().unwrap().len(), 2);
    assert_eq!(read(&rc, Bdf::new(1, 0, 0), 0), ids(EP));
    write(&rc, root, slot, 0x100 << 16 | SLOT_EVENTS);

    assert!(rc.change().port_mut("rp0").unwrap().unplug());
    assert_eq!(read(&rc, root, slot) >> 16, 0x41, "attention button");
    assert_eq!(msis.lock().unwrap().len(), 3);
    assert!(
        rc.change().port_mut("rp0").unwrap().unplug(),
        "pressed once only"
    );
    assert_eq!(msis.lock().unwrap().len(), 3);
    write(&rc, root, slot, 0x1 << 16 | SLOT_EVENTS);
    let state = |rc: &RootComplex| rc.change().port_mut("rp0").unwrap().status(None).state;
    assert_eq!(state(&rc), State::Ejecting);
    write(&rc, root, slot, pcie::SLOT_POWER_OFF | SLOT_EVENTS);
    assert_eq!(state(&rc), State::Empty);
    assert_eq!(read(&rc, root, slot) >> 16 & 0x48, 0x08, "absent, changed");
    assert!(
        rc.change()
            .port_mut("rp0")
            .unwrap()
            .plug(Endpoint::boxed().0, ())
            .is_ok(),
        "slot empty"
    );
}

/// As Linux does that has yet to find the port, and clears its events then.
#[test]
fn a_missed_attention_button_is_pressed_again() {
    let (msi_sender, _) = recording_msi_sender();
    let mut rp = Port::root("rp0", 1, msi_sender, false);
    rp.insert(Endpoint::boxed().0, ());
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change().add(0, rp).unwrap();
    let root = Bdf::new(0, 1, 0);
    let slot = read(&rc, root, spec::CAP_PTR) as u16 + pcie::SLOTCTL;
    let start = Instant::now();
    // Whether it is pressed, which the guest then clears.
    let pressed = |after| {
        let now = start + Duration::from_secs(after);
        assert!(rc.change().port_mut("rp0").unwrap().unplug_at(now));
        let value = read(&rc, root, slot);
        write(&rc, root, slot, value);
        value >> 16 & pcie::SLOT_ABP != 0
    };
    assert!(pressed(0));
    assert!(!pressed(4), "would take the first back");
    write(&rc, root, slot, pcie::SLOT_POWER_BLINK);
    assert!(!pressed(60), "the guest is at work");
    write(&rc, root, slot, 0);
    assert!(pressed(60));
    assert!(!pressed(64), "would take the second back");
    write(&rc, root, slot, pcie::SLOT_POWER_OFF);
    let state = rc.change().port_mut("rp0").unwrap().status(None).state;
    assert_eq!(state, State::Empty);
}

#[test]
fn secondary_bus_reset_resets_the_link() {
    let (msi_sender, _) = recording_msi_sender();
    let rc: RootComplex = RootComplex::new(ECAM);
    let mut rp = Port::root("rp0", 1, msi_sender, false);
    let (ep, resets) = Endpoint::boxed();
    rp.insert(ep, ());
    rc.change().add(0, rp).unwrap();
    let root = Bdf::new(0, 1, 0);
    write(&rc, root, spec::BRIDGE_CONTROL, spec::BRIDGE_SBR);
    write(&rc, root, spec::BRIDGE_CONTROL, 0);
    assert_eq!(*resets.lock().unwrap(), 1);
}

#[test]
fn unplugging_a_powered_off_slot_empties_it() {
    let (msi_sender, msis) = recording_msi_sender();
    let mut rp = Port::root("rp0", 1, msi_sender, false);
    rp.insert(Endpoint::boxed().0, ());
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change().add(0, rp).unwrap();
    let root = Bdf::new(0, 1, 0);
    let slot = read(&rc, root, spec::CAP_PTR) as u16 + pcie::SLOTCTL;
    write(&rc, root, slot, pcie::SLOT_POWER_OFF);
    let mut change = rc.change();
    let port = change.port_mut("rp0").unwrap();
    assert_eq!(port.status(None).state, State::Off);
    assert!(port.unplug());
    assert_eq!(port.status(None).state, State::Empty);
    assert!(!port.unplug());
    assert!(msis.lock().unwrap().is_empty(), "no button press");
}

#[test]
fn ports_report_where_they_are() {
    let (msi_sender, _) = recording_msi_sender();
    let mut sw = Switch::new("sw0", 2, 2, &msi_sender);
    sw.port_mut("sw0.0")
        .unwrap()
        .insert(Endpoint::boxed().0, ());
    let mut rp = Port::root("rp0", 1, msi_sender, false);
    rp.insert(sw, ());
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change().add(0, rp).unwrap();
    rc.change().number_buses().unwrap();
    let ports = rc.hierarchy().ports();
    let summary: Vec<_> = ports
        .iter()
        .map(|p| {
            (
                p.id.as_str(),
                p.address.map(|a| a.to_string()),
                p.slot,
                p.buses.clone(),
                p.state,
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("rp0", Some("00:01.0".into()), 1, Some(1..=34), State::On),
            ("sw0.0", Some("02:00.0".into()), 2, Some(3..=18), State::On),
            (
                "sw0.1",
                Some("02:01.0".into()),
                3,
                Some(19..=34),
                State::Empty
            ),
        ]
    );
}

#[test]
fn without_a_port_there_is_one_bus() {
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change().number_buses().unwrap();
    assert_eq!(rc.hierarchy().host_bridges(), [(0, 0..=0)]);
}

#[test]
fn a_second_host_bridge_numbers_its_buses_after_the_first() {
    let (msi_sender, _) = recording_msi_sender();
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change()
        .add(0, Port::root("rp0", 1, msi_sender.clone(), false))
        .unwrap();
    let mut rp1 = Port::root("rp1", 2, msi_sender, false);
    let (ep, _) = Endpoint::boxed();
    rp1.insert(ep, ());
    assert_eq!(rc.change().add(1, rp1).unwrap(), 0);
    rc.change().number_buses().unwrap();

    assert_eq!(
        rc.hierarchy().host_bridges(),
        [(0, 0..=16), (1, 17..=33)],
        "rp0 reserves 1 to 16, and rp1 18 to 33"
    );
    assert_eq!(read(&rc, Bdf::new(17, 0, 0), 0), ids(ROOT_PORT));
    assert_eq!(
        read(&rc, Bdf::new(17, 0, 0), spec::BUS_NUMBERS) & 0xff_ffff,
        0x21_12_11,
        "rp1: 18 to 33"
    );
    assert_eq!(read(&rc, Bdf::new(18, 0, 0), 0), ids(EP));
    assert_eq!(read(&rc, Bdf::new(17, 1, 0), 0), !0);
    let ports: Vec<_> = rc
        .hierarchy()
        .ports()
        .into_iter()
        .map(|p| (p.id, p.address))
        .collect();
    assert_eq!(
        ports,
        [
            ("rp0".into(), Some(Bdf::new(0, 1, 0))),
            ("rp1".into(), Some(Bdf::new(17, 0, 0)))
        ]
    );
}

/// A device on a link that is down once its flag is set.
#[derive(Debug)]
struct Vanishing(Arc<AtomicBool>);

impl Peer for Vanishing {
    fn config_request(&self, _: ConfigRequest, _: u16, _: Access<'_>) -> bool {
        false
    }
    fn memory_request(&self, _: u64, _: Access<'_>) {}
    fn forward(&self, _: Vec<u32>) -> io::Result<()> {
        Ok(())
    }
    fn is_closed(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    fn close(&self) {}
    fn begin_reset(&self) {}
    fn send_reset(&self) {}
    fn await_reset(&self) {}
    fn settle(&self) {}
    fn requesters(&self, _: Bdf, _: &mut Vec<(Bdf, Arc<Requester>)>) {}
    fn take_errors(&self, _: &mut Vec<ErrorMessage>) {}
}

#[test]
fn a_device_gone_from_its_slot_is_a_surprise_removal() {
    let (msi_sender, msis) = recording_msi_sender();
    let gone = Arc::new(AtomicBool::new(false));
    let mut rp = Port::root("rp0", 1, msi_sender, false);
    rp.insert(Arc::new(Vanishing(Arc::clone(&gone))), ());
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change().add(0, rp).unwrap();
    let root = Bdf::new(0, 1, 0);
    let pcie = read(&rc, root, spec::CAP_PTR) as u16;
    let msi = (read(&rc, root, pcie) >> 8 & 0xff) as u16;
    write(&rc, root, msi + 4, 0xfee0_0000);
    write(&rc, root, msi, spec::msi::ENABLE);
    write(&rc, root, pcie + pcie::SLOTCTL, SLOT_EVENTS);

    rc.change().port_mut("rp0").unwrap().detect_removal();
    assert!(msis.lock().unwrap().is_empty(), "still there");
    gone.store(true, Ordering::Relaxed);
    rc.change().port_mut("rp0").unwrap().detect_removal();
    rc.route_errors();
    assert_eq!(msis.lock().unwrap().len(), 1);
    let errors = read(&rc, root, AER + aer::UNCOR_STATUS);
    assert_eq!(errors, 1 << 5, "Surprise Down");
    let status = read(&rc, root, pcie + pcie::SLOTCTL) >> 16;
    assert_eq!(status & 0x148, 0x108, "absent; presence and link changed");
    let link = read(&rc, root, pcie + pcie::LINKCTL);
    assert_eq!(link & pcie::LINK_ACTIVE, 0);
    let state = rc.change().port_mut("rp0").unwrap().status(None).state;
    assert_eq!(state, State::Empty);
    assert_eq!(detected(&rc, "surprise-down-error"), [("rp0".into(), 1)]);
    rc.reset();
    assert_eq!(detected(&rc, "surprise-down-error"), [("rp0".into(), 1)]);
}

/// The ports that detected `error`, and how often.
fn detected(rc: &RootComplex, error: &str) -> Vec<(String, u64)> {
    let counts = rc.routing().get().counts().into_iter();
    counts
        .filter(|c| c.labels[1].1 == error)
        .filter_map(|c| match c.value {
            Value::Total(n) if n > 0 => Some((c.labels[0].1.clone(), n)),
            Value::Total(_) | Value::Level(_) | Value::Durations(_) => None,
        })
        .collect()
}

const AER: u16 = spec::EXT_CAPS;

/// Enables `port`'s MSI and the interrupts of its Root Error Command.
fn enable_error_interrupts(rc: &RootComplex, port: Bdf) {
    let pcie = read(rc, port, spec::CAP_PTR) as u16;
    let msi = (read(rc, port, pcie) >> 8 & 0xff) as u16;
    write(rc, port, msi + 4, 0xfee0_0000);
    write(rc, port, msi, 1 << 16);
    write(rc, port, AER + aer::ROOT_COMMAND, 0x7);
}

/// Device Control, and in the upper half Device Status.
fn devctl(rc: &RootComplex, f: Bdf) -> u16 {
    read(rc, f, spec::CAP_PTR) as u16 + pcie::DEVCTL
}

/// Sets Device Control's error reporting enables `enables`.
fn report_errors(rc: &RootComplex, f: Bdf, enables: u32) {
    let devctl = devctl(rc, f);
    let value = read(rc, f, devctl) & 0xffff | enables;
    write(rc, f, devctl, value);
}

#[test]
fn errors_cross_a_switch_to_the_root_port() {
    let (msi_sender, msis) = recording_msi_sender();
    let mut rp = Port::root("rp0", 3, msi_sender.clone(), false);
    rp.insert(Switch::new("sw0", 2, 1, &msi_sender), ());
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change().add(0, rp).unwrap();
    rc.change().number_buses().unwrap();
    let (root, up, down) = (Bdf::new(0, 1, 0), Bdf::new(1, 0, 0), Bdf::new(2, 0, 0));
    assert_eq!(read(&rc, up, AER) & 0xffff, u32::from(spec::EXT_CAP_AER));
    enable_error_interrupts(&rc, root);
    let inject = |rc: &RootComplex, error| {
        assert!(rc.change().port_mut("sw0.0").unwrap().detect(error));
        rc.route_errors();
        read(rc, root, AER + aer::ROOT_STATUS)
    };

    assert_eq!(inject(&rc, Error::BadTlp), 0, "reporting disabled");
    assert_eq!(read(&rc, down, AER + aer::COR_STATUS), 1 << 6);
    let at = devctl(&rc, down);
    let devsta = read(&rc, down, at);
    assert_eq!(devsta >> 16, 1, "Correctable Error Detected");
    report_errors(&rc, down, pcie::COR_ERR);
    assert_eq!(
        inject(&rc, Error::ReceiverError),
        0,
        "the switch does not forward it"
    );
    for bridge in [up, root] {
        write(&rc, bridge, spec::BRIDGE_CONTROL, spec::BRIDGE_SERR);
    }
    assert_eq!(inject(&rc, Error::BadDllp), aer::ROOT_COR);
    assert_eq!(read(&rc, root, AER + aer::SOURCE_ID), 0x0200);
    assert_eq!(msis.lock().unwrap().len(), 1);
    assert_eq!(
        inject(&rc, Error::ReplayTimerTimeout),
        aer::ROOT_COR | aer::ROOT_MULTIPLE_COR
    );
    assert_eq!(msis.lock().unwrap().len(), 1, "until software clears it");
    write(&rc, root, AER + aer::ROOT_STATUS, 0x7f);
    assert_eq!(inject(&rc, Error::BadTlp), aer::ROOT_COR);
    assert_eq!(msis.lock().unwrap().len(), 2);
}

#[test]
fn a_root_port_logs_its_own_uncorrectable_errors() {
    let (msi_sender, msis) = recording_msi_sender();
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change()
        .add(0, Port::root("rp0", 1, msi_sender, false))
        .unwrap();
    let root = Bdf::new(0, 1, 0);
    enable_error_interrupts(&rc, root);
    report_errors(&rc, root, pcie::NONFATAL_ERR | pcie::FATAL_ERR);
    let inject = |rc: &RootComplex, error| {
        assert!(rc.change().port_mut("rp0").unwrap().detect(error));
        rc.route_errors();
        read(rc, root, AER + aer::ROOT_STATUS)
    };

    let nonfatal = aer::ROOT_UNCOR | aer::ROOT_NONFATAL;
    assert_eq!(inject(&rc, Error::UnsupportedRequestError), nonfatal);
    assert_eq!(read(&rc, root, AER + aer::SOURCE_ID), 0x0008 << 16);
    assert_eq!(read(&rc, root, AER + aer::CAP_CTRL) & 0x1f, 20);
    let both = nonfatal | aer::ROOT_MULTIPLE_UNCOR | aer::ROOT_FATAL;
    assert_eq!(inject(&rc, Error::MalformedTlp), both);
    assert_eq!(
        inject(&rc, Error::UncorrectableInternalError),
        both,
        "masked"
    );
    let errors = read(&rc, root, AER + aer::UNCOR_STATUS);
    assert_eq!(errors, 1 << 22 | 1 << 20 | 1 << 18);
    assert_eq!(read(&rc, root, AER + aer::CAP_CTRL) & 0x1f, 20, "first");
    let at = devctl(&rc, root);
    let devsta = read(&rc, root, at);
    assert_eq!(
        devsta >> 16,
        0b1110,
        "non-fatal, fatal, unsupported request"
    );
    assert_eq!(msis.lock().unwrap().len(), 1);
}

#[test]
fn an_acs_violation_is_logged_as_section_6_12_5_says() {
    let (msi_sender, _) = recording_msi_sender();
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change()
        .add(0, Port::root("rp0", 1, msi_sender, false))
        .unwrap();
    let root = Bdf::new(0, 1, 0);
    let header = [0x0000_0001, 0x0300_07ff, 0xc010_0000, 0];
    let violate = |rc: &RootComplex, completed| {
        rc.change()
            .port_mut("rp0")
            .unwrap()
            .acs_violation(header, completed);
        rc.route_errors();
        read(rc, root, AER + aer::ROOT_STATUS)
    };
    let at = devctl(&rc, root);
    let status = |rc: &RootComplex| {
        let cor = read(rc, root, AER + aer::COR_STATUS);
        let uncor = read(rc, root, AER + aer::UNCOR_STATUS);
        let devctl = read(rc, root, at);
        write(rc, root, AER + aer::COR_STATUS, cor);
        write(rc, root, AER + aer::UNCOR_STATUS, uncor);
        write(rc, root, at, devctl);
        (cor, uncor, devctl >> 16)
    };
    let header_log = |rc: &RootComplex| {
        (0..4)
            .map(|i| read(rc, root, AER + aer::HEADER_LOG + 4 * i))
            .collect::<Vec<_>>()
    };
    report_errors(
        &rc,
        root,
        pcie::COR_ERR | pcie::NONFATAL_ERR | pcie::FATAL_ERR,
    );

    // Completed with CA, it is an Advisory Non-Fatal Error, masked at reset.
    assert_eq!(violate(&rc, true), 0);
    assert_eq!(
        status(&rc),
        (1 << 13, 0, 0b0001),
        "Correctable Error Detected"
    );
    let abort = spec::STATUS_SIGNALED_TARGET_ABORT;
    assert_ne!(read(&rc, root, spec::SECONDARY_STATUS) & abort, 0);
    write(&rc, root, spec::SECONDARY_STATUS, abort);
    assert_eq!(read(&rc, root, spec::SECONDARY_STATUS) & abort, 0, "RW1C");

    write(&rc, root, AER + aer::COR_MASK, 1 << 14);
    assert_eq!(violate(&rc, true), aer::ROOT_COR, "ERR_COR");
    assert_eq!(read(&rc, root, AER + aer::CAP_CTRL) & 0x1f, 21);
    assert_eq!(header_log(&rc), header);
    assert_eq!(status(&rc), (1 << 13, 1 << 21, 0b0001));
    write(&rc, root, AER + aer::ROOT_STATUS, 0x7f);

    // A posted request is no advisory case: ERR_NONFATAL, or as its
    // severity says.
    assert_eq!(violate(&rc, false), aer::ROOT_UNCOR | aer::ROOT_NONFATAL);
    assert_eq!(status(&rc), (0, 1 << 21, 0b0010));
    write(&rc, root, AER + aer::ROOT_STATUS, 0x7f);
    write(&rc, root, AER + aer::UNCOR_SEVERITY, 1 << 21);
    let fatal = aer::ROOT_UNCOR | aer::ROOT_FIRST_FATAL | aer::ROOT_FATAL;
    assert_eq!(violate(&rc, true), fatal, "fatal, so not advisory");
    assert_eq!(status(&rc), (0, 1 << 21, 0b0100));
    write(&rc, root, AER + aer::ROOT_STATUS, 0x7f);

    // Masked, it is still logged, and Device Status still says so.
    write(&rc, root, AER + aer::UNCOR_MASK, 1 << 21);
    assert_eq!(violate(&rc, false), 0);
    assert_eq!(status(&rc), (0, 1 << 21, 0b0100));
}

#[test]
fn a_poisoned_tlp_is_logged_where_it_came_in() {
    let (msi_sender, _) = recording_msi_sender();
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change()
        .add(0, Port::root("rp0", 1, msi_sender, false))
        .unwrap();
    let root = Bdf::new(0, 1, 0);
    report_errors(&rc, root, pcie::NONFATAL_ERR);
    let header = [0x4000_4001, 0x0100_000f, 0x2000, 0];
    rc.change().port_mut("rp0").unwrap().poisoned(header);
    rc.route_errors();
    let status = read(&rc, root, AER + aer::UNCOR_STATUS);
    assert_eq!(status, Error::PoisonedTlpReceived.bit());
    let logged = [0, 4, 8, 12].map(|i| read(&rc, root, AER + aer::HEADER_LOG + i));
    assert_eq!(logged, header);
    let received = read(&rc, root, AER + aer::ROOT_STATUS);
    assert_eq!(received, aer::ROOT_UNCOR | aer::ROOT_NONFATAL);
    let parity = spec::STATUS_DETECTED_PARITY_ERROR;
    assert_ne!(read(&rc, root, spec::SECONDARY_STATUS) & parity, 0);
    write(&rc, root, spec::SECONDARY_STATUS, parity);
    let cleared = read(&rc, root, spec::SECONDARY_STATUS);
    assert_eq!(cleared & parity, 0, "RW1C");
}

/// Whether the ports above forward the requests of a device that claims
/// nothing.
#[derive(Debug)]
struct Forwarded(Arc<AtomicBool>);

impl PciDevice for Forwarded {
    fn config_request(&mut self, _: ConfigRequest, _: u16, _: Access<'_>) -> bool {
        false
    }

    fn memory_request(&mut self, _: u64, _: Access<'_>) -> bool {
        false
    }

    fn set_forwarded(&mut self, forwarded: bool) {
        self.0.store(forwarded, Ordering::Relaxed);
    }
}

#[test]
fn requests_are_forwarded_if_every_port_above_is_a_bus_master() {
    let (msi_sender, _) = recording_msi_sender();
    let forwarded = Arc::new(AtomicBool::new(true));
    let mut sw = Switch::new("sw0", 1, 2, &msi_sender);
    let dev = Box::new(Forwarded(Arc::clone(&forwarded)));
    sw.port_mut("sw0.0").unwrap().insert(dev, ());
    let mut rp = Port::root("rp0", 1, msi_sender, false);
    rp.insert(sw, ());
    let rc: RootComplex = RootComplex::new(ECAM);
    rc.change().add(0, rp).unwrap();
    rc.change().number_buses().unwrap();
    let ports = [Bdf::new(0, 1, 0), Bdf::new(1, 0, 0), Bdf::new(2, 0, 0)];
    for (n, port) in ports.into_iter().enumerate() {
        write(&rc, port, spec::COMMAND, spec::CMD_BUS_MASTER);
        assert_eq!(forwarded.load(Ordering::Relaxed), n == 2, "{port} on");
    }
    for port in ports {
        write(&rc, port, spec::COMMAND, 0);
        assert!(!forwarded.load(Ordering::Relaxed), "{port} off");
        write(&rc, port, spec::COMMAND, spec::CMD_BUS_MASTER);
        assert!(forwarded.load(Ordering::Relaxed));
    }
}
