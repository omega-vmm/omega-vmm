//! What virtio 1.4 asks of a block device (5.2).

use crate::driver::blk::{Blk, SECTOR, segment};
use crate::{Buf, Driver};
use pci_testing::{Function, NOWHERE, PAGE, pattern};
use std::collections::HashMap;
use virtio_bindings::virtio_blk::{
    VIRTIO_BLK_F_DISCARD, VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_F_MQ, VIRTIO_BLK_F_RO,
    VIRTIO_BLK_F_SECURE_ERASE, VIRTIO_BLK_F_SEG_MAX, VIRTIO_BLK_F_WRITE_ZEROES, VIRTIO_BLK_F_ZONED,
    VIRTIO_BLK_ID_BYTES, VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK, VIRTIO_BLK_S_UNSUPP,
    VIRTIO_BLK_T_DISCARD, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_GET_ID, VIRTIO_BLK_T_IN,
    VIRTIO_BLK_T_OUT, VIRTIO_BLK_T_SECURE_ERASE, VIRTIO_BLK_T_WRITE_ZEROES,
    VIRTIO_BLK_T_ZONE_APPEND, VIRTIO_BLK_T_ZONE_RESET_ALL, VIRTIO_BLK_WRITE_ZEROES_FLAG_UNMAP,
};

/// A block device under test, and the disk it serves.
#[derive(Debug)]
pub struct Disk<F> {
    pub new: fn() -> F,
    pub sectors: u64,
    pub serial: &'static [u8],
}

/// What the chip offers.
pub const FEATURES: u64 =
    virtio_spec::platform::CHIP | 1 << VIRTIO_BLK_F_FLUSH | 1 << VIRTIO_BLK_F_SEG_MAX;

/// `VIRTIO_BLK_T_GET_LIFETIME` and its feature.
const T_GET_LIFETIME: u32 = 10;
const F_LIFETIME: u32 = 15;

/// Offsets in `struct virtio_blk_config` (5.2.4).
const CAPACITY: u64 = 0;
const SEG_MAX: u64 = 12;
const UNUSED0: u64 = 33;
const NUM_QUEUES: u64 = 34;
const MAX_DISCARD_SECTORS: u64 = 36;
const MAX_DISCARD_SEG: u64 = 40;
const DISCARD_SECTOR_ALIGNMENT: u64 = 44;
const MAX_WRITE_ZEROES_SECTORS: u64 = 48;
const MAX_WRITE_ZEROES_SEG: u64 = 52;
const UNUSED1: u64 = 57;

/// A device ID request, the status after the ID in one buffer.
pub fn nop<F: Function>(d: &mut Driver<F>) -> (Vec<Buf>, u32) {
    let hdr = d.header(VIRTIO_BLK_T_GET_ID, 0);
    let id = d.buffer(VIRTIO_BLK_ID_BYTES as usize + 1, true);
    (vec![hdr, id], VIRTIO_BLK_ID_BYTES + 1)
}

/// With every feature the device offers.
fn ready<F: Function>(disk: &Disk<F>) -> Driver<F> {
    let mut d = Driver::new((disk.new)());
    let offered = d.device_features();
    d.start(offered);
    d
}

