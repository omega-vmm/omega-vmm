//! virtio-net, a chip's or the VMM's, against the host end of its tap at
//! 10.0.0.1.

use crate::check::expect;
use crate::pci;
use anyhow::{Context, Result, ensure};
use std::process::Command;

/// The echo requests `run` sends.
pub(crate) const PINGS: u64 = 3 + 3 + 50;

pub(crate) fn run() -> Result<()> {
    let dev = pci::find("0x1af4", "0x1041")?;
    expect("driver", &pci::driver(&dev), "virtio-pci")?;
    let ifc = pci::virtio_child(&dev, "net").context("no network interface")?;
    ip(&["link", "set", &ifc, "up"])?;
    ip(&["addr", "add", "10.0.0.2/24", "dev", &ifc])?;
    expect("replies to 3 pings", &replies(&["-c", "3"])?, &3)?;
    let full = replies(&["-c", "3", "-s", "1472"])?;
    expect("replies to 3 full-size pings", &full, &3)?;
    let quick = replies(&["-c", "50", "-i", "0.01", "-s", "200"])?;
    expect("replies to 50 quick pings", &quick, &50)
}

fn ip(args: &[&str]) -> Result<()> {
    let status = Command::new("ip").args(args).status()?;
    ensure!(status.success(), "ip {}", args.join(" "));
    Ok(())
}

/// How many of the pings `args` asks for were answered.
fn replies(args: &[&str]) -> Result<u32> {
    let out = Command::new("ping")
        .args(args)
        .args(["-W", "5", "10.0.0.1"])
        .output()?;
    let out = String::from_utf8_lossy(&out.stdout);
    let received = out
        .split(", ")
        .find_map(|s| s.strip_suffix(" packets received"));
    let received = received.with_context(|| format!("ping said: {out}"))?;
    Ok(received.parse()?)
}
