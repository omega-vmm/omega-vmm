//! The BARs of a function on this host as dma-bufs, which iommufd maps for
//! the DMA of another: it maps no BAR by its address in this process.
//!
//! Linux 6.19 is the first to export them, with `CONFIG_PCI_P2PDMA`.

use log::warn;
use pci::msix::Location;
use pci_spec::{self as spec, msix};
use std::fs::File;
use std::ops::Range;
use std::sync::{Arc, Once, OnceLock};
use vfio_bindings::bindings::vfio::{
    VFIO_PCI_CONFIG_REGION_INDEX as CONFIG, VFIO_REGION_INFO_FLAG_MMAP,
};
use vfio_ioctls::{VfioDevice, VfioRegionDmaRange, VfioRegionInfoCap};

/// Part of a BAR as a dma-buf.
#[derive(Clone, Debug)]
pub struct DmaBuf {
    /// Where in the BAR it is.
    pub range: Range<u64>,
    pub file: Arc<File>,
}

/// BAR `index` of `device`, but for the MSI-X table and PBA, which are the VMM's:
/// one dma-buf for each part, as iommufd maps none of several ranges.
pub(crate) fn export(device: &VfioDevice, index: u32) -> Vec<DmaBuf> {
    if device.get_region_flags(index) & VFIO_REGION_INFO_FLAG_MMAP == 0 {
        return Vec::new();
    }
    let whole = 0..device.get_region_size(index);
    let sparse = (device.get_region_caps(index).into_iter()).find_map(|cap| match cap {
        VfioRegionInfoCap::SparseMmap(s) => Some(s.areas),
        VfioRegionInfoCap::Type(_)
        | VfioRegionInfoCap::MsixMappable
        | VfioRegionInfoCap::Nvlink2Ssatgt(_)
        | VfioRegionInfoCap::Nvlink2Lnkspd(_) => None,
    });
    let areas = sparse.map_or_else(
        || vec![whole],
        |areas| areas.iter().map(|a| a.offset..a.offset + a.size).collect(),
    );
    let config = |reg: u16| {
        let mut b = [0; 4];
        device.region_read(CONFIG, &mut b, reg.into());
        u32::from_le_bytes(b)
    };
    // SAFETY: sysconf takes no pointers.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.cast_unsigned();
    let mut out = Vec::new();
    for range in without(&areas, &msix(config, index), page) {
        let part = VfioRegionDmaRange {
            offset: range.start,
            length: range.end - range.start,
        };
        match device.export_dma_buf(index, &[part], (libc::O_RDWR | libc::O_CLOEXEC) as u32) {
            Ok(Some(file)) => out.push(DmaBuf {
                range,
                file: Arc::new(file),
            }),
            Ok(None) => {
                unsupported(device);
                break;
            }
            Err(e) => warn!("BAR{index} at {range:x?}: no peer can reach it: {e}"),
        }
    }
    out
}

/// Warns once, of the second function: one alone has no peer to miss.
fn unsupported(device: &VfioDevice) {
    static FIRST: OnceLock<usize> = OnceLock::new();
    static WARNED: Once = Once::new();
    let this = std::ptr::from_ref(device).addr();
    if *FIRST.get_or_init(|| this) != this {
        WARNED.call_once(|| {
            warn!(
                "VFIO: this kernel exports no BARs as dma-bufs, so passed-through devices do \
                 not reach each other's: that takes Linux 6.19 with CONFIG_PCI_P2PDMA"
            );
        });
    }
}

/// Where the MSI-X table and PBA are in BAR `index`.
fn msix(read: impl Fn(u16) -> u32, index: u32) -> Vec<Range<u64>> {
    let Some(cap) = spec::find_cap(&read, spec::CAP_MSIX) else {
        return Vec::new();
    };
    let vectors = u64::from(msix::table_size(read(cap)));
    [
        (msix::TABLE, vectors * msix::ENTRY as u64),
        (msix::PBA, vectors.div_ceil(64) * 8),
    ]
    .into_iter()
    .map(|(reg, len)| (Location::from_register(read(cap + reg)), len))
    .filter(|(at, _)| at.bar == index as usize)
    .map(|(at, len)| at.offset..at.offset + len)
    .collect()
}

/// The whole pages of `areas` that hold nothing of `hidden`.
fn without(areas: &[Range<u64>], hidden: &[Range<u64>], page: u64) -> Vec<Range<u64>> {
    let mut left: Vec<_> = (areas.iter())
        .map(|a| a.start.next_multiple_of(page)..a.end & !(page - 1))
        .collect();
    for h in hidden {
        let (start, end) = (h.start & !(page - 1), h.end.next_multiple_of(page));
        left = (left.into_iter())
            .flat_map(|a| [a.start..a.end.min(start), a.start.max(end)..a.end])
            .collect();
    }
    left.retain(|a| !a.is_empty());
    left
}

#[cfg(test)]
#[expect(clippy::single_range_in_vec_init, reason = "lists of ranges")]
mod tests {
    use super::*;

    const PAGE: u64 = 0x1000;

    /// What is left of a 64 KiB BAR.
    fn of(hidden: &[Range<u64>], page: u64) -> Vec<Range<u64>> {
        without(&[0..0x1_0000], hidden, page)
    }

    #[test]
    fn a_page_of_the_msix_table_is_left_out() {
        let of = |hidden: &[_]| of(hidden, PAGE);
        assert_eq!(of(&[]), [0..0x1_0000]);
        assert_eq!(of(&[0x2000..0x2010]), [0..0x2000, 0x3000..0x1_0000]);
        assert_eq!(
            of(&[0x2ff0..0x3010, 0x3800..0x3808]),
            [0..0x2000, 0x4000..0x1_0000]
        );
        assert_eq!(of(&[0..0x10, 0xf000..0xf008]), [0x1000..0xf000]);
    }

    #[test]
    fn a_table_in_the_only_page_leaves_nothing() {
        assert_eq!(of(&[0x2000..0x2010], 0x1_0000), []);
    }

    #[test]
    fn only_whole_pages_are_left() {
        assert_eq!(without(&[0..0x800], &[], PAGE), []);
        assert_eq!(
            without(&[0x800..0x2800, 0x4000..0x5000], &[], PAGE),
            [0x1000..0x2000, 0x4000..0x5000]
        );
    }

    #[test]
    fn the_msix_table_and_pba_are_where_the_capability_says() {
        let read = |reg| match reg {
            spec::COMMAND => spec::STATUS_CAP_LIST,
            spec::CAP_PTR => 0x40,
            // 65 vectors.
            0x40 => 64 << 16 | u32::from(spec::CAP_MSIX),
            0x44 => 0x2000 | 4,
            0x48 => 0x3000 | 2,
            _ => 0,
        };
        assert_eq!(msix(read, 4), [0x2000..0x2410]);
        assert_eq!(msix(read, 2), [0x3000..0x3010]);
        assert_eq!(msix(read, 0), []);
    }
}
