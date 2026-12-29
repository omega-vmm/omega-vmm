use pci_spec::Bdf;

/// A read or write of bytes, within one DW for configuration space.
#[derive(Debug)]
pub enum Access<'a> {
    /// Fills the bytes.
    Read(&'a mut [u8]),
    /// Stores the bytes.
    Write(&'a [u8]),
}

impl Access<'_> {
    /// How many bytes.
    pub const fn size(&self) -> usize {
        match self {
            Access::Read(d) => d.len(),
            Access::Write(d) => d.len(),
        }
    }

    /// Whether it is a write.
    pub const fn is_write(&self) -> bool {
        matches!(self, Access::Write(_))
    }

    /// The same access, for a shorter borrow.
    pub const fn reborrow(&mut self) -> Access<'_> {
        match self {
            Access::Read(d) => Access::Read(d),
            Access::Write(d) => Access::Write(d),
        }
    }

    /// At most the first `n` bytes.
    #[must_use]
    pub fn truncate(self, n: usize) -> Self {
        match self {
            Access::Read(d) => {
                let n = n.min(d.len());
                Access::Read(&mut d[..n])
            }
            Access::Write(d) => Access::Write(&d[..n.min(d.len())]),
        }
    }

    /// Completes an access nothing claimed: reads return all ones.
    pub fn unclaimed(self) {
        if let Access::Read(d) = self {
            d.fill(0xff);
        }
    }
}

/// A configuration request as it crosses a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigRequest {
    /// For a function of the device on `bus` that receives it: 0 to 7, or
    /// to 255 with ARI.
    Type0 {
        /// The number of the bus.
        bus: u8,
        /// The number of the function.
        function: u8,
    },
    /// For a bus below it.
    Type1(Bdf),
}
