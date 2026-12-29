//! ACPI's part for arm64: the GIC and its MSI frame, the CPUs and their
//! topology, the timers, and that the guest powers off by PSCI.

use super::layout::{COM1_IRQ, GICD, GICR, MSI_FRAME, MSI_IRQS, SERIAL};
use super::topology::{Topology, mpidr};
use crate::acpi::{OEM, Platform, TABLE, bytes};
use acpi_tables::aml::{self, Memory32Fixed};
use acpi_tables::fadt::FADTBuilder;
use acpi_tables::gas::{AccessSize, AddressSpace, GAS};
use acpi_tables::madt::{
    EnabledStatus, GicVersion, Gicc, Gicd, Gicr, LocalInterruptController, MADT, Trigger,
};
use acpi_tables::pptt::{CacheNodeBuilder, CacheType, PPTT, ProcessorNode, WritePolicy};
use acpi_tables::sdt::Sdt;

/// Whether a device that does DMA must say it is coherent.
pub(crate) const SAY_COHERENT: bool = true;

/// The FADT's flags of PSCI, and of calling it by HVC and not SMC.
const PSCI_COMPLIANT: u16 = 1 << 0;
const PSCI_USE_HVC: u16 = 1 << 1;

/// The private peripheral interrupts that Arm's Base System Architecture
/// gives the timers, and the GIC's to a hypervisor.
const EL1_SECURE_TIMER: u32 = 29;
const EL1_TIMER: u32 = 30;
const VIRTUAL_TIMER: u32 = 27;
const EL2_TIMER: u32 = 26;
const GIC_MAINTENANCE: u32 = 25;

/// What the hypervisor has the tables say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Firmware {
    pub conduit: Conduit,
    /// Whether `CLIDR_EL1` has one L1 for both instructions and data, as KVM
    /// makes up where neither needs maintenance. Linux takes the kinds of
    /// cache from there and how many from the PPTT: if it finds fewer than
    /// the PPTT has, it drops all that `CLIDR_EL1` lacks.
    pub unified_l1: bool,
}

/// How the hypervisor has the guest call it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Conduit {
    /// PSCI by HVC.
    Hvc,
    /// PSCI by SMC: the guest has EL2, which takes an HVC itself.
    Smc,
}

pub(crate) fn fadt(fadt: &mut FADTBuilder, p: &Platform<'_>) {
    let hvc = match p.firmware.conduit {
        Conduit::Hvc => PSCI_USE_HVC,
        Conduit::Smc => 0,
    };
    fadt.arm_boot_arch = (PSCI_COMPLIANT | hvc).into();
}

/// The tables of arm64 alone.
pub(crate) fn tables(p: &Platform<'_>) -> Vec<Vec<u8>> {
    vec![
        madt(p),
        gtdt().as_slice().to_vec(),
        pptt(p.topology, p.firmware.unified_l1),
        spcr().as_slice().to_vec(),
    ]
}

fn madt(p: &Platform<'_>) -> Vec<u8> {
    /// ACPI 6.5's, whose GICC structure of 82 bytes `acpi_tables` has.
    const REVISION: u8 = 6;
    let mut madt = MADT::new(OEM, TABLE, 1, LocalInterruptController::Address(0));
    for n in 0..p.topology.count() {
        let mut gicc = Gicc::new(EnabledStatus::Enabled)
            .cpu_interface_number(n.into())
            .acpi_processor_uid(n.into())
            .mpidr(mpidr(n));
        if p.firmware.conduit == Conduit::Smc {
            gicc = gicc.maintenance_interrupt(GIC_MAINTENANCE, Trigger::Level);
        }
        madt.add_structure(gicc);
    }
    madt.add_structure(Gicd::new(0, GICD.start, GicVersion::GICv3));
    let len = (GICR.end - GICR.start) as u32;
    madt.add_structure(Gicr::new(GICR.start, len));
    let mut madt = bytes(&madt);
    madt.extend(msi_frame());
    madt[8] = REVISION;
    finish(madt)
}

/// The GIC MSI Frame structure, whose flag says that its SPIs are those it
/// gives. `acpi_tables`'s has that the other way around.
fn msi_frame() -> [u8; 24] {
    const SPIS_VALID: u32 = 1;
    let mut frame = [0; 24];
    frame[0] = 0xd;
    frame[1] = 24;
    frame[8..16].copy_from_slice(&MSI_FRAME.start.to_le_bytes());
    frame[16..20].copy_from_slice(&SPIS_VALID.to_le_bytes());
    let count = (MSI_IRQS.end - MSI_IRQS.start) as u16;
    frame[20..22].copy_from_slice(&count.to_le_bytes());
    frame[22..24].copy_from_slice(&(MSI_IRQS.start as u16).to_le_bytes());
    frame
}

