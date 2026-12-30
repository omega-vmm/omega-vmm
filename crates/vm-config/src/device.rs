use crate::{Addr, Mac};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::num::NonZeroU8;
use std::path::PathBuf;
use std::str::FromStr;

/// A device, or a port or switch that devices go in.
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
    Fs(Fs),
    Rng(Rng),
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
            | Self::Fs(_)
            | Self::Rng(_)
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
            | Self::Fs(_)
            | Self::Rng(_)
            | Self::Vsock(_) => Vec::new(),
        }
    }

    /// Whether this or a device below it does its own DMA, for which it
    /// maps the guest's memory.
    pub fn maps_memory(&self) -> bool {
        matches!(self, Self::VfioUser(_) | Self::Vfio(_) | Self::Fs(_))
            || (self.ports().iter()).any(|(_, d)| d.is_some_and(Self::maps_memory))
    }

    /// Whether this or a device below it reaches the guest's memory with no
    /// IOMMU between, so may not be behind one.
    pub fn bypasses_iommu(&self) -> bool {
        matches!(self, Self::Fs(_))
            || (self.ports().iter()).any(|(_, d)| d.is_some_and(Self::bypasses_iommu))
    }

    /// The IDs of the ports at or below this.
    pub fn port_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for (id, below) in self.ports() {
            ids.push(id);
            ids.extend(below.into_iter().flat_map(Self::port_ids));
        }
        ids
    }

    /// This alone, with nothing in its ports.
    #[must_use]
    pub fn with_empty_ports(&self) -> Self {
        let mut alone = self.clone();
        for (_, below) in alone.ports_mut() {
            *below = None;
        }
        alone
    }

    /// Gives each virtio-net without a MAC address, at or below this, a
    /// random one, which its configuration then says.
    pub fn give_macs(&mut self) {
        if let Self::Net(n) = self {
            n.mac.get_or_insert_with(Mac::random);
        }
        for (_, below) in self.ports_mut() {
            if let Some(d) = below {
                d.give_macs();
            }
        }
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

/// A PCI Express switch, with its downstream ports in order.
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

/// A device served over vfio-user.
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
        // The kernel would make a tap and choose its name.
        ensure!(
            wire != Wire::Tap(String::new()),
            "a network device's tap needs a name"
        );
        ensure!(
            matches!(wire, Wire::Tap(_)) || queues == NonZeroU8::MIN,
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
    /// What the guest reads as its serial number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<DiskSerial>,
}

/// The serial number of a disk: up to 20 bytes, none of them 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskSerial(String);

impl DiskSerial {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for DiskSerial {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        ensure!(
            s.len() <= 20 && !s.contains('\0'),
            "serial {s:?} is not of up to 20 bytes, without a 0"
        );
        Ok(Self(s.into()))
    }
}

impl fmt::Display for DiskSerial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// virtio-fs, served over vhost-user, as by virtiofsd.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fs {
    pub socket: PathBuf,
    /// What the guest mounts it as.
    pub tag: FsTag,
    /// Request queues, which the server must have.
    #[serde(default = "one")]
    pub queues: NonZeroU8,
}

/// The name of a virtio-fs file system: 1 to 36 bytes, none of them 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsTag(String);

impl FsTag {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for FsTag {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        ensure!(
            (1..=36).contains(&s.len()) && !s.contains('\0'),
            "tag {s:?} is not of 1 to 36 bytes, without a 0"
        );
        Ok(Self(s.into()))
    }
}

impl fmt::Display for FsTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// virtio-rng, on the host's `/dev/urandom`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rng;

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
            Self::Fs(d) => write!(f, "fs {} on {}", d.tag, d.socket.display()),
            Self::Rng(_) => write!(f, "rng"),
            Self::Vsock(v) => write!(f, "vsock {}", v.socket.display()),
        }
    }
}
