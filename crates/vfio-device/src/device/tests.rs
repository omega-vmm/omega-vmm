use super::*;
use crate::DmaBuf;
use pci::config_space::{ConfigSpace, PciId, PortType};
use pci::dma::{BarMemory, Mapper, Mapping};
use pci::{Msis, recording_msi_sender};
use pci_spec::{self as spec, BAR0};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::BorrowedFd;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use vfio_bindings::bindings::vfio::{
    VFIO_PCI_CONFIG_REGION_INDEX as CONFIG, VFIO_PCI_MSI_IRQ_INDEX as MSI,
    VFIO_PCI_MSIX_IRQ_INDEX as MSIX,
};

#[derive(Debug, Default)]
struct State {
    writes: Vec<(u64, Vec<u8>)>,
    /// The eventfds of each kind of interrupt.
    irqs: BTreeMap<u32, Vec<File>>,
    resets: u32,
    /// Each mapping's IOVA and length.
    dma: Vec<(u64, u64)>,
}

/// A device with a 4 KiB BAR0 holding a 2-vector MSI-X table at 0x800, a
/// 4-vector MSI capability, and an I/O BAR the VMM hides.
#[derive(Debug)]
struct Fake {
    cfg: ConfigSpace,
    state: Arc<Mutex<State>>,
}

fn fake(device: u16) -> (Box<dyn Vfio>, Arc<Mutex<State>>) {
    let id = PciId {
        vendor: 0x1234,
        device,
        class: 0x0012_0000,
        revision: 1,
    };
    let mut cfg = ConfigSpace::endpoint(id, 0x1234, device);
    cfg.pcie_cap(PortType::Integrated, 0, None);
    cfg.bar(BAR0, 0x1000, 0);
    cfg.bar(BAR0 + 4, 0x80, spec::BAR_IO);
    let msix = cfg.msix_cap(2, 0, 0x800, 0xc00);
    let msi = cfg.msi_cap();
    // As under VFIO, software's Enable bits do not stick.
    cfg.reg(msix, cfg.u32(msix), 0);
    cfg.reg(msi, cfg.u32(msi) | 0x0004_0000, 0x0070 << 16);
    let state = Arc::new(Mutex::new(State::default()));
    (
        Box::new(Fake {
            cfg,
            state: Arc::clone(&state),
        }),
        state,
    )
}

impl Vfio for Fake {
    fn region_size(&self, index: u32) -> u64 {
        match index {
            0 | CONFIG => 0x1000,
            1 => 0x80,
            _ => 0,
        }
    }

    fn read(&mut self, index: u32, off: u64, data: &mut [u8]) -> io::Result<()> {
        if index == CONFIG {
            self.cfg.read(off as u16, data);
        } else {
            data.fill(0x5a);
        }
        Ok(())
    }

    fn write(&mut self, index: u32, off: u64, data: &[u8]) -> io::Result<()> {
        if index == CONFIG {
            self.cfg.write(off as u16, data);
        } else {
            self.state.lock().unwrap().writes.push((off, data.to_vec()));
        }
        Ok(())
    }

    fn set_irqs(&mut self, index: u32, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        let files = fds
            .iter()
            .map(|fd| fd.try_clone_to_owned().map(File::from))
            .collect::<io::Result<_>>()?;
        self.state.lock().unwrap().irqs.insert(index, files);
        Ok(())
    }

    fn reset(&mut self) -> io::Result<()> {
        self.cfg.write(spec::COMMAND, &[0, 0]);
        self.state.lock().unwrap().resets += 1;
        Ok(())
    }

    fn mapper(&self) -> Box<dyn Mapper> {
        Box::new(FakeDma(Arc::clone(&self.state)))
    }

    /// As if of BAR0 but for its MSI-X table: smaller pages than any host's.
    fn dma_bufs(&self, index: u32) -> Vec<DmaBuf> {
        assert_eq!(index, 0, "the only memory BAR");
        let file = Arc::new(File::open("/dev/null").unwrap());
        vec![DmaBuf {
            range: 0..0x800,
            file,
        }]
    }
}

#[derive(Debug)]
struct FakeDma(Arc<Mutex<State>>);

