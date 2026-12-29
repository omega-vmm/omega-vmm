//! The VM as JSON, which `omega-vmm --config` reads and `GET /v1/vm` gives.

use crate::flags::options;
use anyhow::{Context, Result, bail, ensure};
pub use pci_spec::aer::Error as PortError;
pub use pcie_link::Addr;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::num::NonZeroU8;
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub const DEFAULT_CMDLINE: &str = "console=ttyS0";
pub const DEFAULT_MEMORY: Size = Size(512 << 20);
pub const DEFAULT_CPUS: Cpus = Cpus::cores(NonZeroU8::MIN);

/// Serializes each type as the string its `Display` writes, and
/// deserializes it with its `FromStr`.
macro_rules! serde_string {
    ($($t:ty),*) => {$(
        impl Serialize for $t {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $t {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                String::deserialize(d)?
                    .parse()
                    .map_err(serde::de::Error::custom)
            }
        }
    )*};
}

serde_string!(Cpus, CpuList, Mac, Size);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vm {
    pub kernel: PathBuf,
    /// Archives the kernel unpacks in turn, later files replacing earlier.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initramfs: Vec<PathBuf>,
    #[serde(default = "default_cmdline")]
    pub cmdline: String,
    #[serde(default = "default_memory")]
    pub memory: Size,
    /// Whether other processes can map the memory, which plugging in a
    /// device that does takes; it is so anyway if `pci` has one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_memory: bool,
    #[serde(default = "default_cpus")]
    pub cpus: Cpus,
    /// Whether the guest can run KVM guests of its own; if not given, an
    /// x86-64 guest can where the host allows it, and an arm64 guest cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested: Option<bool>,
    /// The NUMA nodes, node n at index n; none is one node with every CPU
    /// and all memory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub numa: Vec<Node>,
    /// The IOMMU behind the root ports with `iommu`.
    #[serde(default, skip_serializing_if = "Iommu::is_default")]
    pub iommu: Iommu,
    /// Bus 0, after the host bridge and the virtio console, if any.
    #[serde(default)]
    pub pci: Vec<Device>,
}

fn default_cmdline() -> String {
    DEFAULT_CMDLINE.into()
}

const fn default_memory() -> Size {
    DEFAULT_MEMORY
}

const fn default_cpus() -> Cpus {
    DEFAULT_CPUS
}

impl Vm {
    pub fn load(path: &Path) -> Result<Self> {
        let at = || path.display().to_string();
        let text = std::fs::read_to_string(path).with_context(at)?;
        serde_json::from_str(&text).with_context(at)
    }
}

/// The IOMMU that translates DMA from below the root ports with `iommu`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Iommu {
    /// A virtio-iommu on bus 0.
    #[default]
    Virtio,
    /// An Intel VT-d DMA remapping hardware unit, for x86-64 guests.
    Intel,
}

impl Iommu {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde passes a reference"
    )]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Device {
    RootPort(RootPort),
    Switch(Switch),
    PcieLink(PcieLink),
    VfioUser(VfioUser),
    Vfio(Vfio),
    Net(Net),
    Disk(Disk),
    Vsock(Vsock),
}

impl Device {
    /// The hot-plug ports of a root port or switch, by ID, each with what
    /// is in it; none for an endpoint.
    pub fn ports(&self) -> Vec<(String, Option<&Self>)> {
        match self {
            Self::RootPort(rp) => vec![(rp.id.clone(), rp.device.as_deref())],
            Self::Switch(s) => (s.ports.iter().enumerate())
                .map(|(n, d)| (port_id(&s.id, n), d.as_deref()))
                .collect(),
            Self::PcieLink(_)
            | Self::VfioUser(_)
            | Self::Vfio(_)
            | Self::Net(_)
            | Self::Disk(_)
            | Self::Vsock(_) => Vec::new(),
        }
    }

    /// As `ports`, to change what is in each.
    pub fn ports_mut(&mut self) -> Vec<(String, &mut Option<Box<Self>>)> {
        match self {
            Self::RootPort(rp) => vec![(rp.id.clone(), &mut rp.device)],
            Self::Switch(s) => (s.ports.iter_mut().enumerate())
                .map(|(n, d)| (port_id(&s.id, n), d))
                .collect(),
            Self::PcieLink(_)
            | Self::VfioUser(_)
            | Self::Vfio(_)
            | Self::Net(_)
            | Self::Disk(_)
            | Self::Vsock(_) => Vec::new(),
        }
    }

