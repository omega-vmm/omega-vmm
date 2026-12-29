//! virtio-net, a chip's or the VMM's, against the host end of its tap
//! or the peer on its socket.

use crate::check::expect;
use crate::pci;
use crate::sys;
use anyhow::{Context, Result};
use e2e_protocol::echo;
use std::process::Command;
use virtio_bindings::virtio_ids::VIRTIO_ID_NET;

/// The echo requests `run` sends.
pub const PINGS: u64 = 3 + 3 + 50;

pub fn run() -> Result<()> {
    let dev = pci::virtio(VIRTIO_ID_NET)?;
    expect("driver", &pci::driver(&dev), "virtio-pci")?;
    let ifc = pci::virtio_child(&dev, "net").context("no network interface")?;
    sys::run("ip", &["link", "set", &ifc, "up"])?;
    let addr = format!("{}/24", echo::GUEST);
    sys::run("ip", &["addr", "add", &addr, "dev", &ifc])?;
    expect("replies to 3 pings", &replies(&["-c", "3"])?, &3)?;
    let full = replies(&["-c", "3", "-s", "1472"])?;
    expect("replies to 3 full-size pings", &full, &3)?;
    let quick = replies(&["-c", "50", "-i", "0.01", "-s", "200"])?;
    expect("replies to 50 quick pings", &quick, &50)
}

/// How many of the pings `args` asks for were answered.
fn replies(args: &[&str]) -> Result<u32> {
    let out = Command::new("ping")
        .args(args)
        .args(["-W", "5", &echo::ADDR.ip().to_string()])
        .output()?;
    let out = String::from_utf8_lossy(&out.stdout);
    // busybox says "3 packets received", iputils "3 received".
    let received = out.split(", ").find_map(|s| {
        (s.strip_suffix(" packets received")).or_else(|| s.strip_suffix(" received"))
    });
    let received = received.with_context(|| format!("ping said: {out}"))?;
    Ok(received.parse()?)
}