/// 5.2.5.2: the device offers `VIRTIO_BLK_F_FLUSH`, as it should, and
/// zeroes `unused0` and `unused1`.
///
/// 5.2.4: `capacity` is in sectors,
/// `seg_max` leaves room for the header and status, and `num_queues`
/// counts the request queues (5.2.2); 2.5.2: all before `FEATURES_OK`.
/// 5.2.5: discard and write zeroes requests have limits.
/// 4.1.3.2: `capacity`'s halves read independently, in either order.
pub fn device_configuration<F: Function>(disk: &Disk<F>) {
    let mut d = Driver::new((disk.new)());
    let offered = d.device_features();
    assert_ne!(offered & 1 << VIRTIO_BLK_F_FLUSH, 0, "VIRTIO_BLK_F_FLUSH");
    let low = d.device_cfg(CAPACITY, 4);
    let high = d.device_cfg(CAPACITY + 4, 4);
    assert_eq!(high << 32 | low, disk.sectors, "capacity");
    assert_eq!(d.device_cfg(CAPACITY + 4, 4), high);
    assert_eq!(d.device_cfg(CAPACITY, 4), low);
    if offered & 1 << VIRTIO_BLK_F_SEG_MAX != 0 {
        let seg_max = d.device_cfg(SEG_MAX, 4);
        assert!(
            (1..=u64::from(d.vqs[0].size) - 2).contains(&seg_max),
            "seg_max {seg_max}"
        );
    }
    let queues = d.vqs.len() as u64;
    if offered & 1 << VIRTIO_BLK_F_MQ != 0 {
        assert_eq!(d.device_cfg(NUM_QUEUES, 2), queues, "num_queues");
    } else {
        assert_eq!(queues, 1, "one request queue");
    }
    if offered & 1 << VIRTIO_BLK_F_DISCARD != 0 {
        for at in [
            MAX_DISCARD_SECTORS,
            MAX_DISCARD_SEG,
            DISCARD_SECTOR_ALIGNMENT,
        ] {
            assert_ne!(d.device_cfg(at, 4), 0, "discard limit at {at}");
        }
    }
    if offered & 1 << VIRTIO_BLK_F_WRITE_ZEROES != 0 {
        for at in [MAX_WRITE_ZEROES_SECTORS, MAX_WRITE_ZEROES_SEG] {
            assert_ne!(d.device_cfg(at, 4), 0, "write zeroes limit at {at}");
        }
    }
    let len = d.device_len();
    if len > UNUSED0 {
        assert_eq!(d.device_cfg(UNUSED0, 1), 0, "unused0");
    }
    if len >= UNUSED1 + 3 {
        for at in UNUSED1..UNUSED1 + 3 {
            assert_eq!(d.device_cfg(at, 1), 0, "unused1");
        }
    }
}

/// 5.2.6: an OUT request writes `data` at `sector`, which an IN request
/// reads back, writing it and the status.
pub fn writes_read_back<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    let data = pattern(1, 8 * SECTOR);
    assert_eq!(d.write(10, &data), VIRTIO_BLK_S_OK);
    let (status, back) = d.read(10, data.len());
    assert_eq!(status, VIRTIO_BLK_S_OK);
    assert_eq!(back, data);

    let last = pattern(2, SECTOR);
    assert_eq!(d.write(disk.sectors - 1, &last), VIRTIO_BLK_S_OK);
    assert_eq!(d.read(disk.sectors - 1, SECTOR).1, last);
    assert!(d.read(10, SECTOR).1 == data[..SECTOR], "the rest untouched");
}

/// 2.7.4.1: data may come in descriptors of any length, across pages.
pub fn data_may_span_descriptors_and_pages<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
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

/// 2.7.4.1: the header may share a descriptor with data, the status may
/// share one with data, and either may be split; buffers may start at any
/// byte.
pub fn requests_may_be_framed_any_way<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    let data = pattern(4, 3 * SECTOR);
    let hdr = d.header(VIRTIO_BLK_T_OUT, 20);
    let mut joined = d.mem(hdr.addr, 16);
    joined.extend(&data[..SECTOR + 3]);
    let first = d.data(&joined, 1);
    let rest = d.data(&data[SECTOR + 3..], 3);
    let status = d.status_buf();
    assert_eq!(d.status_of(0, &[first, rest, status]), (VIRTIO_BLK_S_OK, 1));

    let into = d.alloc(data.len() as u64 + 8, 4) + 2;
    let pieces = [
        Buf::writable(into, 7),
        Buf::writable(into + 7, data.len() as u32 - 7 + 1),
    ];
    let hdr = d.header(VIRTIO_BLK_T_IN, 20);
    let halves = hdr.pieces(8);
    let (status, len) = d.status_of(0, &[halves[0], halves[1], pieces[0], pieces[1]]);
    assert_eq!((status, len), (VIRTIO_BLK_S_OK, data.len() as u32 + 1));
    assert_eq!(d.mem(into, data.len()), data);
}