    /// Whether this or a device below it does its own DMA, for which it
    /// maps the guest's memory.
    pub fn maps_memory(&self) -> bool {
        matches!(self, Self::VfioUser(_) | Self::Vfio(_))
            || (self.ports().iter()).any(|(_, d)| d.is_some_and(Self::maps_memory))
    }
}

/// The ID of downstream port `n` of switch `switch`.
pub fn port_id(switch: &str, n: usize) -> String {
    format!("{switch}.{n}")
}

/// A hot-plug slot on a root bus: bus 0, or for a NUMA node other than 0,
/// that node's own host bridge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootPort {
    pub id: String,
    /// The VM's IOMMU translates DMA from everything below.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub iommu: bool,
    /// The NUMA node of everything below.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub numa: u8,
    #[serde(default)]
    pub device: Option<Box<Device>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Switch {
    pub id: String,
    /// Downstream port n, the hot-plug slot `<id>.<n>`; None if empty.
    pub ports: Vec<Option<Box<Device>>>,
}

/// A device at the far end of a PCI Express link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PcieLink {
    pub addr: Addr,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VfioUser {
    pub socket: PathBuf,
    /// One socket per SR-IOV VF.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vfs: Vec<PathBuf>,
}

/// A function on this Linux host, bound to vfio-pci.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vfio {
    /// DOMAIN:BUS:DEVICE.FUNCTION.
    pub device: String,
}

/// virtio-net, in JSON with `tap` or `socket`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "NetFields", into = "NetFields")]
pub struct Net {
    pub wire: Wire,
    /// Random if not given.
    pub mac: Option<Mac>,
    /// Queue pairs, 1 on a socket.
    pub queues: NonZeroU8,
}

/// What a virtio-net device's frames go through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wire {
    /// The Linux tap of this name, with a queue per queue pair.
    Tap(String),
    /// The Unix datagram socket at this path, a frame a datagram.
    Socket(PathBuf),
}

impl Net {
    pub(crate) fn new(
        tap: Option<String>,
        socket: Option<PathBuf>,
        mac: Option<Mac>,
        queues: NonZeroU8,
    ) -> Result<Self> {
        let wire = match (tap, socket) {
            (Some(tap), None) => Wire::Tap(tap),
            (None, Some(socket)) => Wire::Socket(socket),
            _ => bail!("a network device is on either a tap or a socket"),
        };
        ensure!(
            queues == NonZeroU8::MIN || matches!(wire, Wire::Tap(_)),
            "a network device on a socket has one queue pair"
        );
        Ok(Self { wire, mac, queues })
    }
}

/// `Net` as it is in JSON.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NetFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    socket: Option<PathBuf>,
    #[serde(default)]
    mac: Option<Mac>,
    #[serde(default = "one")]
    queues: NonZeroU8,
}

impl TryFrom<NetFields> for Net {
    type Error = anyhow::Error;

    fn try_from(f: NetFields) -> Result<Self> {
        Self::new(f.tap, f.socket, f.mac, f.queues)
    }
}

impl From<Net> for NetFields {
    fn from(net: Net) -> Self {
        let (tap, socket) = match net.wire {
            Wire::Tap(tap) => (Some(tap), None),
            Wire::Socket(socket) => (None, Some(socket)),
        };
        Self {
            tap,
            socket,
            mac: net.mac,
            queues: net.queues,
        }
    }
}

/// virtio-blk on a file or, on Linux, a block device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disk {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub readonly: bool,
    /// Past the host's page cache.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub direct: bool,
    /// One per vCPU, up to 16, if not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queues: Option<NonZeroU8>,
    /// What the guest reads as its serial number, up to 20 bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
}

/// virtio-vsock, its host side on Unix sockets.
///
/// A host program reaches the guest's port P by writing `CONNECT P\n` to
/// `socket` and, once the guest accepts, reading `OK <host port>\n`; the
/// guest's connections to the host's port P go to `<socket>_P`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vsock {
    /// The guest's context ID, 3 or more.
    pub cid: u32,
    pub socket: PathBuf,
}

const fn one() -> NonZeroU8 {
    NonZeroU8::MIN
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes a reference"
)]
const fn is_zero(n: &u8) -> bool {
    *n == 0
}