/// `table` with its length and checksum as they now are.
fn finish(mut table: Vec<u8>) -> Vec<u8> {
    let len = table.len() as u32;
    table[4..8].copy_from_slice(&len.to_le_bytes());
    table[9] = 0;
    let sum = table.iter().fold(0_u8, |sum, b| sum.wrapping_add(*b));
    table[9] = sum.wrapping_neg();
    table
}

/// The timers, by system registers alone.
fn gtdt() -> Sdt {
    const NO_ADDRESS: u64 = !0;
    /// Level triggered, active high; the timer runs whatever a CPU sleeps.
    const ALWAYS_ON: u32 = 1 << 2;
    let mut gtdt = Sdt::new(*b"GTDT", 104, 3, OEM, TABLE, 1);
    gtdt.write_u64(36, NO_ADDRESS);
    let timers = [EL1_SECURE_TIMER, EL1_TIMER, VIRTUAL_TIMER, EL2_TIMER];
    for (at, irq) in (48..).step_by(8).zip(timers) {
        gtdt.write_u32(at, irq);
        gtdt.write_u32(at + 4, ALWAYS_ON);
    }
    gtdt.write_u64(80, NO_ADDRESS);
    gtdt
}

/// Sockets of cores of threads. A core's threads share its L1 and L2, a
/// socket's cores an L3: Linux balances load, and wakes, across CPUs by the
/// last cache they share. How large they are is not known: the L3 is what
/// the host's CPUs share, whatever that is.
fn pptt(topology: Topology, unified_l1: bool) -> Vec<u8> {
    let l1: &[CacheType] = if unified_l1 {
        &[CacheType::Unified]
    } else {
        &[CacheType::Data, CacheType::Instruction]
    };
    let mut pptt = PPTT::new(OEM, TABLE, 1);
    let mut cpu = 0_u32;
    for socket in 0..topology.sockets() {
        let cache = |kind| {
            CacheNodeBuilder::default()
                .cache_type(kind)
                .write_policy(WritePolicy::Writeback)
        };
        let l3 = pptt.add_cache(cache(CacheType::Unified).to_node());
        let package = ProcessorNode::new(None, socket.into())
            .physical()
            .valid()
            .add_cache(&l3);
        let package = pptt.add_processor(package);
        for _ in 0..topology.cores() {
            let l2 = pptt.add_cache(cache(CacheType::Unified).to_node());
            let l1: Vec<_> = (l1.iter())
                .map(|&kind| pptt.add_cache(cache(kind).next_level(&l2).to_node()))
                .collect();
            let with_l1 = |node| l1.iter().fold(node, ProcessorNode::add_cache);
            let node = |parent, id| ProcessorNode::new(Some(parent), id);
            if topology.threads() == 1 {
                let core = node(&package, cpu).valid().leaf();
                pptt.add_processor(with_l1(core));
                cpu += 1;
                continue;
            }
            let core = pptt.add_processor(with_l1(node(&package, 0)));
            for _ in 0..topology.threads() {
                pptt.add_processor(node(&core, cpu).valid().thread().leaf());
                cpu += 1;
            }
        }
    }
    bytes(&pptt)
}

/// The serial port, for `earlycon` and a kernel told of no console.
fn spcr() -> Sdt {
    const GIC: u8 = 1 << 3;
    const BAUD_115200: u8 = 7;
    const ONE_STOP_BIT: u8 = 1;
    const NOT_PCI: u16 = !0;
    let mut spcr = Sdt::new(*b"SPCR", 80, 2, OEM, TABLE, 1);
    // Interface type 0, a full 16550.
    let registers = GAS::new(
        AddressSpace::SystemMemory,
        8,
        0,
        AccessSize::ByteAccess,
        SERIAL.start,
    );
    spcr.write_bytes(40, &bytes(&registers));
    spcr.write_u8(52, GIC);
    spcr.write_u32(54, COM1_IRQ);
    spcr.write_u8(58, BAUD_115200);
    spcr.write_u8(60, ONE_STOP_BIT);
    spcr.write_u16(64, NOT_PCI);
    spcr.write_u16(66, NOT_PCI);
    spcr
}

