use crate::{Device, Size};
use pcie_link::AddrParseError;
use std::num::ParseIntError;
use std::path::PathBuf;
use std::{fmt, io};

/// Why a VM, or a part of one, is not as its user can describe it.
///
/// It says all of why when displayed, and has no `source`: clap and serde
/// show no more of an error than that.
#[derive(Debug)]
#[non_exhaustive]
pub enum ConfigError {
    /// What the number is of or, for an option, its `KEY=`.
    Number(String, ParseIntError),
    SizeOverflows(String),
    MacLength(String),
    /// A range of CPUs whose last is before its first.
    CpusBackwards(String),
    /// A list that has a CPU twice.
    CpusTwice(String),
    /// More vCPUs than 255.
    TooManyCpus(String),
    /// Neither a count of vCPUs nor options.
    Cpus(Box<Self>),
    Level(&'static str, ParseIntError),
    Console,
    Addr(AddrParseError),

    NotKeyValue(String),
    UnknownOption {
        option: String,
        expected: String,
    },
    OptionTwice(String),
    NoOption(&'static str),
    NotOnOff {
        option: &'static str,
        value: String,
    },

    /// A network device on both a tap and a socket, or neither.
    TapOrSocket,
    /// More queue pairs than one on a socket.
    SocketQueues,
    /// A port that has another device too.
    PortTwice {
        port: String,
        other: Box<Device>,
    },
    NoPort {
        device: Box<Device>,
        port: String,
    },
    NotOneDevice,

    Read(PathBuf, io::Error),
    Json(PathBuf, serde_json::Error),
    NoNumaNode {
        port: String,
        node: u8,
    },
    NumaMemory {
        nodes: u64,
        vm: Size,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(what, e) => write!(f, "{what}: {e}"),
            Self::SizeOverflows(size) => write!(f, "size {size:?} overflows"),
            Self::MacLength(mac) => write!(f, "MAC address {mac:?} is not 6 bytes"),
            Self::CpusBackwards(cpus) => write!(f, "CPUs {cpus}: the range is backwards"),
            Self::CpusTwice(cpus) => write!(f, "CPUs {cpus}: one is given twice"),
            Self::TooManyCpus(cpus) => write!(f, "{cpus}: more than 255 CPUs"),
            Self::Cpus(e) => write!(f, "cpus: {e}"),
            Self::Level(level, e) => write!(f, "{level}= is 1 to 255: {e}"),
            Self::Console => f.write_str("expected tty, file=PATH or off"),
            Self::Addr(e) => e.fmt(f),
            Self::NotKeyValue(part) => write!(f, "{part:?} is not KEY=VALUE"),
            Self::UnknownOption { option, expected } => {
                write!(f, "unknown option {option:?}; expected {expected}")
            }
            Self::OptionTwice(option) => write!(f, "{option} is given twice"),
            Self::NoOption(option) => write!(f, "{option}= is required"),
            Self::NotOnOff { option, value } => {
                write!(f, "{option}={value}: expected on or off")
            }
            Self::TapOrSocket => f.write_str("a network device is on either a tap or a socket"),
            Self::SocketQueues => f.write_str("a network device on a socket has one queue pair"),
            Self::PortTwice { port, other } => {
                write!(f, "{port} has two devices, one of them {other}")
            }
            Self::NoPort { device, port } => write!(f, "{device}: no port {port}"),
            Self::NotOneDevice => f.write_str("give one device without bus=, the one in the slot"),
            Self::Read(path, e) => write!(f, "{}: {e}", path.display()),
            Self::Json(path, e) => write!(f, "{}: {e}", path.display()),
            Self::NoNumaNode { port, node } => write!(f, "root port {port}: no NUMA node {node}"),
            Self::NumaMemory { nodes, vm } => {
                write!(
                    f,
                    "the NUMA nodes have {nodes} bytes of memory, the VM {vm}"
                )
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// The result of what may not be as a VM can be described.
pub type Result<T> = std::result::Result<T, ConfigError>;