impl Mapper for FakeDma {
    fn map(&mut self, m: &Mapping, _: vm_memory::FileOffset) -> io::Result<()> {
        self.0.lock().unwrap().dma.push((m.iova, m.len));
        Ok(())
    }

    fn unmap(&mut self, iova: u64, len: u64) -> io::Result<()> {
        self.0.lock().unwrap().dma.retain(|&m| m != (iova, len));
        Ok(())
    }
}

fn device(pf: Box<dyn Vfio>, vfs: Vec<Box<dyn Vfio>>, msi_sender: &MsiSender) -> VfioDevice {
    let ram = guest_ram::shared(std::slice::from_ref(&(0..0x1_0000))).unwrap();
    VfioDevice::new("test".into(), pf, vfs, msi_sender, &ram.into()).unwrap()
}

const fn function(n: u8) -> ConfigRequest {
    ConfigRequest::Type0 {
        bus: 1,
        function: n,
    }
}

const PF: ConfigRequest = function(0);
const VF1: ConfigRequest = function(2);

/// A DW, or None for an Unsupported Request.
fn read(d: &mut VfioDevice, to: ConfigRequest, off: u16) -> Option<u32> {
    let mut b = [0; 4];
    d.config_request(to, off, Access::Read(&mut b))
        .then(|| u32::from_le_bytes(b))
}

fn write(d: &mut VfioDevice, off: u16, value: u32) {
    assert!(d.config_request(PF, off, Access::Write(&value.to_le_bytes())));
}

fn mem_read(d: &mut VfioDevice, addr: u64) -> Option<[u8; 4]> {
    let mut b = [0; 4];
    d.memory_request(addr, Access::Read(&mut b)).then_some(b)
}

fn mem_write(d: &mut VfioDevice, addr: u64, data: &[u8]) -> bool {
    d.memory_request(addr, Access::Write(data))
}

fn wait_for(msis: &Msis, n: usize) -> Vec<(u64, u32)> {
    let start = Instant::now();
    while msis.lock().unwrap().len() < n && start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(1));
    }
    msis.lock().unwrap().clone()
}

#[test]
fn bars_and_msix_are_the_vmms() {
    let (msi_sender, msis) = recording_msi_sender();
    let (pf, state) = fake(0xbeef);
    let mut d = device(pf, Vec::new(), &msi_sender);
    assert_eq!(read(&mut d, PF, 0), Some(0xbeef_1234));
    assert_eq!(read(&mut d, function(1), 0), None);

    write(&mut d, BAR0, !0);
    assert_eq!(read(&mut d, PF, BAR0), Some(0xffff_f000));
    write(&mut d, BAR0, 0xc000_0000);
    assert_eq!(mem_read(&mut d, 0xc000_0000), None, "memory decode is off");
    write(&mut d, spec::COMMAND, spec::CMD_MEM);
    assert_eq!(mem_read(&mut d, 0xc000_0000), Some([0x5a; 4]));
    assert!(mem_write(&mut d, 0xc000_0010, &[1, 2]));
    assert_eq!(state.lock().unwrap().writes, [(0x10, vec![1, 2])]);

    let msix_cap = spec::find_cap(|reg| d.pf.dev.config_u32(reg), spec::CAP_MSIX).unwrap();
    write(&mut d, msix_cap, spec::msix::ENABLE);
    assert_eq!(state.lock().unwrap().irqs[&MSIX].len(), 2);
    assert_ne!(read(&mut d, PF, msix_cap).unwrap() & spec::msix::ENABLE, 0);
    let entry = 0xc000_0800 + 16;
    mem_write(&mut d, entry, &0xfee0_1000_u32.to_le_bytes());
    mem_write(&mut d, entry + 8, &0x45_u32.to_le_bytes());
    mem_write(&mut d, entry + 12, &0_u32.to_le_bytes());
    assert_eq!(
        state.lock().unwrap().writes.len(),
        1,
        "the table stays in the VMM"
    );
    state.lock().unwrap().irqs.get_mut(&MSIX).unwrap()[1]
        .write_all(&1_u64.to_ne_bytes())
        .unwrap();
    assert_eq!(wait_for(&msis, 1), [(0xfee0_1000, 0x45)]);

    write(&mut d, msix_cap, 0);
    assert!(state.lock().unwrap().irqs[&MSIX].is_empty());
    assert_eq!(read(&mut d, PF, BAR0 + 4), Some(0), "no I/O space");
}