/// The SRAT's GICC Affinity for vCPU `cpu`.
pub(crate) fn cpu_affinity(_: Topology, cpu: u8, domain: u32) -> Vec<u8> {
    const ENABLED: u32 = 1;
    let mut gicc = vec![3, 18];
    for field in [domain, cpu.into(), ENABLED, 0] {
        gicc.extend(field.to_le_bytes());
    }
    gicc
}

/// PCI configuration is by ECAM alone.
pub(crate) const fn host_bridge_ports() -> Option<aml::IO> {
    None
}

pub(crate) fn serial_registers() -> Memory32Fixed {
    let len = (SERIAL.end - SERIAL.start) as u32;
    Memory32Fixed::new(true, SERIAL.start as u32, len)
}

/// What the DSDT has of arm64 alone: the CPUs in their sockets, by the
/// numbers they have in the MADT and PPTT.
pub(crate) fn devices(topology: Topology) -> Vec<u8> {
    let per_socket = topology.cores() * topology.threads();
    let device = |path: String, hid: &'static str, uid: u8, inside: &[u8]| {
        let mut body = bytes(&aml::Name::new("_HID".into(), &hid));
        body.extend(bytes(&aml::Name::new("_UID".into(), &uid)));
        body.extend(inside);
        bytes(&aml::Device::new(path.as_str().into(), vec![&Raw(body)]))
    };
    let mut out = Vec::new();
    for socket in 0..topology.sockets() {
        let first = socket * per_socket;
        let cpus: Vec<u8> = (0..per_socket)
            .flat_map(|n| device(format!("CP{:02X}", first + n), "ACPI0007", first + n, &[]))
            .collect();
        out.extend(device(
            format!("_SB_.SK{socket:02X}"),
            "ACPI0010",
            socket,
            &cpus,
        ));
    }
    out
}

/// AML as it is.
struct Raw(Vec<u8>);