/// The vCPUs: sockets of dies of cores of threads.
///
/// vCPU n is thread n % threads of its core, the next vCPU the next thread
/// or core. Written as a count, of cores in one socket, or as
/// "sockets=2,dies=1,cores=4,threads=2", any of them 1 if not given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cpus {
    pub sockets: NonZeroU8,
    pub dies: NonZeroU8,
    pub cores: NonZeroU8,
    pub threads: NonZeroU8,
}

impl Cpus {
    /// `n` cores of one thread, in one socket.
    pub const fn cores(n: NonZeroU8) -> Self {
        Self {
            sockets: NonZeroU8::MIN,
            dies: NonZeroU8::MIN,
            cores: n,
            threads: NonZeroU8::MIN,
        }
    }

    /// How many vCPUs there are.
    pub fn count(self) -> u8 {
        // FromStr makes sure the product fits.
        [self.sockets, self.dies, self.cores, self.threads]
            .iter()
            .map(|n| n.get())
            .product()
    }
}

const LEVELS: [&str; 4] = ["sockets", "dies", "cores", "threads"];

impl FromStr for Cpus {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        if let Ok(n) = s.parse() {
            return Ok(Self::cores(n));
        }
        let mut o = options(s, &LEVELS).context("cpus")?;
        let mut level = |key| -> Result<NonZeroU8> {
            o.remove(key)
                .map_or(Ok(NonZeroU8::MIN), str::parse)
                .with_context(|| format!("{key}= is 1 to 255"))
        };
        let cpus = Self {
            sockets: level("sockets")?,
            dies: level("dies")?,
            cores: level("cores")?,
            threads: level("threads")?,
        };
        let count = [cpus.sockets, cpus.dies, cpus.cores, cpus.threads]
            .iter()
            .try_fold(1_u8, |n, l| n.checked_mul(l.get()));
        ensure!(count.is_some(), "{s}: more than 255 CPUs");
        Ok(cpus)
    }
}

impl fmt::Display for Cpus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::cores(self.cores) {
            return write!(f, "{}", self.cores);
        }
        let levels = [self.sockets, self.dies, self.cores, self.threads];
        let given = LEVELS.iter().zip(levels);
        let given: Vec<String> = given
            .filter(|&(key, n)| n.get() > 1 || *key == "cores")
            .map(|(key, n)| format!("{key}={n}"))
            .collect();
        f.write_str(&given.join(","))
    }
}

/// A NUMA node: its vCPUs, its share of the memory, and its distance to
/// each node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    #[serde(default, skip_serializing_if = "CpuList::is_empty")]
    pub cpus: CpuList,
    pub memory: Size,
    /// To node n at index n, 10 to itself; if not given, 10 to itself
    /// and 20 to the others.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub distances: Vec<u8>,
}

/// vCPU numbers, written as ranges and numbers joined by colons: "0-3:8".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuList(pub Vec<u8>);

impl CpuList {
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromStr for CpuList {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let mut cpus = Vec::new();
        for part in s.split(':').filter(|p| !p.is_empty()) {
            let n = |n: &str| n.parse::<u8>().with_context(|| format!("CPU {n:?}"));
            let (first, last) = match part.split_once('-') {
                Some((a, b)) => (n(a)?, n(b)?),
                None => (n(part)?, n(part)?),
            };
            ensure!(first <= last, "CPUs {part}: the range is backwards");
            cpus.extend(first..=last);
        }
        let mut sorted = cpus.clone();
        sorted.sort_unstable();
        sorted.dedup();
        ensure!(sorted.len() == cpus.len(), "CPUs {s}: one is given twice");
        Ok(Self(sorted))
    }
}

impl fmt::Display for CpuList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut ranges: Vec<(u8, u8)> = Vec::new();
        for &n in &self.0 {
            match ranges.last_mut() {
                Some((_, last)) if last.checked_add(1) == Some(n) => *last = n,
                _ => ranges.push((n, n)),
            }
        }
        let ranges: Vec<String> = ranges
            .into_iter()
            .map(|(a, b)| {
                if a == b {
                    a.to_string()
                } else {
                    format!("{a}-{b}")
                }
            })
            .collect();
        f.write_str(&ranges.join(":"))
    }
}

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootPort(rp) => write!(f, "root port {}", rp.id),
            Self::Switch(s) => write!(f, "switch {}", s.id),
            Self::PcieLink(l) => write!(f, "PCIe link {}", l.addr),
            Self::VfioUser(v) => {
                write!(f, "vfio-user {}", v.socket.display())?;
                match v.vfs.len() {
                    0 => Ok(()),
                    1 => write!(f, " (1 VF)"),
                    n => write!(f, " ({n} VFs)"),
                }
            }
            Self::Vfio(v) => write!(f, "VFIO {}", v.device),
            Self::Net(n) => match &n.wire {
                Wire::Tap(tap) => write!(f, "net on tap {tap}"),
                Wire::Socket(socket) => write!(f, "net on socket {}", socket.display()),
            },
            Self::Disk(d) => write!(f, "disk {}", d.path.display()),
            Self::Vsock(v) => write!(f, "vsock {}", v.socket.display()),
        }
    }
}

