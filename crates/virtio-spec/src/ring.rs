//! Split virtqueues (virtio 1.4, 2.7): where each field of the descriptor
//! table and the rings is, given where the driver put them and the queue's
//! size, and a descriptor's bytes.

/// struct `virtq_desc`'s length.
pub const DESC_LEN: u64 = 16;
/// struct `virtq_used_elem`'s length.
pub const USED_ELEM_LEN: u64 = 8;
/// Offset of `flags` in either ring.
pub const FLAGS: u64 = 0;
/// Offset of `idx` in either ring.
pub const IDX: u64 = 2;

/// Descriptor `i` of the table at `desc`.
pub fn desc(desc: u64, i: u16) -> u64 {
    desc + DESC_LEN * u64::from(i)
}

/// The entry of the available ring at `avail` that index `idx` names.
pub fn avail_entry(avail: u64, size: u16, idx: u16) -> u64 {
    avail + 4 + 2 * u64::from(idx % size)
}

/// `used_event`, after the available ring.
pub fn used_event(avail: u64, size: u16) -> u64 {
    avail + 4 + 2 * u64::from(size)
}

/// The element of the used ring at `used` that index `idx` names.
pub fn used_elem(used: u64, size: u16, idx: u16) -> u64 {
    used + 4 + USED_ELEM_LEN * u64::from(idx % size)
}

/// `avail_event`, after the used ring.
pub fn avail_event(used: u64, size: u16) -> u64 {
    used + 4 + USED_ELEM_LEN * u64::from(size)
}

/// struct `virtq_desc` (2.7.5).
pub fn descriptor(addr: u64, len: u32, flags: u16, next: u16) -> [u8; 16] {
    let mut d = [0; 16];
    d[..8].copy_from_slice(&addr.to_le_bytes());
    d[8..12].copy_from_slice(&len.to_le_bytes());
    d[12..14].copy_from_slice(&flags.to_le_bytes());
    d[14..].copy_from_slice(&next.to_le_bytes());
    d
}

/// Whether a ring's event index asks for a notification when its index
/// moves from `old` to `new`: `vring_need_event` (2.7.10).
pub const fn need_event(event: u16, new: u16, old: u16) -> bool {
    new.wrapping_sub(event).wrapping_sub(1) < new.wrapping_sub(old)
}