/// 5.2.4: a request may have `seg_max` data segments.
pub fn seg_max_segments<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    let segments = if d.has(VIRTIO_BLK_F_SEG_MAX) {
        d.device_cfg(SEG_MAX, 4) as usize
    } else {
        1
    };
    let data = pattern(5, segments * SECTOR);
    let out: Vec<Buf> = data.chunks(SECTOR).map(|s| d.data(s, 0)).collect();
    assert_eq!(d.request(VIRTIO_BLK_T_OUT, 7, &out), (VIRTIO_BLK_S_OK, 1));
    let into: Vec<Buf> = (0..segments).map(|_| d.buffer(SECTOR, true)).collect();
    let (status, len) = d.request(VIRTIO_BLK_T_IN, 7, &into);
    assert_eq!((status, len), (VIRTIO_BLK_S_OK, data.len() as u32 + 1));
    let back: Vec<u8> = into.iter().flat_map(|b| d.mem(b.addr, SECTOR)).collect();
    assert!(back == data, "{segments} segments read back");
}

/// 5.2.6: the status is the last byte of the chain, and the device
/// writes nothing past it.
pub fn the_status_byte_alone_is_written<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    let around = d.alloc(8, 4);
    d.set_mem(around, &[0xaa; 8]);
    for at in 0..4 {
        let hdr = d.header(VIRTIO_BLK_T_FLUSH, 0);
        let status = Buf::writable(around + 2 + at, 1);
        assert_eq!(d.status_of(0, &[hdr, status]), (VIRTIO_BLK_S_OK, 1));
        let mut want = [0xaa; 8];
        for i in 0..=at as usize {
            want[2 + i] = VIRTIO_BLK_S_OK as u8;
        }
        assert_eq!(d.mem(around, 8), want);
    }
}

/// 5.2.6: `VIRTIO_BLK_T_GET_ID` fetches the device ID string, NUL-padded
/// to 20 bytes.
pub fn get_id_returns_the_serial<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    let mut serial = [0; VIRTIO_BLK_ID_BYTES as usize];
    serial[..disk.serial.len()].copy_from_slice(disk.serial);
    let id = d.buffer(serial.len(), true);
    d.set_mem(id.addr, &[0xff; VIRTIO_BLK_ID_BYTES as usize]);
    let want = (VIRTIO_BLK_S_OK, VIRTIO_BLK_ID_BYTES + 1);
    assert_eq!(d.request(VIRTIO_BLK_T_GET_ID, 0, &[id]), want);
    assert_eq!(d.mem(id.addr, serial.len()), serial);
}

/// 5.2.6: a flush succeeds.
pub fn flush_succeeds<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    assert_eq!(d.write(3, &pattern(6, SECTOR)), VIRTIO_BLK_S_OK);
    assert_eq!(d.request(VIRTIO_BLK_T_FLUSH, 0, &[]), (VIRTIO_BLK_S_OK, 1));
}

/// 5.2.6: a request of a type the device does not support gets
/// `VIRTIO_BLK_S_UNSUPP`, writing nothing else; 5.2.6.2: zoned requests
/// must, without `VIRTIO_BLK_F_ZONED`.
pub fn unsupported_requests<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    let offered = d.features;
    let needs = [
        (T_GET_LIFETIME, F_LIFETIME),
        (VIRTIO_BLK_T_DISCARD, VIRTIO_BLK_F_DISCARD),
        (VIRTIO_BLK_T_WRITE_ZEROES, VIRTIO_BLK_F_WRITE_ZEROES),
        (VIRTIO_BLK_T_SECURE_ERASE, VIRTIO_BLK_F_SECURE_ERASE),
    ];
    let zoned = VIRTIO_BLK_T_ZONE_APPEND..=VIRTIO_BLK_T_ZONE_RESET_ALL;
    let types = [2, 3, 5, 6, 7, 9, 12]
        .into_iter()
        .chain(needs.iter().map(|&(t, _)| t))
        .chain(zoned)
        .chain([0x8000_0000, u32::MAX]);
    for ty in types {
        let feature = needs.iter().find(|&&(t, _)| t == ty).map(|&(_, f)| f);
        let feature = feature.or_else(|| (15..=26).contains(&ty).then_some(VIRTIO_BLK_F_ZONED));
        if feature.is_some_and(|f| offered & 1 << f != 0) {
            continue;
        }
        let data = d.buffer(SECTOR, true);
        d.set_mem(data.addr, &[0xaa; SECTOR]);
        let got = d.request(ty, 0, &[data]);
        assert_eq!(got, (VIRTIO_BLK_S_UNSUPP, 1), "type {ty}");
        assert!(
            d.mem(data.addr, SECTOR) == [0xaa; SECTOR],
            "type {ty}: data untouched"
        );
    }
}

