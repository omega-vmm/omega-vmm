//! Requests to a block device (virtio 1.4, 5.2).

use crate::{Buf, Driver};
use pci_testing::Function;
use virtio_bindings::virtio_blk::{VIRTIO_BLK_S_OK, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT};

/// The unit of `sector` in a request (5.2.6).
pub const SECTOR: usize = 512;

/// The driver of a block device.
pub trait Blk {
    /// `struct virtio_blk_req`'s header (5.2.6).
    fn header(&mut self, ty: u32, sector: u64) -> Buf;
    fn status_buf(&mut self) -> Buf;
    /// The status byte, last in the chain, and the used length.
    fn status_of(&mut self, q: u16, bufs: &[Buf]) -> (u32, u32);
    fn request_on(&mut self, q: u16, ty: u32, sector: u64, data: &[Buf]) -> (u32, u32);
    fn request(&mut self, ty: u32, sector: u64, data: &[Buf]) -> (u32, u32);
    fn write_on(&mut self, q: u16, sector: u64, data: &[u8]) -> u32;
    fn write(&mut self, sector: u64, data: &[u8]) -> u32;
    fn read_on(&mut self, q: u16, sector: u64, len: usize) -> (u32, Vec<u8>);
    fn read(&mut self, sector: u64, len: usize) -> (u32, Vec<u8>);
    /// A discard or write zeroes request of one segment (5.2.6); its status.
    fn range(&mut self, ty: u32, sector: u64, sectors: u32, flags: u32) -> u32;
}

/// `struct virtio_blk_discard_write_zeroes` (5.2.6).
#[must_use]
pub fn segment(sector: u64, sectors: u32, flags: u32) -> [u8; 16] {
    let mut s = [0; 16];
    s[..8].copy_from_slice(&sector.to_le_bytes());
    s[8..12].copy_from_slice(&sectors.to_le_bytes());
    s[12..].copy_from_slice(&flags.to_le_bytes());
    s
}

impl<F: Function> Blk for Driver<F> {
    fn header(&mut self, ty: u32, sector: u64) -> Buf {
        let mut h = Vec::with_capacity(16);
        h.extend(ty.to_le_bytes());
        h.extend(0_u32.to_le_bytes());
        h.extend(sector.to_le_bytes());
        self.data(&h, 0)
    }

    fn status_buf(&mut self) -> Buf {
        let addr = self.alloc(1, 1);
        self.set_mem(addr, &[0xff]);
        Buf::writable(addr, 1)
    }

    fn status_of(&mut self, q: u16, bufs: &[Buf]) -> (u32, u32) {
        let len = self.run(q, bufs);
        let last = bufs.last().unwrap();
        let status = self.mem(last.addr + u64::from(last.len) - 1, 1)[0];
        (u32::from(status), len)
    }

    fn request_on(&mut self, q: u16, ty: u32, sector: u64, data: &[Buf]) -> (u32, u32) {
        let mut bufs = vec![self.header(ty, sector)];
        bufs.extend(data);
        bufs.push(self.status_buf());
        self.status_of(q, &bufs)
    }

    fn request(&mut self, ty: u32, sector: u64, data: &[Buf]) -> (u32, u32) {
        self.request_on(0, ty, sector, data)
    }

    fn write_on(&mut self, q: u16, sector: u64, data: &[u8]) -> u32 {
        let buf = self.data(data, 0);
        let (status, len) = self.request_on(q, VIRTIO_BLK_T_OUT, sector, &[buf]);
        assert_eq!(len, 1, "only the status written");
        status
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> u32 {
        self.write_on(0, sector, data)
    }

    fn read_on(&mut self, q: u16, sector: u64, len: usize) -> (u32, Vec<u8>) {
        let buf = self.buffer(len, true);
        let (status, used) = self.request_on(q, VIRTIO_BLK_T_IN, sector, &[buf]);
        if status == VIRTIO_BLK_S_OK {
            assert_eq!(used, len as u32 + 1, "data and status written");
        }
        (status, self.mem(buf.addr, len))
    }

    fn read(&mut self, sector: u64, len: usize) -> (u32, Vec<u8>) {
        self.read_on(0, sector, len)
    }

    fn range(&mut self, ty: u32, sector: u64, sectors: u32, flags: u32) -> u32 {
        let segment = self.data(&segment(sector, sectors, flags), 0);
        let (status, len) = self.request(ty, 0, &[segment]);
        assert_eq!(len, 1, "only the status written");
        status
    }
}