#[test]
fn msi_vectors_follow_the_capability() {
    let (msi_sender, msis) = recording_msi_sender();
    let (pf, state) = fake(0xbeef);
    let mut d = device(pf, Vec::new(), &msi_sender);
    let cap = spec::find_cap(|reg| d.pf.dev.config_u32(reg), spec::CAP_MSI).unwrap();
    write(&mut d, cap + 4, 0xfee0_2000);
    write(&mut d, cap + 12, 0x60);
    write(&mut d, cap, spec::msi::ENABLE | 1 << spec::msi::MME_SHIFT);
    assert_eq!(state.lock().unwrap().irqs[&MSI].len(), 2);
    assert_ne!(read(&mut d, PF, cap).unwrap() & spec::msi::ENABLE, 0);
    state.lock().unwrap().irqs.get_mut(&MSI).unwrap()[1]
        .write_all(&1_u64.to_ne_bytes())
        .unwrap();
    assert_eq!(wait_for(&msis, 1), [(0xfee0_2000, 0x61)]);
    write(&mut d, cap, 0);
    assert!(state.lock().unwrap().irqs[&MSI].is_empty());
}

#[test]
fn sriov_enables_vfs_behind_the_pf() {
    let (msi_sender, _) = recording_msi_sender();
    let (pf, pf_state) = fake(0xbeef);
    let (vf0, _) = fake(0xbef0);
    let (vf1, vf1_state) = fake(0xbef0);
    let mut d = device(pf, vec![vf0, vf1], &msi_sender);
    let at = Bdf::new(2, 0, 0);
    let rids = |d: &VfioDevice| {
        let mut out = Vec::new();
        d.requesters(at, &mut out);
        out.iter().map(|(b, _)| b.to_string()).collect::<Vec<_>>()
    };
    assert_eq!(rids(&d), ["02:00.0"]);
    assert_eq!(pf_state.lock().unwrap().dma, [(0, 0x1_0000)], "all of RAM");

    let ari = read(&mut d, PF, spec::EXT_CAPS).unwrap();
    assert_eq!(ari & 0xffff, u32::from(spec::EXT_CAP_ARI));
    let cap = (ari >> 20) as u16;
    assert_eq!(read(&mut d, PF, cap).unwrap() & 0xffff, 0x10);
    assert_eq!(read(&mut d, PF, cap + sriov::VFS), Some(0x0002_0002));
    assert_eq!(read(&mut d, PF, cap + sriov::VF_DEVICE), Some(0xbef0_0000));
    write(&mut d, cap + sriov::VF_BAR0, !0);
    assert_eq!(read(&mut d, PF, cap + sriov::VF_BAR0), Some(0xffff_f000));
    write(&mut d, cap + sriov::VF_BAR0, 0xd000_0000);
    assert_eq!(read(&mut d, function(1), 0), None, "VFs off");

    write(&mut d, cap + sriov::NUM_VFS, 2);
    write(&mut d, cap + sriov::CTRL, sriov::VF_ENABLE | sriov::VF_MEM);
    assert_eq!(read(&mut d, VF1, 0), Some(!0), "VF IDs read all ones");
    assert_eq!(read(&mut d, VF1, spec::CLASS), Some(0x1200_0001));
    assert_eq!(read(&mut d, VF1, BAR0), Some(0), "VF BARs are the PF's");
    assert_eq!(read(&mut d, VF1, spec::COMMAND).unwrap() & spec::CMD_MEM, 0);
    assert_eq!(read(&mut d, function(3), 0), None);
    assert_eq!(rids(&d), ["02:00.0", "02:00.1", "02:00.2"]);

    assert!(mem_write(&mut d, 0xd000_1004, &[7]));
    assert_eq!(vf1_state.lock().unwrap().writes, [(4, vec![7])]);
    let vf1_dev = d.vfs[1].dev.as_mut();
    assert_eq!(vf1_dev.config_u32(BAR0), 0xd000_1000);
    assert_ne!(vf1_dev.config_u32(spec::COMMAND) & spec::CMD_MEM, 0);

    write(&mut d, cap + sriov::CTRL, 0);
    assert_eq!(read(&mut d, VF1, 0), None);
    assert_eq!(vf1_state.lock().unwrap().resets, 1);
    assert!(!mem_write(&mut d, 0xd000_1004, &[7]));
}

