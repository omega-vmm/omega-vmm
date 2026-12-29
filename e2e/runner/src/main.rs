//! `e2e bench`: how fast the VMM's devices are. Logs go to build/bench/.

mod bench;

use anyhow::Result;
use clap::{Parser, Subcommand};
use e2e_runner::Image;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The multi-queue tap of tools/tap-pair.sh.
const TAP: &str = "omega-mq0";
const TOP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

#[derive(Parser, Debug)]
struct Args {
    #[command(subcommand)]
    test: Test,
}

#[derive(Subcommand, Debug)]
enum Test {
    /// Not a test: how fast virtio-blk, virtio-net and virtio-vsock are,
    /// the disk also behind each IOMMU, on the tap omega-mq0. The disk is
    /// a file in TMPDIR, to be in memory.
    Bench {
        #[arg(long, default_value_t = 3)]
        runs: usize,
        /// Another omega-vmm to compare with.
        #[arg(long, value_name = "PROGRAM")]
        base: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    let args = Args::parse();
    let status = match args.test {
        Test::Bench { runs, base } => bench::run(runs, base),
    };
    match status {
        Ok(status) => ExitCode::from(status),
        Err(e) => {
            eprintln!("e2e: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn build() -> PathBuf {
    Path::new(TOP).join("build")
}

/// This checkout's VMM, beside this program, and its guest image.
fn image() -> Result<Image> {
    let exe = std::env::current_exe()?;
    Ok(Image {
        vmm: exe.with_file_name("omega-vmm"),
        kernel: build().join("vmlinuz"),
        initramfs: vec![build().join("guest.cpio")],
        cloudimg: build().join("cloudimg"),
    })
}
