use crate::{Device, Ioas, Iommufd, Result};
use pci_spec as spec;
use std::collections::BTreeMap;
use std::path::Path;
use vfio_bindings::bindings::vfio::VFIO_PCI_CONFIG_REGION_INDEX as CONFIG;

/// Extended capabilities of the functions a PF's SR-IOV enables.
const HIDDEN: [u16; 2] = [spec::EXT_CAP_SRIOV, spec::EXT_CAP_VF_REBAR];

/// A PCI function, alone in an I/O address space of its own, and without
/// its VFs: configuration space skips its SR-IOV and VF Resizable BAR
/// capabilities.
#[derive(Debug)]
pub struct Function {
    dev: Device,
    ioas: Ioas,
    /// The extended capability headers that skip the hidden capabilities.
    headers: BTreeMap<u16, u32>,
}

impl Function {
    /// Opens the function at sysfs path `dev`, such as
    /// `/sys/bus/pci/devices/0000:01:00.0`, with its DMA in a new, empty
    /// address space.
    pub fn open(dev: &Path) -> Result<Self> {
        let iommufd = Iommufd::open()?;
        let dev = Device::open(dev, &iommufd)?;
        let ioas = Ioas::new(&iommufd)?;
        dev.attach(&ioas)?;
        let mut config = [0; 4096];
        dev.read(CONFIG, 0, &mut config)?;
        let headers = unlinked(|reg| {
            let at = usize::from(reg);
            u32::from_le_bytes(config[at..at + 4].try_into().unwrap())
        });
        Ok(Self { dev, ioas, headers })
    }

    /// The function's VFIO device.
    pub const fn device(&self) -> &Device {
        &self.dev
    }

    /// The address space its DMA reaches.
    pub const fn ioas(&self) -> &Ioas {
        &self.ioas
    }

    /// Reads configuration space at `offset`.
    pub fn read_config(&self, offset: u64, data: &mut [u8]) -> Result<()> {
        self.dev.read(CONFIG, offset, data)?;
        overlay(&self.headers, offset, data);
        Ok(())
    }

    /// The DW of configuration space at `reg`.
    pub fn config_u32(&self, reg: u16) -> Result<u32> {
        let mut b = [0; 4];
        self.read_config(u64::from(reg), &mut b)?;
        Ok(u32::from_le_bytes(b))
    }
}

/// The extended capability headers, by offset, that skip the hidden
/// capabilities; one at 0x100, where the list must start, becomes a null
/// capability.
fn unlinked(config: impl Fn(u16) -> u32) -> BTreeMap<u16, u32> {
    let caps: Vec<(u16, u16)> = spec::ext_caps(&config).collect();
    let shown = |&&(id, _): &&(u16, u16)| !HIDDEN.contains(&id);
    let mut headers = BTreeMap::new();
    for (i, &(id, at)) in caps.iter().enumerate() {
        let hidden = HIDDEN.contains(&id);
        if hidden && at != spec::EXT_CAPS {
            continue;
        }
        let next = caps[i + 1..].iter().find(shown).map_or(0, |&(_, at)| at);
        let own = if hidden { 0 } else { config(at) & 0xf_ffff };
        headers.insert(at, own | u32::from(next) << 20);
    }
    headers
}

/// Overwrites the bytes of `data`, read at `offset`, that `dws` give.
fn overlay(dws: &BTreeMap<u16, u32>, offset: u64, data: &mut [u8]) {
    for (&reg, dw) in dws {
        for (at, b) in (u64::from(reg)..).zip(dw.to_le_bytes()) {
            let i = at.checked_sub(offset).and_then(|i| usize::try_from(i).ok());
            if let Some(d) = i.and_then(|i| data.get_mut(i)) {
                *d = b;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A header for capability `id`, version 1, followed by `next`.
    fn header(id: u16, next: u16) -> u32 {
        u32::from(id) | 1 << 16 | u32::from(next) << 20
    }

    fn config(caps: &[(u16, u16, u16)]) -> impl Fn(u16) -> u32 {
        let caps = caps.to_vec();
        move |reg| {
            let cap = caps.iter().find(|&&(at, _, _)| at == reg);
            cap.map_or(0, |&(_, id, next)| header(id, next))
        }
    }

    #[test]
    fn hidden_capabilities_are_unlinked() {
        let aer = 0x1;
        let headers = unlinked(config(&[
            (0x100, aer, 0x140),
            (0x140, spec::EXT_CAP_SRIOV, 0x180),
            (0x180, spec::EXT_CAP_VF_REBAR, 0x1c0),
            (0x1c0, aer, 0),
        ]));
        let want = [(0x100, header(aer, 0x1c0)), (0x1c0, header(aer, 0))];
        assert_eq!(headers, BTreeMap::from(want));
    }

    #[test]
    fn reads_of_any_size_see_the_headers() {
        let dws = BTreeMap::from([(0x100, 0x4433_2211)]);
        let mut data = [0; 4];
        overlay(&dws, 0xfe, &mut data);
        assert_eq!(data, [0, 0, 0x11, 0x22]);
        let mut byte = [0];
        overlay(&dws, 0x103, &mut byte);
        assert_eq!(byte, [0x44]);
    }

    #[test]
    fn a_hidden_first_capability_becomes_null() {
        let headers = unlinked(config(&[
            (0x100, spec::EXT_CAP_SRIOV, 0x140),
            (0x140, 0x1, 0),
        ]));
        assert_eq!(headers[&0x100], 0x140 << 20);
    }
}
