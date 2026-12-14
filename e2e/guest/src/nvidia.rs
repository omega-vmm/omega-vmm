//! A GPU through NVIDIA's driver: opening it boots its GSP, which takes DMA
//! and interrupts; then nvidia-smi asks it what it is.

use crate::check::{expect, ok};
use crate::pci;
use anyhow::{Context, Result, ensure};
use std::ffi::CString;
use std::fs::{self, File};
use std::process::Command;

/// The character devices' major number, which the driver registers.
const MAJOR: u32 = 195;

pub(crate) fn run(vendor: &str, device: &str) -> Result<()> {
    let dev = pci::find(vendor, device)?;
    expect("driver", &pci::driver(&dev), "nvidia")?;
    for (name, minor) in [("nvidiactl", 255), ("nvidia0", 0)] {
        mknod(name, minor)?;
    }
    let gpu = File::open("/dev/nvidia0").context("opening the GPU")?;
    ok("the GPU initialized");
    let irqs = interrupts()?;
    ensure!(irqs > 0, "no interrupts from the GPU");
    ok(format_args!("{irqs} interrupts"));
    let smi = Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,pci.bus_id,memory.total",
            "--format=csv,noheader",
        ])
        .output()
        .context("nvidia-smi")?;
    let out = String::from_utf8_lossy(&smi.stdout);
    ensure!(smi.status.success(), "nvidia-smi: {}", out.trim());
    let [name, bus, memory] = out.trim().split(", ").collect::<Vec<_>>()[..] else {
        anyhow::bail!("nvidia-smi said {out:?}");
    };
    let want = format!("0000{}", pci::bdf(&dev));
    expect("nvidia-smi's bus ID", &bus.to_lowercase(), &want)?;
    ok(format_args!("nvidia-smi: {name}, {memory}"));
    drop(gpu);
    Ok(())
}

fn mknod(name: &str, minor: u32) -> Result<()> {
    let path = CString::new(format!("/dev/{name}"))?;
    let dev = libc::makedev(MAJOR, minor);
    // SAFETY: `path` is NUL-terminated.
    let ret = unsafe { libc::mknod(path.as_ptr(), libc::S_IFCHR | 0o666, dev) };
    ensure!(
        ret == 0,
        "mknod {name}: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// The interrupts the driver's vectors have taken, on every CPU.
fn interrupts() -> Result<u64> {
    let table = fs::read_to_string("/proc/interrupts")?;
    let counts = table
        .lines()
        .filter(|l| l.trim_end().ends_with("nvidia"))
        .flat_map(|l| {
            l.split_whitespace()
                .skip(1)
                .map_while(|n| n.parse::<u64>().ok())
        });
    Ok(counts.sum())
}
