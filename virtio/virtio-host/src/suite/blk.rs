//! A virtio-blk driver over `Driver`, and the tests every block device
//! passes: one with `SECTORS` sectors, serial "0001" and 128-entry queues.

use crate::{Buf, Driver, Function, NOWHERE, PAGE, pattern};
use virtio_bindings::virtio_blk::{
    VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_F_SEG_MAX, VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK,
    VIRTIO_BLK_S_UNSUPP, VIRTIO_BLK_T_DISCARD, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_GET_ID,
    VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT,
};
use virtio_bindings::virtio_config::VIRTIO_F_VERSION_1;

pub const SECTOR: usize = 512;
pub const SECTORS: u64 = 2048;
pub const QSIZE: u16 = 128;
pub const SERIAL: &[u8] = b"0001";
pub const FEATURES: u64 =
    1 << VIRTIO_F_VERSION_1 | 1 << VIRTIO_BLK_F_FLUSH | 1 << VIRTIO_BLK_F_SEG_MAX;

/// A flush.
pub fn nop<F: Function>(d: &mut Driver<F>) -> (Vec<Buf>, u32) {
    let hdr = d.header(VIRTIO_BLK_T_FLUSH, 0);
    (vec![hdr, d.status_buf()], 1)
}

pub trait Blk {
    fn header(&mut self, ty: u32, sector: u64) -> Buf;
    fn status_buf(&mut self) -> Buf;
    /// The status byte, last in the chain, and the used length.
    fn status_of(&mut self, bufs: &[Buf]) -> (u32, u32);
    fn request(&mut self, ty: u32, sector: u64, data: &[Buf]) -> (u32, u32);
    fn write(&mut self, sector: u64, data: &[u8]) -> u32;
    fn read(&mut self, sector: u64, len: usize) -> (u32, Vec<u8>);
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
        Buf {
            addr,
            len: 1,
            write: true,
        }
    }

    fn status_of(&mut self, bufs: &[Buf]) -> (u32, u32) {
        let len = self.run(0, bufs);
        let last = bufs.last().unwrap();
        (
            u32::from(self.mem(last.addr + u64::from(last.len) - 1, 1)[0]),
            len,
        )
    }

    fn request(&mut self, ty: u32, sector: u64, data: &[Buf]) -> (u32, u32) {
        let mut bufs = vec![self.header(ty, sector)];
        bufs.extend(data);
        bufs.push(self.status_buf());
        self.status_of(&bufs)
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> u32 {
        let buf = self.data(data, 0);
        let (status, len) = self.request(VIRTIO_BLK_T_OUT, sector, &[buf]);
        assert_eq!(len, 1, "only the status written");
        status
    }

    fn read(&mut self, sector: u64, len: usize) -> (u32, Vec<u8>) {
        let buf = self.buffer(len, true);
        let (status, _) = self.request(VIRTIO_BLK_T_IN, sector, &[buf]);
        (status, self.mem(buf.addr, len))
    }
}

fn ready<F: Function>(new: fn() -> F) -> Driver<F> {
    Driver::ready(new(), FEATURES)
}

pub fn device_configuration<F: Function>(new: fn() -> F) {
    let mut d = ready(new);
    assert_eq!(d.device_cfg(0, 8), SECTORS, "capacity");
    assert_eq!(d.device_cfg(0xc, 4), u64::from(QSIZE) - 2, "seg_max");
}

pub fn writes_read_back<F: Function>(new: fn() -> F) {
    let mut d = ready(new);
    let data = pattern(1, 8 * SECTOR);
    assert_eq!(d.write(10, &data), VIRTIO_BLK_S_OK);
    let (status, back) = d.read(10, data.len());
    assert_eq!(status, VIRTIO_BLK_S_OK);
    assert_eq!(back, data);

    let last = pattern(2, SECTOR);
    assert_eq!(d.write(SECTORS - 1, &last), VIRTIO_BLK_S_OK);
    assert_eq!(d.read(SECTORS - 1, SECTOR).1, last);
    assert!(d.read(10, SECTOR).1 == data[..SECTOR], "the rest untouched");
}

pub fn data_may_span_descriptors_and_pages<F: Function>(new: fn() -> F) {
    let mut d = ready(new);
    let data = pattern(3, 6 * SECTOR);
    d.alloc(PAGE - 0x104, 1);
    let pieces = [SECTOR, 4 * SECTOR, SECTOR];
    let mut at = 0;
    let out: Vec<Buf> = pieces
        .iter()
        .map(|&n| {
            at += n;
            d.data(&data[at - n..at], 0)
        })
        .collect();
    assert_eq!(d.request(VIRTIO_BLK_T_OUT, 100, &out), (VIRTIO_BLK_S_OK, 1));

    let into: Vec<Buf> = pieces.iter().rev().map(|&n| d.buffer(n, true)).collect();
    let (status, len) = d.request(VIRTIO_BLK_T_IN, 100, &into);
    assert_eq!((status, len), (VIRTIO_BLK_S_OK, data.len() as u32 + 1));
    let back: Vec<u8> = into
        .iter()
        .flat_map(|b| d.mem(b.addr, b.len as usize))
        .collect();
    assert_eq!(back, data);
}

