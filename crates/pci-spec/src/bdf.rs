use std::fmt;

/// A function's address: bus, then device and function as one byte, which
/// ARI reads as an 8-bit function number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bdf {
    /// Bus number.
    pub bus: u8,
    /// Device number in bits 7:3, function number in bits 2:0.
    pub devfn: u8,
}

impl Bdf {
    /// Bus `bus`, device `dev`, function `func`.
    pub const fn new(bus: u8, dev: u8, func: u8) -> Self {
        Self {
            bus,
            devfn: dev << 3 | func & 7,
        }
    }

    /// Device number.
    pub const fn dev(self) -> u8 {
        self.devfn >> 3
    }

    /// Function number, without ARI.
    pub const fn func(self) -> u8 {
        self.devfn & 7
    }

    /// The 16-bit Requester or Completer ID.
    pub fn id(self) -> u16 {
        u16::from(self.bus) << 8 | u16::from(self.devfn)
    }

    /// The function a Requester or Completer ID names.
    pub const fn from_id(id: u16) -> Self {
        Self {
            bus: (id >> 8) as u8,
            devfn: id as u8,
        }
    }
}

impl fmt::Display for Bdf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02x}:{:02x}.{}", self.bus, self.dev(), self.func())
    }
}