/// Each of the discard and write zeroes requests the device offers, with
/// where its most sectors and most segments are.
fn ranges<F: Function>(d: &Driver<F>) -> Vec<(u32, u64, u64)> {
    let discard = (VIRTIO_BLK_T_DISCARD, MAX_DISCARD_SECTORS, MAX_DISCARD_SEG);
    let zero = (
        VIRTIO_BLK_T_WRITE_ZEROES,
        MAX_WRITE_ZEROES_SECTORS,
        MAX_WRITE_ZEROES_SEG,
    );
    let mut all = Vec::new();
    all.extend(d.has(VIRTIO_BLK_F_DISCARD).then_some(discard));
    all.extend(d.has(VIRTIO_BLK_F_WRITE_ZEROES).then_some(zero));
    all
}

/// 5.2.6.2: sectors zeroed read as zeroes, whether or not they may be
/// unmapped, and those around them as before; around sectors discarded too.
pub fn ranges_spare_the_rest<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    for (ty, ..) in ranges(&d) {
        let flags: &[u32] = if ty == VIRTIO_BLK_T_DISCARD {
            &[0]
        } else {
            &[0, VIRTIO_BLK_WRITE_ZEROES_FLAG_UNMAP]
        };
        for &flags in flags {
            for (at, n) in [(0, 64), (1, 1), (3, 30), (8, 8), (63, 1)] {
                let data = pattern(11, 64 * SECTOR);
                assert_eq!(d.write(32, &data), VIRTIO_BLK_S_OK);
                let status = d.range(ty, 32 + at as u64, n as u32, flags);
                assert_eq!(status, VIRTIO_BLK_S_OK, "type {ty}: {n} at {at}");
                let (status, back) = d.read(32, data.len());
                assert_eq!(status, VIRTIO_BLK_S_OK);
                let (start, end) = (at * SECTOR, (at + n) * SECTOR);
                assert!(back[..start] == data[..start], "type {ty}: before {at}");
                assert!(back[end..] == data[end..], "type {ty}: after {at} + {n}");
                if ty == VIRTIO_BLK_T_WRITE_ZEROES {
                    let zeroed = back[start..end].iter().all(|&b| b == 0);
                    assert!(zeroed, "{n} at {at}, flags {flags}");
                }
            }
        }
        assert_eq!(d.range(ty, disk.sectors, 0, 0), VIRTIO_BLK_S_OK, "nothing");
    }
}

/// Discard and write zeroes requests that fail change nothing.
///
/// 5.2.6.2: `VIRTIO_BLK_S_UNSUPP` for unknown flags, and for unmap in a
/// discard. 5.2.6: `VIRTIO_BLK_S_IOERR` for sectors past the disk, and for
/// what 5.2.6.1 forbids: too many sectors or segments, or part of a segment.
pub fn bad_ranges_fail_untouched<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    let last = disk.sectors - 8;
    let data = pattern(12, 8 * SECTOR);
    assert_eq!(d.write(last, &data), VIRTIO_BLK_S_OK);
    for (ty, max_sectors, max_seg) in ranges(&d) {
        let unmap = VIRTIO_BLK_WRITE_ZEROES_FLAG_UNMAP;
        let mut unknown = vec![2, 1 << 31, unmap | 2, u32::MAX];
        unknown.extend((ty == VIRTIO_BLK_T_DISCARD).then_some(unmap));
        for flags in unknown {
            let status = d.range(ty, last, 8, flags);
            assert_eq!(status, VIRTIO_BLK_S_UNSUPP, "type {ty}: flags {flags:#x}");
        }
        for (sector, n) in [
            (last, 9),
            (disk.sectors, 1),
            (disk.sectors + 1, 0),
            (u64::MAX, 1),
            (u64::MAX, 0),
            (1 << 55, 1),
            ((1 << 55) - 1, 1),
            ((1 << 55) - 1, u32::MAX),
        ] {
            let status = d.range(ty, sector, n, 0);
            assert_eq!(status, VIRTIO_BLK_S_IOERR, "type {ty}: {n} at {sector}");
        }
        let max = d.device_cfg(max_sectors, 4) as u32;
        if let Some(more) = max.checked_add(1) {
            assert_eq!(d.range(ty, 0, more, 0), VIRTIO_BLK_S_IOERR, "type {ty}");
        }
        let segments = d.device_cfg(max_seg, 4) as usize + 1;
        let one = segment(last, 1, 0);
        let mut lengths = vec![0, 1, 15, 17];
        lengths.extend((segments < 256).then_some(segments * one.len()));
        for len in lengths {
            let segments: Vec<u8> = one.iter().copied().cycle().take(len).collect();
            let bufs: Vec<Buf> = if len == 0 {
                Vec::new()
            } else {
                vec![d.data(&segments, 0)]
            };
            let got = d.request(ty, 0, &bufs);
            assert_eq!(got, (VIRTIO_BLK_S_IOERR, 1), "type {ty}: {len} bytes");
        }
        let nowhere = Buf {
            addr: NOWHERE,
            len: one.len() as u32,
            write: false,
        };
        let got = d.request(ty, 0, &[nowhere]);
        assert_eq!(got, (VIRTIO_BLK_S_IOERR, 1), "type {ty}: unreadable");
        assert!(d.read(last, data.len()).1 == data, "type {ty}: untouched");
    }
}