fn bar_memory(d: &VfioDevice) -> Vec<BarMemory> {
    let mut out = Vec::new();
    d.bar_memory(&mut out);
    out
}

fn addresses(d: &VfioDevice) -> Vec<(u64, u64)> {
    bar_memory(d).iter().map(|b| (b.gpa, b.len)).collect()
}

const BAR: u32 = 0xc000_0000;

/// A device whose BAR0 others' DMA can be given, where BAR0 is.
fn sharing(pf: Box<dyn Vfio>) -> VfioDevice {
    let mut d = device(pf, Vec::new(), &recording_msi_sender().0);
    write(&mut d, BAR0, BAR);
    write(&mut d, spec::COMMAND, spec::CMD_MEM);
    d
}

#[test]
fn bar_memory_is_where_the_bar_is() {
    let mut d = sharing(fake(0xbeef).0);
    let at = u64::from(BAR);
    assert_eq!(addresses(&d), [(at, 0x800)]);
    write(&mut d, BAR0, BAR + 0x1000);
    assert_eq!(addresses(&d), [(at + 0x1000, 0x800)]);
    write(&mut d, spec::COMMAND, spec::CMD_BUS_MASTER);
    assert_eq!(addresses(&d), [], "memory decode is off");
    write(&mut d, spec::COMMAND, spec::CMD_MEM);
    assert_eq!(addresses(&d), [(at + 0x1000, 0x800)]);
    d.reset();
    assert_eq!(addresses(&d), []);
}

/// After whatever has the kernel revoke the dma-bufs, and after nothing
/// else: to map them again interrupts DMA.
#[test]
fn bar_memory_is_new_once_the_kernel_revoked_it() {
    let (mut pf, _) = fake(0xbeef);
    let pcie = spec::find_cap(|reg| pf.config_u32(reg), spec::CAP_PCIE).unwrap();
    let mut d = sharing(pf);
    let mut last = bar_memory(&d);
    let mut same = |d: &VfioDevice| {
        let now = bar_memory(d);
        now == std::mem::replace(&mut last, now.clone())
    };
    write(&mut d, spec::COMMAND, spec::CMD_MEM | spec::CMD_BUS_MASTER);
    write(&mut d, pcie + spec::pcie::DEVCTL, 0xf);
    write(&mut d, BAR0, BAR);
    assert!(same(&d));

    write(&mut d, pcie + spec::pcie::DEVCTL, spec::pcie::INITIATE_FLR);
    assert!(!same(&d), "a Function Level Reset");
    write(&mut d, spec::COMMAND, 0);
    write(&mut d, spec::COMMAND, spec::CMD_MEM);
    assert!(!same(&d), "off and on, though none looked meanwhile");
    d.reset();
    write(&mut d, BAR0, BAR);
    write(&mut d, spec::COMMAND, spec::CMD_MEM);
    assert!(!same(&d), "a reset");
}

#[test]
fn a_function_in_d3hot_has_no_bar_memory() {
    let id = PciId {
        vendor: 0x1234,
        device: 1,
        class: 0x0012_0000,
        revision: 1,
    };
    let mut cfg = ConfigSpace::endpoint(id, 0x1234, 1);
    cfg.bar(BAR0, 0x1000, 0);
    cfg.bar(BAR0 + 4, 0x80, spec::BAR_IO);
    let pm = cfg.cap(spec::CAP_PM, 8);
    let state = Arc::default();
    let mut d = sharing(Box::new(Fake { cfg, state }));
    let awake = bar_memory(&d);
    assert_eq!(awake.len(), 1);
    write(&mut d, pm + 4, 3);
    assert_eq!(addresses(&d), []);
    write(&mut d, pm + 4, 0);
    assert_eq!(bar_memory(&d).len(), 1);
    assert_ne!(bar_memory(&d), awake, "to be mapped again");
}