/// A port as `GET /v1/ports/{id}` gives it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub id: String,
    pub address: Option<String>,
    pub slot: u16,
    pub buses: Option<[u8; 2]>,
    pub state: State,
    pub device: Option<Device>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Empty,
    /// Powered, link up.
    On,
    /// Occupied, powered off.
    Off,
    /// Attention button pressed; the guest has yet to power the slot off.
    Ejecting,
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "empty",
            Self::On => "on",
            Self::Off => "off",
            Self::Ejecting => "ejecting",
        })
    }
}

/// Where a console goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConsoleOutput {
    /// stdin and stdout.
    Tty,
    File(PathBuf),
    Off,
}

impl FromStr for ConsoleOutput {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "tty" => Ok(Self::Tty),
            "off" => Ok(Self::Off),
            _ => match s.strip_prefix("file=") {
                Some(path) if !path.is_empty() => Ok(Self::File(path.into())),
                _ => Err("expected tty, file=PATH or off".into()),
            },
        }
    }
}

/// A MAC address, written as six hex bytes: "52:54:00:12:34:56".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mac(pub [u8; 6]);

impl Mac {
    /// A random unicast address, locally administered.
    pub fn random() -> Self {
        // A hasher's keys are random.
        let bits = RandomState::new().build_hasher().finish().to_le_bytes();
        let mut mac = [0; 6];
        mac.copy_from_slice(&bits[..6]);
        mac[0] = mac[0] & 0xfc | 0x02;
        Self(mac)
    }
}

impl FromStr for Mac {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let bytes: Vec<u8> = s
            .split(':')
            .map(|b| u8::from_str_radix(b, 16))
            .collect::<Result<_, _>>()
            .with_context(|| format!("MAC address {s:?}"))?;
        let bytes = bytes.try_into().ok();
        Ok(Self(bytes.with_context(|| {
            format!("MAC address {s:?} is not 6 bytes")
        })?))
    }
}

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes: Vec<String> = self.0.iter().map(|b| format!("{b:02x}")).collect();
        f.write_str(&bytes.join(":"))
    }
}

/// A byte count, written with an optional K, M or G suffix: "512M".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size(pub u64);

const UNITS: [(u32, char); 3] = [(30, 'G'), (20, 'M'), (10, 'K')];

