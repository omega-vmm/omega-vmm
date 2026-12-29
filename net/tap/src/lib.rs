//! Tap interfaces: Ethernet frames to and from the host's network stack.
//! Empty but on Linux.

#![cfg(target_os = "linux")]
#![deny(missing_docs)]

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;

const TUNSETIFF: libc::Ioctl = 0x4004_54ca;
const TUNSETOFFLOAD: libc::Ioctl = 0x4004_54d0;
const TUNSETVNETHDRSZ: libc::Ioctl = 0x4004_54d8;
const TUNSETQUEUE: libc::Ioctl = 0x4004_54d9;
const IFF_TAP: i16 = 0x0002;
const IFF_MULTI_QUEUE: i16 = 0x0100;
const IFF_ATTACH_QUEUE: i16 = 0x0200;
const IFF_DETACH_QUEUE: i16 = 0x0400;
const IFF_NO_PI: i16 = 0x1000;
const IFF_VNET_HDR: i16 = 0x4000;

/// `struct virtio_net_hdr_v1`, which a virtio tap puts before each frame.
pub const VNET_HDR_LEN: usize = 12;

/// Offload for `set_offload`: partial checksums.
pub const TUN_F_CSUM: u32 = 0x01;
/// Offload for `set_offload`: TCP segmentation over IPv4.
pub const TUN_F_TSO4: u32 = 0x02;
/// Offload for `set_offload`: TCP segmentation over IPv6.
pub const TUN_F_TSO6: u32 = 0x04;
/// Offload for `set_offload`: TCP segmentation with ECN.
pub const TUN_F_TSO_ECN: u32 = 0x08;

#[repr(C)]
struct IfReq {
    name: [u8; libc::IFNAMSIZ],
    flags: i16,
    _pad: [u8; 22],
}

impl IfReq {
    const fn new(flags: i16) -> Self {
        Self {
            name: [0; libc::IFNAMSIZ],
            flags,
            _pad: [0; 22],
        }
    }
}

/// Tap `name`, whose reads and writes are whole frames.
pub fn open(name: &str) -> io::Result<File> {
    attach(name, 0, 0)
}

/// `queues` nonblocking queues of tap `name`, each frame behind a
/// `virtio_net_hdr_v1` that carries its offloads. More than one needs a
/// multi-queue tap.
pub fn open_virtio(name: &str, queues: usize) -> io::Result<Vec<File>> {
    let mq = if queues > 1 { IFF_MULTI_QUEUE } else { 0 };
    (0..queues)
        .map(|_| {
            let tap = attach(name, IFF_VNET_HDR | mq, libc::O_NONBLOCK)?;
            let len = libc::c_int::try_from(VNET_HDR_LEN).map_err(io::Error::other)?;
            // SAFETY: TUNSETVNETHDRSZ reads an int.
            check(unsafe { libc::ioctl(tap.as_raw_fd(), TUNSETVNETHDRSZ, &len) })?;
            Ok(tap)
        })
        .collect()
}

/// The offloads, `TUN_F_*`, that frames the tap hands over may use: those
/// the guest can take.
pub fn set_offload(tap: &File, flags: u32) -> io::Result<()> {
    // SAFETY: TUNSETOFFLOAD takes an unsigned int by value.
    check(unsafe { libc::ioctl(tap.as_raw_fd(), TUNSETOFFLOAD, libc::c_ulong::from(flags)) })
}

/// Whether the tap hands received frames to queue `tap`, one of a
/// multi-queue tap's: it spreads them over the queues attached.
pub fn set_queue(tap: &File, attach: bool) -> io::Result<()> {
    let req = IfReq::new(if attach {
        IFF_ATTACH_QUEUE
    } else {
        IFF_DETACH_QUEUE
    });
    // SAFETY: TUNSETQUEUE reads a struct ifreq, which IfReq lays out.
    match check(unsafe { libc::ioctl(tap.as_raw_fd(), TUNSETQUEUE, &req) }) {
        // The queue is that way already.
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => result,
    }
}

fn attach(name: &str, flags: i16, open_flags: libc::c_int) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(open_flags)
        .open("/dev/net/tun")?;
    let mut req = IfReq::new(IFF_TAP | IFF_NO_PI | flags);
    if name.len() >= req.name.len() {
        return Err(io::Error::other(format!("{name}: interface name too long")));
    }
    req.name[..name.len()].copy_from_slice(name.as_bytes());
    // SAFETY: TUNSETIFF reads and writes a struct ifreq, which IfReq lays out.
    if unsafe { libc::ioctl(file.as_raw_fd(), TUNSETIFF, &mut req) } < 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::new(e.kind(), format!("tap {name}: {e}")));
    }
    Ok(file)
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