pub fn buffers_may_lie_at_any_byte<F: Function>(new: fn() -> F) {
    let mut d = ready(new);
    let data = pattern(4, 3 * SECTOR);
    let hdr = d.header(VIRTIO_BLK_T_OUT, 20);
    let mut joined = d.mem(hdr.addr, 16);
    joined.extend(&data[..SECTOR + 3]);
    let first = d.data(&joined, 1);
    let rest = d.data(&data[SECTOR + 3..], 3);
    let status = d.status_buf();
    assert_eq!(d.status_of(&[first, rest, status]), (VIRTIO_BLK_S_OK, 1));

    let into = d.alloc(data.len() as u64 + 8, 4) + 2;
    let pieces = [
        Buf {
            addr: into,
            len: 7,
            write: true,
        },
        Buf {
            addr: into + 7,
            len: data.len() as u32 - 7 + 1,
            write: true,
        },
    ];
    let hdr = d.header(VIRTIO_BLK_T_IN, 20);
    let (status, len) = d.status_of(&[hdr, pieces[0], pieces[1]]);
    assert_eq!((status, len), (VIRTIO_BLK_S_OK, data.len() as u32 + 1));
    assert_eq!(d.mem(into, data.len()), data);
}

pub fn the_status_byte_alone_is_written<F: Function>(new: fn() -> F) {
    let mut d = ready(new);
    let hdr = d.header(VIRTIO_BLK_T_FLUSH, 0);
    let around = d.alloc(8, 4);
    d.set_mem(around, &[0xaa; 8]);
    for at in 0..4 {
        let status = Buf {
            addr: around + 2 + at,
            len: 1,
            write: true,
        };
        assert_eq!(d.status_of(&[hdr, status]), (VIRTIO_BLK_S_OK, 1));
        let mut want = [0xaa; 8];
        for i in 0..=at as usize {
            want[2 + i] = VIRTIO_BLK_S_OK as u8;
        }
        assert_eq!(d.mem(around, 8), want);
    }
}

pub fn get_id_returns_the_serial<F: Function>(new: fn() -> F) {
    let mut d = ready(new);
    let mut serial = [0; 20];
    serial[..SERIAL.len()].copy_from_slice(SERIAL);
    for len in [20, 3] {
        let id = d.buffer(len, true);
        d.set_mem(id.addr, &vec![0xff; len]);
        assert_eq!(
            d.request(VIRTIO_BLK_T_GET_ID, 0, &[id]),
            (VIRTIO_BLK_S_OK, len as u32 + 1)
        );
        assert_eq!(d.mem(id.addr, len), serial[..len]);
    }
}

pub fn flush_succeeds_and_other_types_are_unsupported<F: Function>(new: fn() -> F) {
    let mut d = ready(new);
    assert_eq!(d.request(VIRTIO_BLK_T_FLUSH, 0, &[]), (VIRTIO_BLK_S_OK, 1));
    let data = d.buffer(SECTOR, false);
    assert_eq!(
        d.request(VIRTIO_BLK_T_DISCARD, 0, &[data]),
        (VIRTIO_BLK_S_UNSUPP, 1)
    );
}

pub fn requests_past_the_disk_fail_untouched<F: Function>(new: fn() -> F) {
    let mut d = ready(new);
    let last = pattern(5, SECTOR);
    assert_eq!(d.write(SECTORS - 1, &last), VIRTIO_BLK_S_OK);
    assert_eq!(d.read(SECTORS, SECTOR).0, VIRTIO_BLK_S_IOERR);
    assert_eq!(
        d.write(SECTORS - 1, &pattern(6, 2 * SECTOR)),
        VIRTIO_BLK_S_IOERR
    );
    assert_eq!(d.write(u64::MAX, &pattern(6, SECTOR)), VIRTIO_BLK_S_IOERR);
    assert!(d.read(SECTORS - 1, SECTOR).1 == last, "untouched");
}

pub fn partial_sectors_fail<F: Function>(new: fn() -> F) {
    let mut d = ready(new);
    let short = d.buffer(SECTOR - 4, false);
    assert_eq!(
        d.request(VIRTIO_BLK_T_OUT, 0, &[short]).0,
        VIRTIO_BLK_S_IOERR
    );
    let short = Buf {
        write: true,
        ..short
    };
    assert_eq!(
        d.request(VIRTIO_BLK_T_IN, 0, &[short]).0,
        VIRTIO_BLK_S_IOERR
    );

    let hdr = d.header(VIRTIO_BLK_T_FLUSH, 0);
    let half = Buf { len: 8, ..hdr };
    let status = d.status_buf();
    assert_eq!(
        d.status_of(&[half, status]),
        (VIRTIO_BLK_S_IOERR, 1),
        "header cut short"
    );
}

pub fn unreadable_data_fails_the_request<F: Function>(new: fn() -> F) {
    let mut d = ready(new);
    let nowhere = Buf {
        addr: NOWHERE,
        len: SECTOR as u32,
        write: false,
    };
    assert_eq!(
        d.request(VIRTIO_BLK_T_OUT, 0, &[nowhere]).0,
        VIRTIO_BLK_S_IOERR
    );
}

pub fn the_disk_survives_a_reset<F: Function>(new: fn() -> F) {
    let mut d = ready(new);
    let data = pattern(9, SECTOR);
    assert_eq!(d.write(1, &data), VIRTIO_BLK_S_OK);
    d.restart();
    assert_eq!(d.read(1, SECTOR).1, data);
}

/// The tests above for the device `$new()` makes.
#[macro_export]
macro_rules! virtio_blk_tests {
    ($new:expr) => {
        mod virtio_blk {
            use super::*;

            $crate::tests!(blk, $new;
                device_configuration,
                writes_read_back,
                data_may_span_descriptors_and_pages,
                buffers_may_lie_at_any_byte,
                the_status_byte_alone_is_written,
                get_id_returns_the_serial,
                flush_succeeds_and_other_types_are_unsupported,
                requests_past_the_disk_fail_untouched,
                partial_sectors_fail,
                unreadable_data_fails_the_request,
                the_disk_survives_a_reset,
            );
        }
    };
}