impl acpi_tables::Aml for Raw {
    fn to_aml_bytes(&self, sink: &mut dyn acpi_tables::AmlSink) {
        sink.vec(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn platform(cpus: &str, conduit: Conduit) -> Platform<'static> {
        Platform {
            topology: Topology::new(cpus.parse().unwrap()).unwrap(),
            numa: &[],
            host_bridges: Vec::new(),
            mmio64: 0..0,
            iommu: None,
            firmware: Firmware {
                conduit,
                unified_l1: false,
            },
        }
    }

    fn u32_at(table: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(table[at..at + 4].try_into().unwrap())
    }

    /// The structures of `table` from `at`, each of a type and length.
    fn structures(table: &[u8], mut at: usize) -> Vec<(usize, &[u8])> {
        assert_eq!(u32_at(table, 4) as usize, table.len());
        let sum = table.iter().fold(0_u8, |sum, b| sum.wrapping_add(*b));
        assert_eq!(sum, 0, "the checksum");
        let mut found = Vec::new();
        while at < table.len() {
            let len = usize::from(table[at + 1]);
            found.push((at, &table[at..at + len]));
            at += len;
        }
        found
    }

    #[test]
    fn the_madt_has_the_gic_and_every_cpu() {
        let table = madt(&platform("cores=17", Conduit::Hvc));
        assert_eq!(table[8], 6, "the revision that has GICCs of 82 bytes");
        let found = structures(&table, 44);
        let kinds: Vec<u8> = found.iter().map(|(_, s)| s[0]).collect();
        assert_eq!(kinds[..17], [0xb; 17]);
        assert_eq!(kinds[17..], [0xc, 0xe, 0xd]);
        let last = found[16].1;
        assert_eq!((last.len(), u32_at(last, 8), u32_at(last, 12)), (82, 16, 1));
        assert_eq!(u32_at(last, 56), 0, "no maintenance interrupt");
        assert_eq!(u32_at(last, 68), 0x100, "its MPIDR");
        assert_eq!(u32_at(found[17].1, 8), 0x0800_0000);
        assert_eq!(found[17].1[20], 3, "a GICv3");
        assert_eq!(u32_at(found[18].1, 4), 0x0a00_0000);
        let frame = [
            0xd, 24, 0, 0, 0, 0, 0, 0, 0, 0, 2, 8, 0, 0, 0, 0, 1, 0, 0, 0, 0xa0, 3, 64, 0,
        ];
        assert_eq!(found[19].1, frame);

        let nested = madt(&platform("1", Conduit::Smc));
        assert_eq!(u32_at(structures(&nested, 44)[0].1, 56), 25);
    }

    /// The nodes above each CPU, its own first, with their flags; and the
    /// caches of each.
    fn levels(cpus: &str, unified_l1: bool) -> Vec<Vec<(u32, Vec<u32>)>> {
        let table = pptt(platform(cpus, Conduit::Hvc).topology, unified_l1);
        let nodes = structures(&table, 36);
        let node = |at: u32| nodes.iter().find(|(n, _)| *n == at as usize).unwrap().1;
        let leaf = 1 << 3;
        (nodes.iter())
            .filter(|(_, s)| s[0] == 0 && u32_at(s, 4) & leaf != 0)
            .enumerate()
            .map(|(cpu, (_, s))| {
                assert_eq!(u32_at(s, 12) as usize, cpu, "its UID");
                let mut up = vec![*s];
                while let Some(parent) = up.last().map(|s| u32_at(s, 8)).filter(|p| *p != 0) {
                    up.push(node(parent));
                }
                up.iter()
                    .map(|s| {
                        let caches = (0..u32_at(s, 16) as usize).map(|i| u32_at(s, 20 + 4 * i));
                        (u32_at(s, 4), caches.collect())
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn the_pptt_has_threads_in_cores_in_sockets() {
        const PACKAGE: u32 = 1 << 0 | 1 << 1;
        const THREAD: u32 = 1 << 1 | 1 << 2 | 1 << 3;
        const CORE: u32 = 1 << 1 | 1 << 3;
        let cpus = levels("sockets=2,cores=2,threads=2", false);
        assert_eq!(cpus.len(), 8);
        for up in &cpus {
            let flags: Vec<u32> = up.iter().map(|(flags, _)| *flags).collect();
            assert_eq!(flags, [THREAD, 0, PACKAGE]);
            let caches: Vec<usize> = up.iter().map(|(_, caches)| caches.len()).collect();
            assert_eq!(caches, [0, 2, 1]);
        }
        assert_eq!(cpus[0], cpus[1], "threads share a core");
        assert_ne!(cpus[1][1], cpus[2][1], "cores do not share an L1");
        assert_eq!(cpus[0][2], cpus[3][2], "cores share a socket");
        assert_ne!(cpus[3][2], cpus[4][2], "sockets do not share an L3");

        let cpus = levels("2", false);
        let flags: Vec<u32> = cpus[1].iter().map(|(flags, _)| *flags).collect();
        assert_eq!(flags, [CORE, PACKAGE]);
        assert_eq!(cpus[1][0].1.len(), 2);
        assert_eq!(levels("2", true)[1][0].1.len(), 1, "one L1");
    }

    #[test]
    fn fixed_tables() {
        let timers = gtdt();
        let timers = timers.as_slice();
        assert_eq!(timers.len(), 104);
        let irqs = [48, 56, 64, 72].map(|at| (u32_at(timers, at), u32_at(timers, at + 4)));
        assert_eq!(irqs, [(29, 4), (30, 4), (27, 4), (26, 4)]);
        let console = spcr();
        let console = console.as_slice();
        assert_eq!(console[36], 0, "a 16550");
        assert_eq!(u32_at(console, 44), 0x0c00_0000);
        assert_eq!((console[52], u32_at(console, 54)), (8, 32));
    }

    #[test]
    fn psci_is_called_as_the_guest_can() {
        for (conduit, flags) in [(Conduit::Hvc, 3), (Conduit::Smc, 1)] {
            let mut builder = FADTBuilder::new(OEM, TABLE, 1);
            fadt(&mut builder, &platform("1", conduit));
            assert_eq!(bytes(&builder.finalize())[129], flags);
        }
    }

    #[test]
    fn a_cpu_has_a_node_by_its_uid() {
        let topology = platform("20", Conduit::Hvc).topology;
        let gicc = cpu_affinity(topology, 17, 2);
        assert_eq!(gicc[..11], [3, 18, 2, 0, 0, 0, 17, 0, 0, 0, 1]);
        assert_eq!(gicc.len(), 18);
    }

    #[test]
    fn each_cpu_is_in_its_socket() {
        let aml = devices(platform("sockets=2,cores=2", Conduit::Hvc).topology);
        let at = |name: &[u8]| aml.windows(4).position(|w| w == name).unwrap();
        let order = [b"SK00", b"CP00", b"CP01", b"SK01", b"CP02", b"CP03"].map(|n| at(n));
        assert!(order.is_sorted(), "{order:?}");
    }
}
