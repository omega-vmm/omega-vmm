//! A tap for guests of this guest, of a name and queues as
//! tools/tap-pair.sh gives them, where this guest is `echo::ADDR`.

use crate::sys;
use anyhow::{Context, Result, ensure};
use e2e_protocol::echo;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;

const TUNSETIFF: libc::Ioctl = 0x4004_54ca_u32 as libc::Ioctl;
const TUNSETPERSIST: libc::Ioctl = 0x4004_54cb_u32 as libc::Ioctl;

/// Makes the tap `name`, which outlives this program.
pub fn run(name: &str) -> Result<()> {
    // busybox's tunctl makes none of several queues.
    let node = "/dev/net/tun";
    let tun = (OpenOptions::new().read(true).write(true).open(node)).context(node)?;
    ensure!(name.len() < libc::IFNAMSIZ, "{name} is too long");
    // struct ifreq: the name, then the flags.
    let mut request = [0_u8; 40];
    request[..name.len()].copy_from_slice(name.as_bytes());
    let flags = libc::IFF_TAP | libc::IFF_NO_PI | libc::IFF_MULTI_QUEUE | libc::IFF_VNET_HDR;
    let flags = u16::try_from(flags)?;
    request[libc::IFNAMSIZ..][..2].copy_from_slice(&flags.to_ne_bytes());
    // SAFETY: the kernel reads and writes a struct ifreq, of 40 bytes.
    let made = unsafe { libc::ioctl(tun.as_raw_fd(), TUNSETIFF, request.as_mut_ptr()) };
    ensure!(made == 0, "tap {name}: {}", io::Error::last_os_error());
    // SAFETY: takes a number.
    let kept = unsafe { libc::ioctl(tun.as_raw_fd(), TUNSETPERSIST, 1) };
    ensure!(kept == 0, "tap {name}: {}", io::Error::last_os_error());
    let addr = format!("{}/24", echo::ADDR.ip());
    sys::run("ip", &["addr", "add", &addr, "dev", name])?;
    sys::run("ip", &["link", "set", name, "up"])
}