/// 5.2.6: a device whose driver has not accepted discard and write zeroes
/// requests does not support them.
pub fn ranges_not_negotiated_are_unsupported<F: Function>(disk: &Disk<F>) {
    let mut d = Driver::new((disk.new)());
    let offered = d.device_features();
    let ranges = 1 << VIRTIO_BLK_F_DISCARD | 1 << VIRTIO_BLK_F_WRITE_ZEROES;
    d.start(offered & !ranges);
    let (status, before) = d.read(0, SECTOR);
    assert_eq!(status, VIRTIO_BLK_S_OK);
    for ty in [VIRTIO_BLK_T_DISCARD, VIRTIO_BLK_T_WRITE_ZEROES] {
        assert_eq!(d.range(ty, 0, 1, 0), VIRTIO_BLK_S_UNSUPP, "type {ty}");
    }
    assert_eq!(d.read(0, SECTOR), (VIRTIO_BLK_S_OK, before));
}

/// 5.2.6: `VIRTIO_BLK_S_IOERR` is for driver errors: requests past the
/// disk fail without writing it.
pub fn requests_past_the_disk_fail_untouched<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    let last = pattern(5, SECTOR);
    assert_eq!(d.write(disk.sectors - 1, &last), VIRTIO_BLK_S_OK);
    assert_eq!(d.read(disk.sectors, SECTOR).0, VIRTIO_BLK_S_IOERR);
    assert_eq!(
        d.write(disk.sectors - 1, &pattern(6, 2 * SECTOR)),
        VIRTIO_BLK_S_IOERR
    );
    assert_eq!(d.write(u64::MAX, &pattern(6, SECTOR)), VIRTIO_BLK_S_IOERR);
    assert!(d.read(disk.sectors - 1, SECTOR).1 == last, "untouched");
}

/// 5.2.6: `VIRTIO_BLK_S_IOERR` for data not a whole number of sectors, or
/// a header cut short.
pub fn partial_sectors_fail<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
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
        d.status_of(0, &[half, status]),
        (VIRTIO_BLK_S_IOERR, 1),
        "header cut short"
    );
}

/// 5.2.6: `VIRTIO_BLK_S_IOERR` for a device error: data it cannot read.
pub fn unreadable_data_fails_the_request<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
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

