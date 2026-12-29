use crate::{CAP_PTR, COMMAND, EXT_CAPS, STATUS_CAP_LIST};

/// The capabilities of a function, as (id, offset), whose configuration
/// space `read` gives a DW at a time.
pub fn caps<F: FnMut(u16) -> u32>(mut read: F) -> impl Iterator<Item = (u8, u16)> {
    let mut ptr = if read(COMMAND) & STATUS_CAP_LIST != 0 {
        read(CAP_PTR) as u16 & 0xfc
    } else {
        0
    };
    // The list is in the 48 DWs after the header; anything longer loops.
    std::iter::from_fn(move || {
        if ptr < 0x40 {
            return None;
        }
        let at = ptr;
        let head = read(at);
        ptr = (head >> 8) as u16 & 0xfc;
        Some((head as u8, at))
    })
    .take(48)
}

/// The offset of the first capability with ID `id`.
pub fn find_cap<F: FnMut(u16) -> u32>(read: F, id: u8) -> Option<u16> {
    caps(read).find(|&(cap, _)| cap == id).map(|(_, at)| at)
}

/// The extended capabilities of a PCI Express function, as (id, offset).
pub fn ext_caps<F: FnMut(u16) -> u32>(mut read: F) -> impl Iterator<Item = (u16, u16)> {
    let mut ptr = EXT_CAPS;
    // The list is in the 960 DWs after the first; anything longer loops.
    std::iter::from_fn(move || {
        if ptr < EXT_CAPS {
            return None;
        }
        let at = ptr;
        let head = read(at);
        if head == 0 || head == !0 {
            return None;
        }
        ptr = (head >> 20) as u16 & 0xffc;
        Some((head as u16, at))
    })
    .take(960)
}

/// The offset of the first extended capability with ID `id`.
pub fn find_ext_cap<F: FnMut(u16) -> u32>(read: F, id: u16) -> Option<u16> {
    ext_caps(read).find(|&(cap, _)| cap == id).map(|(_, at)| at)
}