impl FromStr for Size {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let (n, shift) = UNITS
            .into_iter()
            .find_map(|(shift, u)| Some((s.strip_suffix([u, u.to_ascii_lowercase()])?, shift)))
            .unwrap_or((s, 0));
        let n: u64 = n.parse().with_context(|| format!("size {s:?}"))?;
        let bytes = n.checked_shl(shift).filter(|b| b >> shift == n);
        Ok(Self(
            bytes.with_context(|| format!("size {s:?} overflows"))?,
        ))
    }
}

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.0;
        match UNITS
            .into_iter()
            .find(|(shift, _)| n != 0 && n.trailing_zeros() >= *shift)
        {
            Some((shift, unit)) => write!(f, "{}{unit}", n >> shift),
            None => write!(f, "{n}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!("512M".parse::<Size>().unwrap(), Size(512 << 20));
        assert_eq!("2G".parse::<Size>().unwrap(), Size(2 << 30));
        assert_eq!("4096".parse::<Size>().unwrap(), Size(4096));
        assert!("12Q".parse::<Size>().is_err());
        assert!("99999999999G".parse::<Size>().is_err());
        assert_eq!(Size(512 << 20).to_string(), "512M");
        assert_eq!(Size(3 << 30).to_string(), "3G");
        assert_eq!(Size(1536).to_string(), "1536");
    }

    #[test]
    fn json_round_trips() {
        let vm: Vm = serde_json::from_str(
            r#"{
                "kernel": "vmlinuz",
                "memory": "1G",
                "shared_memory": true,
                "pci": [
                    {"type": "root_port", "id": "rp0", "device":
                        {"type": "switch", "id": "sw0", "ports": [
                            {"type": "vfio_user", "socket": "pf.sock", "vfs": ["vf0.sock"]},
                            null
                        ]}},
                    {"type": "root_port", "id": "rp1"}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(
            (vm.memory, vm.cpus, vm.cmdline.as_str()),
            (Size(1 << 30), DEFAULT_CPUS, "console=ttyS0")
        );
        let text = serde_json::to_string(&vm).unwrap();
        assert!(text.contains(r#""memory":"1G""#));
        assert_eq!(serde_json::from_str::<Vm>(&text).unwrap(), vm);
    }

    #[test]
    fn cpus() {
        let n = |n| NonZeroU8::new(n).unwrap();
        assert_eq!("4".parse::<Cpus>().unwrap(), Cpus::cores(n(4)));
        let smt = "sockets=2,cores=3,threads=2".parse::<Cpus>().unwrap();
        assert_eq!(
            (smt.sockets, smt.dies, smt.cores, smt.threads),
            (n(2), n(1), n(3), n(2))
        );
        assert_eq!(smt.count(), 12);
        assert_eq!(smt.to_string(), "sockets=2,cores=3,threads=2");
        assert_eq!(Cpus::cores(n(4)).to_string(), "4");
        assert_eq!(
            "threads=2".parse::<Cpus>().unwrap().to_string(),
            "cores=1,threads=2"
        );
        assert!("0".parse::<Cpus>().is_err());
        assert!("sockets=16,cores=16".parse::<Cpus>().is_err());
        assert!("sockets=2,cpus=4".parse::<Cpus>().is_err());
        let json = serde_json::to_string(&smt).unwrap();
        assert_eq!(serde_json::from_str::<Cpus>(&json).unwrap(), smt);
    }

    #[test]
    fn cpu_lists() {
        let list = |s: &str| s.parse::<CpuList>().map(|c| c.0);
        assert_eq!(list("0-3:8").unwrap(), [0, 1, 2, 3, 8]);
        assert_eq!(list("5:1-2").unwrap(), [1, 2, 5]);
        assert!(list("").unwrap().is_empty());
        assert!(list("3-1").is_err());
        assert!(list("0-2:2").is_err());
        assert_eq!(CpuList(vec![0, 1, 2, 4, 6, 7]).to_string(), "0-2:4:6-7");
    }

    /// What is on a tap prints as it did before there were sockets.
    #[test]
    fn net_json() {
        let round_trip = |json: &str| {
            let device: Device = serde_json::from_str(json).unwrap();
            assert_eq!(serde_json::to_string(&device).unwrap(), json);
            device.to_string()
        };
        let tap = r#"{"type":"net","tap":"t0","mac":"52:54:00:00:00:01","queues":2}"#;
        assert_eq!(round_trip(tap), "net on tap t0");
        let bare = r#"{"type":"net","tap":"t0"}"#;
        let bare: Device = serde_json::from_str(bare).unwrap();
        assert_eq!(
            serde_json::to_string(&bare).unwrap(),
            r#"{"type":"net","tap":"t0","mac":null,"queues":1}"#
        );
        let socket = r#"{"type":"net","socket":"/run/n.sock","mac":null,"queues":1}"#;
        assert_eq!(round_trip(socket), "net on socket /run/n.sock");

        let error = |json: &str| {
            let e = serde_json::from_str::<Device>(json).unwrap_err();
            e.to_string()
        };
        let either = "either a tap or a socket";
        assert!(error(r#"{"type":"net"}"#).contains(either));
        assert!(error(r#"{"type":"net","tap":"t","socket":"s"}"#).contains(either));
        assert!(error(r#"{"type":"net","socket":"s","queues":2}"#).contains("one queue pair"));
        assert!(error(r#"{"type":"net","tap":"t","sock":"s"}"#).contains("unknown field"));
    }

    #[test]
    fn json_rejects_unknown_fields() {
        let bad = |s: &str| serde_json::from_str::<Vm>(s).is_err();
        assert!(bad(r#"{"kernel": "k", "colour": "red"}"#));
        assert!(bad(
            r#"{"kernel": "k", "pci": [{"type": "vfio_user", "sock": "a"}]}"#
        ));
        assert!(bad(r#"{"kernel": "k", "pci": [{"type": "bridge"}]}"#));
    }
}
