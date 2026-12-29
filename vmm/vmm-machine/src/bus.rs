//! What a vCPU's access reaches: a device, and what metrics call it.

use crate::device::{Device, OnMmio, OnPorts, Region};
use anyhow::Result;
use log::debug;
use std::fmt;
use std::sync::Arc;
use vm_device::bus::{MmioAddress, MmioBus, MmioRange, PioAddress, PioBus, PioRange};

/// What an access is to, as metrics tell them apart: a number below
/// `Bus::labels`'s length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place(usize);

impl Place {
    /// No device's.
    pub const NO_PORT: Self = Self(0);
    pub const NO_MEMORY: Self = Self(1);

    /// Its place in `Bus::labels`.
    pub const fn index(self) -> usize {
        self.0
    }
}

/// Why accesses to a place exit, and the device they are to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Labels {
    pub reason: &'static str,
    pub device: &'static str,
}

/// The ports and MMIO of a machine.
pub struct Bus {
    ports: PioBus<(Place, OnPorts)>,
    mmio: MmioBus<(Place, OnMmio)>,
    labels: Vec<Labels>,
}

impl Bus {
    pub fn new(devices: &[Device]) -> Result<Self> {
        let none = |reason| Labels {
            reason,
            device: "none",
        };
        let mut bus = Self {
            ports: PioBus::new(),
            mmio: MmioBus::new(),
            // As `Place` numbers them.
            labels: vec![none(PORTS), none(MMIO)],
        };
        for Device { name, at, .. } in devices {
            match at {
                Some(Region::Ports(range, Some(device))) => {
                    let place = bus.place(PORTS, name);
                    let range = PioRange::new(PioAddress(range.start), range.end - range.start)?;
                    bus.ports.register(range, (place, Arc::clone(device)))?;
                }
                Some(Region::Mmio(range, Some(device))) => {
                    let place = bus.place(MMIO, name);
                    let range = MmioRange::new(MmioAddress(range.start), range.end - range.start)?;
                    bus.mmio.register(range, (place, Arc::clone(device)))?;
                }
                Some(Region::Ports(_, None) | Region::Mmio(_, None)) | None => {}
            }
        }
        Ok(bus)
    }

    /// The place with these labels, which devices may share.
    fn place(&mut self, reason: &'static str, device: &'static str) -> Place {
        let labels = Labels { reason, device };
        let known = self.labels.iter().position(|l| *l == labels);
        Place(known.unwrap_or_else(|| {
            self.labels.push(labels);
            self.labels.len() - 1
        }))
    }

    /// Those of each place.
    pub fn labels(&self) -> &[Labels] {
        &self.labels
    }

    /// Reads `addr`, all ones if there is no device.
    pub fn read(&self, addr: u64, data: &mut [u8]) -> Place {
        let addr = MmioAddress(addr);
        if let Ok((range, (place, device))) = self.mmio.check_access(addr, data.len()) {
            device.mmio_read(range.base(), addr - range.base(), data);
            *place
        } else {
            data.fill(0xff);
            Place::NO_MEMORY
        }
    }

    pub fn write(&self, addr: u64, data: &[u8]) -> Place {
        let at = MmioAddress(addr);
        if let Ok((range, (place, device))) = self.mmio.check_access(at, data.len()) {
            device.mmio_write(range.base(), at - range.base(), data);
            *place
        } else {
            debug!("unhandled write {addr:#x} {data:x?}");
            Place::NO_MEMORY
        }
    }

    /// Whose `addr` is.
    pub fn at(&self, addr: u64) -> Place {
        let device = self.mmio.device(MmioAddress(addr));
        device.map_or(Place::NO_MEMORY, |(_, (place, _))| *place)
    }

    /// Reads `port`, all ones if there is no device.
    pub fn read_port(&self, port: u16, data: &mut [u8]) -> Place {
        let port = PioAddress(port);
        if let Ok((range, (place, device))) = self.ports.check_access(port, data.len()) {
            device.pio_read(range.base(), port - range.base(), data);
            *place
        } else {
            data.fill(0xff);
            Place::NO_PORT
        }
    }

    pub fn write_port(&self, port: u16, data: &[u8]) -> Place {
        let at = PioAddress(port);
        if let Ok((range, (place, device))) = self.ports.check_access(at, data.len()) {
            device.pio_write(range.base(), at - range.base(), data);
            *place
        } else {
            debug!("unhandled out {port:#x} {data:x?}");
            Place::NO_PORT
        }
    }
}