/// 5.2.6: requests in flight together complete, perhaps out of order,
/// each as if alone.
pub fn requests_in_flight_together<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    let n = usize::from(d.vqs[0].size) / 3;
    let mut writes = HashMap::new();
    for i in 0..n {
        let data = pattern(100 + i as u64, SECTOR);
        let hdr = d.header(VIRTIO_BLK_T_OUT, 2 * i as u64);
        let buf = d.data(&data, 0);
        let status = d.status_buf();
        writes.insert(d.add(0, &[hdr, buf, status]), status);
    }
    d.kick(0);
    let used = d.drain(0);
    assert_eq!(used.len(), n);
    for (id, len) in used {
        let status = writes.remove(&(id as u16)).expect("a write in flight");
        assert_eq!(
            (u32::from(d.mem(status.addr, 1)[0]), len),
            (VIRTIO_BLK_S_OK, 1)
        );
    }

    let mut reads = HashMap::new();
    for i in 0..n {
        let hdr = d.header(VIRTIO_BLK_T_IN, 2 * i as u64);
        let buf = d.buffer(SECTOR, true);
        let status = d.status_buf();
        reads.insert(d.add(0, &[hdr, buf, status]), (i, buf));
    }
    d.kick(0);
    let used = d.drain(0);
    assert_eq!(used.len(), n);
    for (id, len) in used {
        let (i, buf) = reads.remove(&(id as u16)).expect("a read in flight");
        assert_eq!(len, SECTOR as u32 + 1);
        assert!(
            d.mem(buf.addr, SECTOR) == pattern(100 + i as u64, SECTOR),
            "sector {}",
            2 * i
        );
    }
}

/// 2.4: a reset resets the device, not the disk.
pub fn the_disk_survives_a_reset<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    let data = pattern(9, SECTOR);
    assert_eq!(d.write(1, &data), VIRTIO_BLK_S_OK);
    d.restart();
    assert_eq!(d.read(1, SECTOR).1, data);
}

/// 5.2.6.2: with `VIRTIO_BLK_F_RO` offered, every write fails with
/// `VIRTIO_BLK_S_IOERR`, writing no data; the rest works.
pub fn a_read_only_device_refuses_writes<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    assert!(d.has(VIRTIO_BLK_F_RO), "VIRTIO_BLK_F_RO");
    let (status, before) = d.read(4, 2 * SECTOR);
    assert_eq!(status, VIRTIO_BLK_S_OK);
    assert_eq!(d.write(4, &pattern(10, 2 * SECTOR)), VIRTIO_BLK_S_IOERR);
    assert_eq!(d.read(4, 2 * SECTOR), (VIRTIO_BLK_S_OK, before));
    assert_eq!(d.request(VIRTIO_BLK_T_FLUSH, 0, &[]), (VIRTIO_BLK_S_OK, 1));
    let (bufs, len) = nop(&mut d);
    assert_eq!(d.run(0, &bufs), len);
}

/// 5.2.2: with `VIRTIO_BLK_F_MQ`, each of `num_queues` request queues
/// serves requests to the one disk.
pub fn every_request_queue_serves_the_disk<F: Function>(disk: &Disk<F>) {
    let mut d = ready(disk);
    assert!(d.has(VIRTIO_BLK_F_MQ), "VIRTIO_BLK_F_MQ");
    let n = d.device_cfg(NUM_QUEUES, 2) as u16;
    assert!(n > 1, "num_queues {n}");
    for q in 0..n {
        let data = pattern(20 + u64::from(q), SECTOR);
        assert_eq!(d.write_on(q, u64::from(q), &data), VIRTIO_BLK_S_OK);
        let other = (q + 1) % n;
        assert_eq!(
            d.read_on(other, u64::from(q), SECTOR),
            (VIRTIO_BLK_S_OK, data)
        );
    }
}

/// The tests every block device passes, for `$disk`, a `Disk`.
#[macro_export]
macro_rules! virtio_blk_tests {
    ($disk:expr) => {
        mod virtio_blk {
            use super::*;

            $crate::tests!(blk, &$disk;
                device_configuration,
                writes_read_back,
                data_may_span_descriptors_and_pages,
                requests_may_be_framed_any_way,
                seg_max_segments,
                the_status_byte_alone_is_written,
                get_id_returns_the_serial,
                flush_succeeds,
                unsupported_requests,
                ranges_spare_the_rest,
                bad_ranges_fail_untouched,
                ranges_not_negotiated_are_unsupported,
                requests_past_the_disk_fail_untouched,
                partial_sectors_fail,
                unreadable_data_fails_the_request,
                requests_in_flight_together,
                the_disk_survives_a_reset,
            );
        }
    };
}