const PORTS: &str = "io";
const MMIO: &str = "mmio";

impl fmt::Debug for Bus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bus")
            .field("labels", &self.labels)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Range;
    use std::sync::Mutex;
    use vm_device::bus::{MmioAddressOffset, PioAddressOffset};
    use vm_device::{DeviceMmio, DevicePio};

    /// Reads as its registers' offset, and keeps what is written.
    #[derive(Default)]
    struct Echo(Mutex<Vec<(u64, Vec<u8>)>>);

    impl DeviceMmio for Echo {
        fn mmio_read(&self, _: MmioAddress, offset: MmioAddressOffset, data: &mut [u8]) {
            data.fill(offset as u8);
        }

        fn mmio_write(&self, _: MmioAddress, offset: MmioAddressOffset, data: &[u8]) {
            self.0.lock().unwrap().push((offset, data.to_vec()));
        }
    }

    impl DevicePio for Echo {
        fn pio_read(&self, _: PioAddress, offset: PioAddressOffset, data: &mut [u8]) {
            data.fill(offset as u8);
        }

        fn pio_write(&self, _: PioAddress, offset: PioAddressOffset, data: &[u8]) {
            self.0.lock().unwrap().push((offset.into(), data.to_vec()));
        }
    }

    fn device(name: &'static str, at: Region) -> Device {
        Device {
            name,
            at: Some(at),
            irq: None,
            aml: None,
        }
    }

    fn mmio(name: &'static str, range: Range<u64>, echo: &Arc<Echo>) -> Device {
        device(name, Region::Mmio(range, Some(Arc::<Echo>::clone(echo))))
    }

    #[test]
    fn an_access_is_to_the_device_there() {
        let echo = Arc::<Echo>::default();
        let ports = Region::Ports(0x10..0x18, Some(Arc::<Echo>::clone(&echo)));
        let bus = Bus::new(&[
            mmio("a", 0x1000..0x1008, &echo),
            mmio("b", 0x1008..0x2000, &echo),
            mmio("a", 0x4000..0x5000, &echo),
            device("a", ports),
            device("off", Region::Mmio(0x8000..0x9000, None)),
        ])
        .unwrap();
        let labels = |place: Place| {
            let Labels { reason, device } = bus.labels()[place.index()];
            (reason, device)
        };
        let read = |addr, len| {
            let mut data = vec![0; len];
            let place = bus.read(addr, &mut data);
            (labels(place), data[0])
        };
        assert_eq!(read(0x1004, 4), (("mmio", "a"), 4));
        assert_eq!(read(0x100a, 2), (("mmio", "b"), 2));
        assert_eq!(bus.at(0x1000), bus.at(0x4fff), "one name, one place");
        // Past the end, though it starts in a device; none; and one that is
        // told of but not there.
        for (addr, len) in [(0x1004, 8), (0x3000, 1), (0x8000, 1)] {
            assert_eq!(read(addr, len), (("mmio", "none"), 0xff));
        }
        assert_eq!(bus.at(0x8000), Place::NO_MEMORY);

        let mut data = [0];
        assert_eq!(labels(bus.read_port(0x13, &mut data)), ("io", "a"));
        assert_eq!(data, [3]);
        assert_eq!(bus.read_port(0x18, &mut data), Place::NO_PORT);
        assert_eq!(data, [0xff]);
        assert_eq!(labels(Place::NO_PORT), ("io", "none"));

        assert_eq!(bus.write(0x1002, &[1, 2]), bus.at(0x1002));
        assert_eq!(bus.write(0x1007, &[1, 2]), Place::NO_MEMORY);
        assert_eq!(labels(bus.write_port(0x11, &[3])), ("io", "a"));
        assert_eq!(bus.write_port(0x20, &[3]), Place::NO_PORT);
        let written = echo.0.lock().unwrap();
        assert_eq!(*written, [(2, vec![1, 2]), (1, vec![3])]);
    }

    #[test]
    fn devices_must_be_apart() {
        let echo = Arc::default();
        let [a, b] = [0x1000..0x2000, 0x1fff..0x3000].map(|r| mmio("a", r, &echo));
        assert!(Bus::new(&[a, b]).is_err());
    }
}
